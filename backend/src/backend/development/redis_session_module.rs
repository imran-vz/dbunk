//! Single-item additions only. Reviews never reserve or create keys, and
//! their private arguments are also the arguments of the displayed command.
use super::*;
use redis::Value;
use std::sync::Arc;
use uuid::Uuid;

const STALE: &str = "The key, item or session changed. Refresh the key before editing";
const ACCESS: &str =
    "Module edits require Redis 7 or later with EVAL_RO, EVAL, TYPE, PEXPIRETIME and module access";
const UNKNOWN: &str =
    "Redis could not confirm the addition. Check the key and expiry before retrying";
const MAX_EXACT: i64 = (1 << 53) - 1;
const ITEM_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedisModuleEdit {
    Bloom,
    Cuckoo,
    CountMin,
    TopK,
    TDigest,
    TimeSeries,
}

impl RedisModuleEdit {
    fn metric(self) -> &'static str {
        match self {
            Self::Bloom | Self::Cuckoo => "Number of items inserted",
            Self::CountMin => "count",
            Self::TopK => "k",
            Self::TDigest => "Observations",
            Self::TimeSeries => "lastTimestamp",
        }
    }
}

#[derive(PartialEq)]
pub(super) struct Snapshot {
    epoch: Uuid,
    db: u8,
    key: String,
    kind: RedisModuleEdit,
    metric: i64,
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.kind, f)
    }
}

impl Snapshot {
    pub(super) fn capture(
        epoch: Uuid,
        db: u8,
        key: &str,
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
            "TSDB-TYPE" if !key.eq_ignore_ascii_case("DEBUG") => RedisModuleEdit::TimeSeries,
            _ => return None,
        };
        let metric = if kind == RedisModuleEdit::TimeSeries {
            match fields.first() {
                Some((RedisValue::Int(time @ 0..=MAX_EXACT), _)) => *time,
                None => -1,
                _ => return None,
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
    write: Vec<String>,
    fingerprint: String,
    count: Option<i64>,
}

impl RedisModuleReview {
    pub fn command(&self) -> String {
        self.write
            .iter()
            .map(|s| quote_arg(s.as_bytes()))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Approximate count of the selected item, where available.
    pub fn count(&self) -> Option<i64> {
        self.count
    }

    fn prepare(
        snapshot: Arc<Snapshot>,
        value: String,
        amount: Option<u32>,
        timestamp: Option<i64>,
    ) -> Result<Self, RedisSessionError> {
        use RedisModuleEdit::*;
        let kind = snapshot.kind;
        if (kind != CountMin && amount.is_some()) || (kind == TimeSeries) != timestamp.is_some() {
            return Err(failed("Unexpected module edit options"));
        }
        if value.is_empty() || value.len() > ITEM_BYTES || value.chars().any(char::is_control) {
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
            Bloom => vec![
                "BF.INSERT".into(),
                key,
                "NOCREATE".into(),
                "ITEMS".into(),
                value,
            ],
            Cuckoo => vec![
                "CF.INSERTNX".into(),
                key,
                "NOCREATE".into(),
                "ITEMS".into(),
                value,
            ],
            CountMin => {
                let n = amount.unwrap_or(1);
                if !(1..=1_000_000).contains(&n) {
                    return Err(failed("Enter an increment from 1 to 1000000"));
                }
                vec!["CMS.INCRBY".into(), key, value, n.to_string()]
            }
            TopK => vec!["TOPK.ADD".into(), key, value],
            TDigest => vec!["TDIGEST.ADD".into(), key, numeric()?],
            TimeSeries => {
                let ts = timestamp
                    .filter(|ts| (0..=MAX_EXACT).contains(ts) && *ts > snapshot.metric)
                    .ok_or_else(|| {
                        failed("Enter a timestamp in milliseconds after the latest sample")
                    })?;
                vec![
                    "TS.ADD".into(),
                    key,
                    ts.to_string(),
                    numeric()?,
                    "ON_DUPLICATE".into(),
                    "BLOCK".into(),
                ]
            }
        };
        Ok(Self {
            snapshot,
            write,
            fingerprint: String::new(),
            count: None,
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
            eval.to_string(),
            GUARD.into(),
            "1".into(),
            self.snapshot.key.clone(),
            self.fingerprint.clone(),
            self.snapshot.metric.to_string(),
            self.write[0].clone(),
        ];
        args.extend_from_slice(&self.write[2..]);
        for command in [&self.write, &args] {
            let words: Vec<_> = command.iter().map(|s| s.as_bytes().to_vec()).collect();
            match admit(&words, true, policy, false) {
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
    /// One new filter item, a positive count-min increment, one additional
    /// occurrence of a ranked item, or a finite t-digest observation.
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
        let Value::Array(reply) = self.guard_addition(&review).await? else {
            return Err(failed(ACCESS));
        };
        let [Value::BulkString(hash), Value::Int(count)] = reply.as_slice() else {
            return Err(failed(ACCESS));
        };
        if hash.len() != 40 || !hash.iter().all(u8::is_ascii_hexdigit) || *count < -1 {
            return Err(failed(ACCESS));
        }
        review.fingerprint = String::from_utf8(hash.clone()).map_err(|_| failed(ACCESS))?;
        review.count = (*count >= 0).then_some(*count);
        Ok(review)
    }

    pub async fn apply_module(&self, review: RedisModuleReview) -> Result<(), RedisSessionError> {
        if review.fingerprint.is_empty() {
            return Err(failed(STALE));
        }
        self.guard_addition(&review).await.map(|_| ())
    }

    async fn guard_addition(&self, review: &RedisModuleReview) -> Result<Value, RedisSessionError> {
        let command = review.command_for(self.policy)?;
        let m = &review.snapshot;
        let active = self.edit_guard(m.epoch, STALE).await?;
        let node = active
            .routes
            .as_ref()
            .map_or(0, |routes| routes.owner(routing::slot(m.key.as_bytes())));
        let mut lane = active.browse[node].lock().await;
        let mut guard = cluster_session::InFlight(Some(&active));
        if let Err(error) = active.switch_db(&mut lane, m.db).await {
            guard.0 = None;
            return Err(error);
        }
        let result = tokio::time::timeout(
            REDIS_COMMAND_TIMEOUT,
            command.query_async::<Value>(&mut lane.connection),
        )
        .await;
        guard.0 = None;
        let checking = review.fingerprint.is_empty();
        // Only documented pre-write statuses are definite failures. Nothing
        // after redis.pcall(write) can promise a rollback or trigger a retry.
        match result {
            Ok(Ok(value @ Value::Array(_))) if checking => Ok(value),
            Ok(Ok(Value::Int(1))) if !checking => Ok(Value::Int(1)),
            Ok(Ok(Value::Int(0))) => Err(failed(STALE)),
            Ok(Ok(Value::Int(-1))) => Err(failed(ACCESS)),
            Ok(Ok(Value::Int(-2))) => Err(failed(
                "The filter reports that this item may already exist",
            )),
            Ok(Ok(Value::Int(-3))) => Err(failed(
                "Only ranked items can be incremented without risking eviction",
            )),
            Ok(Ok(Value::Int(-4))) => Err(failed("This addition could overflow a module counter")),
            Ok(Ok(Value::Int(-5))) => Err(failed(
                "Append requires a series without retention, compaction rules or IGNORE filters",
            )),
            Ok(Err(error)) if error.code() == Some("NOPERM") => Err(failed(ACCESS)),
            Ok(Err(error)) if checking && error.code().is_some() => Err(failed(ACCESS)),
            _ if checking => {
                Err(active.lose("Redis could not complete the read-only review".into()))
            }
            _ => Err(active.lose(UNKNOWN.into())),
        }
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
    ['TDIGEST.ADD'] = {'TDIS-TYPE', 'TDIGEST.INFO', 'Observations'},
    ['TS.ADD']      = {'TSDB-TYPE', 'TS.INFO', 'lastTimestamp'}
}
local spec, allowed = types[op], redis.acl_check_cmd
if not spec or not allowed or not allowed('TYPE',key) or not allowed('PEXPIRETIME',key)
    or not allowed(spec[2],key) or not allowed(op,key,unpack(ARGV,4)) then return -1 end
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
local metric, count = fields[spec[3]], -1
if op == 'TS.ADD' then
    if fields.sourceKey ~= false or type(fields.rules) ~= 'table' or next(fields.rules)
        or fields.retentionTime ~= 0 or (fields.ignoreMaxTimeDiff or 0) ~= 0
        or tonumber(scalar(fields.ignoreMaxValDiff or 0)) ~= 0 then return -5 end
    if fields.totalSamples == 0 then metric = -1 end
    if not metric or tonumber(ARGV[4]) <= metric then return 0 end
    -- Do not include arbitrary labels, rules or key names in the token.
    info = {fields.totalSamples,fields.firstTimestamp,fields.chunkSize,fields.duplicatePolicy}
end
if metric ~= expected then return 0 end
if metric >= 9007199254740991 then return -4 end
if op == 'BF.INSERT' or op == 'CF.INSERTNX' then
    local lookup = op == 'BF.INSERT' and 'BF.EXISTS' or 'CF.EXISTS'
    local present = redis.pcall(lookup,key,ARGV[6])
    if present == 1 then return -2 end
    if present ~= 0 then return -1 end
elseif op == 'CMS.INCRBY' or op == 'TOPK.ADD' then
    local top = op == 'TOPK.ADD'
    if top then
        local ranked = redis.pcall('TOPK.QUERY',key,ARGV[4])
        if ranked.err then return -1 end
        if ranked[1] ~= 1 then return -3 end
    end
    local result = redis.pcall(top and 'TOPK.COUNT' or 'CMS.QUERY',key,ARGV[4])
    count = result[1]
    if type(count) ~= 'number' or count < 0 then return -1 end
    local by = top and 1 or tonumber(ARGV[5])
    if count + by >= 4294967295 or metric + by >= 9007199254740991 then return -4 end
end
local token = redis.sha1hex(cjson.encode(info)..string.format('/%.0f/%.0f',expiry,count))
if prior == '' then return {token,count} end
if prior ~= token then return 0 end

-- Exactly one write. Any unexpected result beyond this point is ambiguous.
local reply = redis.pcall(op,key,unpack(ARGV,4))
if redis.pcall('PEXPIRETIME',key) ~= expiry then return -9 end
if op == 'TS.ADD' then
    if reply ~= tonumber(ARGV[4]) then return -9 end
elseif type(reply) ~= 'table' or reply.err then return -9
elseif op == 'TDIGEST.ADD' then
    if reply.ok ~= 'OK' then return -9 end
elseif op == 'TOPK.ADD' then
    if #reply ~= 1 or reply[1] ~= false then return -9 end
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
            assert!(prepare(kind, "a b", Some(1)).is_err());
            assert!(prepare(kind, &"x".repeat(ITEM_BYTES + 1), None).is_err());
        }
        for invalid in ["NaN", "inf", "-inf", "1e999", "1 2"] {
            assert!(prepare(RedisModuleEdit::TDigest, invalid, None).is_err());
        }
        let review = prepare(RedisModuleEdit::TDigest, "4.250", None).unwrap();
        assert_eq!(review.command(), "TDIGEST.ADD key 4.25");
    }
}
