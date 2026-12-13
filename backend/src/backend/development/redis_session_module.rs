//! Single-item additions only. Reviews never reserve or create keys, and
//! their private arguments are also the arguments of the displayed command.
use super::*;
use redis::Value;
use std::sync::Arc;
use uuid::Uuid;

#[path = "redis_session_stream.rs"]
mod stream;

enum Guarded {
    Reply(Value),
    Watch([u8; 32]),
}

const STALE: &str = "The key, item or session changed. Refresh the key before editing";
const ACCESS: &str =
    "Key edits require Redis 7 or later with EVAL_RO, EVAL, TYPE, PEXPIRETIME and access to the type-specific commands";
const UNKNOWN: &str =
    "Redis could not confirm the addition. Check the key and expiry before retrying";
const MAX_EXACT: i64 = (1 << 53) - 1;
const ITEM_BYTES: usize = 4096;
pub(super) const STREAM_GUARD: &str = include_str!("redis_session_stream.lua");
const STREAM_INPUT: &str =
    r#"Enter 1 to 64 field and value pairs as JSON, such as [["kind","sale"]]"#;

fn stream_id(id: &str) -> bool {
    let part = |n: &str| {
        !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u64>().is_ok()
    };
    id.split_once('-')
        .is_some_and(|(ms, seq)| part(ms) && part(seq))
        && id != "0-0"
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedisModuleEdit {
    Bloom,
    Cuckoo,
    CountMin,
    TopK,
    TDigest,
    TimeSeries,
    Stream,
}

impl RedisModuleEdit {
    fn metric(self) -> &'static str {
        match self {
            Self::Bloom | Self::Cuckoo => "Number of items inserted",
            Self::CountMin => "count",
            Self::TopK => "k",
            Self::TDigest => "Observations",
            Self::TimeSeries => "lastTimestamp",
            Self::Stream => "length",
        }
    }
}

#[derive(PartialEq)]
pub(super) struct Snapshot {
    epoch: Uuid,
    db: u8,
    key: Vec<u8>,
    kind: RedisModuleEdit,
    metric: i64,
    latest_value: Option<String>,
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.kind, f)
    }
}

impl Snapshot {
    pub(super) fn stream(
        epoch: Uuid,
        db: u8,
        key: &[u8],
        length: Option<u64>,
        entries: &[key_inspector::StreamEntry],
    ) -> Option<Self> {
        let length = length?;
        if key.len() + STREAM_GUARD.len() + ITEM_BYTES + 512 > REDIS_COMMAND_BYTES
            || length >= MAX_EXACT as u64
            || entries.len() as u64 != length.min(u64::from(REDIS_INSPECT_ITEMS))
            || entries.iter().any(|row| !stream_id(&row.id))
        {
            return None;
        }
        let first = entries.first().map_or("", |row| row.id.as_str());
        let last = if entries.len() as u64 == length {
            entries.last().map_or("", |row| row.id.as_str())
        } else {
            ""
        };
        Some(Self {
            epoch,
            db,
            key: key.into(),
            kind: RedisModuleEdit::Stream,
            metric: length as i64,
            latest_value: Some(format!("{first}/{last}")),
        })
    }

    pub(super) fn capture(
        epoch: Uuid,
        db: u8,
        key: &[u8],
        name: &str,
        fields: &[(RedisValue, RedisValue)],
    ) -> Option<Self> {
        if key.len() + GUARD.len() + ITEM_BYTES + 256 > REDIS_COMMAND_BYTES {
            return None;
        }
        let kind = match name {
            "MBbloom--" => RedisModuleEdit::Bloom,
            "MBbloomCF" => RedisModuleEdit::Cuckoo,
            "CMSk-TYPE" => RedisModuleEdit::CountMin,
            "TopK-TYPE" => RedisModuleEdit::TopK,
            "TDIS-TYPE" => RedisModuleEdit::TDigest,
            "TSDB-TYPE" if !key.eq_ignore_ascii_case(b"DEBUG") => RedisModuleEdit::TimeSeries,
            _ => return None,
        };
        let mut latest_value = None;
        let metric = if kind == RedisModuleEdit::TimeSeries {
            match fields.first() {
                Some(row) => {
                    let (time, value) = sample::point(row)?;
                    if time > MAX_EXACT {
                        return None;
                    }
                    latest_value = Some(value);
                    time
                }
                None => -1,
            }
        } else {
            fields
                .iter()
                .find_map(|(name, value)| match (name, value) {
                    (
                        RedisValue::Text(s) | RedisValue::Status(s),
                        RedisValue::Int(n @ 0..=MAX_EXACT),
                    ) if s == kind.metric() => Some(*n),
                    _ => None,
                })?
        };
        Some(Self {
            epoch,
            db,
            key: key.into(),
            kind,
            metric,
            latest_value,
        })
    }
}

impl RedisKeyInspection {
    pub fn module_edit(&self) -> Option<RedisModuleEdit> {
        self.module.as_ref().map(|m| m.kind)
    }
}

/// Only a successful, read-only preflight can produce a consumable review.
pub struct RedisModuleReview {
    snapshot: Arc<Snapshot>,
    write: Vec<Vec<u8>>,
    fingerprint: String,
    watched: Option<[u8; 32]>,
    count: Option<i64>,
    may_displace: bool,
}

impl RedisModuleReview {
    pub fn command(&self) -> String {
        self.write
            .iter()
            .map(|s| quote_arg(s))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Approximate count of the selected item, where available.
    pub fn count(&self) -> Option<i64> {
        self.count
    }

    /// TOPK.INFO has no occupancy or minimum. An unranked item can enter
    /// the heap and replace a member. Never promise which member will leave.
    pub fn may_displace(&self) -> bool {
        self.may_displace
    }

    fn prepare(
        snapshot: Arc<Snapshot>,
        value: String,
        amount: Option<u32>,
        timestamp: Option<i64>,
    ) -> Result<Self, RedisSessionError> {
        use RedisModuleEdit::*;
        let kind = snapshot.kind;
        if (!matches!(kind, CountMin | TopK) && amount.is_some())
            || (kind == TimeSeries) != timestamp.is_some()
        {
            return Err(failed("Unexpected module edit options"));
        }
        if value.is_empty()
            || value.len() > ITEM_BYTES
            || (kind != Stream && value.chars().any(char::is_control))
        {
            return Err(failed(
                "Enter an item of 1 to 4096 bytes without control characters",
            ));
        }
        let key = snapshot.key.clone();
        let numeric = || {
            let n = value
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .ok_or_else(|| failed("Enter a finite number"))?;
            let text = n.to_string();
            Ok::<_, RedisSessionError>(if text.len() > 128 {
                format!("{n:e}")
            } else {
                text
            })
        };
        let write = match kind {
            Stream => {
                let pairs: Vec<[String; 2]> =
                    serde_json::from_str(&value).map_err(|_| failed(STREAM_INPUT))?;
                if !(1..=64).contains(&pairs.len())
                    || pairs.iter().any(|[field, _]| field.is_empty())
                {
                    return Err(failed(STREAM_INPUT));
                }
                let mut words = vec!["XADD".into(), key, "NOMKSTREAM".into(), "*".into()];
                words.extend(pairs.into_iter().flatten().map(String::into_bytes));
                words
            }
            Bloom => vec![
                "BF.INSERT".into(),
                key,
                "NOCREATE".into(),
                "ITEMS".into(),
                value.into_bytes(),
            ],
            Cuckoo => vec![
                "CF.INSERTNX".into(),
                key,
                "NOCREATE".into(),
                "ITEMS".into(),
                value.into_bytes(),
            ],
            CountMin => {
                let n = amount.unwrap_or(1);
                if !(1..=1_000_000).contains(&n) {
                    return Err(failed("Enter an increment from 1 to 1000000"));
                }
                vec![
                    "CMS.INCRBY".into(),
                    key,
                    value.into_bytes(),
                    n.to_string().into_bytes(),
                ]
            }
            TopK => match amount {
                None => vec!["TOPK.ADD".into(), key, value.into_bytes()],
                Some(n @ 1..=100_000) => vec![
                    "TOPK.INCRBY".into(),
                    key,
                    value.into_bytes(),
                    n.to_string().into_bytes(),
                ],
                _ => return Err(failed("Enter a Top-K increment from 1 to 100000")),
            },
            TDigest => vec!["TDIGEST.ADD".into(), key, numeric()?.into_bytes()],
            TimeSeries => {
                let ts = timestamp
                    .filter(|ts| (0..=MAX_EXACT).contains(ts))
                    .ok_or_else(|| failed("Enter a nonnegative timestamp in milliseconds"))?;
                if ts == snapshot.metric {
                    return Err(failed(
                        "A sample exists at this timestamp. Edit the existing sample",
                    ));
                }
                vec![
                    "TS.ADD".into(),
                    key,
                    ts.to_string().into_bytes(),
                    numeric()?.into_bytes(),
                    "ON_DUPLICATE".into(),
                    "BLOCK".into(),
                ]
            }
        };
        Ok(Self {
            snapshot,
            write,
            fingerprint: String::new(),
            watched: None,
            count: None,
            may_displace: false,
        })
    }

    fn command_for(&self, policy: RedisPolicy) -> Result<redis::Cmd, RedisSessionError> {
        if policy.read_only {
            return Err(failed("This connection is read-only"));
        }
        // RedisBloom 2.8 registers TOPK.COUNT as a write, even though it
        // only looks up a count. Its review still stops before the mutation.
        let eval = if self.fingerprint.is_empty() && self.snapshot.kind != RedisModuleEdit::TopK {
            "EVAL_RO"
        } else {
            "EVAL"
        };
        let mut args = vec![
            eval.as_bytes().to_vec(),
            if self.snapshot.kind == RedisModuleEdit::Stream {
                STREAM_GUARD.into()
            } else {
                GUARD.into()
            },
            "1".into(),
            self.snapshot.key.clone(),
            self.fingerprint.as_bytes().to_vec(),
            self.snapshot.metric.to_string().into_bytes(),
            self.write[0].clone(),
        ];
        args.extend_from_slice(&self.write[2..]);
        if matches!(
            self.snapshot.kind,
            RedisModuleEdit::TimeSeries | RedisModuleEdit::Stream
        ) {
            // Guard input only. The script removes this before ACL checks
            // and executes exactly the command displayed in the review.
            args.push(
                self.snapshot
                    .latest_value
                    .as_deref()
                    .unwrap_or_default()
                    .as_bytes()
                    .to_vec(),
            );
        }
        for command in [&self.write, &args] {
            match admit(command, true, policy, false) {
                None => (),
                Some(RedisConsoleOutcome::Refused { reason }) => {
                    return Err(RedisSessionError::Failed(reason))
                }
                _ => return Err(failed("Module edits are not allowed on this connection")),
            }
        }
        let mut command = redis::cmd(eval);
        command.arg(&args[1..]);
        Ok(command)
    }
}

fn failed(reason: &str) -> RedisSessionError {
    RedisSessionError::Failed(reason.into())
}

impl RedisSession {
    /// One new filter item, a positive count-min or Top-K increment,
    /// a finite t-digest observation, or a stream entry represented by a JSON
    /// array of ordered string pairs. The default increment is one.
    pub async fn review_module(
        &self,
        inspection: &RedisKeyInspection,
        value: String,
        amount: Option<u32>,
    ) -> Result<RedisModuleReview, RedisSessionError> {
        self.review_addition(inspection, value, amount, None).await
    }

    pub async fn review_append(
        &self,
        inspection: &RedisKeyInspection,
        timestamp: i64,
        value: String,
    ) -> Result<RedisModuleReview, RedisSessionError> {
        if inspection
            .module
            .as_ref()
            .is_some_and(|m| timestamp <= m.metric)
        {
            return Err(failed(
                "Enter a timestamp in milliseconds after the latest sample",
            ));
        }
        self.review_insert_sample(inspection, timestamp, value)
            .await
    }

    /// Add an absent point inside the retained range, or append without
    /// expiring any existing point. Never modify a compaction source or target.
    pub async fn review_insert_sample(
        &self,
        inspection: &RedisKeyInspection,
        timestamp: i64,
        value: String,
    ) -> Result<RedisModuleReview, RedisSessionError> {
        self.review_addition(inspection, value, None, Some(timestamp))
            .await
    }

    async fn review_addition(
        &self,
        inspection: &RedisKeyInspection,
        value: String,
        amount: Option<u32>,
        timestamp: Option<i64>,
    ) -> Result<RedisModuleReview, RedisSessionError> {
        let snapshot = inspection.module.clone().ok_or_else(|| failed(STALE))?;
        let mut review = RedisModuleReview::prepare(snapshot, value, amount, timestamp)?;
        let reply = match self.guard_addition(&review).await? {
            Guarded::Watch(stamp) => {
                review.watched = Some(stamp);
                return Ok(review);
            }
            Guarded::Reply(Value::Array(reply)) => reply,
            _ => return Err(failed(ACCESS)),
        };
        let [Value::BulkString(hash), Value::Int(count), extra @ ..] = reply.as_slice() else {
            return Err(failed(ACCESS));
        };
        if hash.len() != 40 || !hash.iter().all(u8::is_ascii_hexdigit) || *count < -1 {
            return Err(failed(ACCESS));
        }
        review.may_displace = match (review.snapshot.kind, extra) {
            (RedisModuleEdit::TopK, [Value::Int(ranked @ 0..=1)]) => {
                let by = i64::from(amount.unwrap_or(1));
                if *count < 0 || (*ranked == 1 && *count == 0) || *count >= i64::from(u32::MAX) - by
                {
                    return Err(failed("This addition could overflow a module counter"));
                }
                *ranked == 0
            }
            (RedisModuleEdit::TopK, _) => return Err(failed(ACCESS)),
            (_, []) => false,
            _ => return Err(failed(ACCESS)),
        };
        review.fingerprint = String::from_utf8(hash.clone()).map_err(|_| failed(ACCESS))?;
        review.count = (*count >= 0).then_some(*count);
        Ok(review)
    }

    pub async fn apply_module(&self, review: RedisModuleReview) -> Result<(), RedisSessionError> {
        self.apply_module_with_id(review).await.map(|_| ())
    }

    /// Return the generated entry ID for XADD. Module additions have no ID.
    pub async fn apply_module_with_id(
        &self,
        review: RedisModuleReview,
    ) -> Result<Option<String>, RedisSessionError> {
        if review.fingerprint.is_empty() && review.watched.is_none() {
            return Err(failed(STALE));
        }
        match self.guard_addition(&review).await? {
            Guarded::Reply(Value::BulkString(id)) => {
                Ok(Some(String::from_utf8(id).map_err(|_| failed(UNKNOWN))?))
            }
            Guarded::Reply(Value::Int(1)) => Ok(None),
            _ => Err(failed(UNKNOWN)),
        }
    }

    async fn guard_addition(
        &self,
        review: &RedisModuleReview,
    ) -> Result<Guarded, RedisSessionError> {
        let command = review.command_for(self.policy)?;
        let m = &review.snapshot;
        let active = self.edit_guard(m.epoch, STALE).await?;
        let node = active
            .routes
            .as_ref()
            .map_or(0, |routes| routes.owner(routing::slot(&m.key)));
        let mut lane = active.browse[node].lock().await;
        let mut guard = cluster_session::InFlight(Some(&active));
        if let Err(error) = active.switch_db(&mut lane, m.db).await {
            guard.0 = None;
            return Err(error);
        }
        if let Some(stamp) = review.watched {
            let result = tokio::time::timeout(
                self.timeouts.command,
                active.watched_append(&mut lane.connection, review, stamp),
            )
            .await
            .map_err(|_| active.lose(UNKNOWN.into()))?;
            guard.0 = None;
            return result.map(Guarded::Reply);
        }
        let result = tokio::time::timeout(
            self.timeouts.command,
            command.query_async::<Value>(&mut lane.connection),
        )
        .await;
        let checking = review.fingerprint.is_empty();
        if checking
            && m.kind == RedisModuleEdit::Stream
            && matches!(&result,
            Ok(Err(e)) if e.code() == Some("NOPERM"))
        {
            let read = active.stream_stamp(&mut lane.connection, m).await;
            guard.0 = None;
            return read.map(Guarded::Watch);
        }
        guard.0 = None;
        // Only documented pre-write statuses are definite failures. Nothing
        // after redis.pcall(write) can promise a rollback or trigger a retry.
        match result {
            Ok(Ok(value @ Value::Array(_))) if checking => Ok(value),
            Ok(Ok(Value::Int(1))) if !checking && m.kind != RedisModuleEdit::Stream => {
                Ok(Value::Int(1))
            }
            Ok(Ok(Value::BulkString(id)))
                if !checking
                    && m.kind == RedisModuleEdit::Stream
                    && std::str::from_utf8(&id).is_ok_and(stream_id) =>
            {
                Ok(Value::BulkString(id))
            }
            Ok(Ok(Value::Int(-11))) => Err(failed(
                "The stream counters or endpoint entries exceed the review limit",
            )),
            Ok(Ok(Value::Int(0))) => Err(failed(STALE)),
            Ok(Ok(Value::Int(-1))) => Err(failed(ACCESS)),
            Ok(Ok(Value::Int(-2))) => Err(failed(
                "The filter reports that this item may already exist",
            )),
            Ok(Ok(Value::Int(-4))) => Err(failed("This addition could overflow a module counter")),
            Ok(Ok(Value::Int(-5))) => Err(failed(
                "Check compaction rules and retention settings before adding samples",
            )),
            Ok(Ok(Value::Int(-6))) => Err(failed(
                "This timestamp is outside retention or would expire an existing sample",
            )),
            Ok(Ok(Value::Int(-7))) => Err(failed(
                "This sample falls inside the series IGNORE thresholds",
            )),
            Ok(Ok(Value::Int(-8))) => Err(failed(
                "A sample exists at this timestamp. Edit the existing sample",
            )),
            Ok(Ok(Value::Int(-10))) => Err(failed(
                "This Top-K increment is too large for the sketch depth",
            )),
            Ok(Err(error)) if error.code() == Some("NOPERM") => Err(failed(ACCESS)),
            Ok(Err(error)) if checking && error.code().is_some() => Err(failed(ACCESS)),
            _ if checking => {
                Err(active.lose("Redis could not complete the read-only review".into()))
            }
            _ => Err(active.lose(UNKNOWN.into())),
        }
        .map(Guarded::Reply)
    }
}

// The comparison token binds observable module settings, counters, absolute
// expiry and the requested item. DUMP would copy the entire key, and some
// modules compact their internal state while serializing. Two distinct keys
// with identical visible state cannot be distinguished by these commands.
pub(super) const GUARD: &str = r#"
local key, prior, expected, op = KEYS[1], ARGV[1], tonumber(ARGV[2]), ARGV[3]
local types = {
    ['BF.INSERT']   = {'MBbloom--', 'BF.INFO', 'Number of items inserted'},
    ['CF.INSERTNX'] = {'MBbloomCF', 'CF.INFO', 'Number of items inserted'},
    ['CMS.INCRBY']  = {'CMSk-TYPE', 'CMS.INFO', 'count'},
    ['TOPK.ADD']    = {'TopK-TYPE', 'TOPK.INFO', 'k'},
    ['TOPK.INCRBY'] = {'TopK-TYPE', 'TOPK.INFO', 'k'},
    ['TDIGEST.ADD'] = {'TDIS-TYPE', 'TDIGEST.INFO', 'Observations'},
    ['TS.ADD']      = {'TSDB-TYPE', 'TS.INFO', 'lastTimestamp'}
}
local spec, allowed = types[op], redis.acl_check_cmd
local write = {op,key,unpack(ARGV,4)}
local latest
if op == 'TS.ADD' then latest = table.remove(write) end
if not spec or not allowed or not allowed('TYPE',key) or not allowed('PEXPIRETIME',key)
    or not allowed(spec[2],key) or not allowed(unpack(write)) then return -1 end
if redis.pcall('TYPE',key).ok ~= spec[1] then return 0 end
local expiry = redis.pcall('PEXPIRETIME',key)
if type(expiry) ~= 'number' or expiry > 9007199254740991 then return -1 end
if expiry == -2 then return 0 end
local function scalar(v)
    if type(v) == 'table' then return v.ok end
    return v
end
local info = redis.pcall(spec[2],key)
if info.err or #info > 64 or #info % 2 ~= 0 then return -1 end
local fields = {}
for i=1,#info,2 do fields[scalar(info[i])] = info[i+1] end
-- A one-point range is bounded regardless of series length. Return false
-- only for an absent timestamp and nil for access or protocol errors.
local function point(ts)
    if not allowed('TS.RANGE',key,ts,ts,'COUNT',1) then return nil end
    local rows = redis.pcall('TS.RANGE',key,ts,ts,'COUNT',1)
    if rows.err then return nil end
    if #rows == 0 then return false end
    if #rows ~= 1 or type(rows[1]) ~= 'table' or rows[1][1] ~= tonumber(ts) then return nil end
    return tonumber(scalar(rows[1][2]))
end
local function exact(v)
    return type(v) == 'number' and v >= 0 and v <= 9007199254740991
end
local metric, count, ranked = fields[spec[3]], -1, nil
if op == 'TS.ADD' then
    local ts, value = tonumber(ARGV[4]), tonumber(ARGV[5])
    local first, retention = fields.firstTimestamp, fields.retentionTime
    local gap = fields.ignoreMaxTimeDiff or 0
    local delta = tonumber(scalar(fields.ignoreMaxValDiff or 0))
    if fields.sourceKey ~= false or type(fields.rules) ~= 'table' or next(fields.rules)
        or not exact(fields.totalSamples) or not exact(retention) or not exact(gap)
        or not delta or not (delta >= 0 and delta < math.huge) then return -5 end
    if fields.totalSamples == 0 then
        metric, first = -1, 0
        if latest ~= '' then return 0 end
    else
        if metric ~= expected then return 0 end
        if not exact(first) or not exact(metric) or first > metric then return -5 end
        local current = point(ARGV[2])
        if current == nil then return -1 end
        if current ~= tonumber(latest) then return 0 end
        -- Advancing the last timestamp can silently trim old data.
        -- A backfill must also be on or after the retained boundary.
        if retention > 0 and (ts - first > retention or metric - ts > retention) then return -6 end
        if ts > metric and ts - metric <= gap and math.abs(value-current) <= delta then return -7 end
    end
    local target = point(ARGV[4])
    if target == nil then return -1 end
    if target ~= false then return -8 end
    -- Do not include arbitrary labels, rules or key names in the token.
    -- cjson rounds long integer values, so preserve timestamps as strings.
    info = {string.format('%.0f/%.0f/%.0f/%.0f/%.17g',fields.totalSamples,first,retention,gap,delta),
            fields.chunkSize,fields.duplicatePolicy}
end
if metric ~= expected then return 0 end
if metric >= 9007199254740991 then return -4 end
if op == 'BF.INSERT' or op == 'CF.INSERTNX' then
    local lookup = op == 'BF.INSERT' and 'BF.EXISTS' or 'CF.EXISTS'
    local present = redis.pcall(lookup,key,ARGV[6])
    if present == 1 then return -2 end
    if present ~= 0 then return -1 end
elseif op == 'CMS.INCRBY' or op == 'TOPK.ADD' or op == 'TOPK.INCRBY' then
    local top = op ~= 'CMS.INCRBY'
    local by = op == 'TOPK.ADD' and 1 or tonumber(ARGV[5])
    if top then
        -- Worst-case work includes a decay loop per counter per increment.
        if not exact(fields.depth) or fields.depth == 0 or fields.depth * by > 500000 then return -10 end
        if not allowed('TOPK.QUERY',key,ARGV[4]) or not allowed('TOPK.COUNT',key,ARGV[4]) then return -1 end
        local membership = redis.pcall('TOPK.QUERY',key,ARGV[4])
        if membership.err or #membership ~= 1 then return -1 end
        ranked = membership[1]
        if ranked ~= 0 and ranked ~= 1 then return -1 end
    end
    local result = redis.pcall(top and 'TOPK.COUNT' or 'CMS.QUERY',key,ARGV[4])
    count = result[1]
    if result.err or #result ~= 1 or not exact(count) then return -1 end
    -- For a ranked item a zero estimate can mean its matching counters
    -- decayed below the heap minimum. Their headroom is unknowable.
    -- For an unranked item RedisBloom returns the maximum of all
    -- matching counters, including zero for a new item.
    if ranked == 1 and count == 0 then return -4 end
    if count + by >= 4294967295 or metric + by >= 9007199254740991 then return -4 end
end
local state = cjson.encode(info)..string.format('/%.0f/%.0f',expiry,count)
if ranked ~= nil then
    -- Never fetch TOPK.LIST. Its item bytes are unbounded even for k=1,
    -- and the module memory estimate omits those bytes.
    state = state..'/'..ranked..'/'..redis.sha1hex(cjson.encode(write))
end
local token = redis.sha1hex(state)
if prior == '' then
    if ranked ~= nil then return {token,count,ranked} end
    return {token,count}
end
if prior ~= token then return 0 end

-- Exactly one write. Any unexpected result beyond this point is ambiguous.
local reply = redis.pcall(unpack(write))
if redis.pcall('PEXPIRETIME',key) ~= expiry then return -9 end
if op == 'TS.ADD' then
    if reply ~= tonumber(ARGV[4]) or point(ARGV[4]) ~= tonumber(ARGV[5]) then return -9 end
elseif type(reply) ~= 'table' or reply.err then return -9
elseif op == 'TDIGEST.ADD' then
    if reply.ok ~= 'OK' then return -9 end
elseif op == 'TOPK.ADD' or op == 'TOPK.INCRBY' then
    if #reply ~= 1 then return -9 end
    if reply[1] ~= false then
        -- A displacement is a valid outcome only for a reviewed unranked
        -- item. Keep the displaced value on the server.
        if ranked ~= 0 or type(reply[1]) ~= 'string' then return -9 end
        local now = redis.pcall('TOPK.QUERY',key,ARGV[4])
        if now.err or #now ~= 1 or now[1] ~= 1 then return -9 end
    end
elseif op == 'CMS.INCRBY' then
    if reply[1] ~= count + tonumber(ARGV[5]) then return -9 end
elseif reply[1] ~= 1 then return -9 end
return 1
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn additions_keep_items_separate_and_numbers_finite() {
        let prepare = |kind, value: &str, amount| {
            let snapshot = Arc::new(Snapshot {
                epoch: Uuid::nil(),
                db: 0,
                key: "key".into(),
                kind,
                metric: 2,
                latest_value: None,
            });
            RedisModuleReview::prepare(snapshot, value.into(), amount, None)
        };
        for (kind, command) in [
            (
                RedisModuleEdit::Bloom,
                r#"BF.INSERT key NOCREATE ITEMS "a b""#,
            ),
            (
                RedisModuleEdit::Cuckoo,
                r#"CF.INSERTNX key NOCREATE ITEMS "a b""#,
            ),
            (RedisModuleEdit::TopK, r#"TOPK.ADD key "a b""#),
        ] {
            let review = prepare(kind, "a b", None).unwrap();
            assert_eq!(review.command(), command);
            if kind != RedisModuleEdit::TopK {
                assert!(prepare(kind, "a b", Some(1)).is_err());
            }
            assert!(prepare(kind, &"x".repeat(ITEM_BYTES + 1), None).is_err());
        }
        for invalid in ["NaN", "inf", "-inf", "1e999", "1 2"] {
            assert!(prepare(RedisModuleEdit::TDigest, invalid, None).is_err());
        }
        let review = prepare(RedisModuleEdit::TDigest, "4.250", None).unwrap();
        assert_eq!(review.command(), "TDIGEST.ADD key 4.25");
    }
}
