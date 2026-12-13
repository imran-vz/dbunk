//! Review replacements against the original bytes, never the displayed rows.
//! When scripting is denied, a single-write edit can instead use WATCH on
//! the same browse lane. Both paths recheck identity and preserve expiry.
use super::*;
use redis::Value;
use std::sync::Arc;
use uuid::Uuid;

const SCRIPT: &str = include_str!("redis_session_entry.lua");
const STALE: &str = "The key, value or session changed. Refresh before editing";
const ACCESS: &str =
    "Edits need access to Redis scripting or transactions and the key's read and write commands";
const UNKNOWN: &str = "Redis could not confirm this edit. Check the key before retrying";
const MAX_INPUT: usize = 64 * 1024;

fn failed(reason: &str) -> RedisSessionError {
    RedisSessionError::Failed(reason.into())
}

fn decode(text: &str, hex: bool) -> Option<Vec<u8>> {
    if !hex {
        return Some(text.as_bytes().to_vec());
    }
    let digits = text.strip_prefix("0x")?;
    if !digits.len().is_multiple_of(2) || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..digits.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).ok())
        .collect()
}

#[derive(PartialEq)]
struct Cell {
    selector: Vec<u8>,
    original: String,
    hex: bool,
}
impl Cell {
    fn new(selector: Vec<u8>, value: &RedisValue) -> Option<Self> {
        let (original, hex) = match value {
            // The editor normalizes line endings. Keep CR and CRLF lossless.
            RedisValue::Text(s) if s.contains('\r') => {
                if s.len() > (MAX_INPUT - 2) / 2 {
                    return None;
                }
                return Some(Self {
                    selector,
                    original: crate::redis::value::bytes_to_hex(s.as_bytes()),
                    hex: true,
                });
            }
            RedisValue::Text(s) => (s, false),
            RedisValue::Bytes(s) => (s, true),
            _ => return None,
        };
        if original.len() > MAX_INPUT {
            return None;
        }
        Some(Self {
            selector,
            original: original.clone(),
            hex,
        })
    }
}
fn bytes(v: &RedisValue) -> Option<Vec<u8>> {
    match v {
        RedisValue::Text(s) => Some(s.as_bytes().to_vec()),
        RedisValue::Bytes(s) => decode(s, true),
        _ => None,
    }
}

#[derive(PartialEq)]
pub(super) struct Snapshot {
    epoch: Uuid,
    db: u8,
    key: Vec<u8>,
    kind: &'static str,
    length: u64,
    cells: Vec<Option<Cell>>,
}
impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisEntry")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl Snapshot {
    pub(super) fn capture(
        epoch: Uuid,
        db: u8,
        key: &[u8],
        value: &RedisKeyValue,
        length: Option<u64>,
        offset: usize,
    ) -> Option<Arc<Self>> {
        if key.len() + SCRIPT.len() + 64 > REDIS_COMMAND_BYTES {
            return None;
        }
        let (kind, cells) = match value {
            RedisKeyValue::String { value, total_bytes } => {
                let cell = Cell::new(vec![], value)?;
                if decode(&cell.original, cell.hex)?.len() as u64 != *total_bytes {
                    return None;
                }
                ("string", vec![Some(cell)])
            }
            RedisKeyValue::Hash(fields) => (
                "hash",
                fields
                    .iter()
                    .map(|(field, v)| Cell::new(bytes(field)?, v))
                    .collect(),
            ),
            RedisKeyValue::List(values) if length.is_some() => (
                "list",
                values
                    .iter()
                    .enumerate()
                    .map(|(i, v)| Cell::new((offset + i).to_string().into_bytes(), v))
                    .collect(),
            ),
            RedisKeyValue::Set(values) => {
                ("set", values.iter().map(|v| Cell::new(vec![], v)).collect())
            }
            RedisKeyValue::SortedSet(values) => (
                "zset",
                values
                    .iter()
                    .map(|(member, score)| {
                        if !score.is_finite() {
                            return None;
                        }
                        Some(Cell {
                            selector: bytes(member)?,
                            original: score.to_string(),
                            hex: false,
                        })
                    })
                    .collect(),
            ),
            _ => return None,
        };
        Some(Arc::new(Self {
            epoch,
            db,
            key: key.to_vec(),
            kind,
            length: length.unwrap_or_default(),
            cells,
        }))
    }
    fn cell(&self, index: usize) -> Option<&Cell> {
        let cell = self.cells.get(index)?.as_ref()?;
        let bytes = if cell.hex {
            cell.original.len() / 2
        } else {
            cell.original.len()
        };
        (self.key.len() + SCRIPT.len() + cell.selector.len() + bytes + 64 <= REDIS_COMMAND_BYTES)
            .then_some(cell)
    }
}

impl RedisKeyInspection {
    /// Input label and unshortened original, in the order shown in the inspector.
    pub fn entry(&self, index: usize) -> Option<(&'static str, &str)> {
        let source = self.entries.as_ref()?;
        let cell = source.cell(index)?;
        let label = if cell.hex {
            "Hex bytes (0x)"
        } else {
            match source.kind {
                "hash" => "Field value",
                "list" => "List value",
                "set" => "Set member",
                "zset" => "Score",
                _ => "String value",
            }
        };
        Some((label, &cell.original))
    }
}

pub struct RedisEntryReview {
    source: Arc<Snapshot>,
    index: usize,
    old: Vec<u8>,
    new: Vec<u8>,
}
impl RedisEntryReview {
    fn writes(&self) -> Vec<Vec<&[u8]>> {
        let s = &self.source;
        let field = &s.cell(self.index).expect("reviewed entry").selector;
        match s.kind {
            "string" => vec![vec![b"SET", &s.key, &self.new, b"XX", b"KEEPTTL"]],
            // Choose one at apply time. A TTL may have been
            // assigned after inspection, even if the value is unchanged.
            "hash" => vec![
                vec![b"HSET", &s.key, field, &self.new],
                vec![
                    b"HSETEX", &s.key, b"FXX", b"KEEPTTL", b"FIELDS", b"1", field, &self.new,
                ],
            ],
            "list" => vec![vec![b"LSET", &s.key, field, &self.new]],
            "set" => vec![
                vec![b"SADD", &s.key, &self.new],
                vec![b"SREM", &s.key, &self.old],
            ],
            "zset" => vec![vec![b"ZADD", &s.key, b"XX", b"CH", &self.new, field]],
            _ => unreachable!("only built-in types produce entry reviews"),
        }
    }
    pub fn command(&self) -> String {
        let commands = self
            .writes()
            .into_iter()
            .map(|args| {
                args.into_iter()
                    .map(quote_arg)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect::<Vec<_>>();
        if self.source.kind == "hash" {
            format!(
                "Without field expiry\n{}\nWith field expiry (Redis 8+)\n{}",
                commands[0], commands[1]
            )
        } else {
            commands.join("\n")
        }
    }
    fn guarded(&self, policy: RedisPolicy) -> Result<redis::Cmd, RedisSessionError> {
        if policy.read_only {
            return Err(failed("This connection is read-only"));
        }
        let s = &self.source;
        let cell = s.cell(self.index).ok_or_else(|| failed(STALE))?;
        let length = s.length.to_string();
        let eval: Vec<&[u8]> = vec![
            b"EVAL",
            SCRIPT.as_bytes(),
            b"1",
            &s.key,
            s.kind.as_bytes(),
            &cell.selector,
            &self.old,
            &self.new,
            length.as_bytes(),
        ];
        for args in self.writes().iter().chain([&eval]) {
            let words = args.iter().map(|v| v.to_vec()).collect::<Vec<_>>();
            if let Some(refusal) = admit(&words, true, policy, false) {
                return Err(match refusal {
                    RedisConsoleOutcome::Refused { reason } => RedisSessionError::Failed(reason),
                    _ => failed(ACCESS),
                });
            }
        }
        let mut command = redis::cmd("EVAL");
        for arg in &eval[1..] {
            command.arg(*arg);
        }
        Ok(command)
    }
}

impl RedisSession {
    pub fn review_entry(
        &self,
        inspection: &RedisKeyInspection,
        index: usize,
        value: String,
    ) -> Result<RedisEntryReview, RedisSessionError> {
        let source = inspection.entries.clone().ok_or_else(|| failed(STALE))?;
        let cell = source.cell(index).ok_or_else(|| failed(STALE))?;
        let active = self
            .active
            .try_read()
            .map_err(|_| failed("Redis is busy. Review again"))?;
        active.check()?;
        if active.epoch != source.epoch || active.stale.load(std::sync::atomic::Ordering::Acquire) {
            return Err(failed(STALE));
        }
        if value.len() > MAX_INPUT {
            return Err(failed("Enter up to 64 KiB"));
        }
        let old = decode(&cell.original, cell.hex).ok_or_else(|| failed(STALE))?;
        let new = if source.kind == "zset" {
            let score = value
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .ok_or_else(|| failed("Enter a finite score"))?;
            if Some(score) == cell.original.parse().ok() {
                return Err(failed("The score has not changed"));
            }
            score.to_string().into_bytes()
        } else {
            decode(&value, cell.hex)
                .ok_or_else(|| failed("Enter 0x followed by pairs of hexadecimal digits"))?
        };
        if old == new {
            return Err(failed("The value has not changed"));
        }
        let review = RedisEntryReview {
            source,
            index,
            old,
            new,
        };
        review.guarded(self.policy)?;
        Ok(review)
    }

    pub async fn apply_entry(&self, review: RedisEntryReview) -> Result<(), RedisSessionError> {
        let command = review.guarded(self.policy)?;
        let source = &review.source;
        let active = self.edit_guard(source.epoch, STALE).await?;
        let node = active
            .routes
            .as_ref()
            .map_or(0, |routes| routes.owner(routing::slot(&source.key)));
        let mut lane = active.browse[node].lock().await;
        let mut guard = cluster_session::InFlight(Some(&active));
        let result = tokio::time::timeout(self.timeouts.command, async {
            active.switch_db(&mut lane, source.db).await?;
            match command.query_async::<Value>(&mut lane.connection).await {
                Ok(Value::Int(1)) => Ok(()),
                Ok(Value::Int(0)) => Err(failed(STALE)),
                Ok(Value::Int(-2)) => Err(failed(FIELD_EXPIRY)),
                // The script returns -1 only before a write. NOPERM and
                // unknown EVAL both reject the command before execution.
                Ok(Value::Int(-1)) => active.watched_entry(&mut lane.connection, &review).await,
                Err(error) if scripting_denied(&error) => {
                    active.watched_entry(&mut lane.connection, &review).await
                }
                _ => Err(active.lose(UNKNOWN.into())),
            }
        })
        .await
        .map_err(|_| active.lose(UNKNOWN.into()))?;
        guard.0 = None;
        result
    }
}

const FIELD_EXPIRY: &str = "Editing a field with its own expiry requires Redis 8 or later";

fn scripting_denied(error: &redis::RedisError) -> bool {
    error.code() == Some("NOPERM")
        || (error.kind() == redis::ErrorKind::ResponseError
            && error
                .detail()
                .is_some_and(|detail| detail.starts_with("unknown command 'EVAL'")))
}

impl Connections {
    async fn watched_entry(
        &self,
        conn: &mut MultiplexedConnection,
        review: &RedisEntryReview,
    ) -> Result<(), RedisSessionError> {
        // EXEC does not roll back earlier commands on a runtime error.
        // SADD and SREM must stay together in the guarded script.
        if review.source.kind == "set" {
            return Err(failed(
                "Replacing a set member requires Redis 7 or later and EVAL access",
            ));
        }
        self.watch_key(conn, &review.source.key, UNKNOWN).await?;
        let checked = self.check_entry(conn, review).await;
        let keep_field_ttl = self.begin_watched(conn, checked, UNKNOWN).await?;
        let writes = review.writes();
        let args = &writes[usize::from(keep_field_ttl)];
        let mut command = redis::Cmd::new();
        for arg in args {
            command.arg(*arg);
        }
        let response = self
            .exec_watched(
                conn,
                &[command],
                STALE,
                "Redis refused the reviewed edit. No changes were sent",
                UNKNOWN,
            )
            .await?;
        match (review.source.kind, keep_field_ttl, response.as_slice()) {
            ("string" | "list", false, [Value::Okay])
            | ("hash", false, [Value::Int(0)])
            | ("zset", false, [Value::Int(1)])
            | ("hash", true, [Value::Int(1)]) => Ok(()),
            ("string", false, [Value::Nil])
            | ("hash", true, [Value::Int(0)])
            | ("zset", false, [Value::Int(0)]) => Err(failed(STALE)),
            _ => Err(self.lose(UNKNOWN.into())),
        }
    }

    /// Return true only when the reviewed HSETEX variant is required.
    async fn check_entry(
        &self,
        conn: &mut MultiplexedConnection,
        review: &RedisEntryReview,
    ) -> Result<bool, RedisSessionError> {
        let source = &review.source;
        let key = &source.key;
        let selector = &source
            .cell(review.index)
            .ok_or_else(|| failed(STALE))?
            .selector;
        let kind: String = self.query(conn, redis::cmd("TYPE").arg(key)).await?;
        if kind != source.kind {
            return Err(failed(STALE));
        }
        let exact = |value: Value| {
            if matches!(value, Value::BulkString(bytes) if bytes == review.old) {
                Ok(())
            } else {
                Err(failed(STALE))
            }
        };
        match source.kind {
            "string" => {
                // GETRANGE is inclusive. One extra byte detects a longer
                // value without fetching an unbounded replacement.
                exact(
                    self.query(
                        conn,
                        redis::cmd("GETRANGE").arg(key).arg(0).arg(review.old.len()),
                    )
                    .await?,
                )?;
            }
            "list" => {
                let length: u64 = self.query(conn, redis::cmd("LLEN").arg(key)).await?;
                if length != source.length {
                    return Err(failed(STALE));
                }
                exact(
                    self.query(conn, redis::cmd("LINDEX").arg(key).arg(selector))
                        .await?,
                )?;
            }
            "zset" => {
                let score: Option<f64> = self
                    .query(conn, redis::cmd("ZSCORE").arg(key).arg(selector))
                    .await?;
                let old = std::str::from_utf8(&review.old)
                    .ok()
                    .and_then(|s| s.parse::<f64>().ok());
                if score.is_none() || score != old {
                    return Err(failed(STALE));
                }
            }
            "hash" => {
                let length: usize = self
                    .query(conn, redis::cmd("HSTRLEN").arg(key).arg(selector))
                    .await?;
                if length != review.old.len() {
                    return Err(failed(STALE));
                }
                exact(
                    self.query(conn, redis::cmd("HGET").arg(key).arg(selector))
                        .await?,
                )?;
                return self.field_expiry(conn, key, selector).await;
            }
            _ => return Err(failed(ACCESS)),
        }
        Ok(false)
    }

    async fn field_expiry(
        &self,
        conn: &mut MultiplexedConnection,
        key: &[u8],
        selector: &[u8],
    ) -> Result<bool, RedisSessionError> {
        let mut ttl = redis::cmd("HPTTL");
        ttl.arg(key).arg("FIELDS").arg(1).arg(selector);
        match self.query::<Vec<i64>>(conn, &ttl).await {
            Ok(values) => match values.as_slice() {
                [-1] => Ok(false),
                [-2] => Err(failed(STALE)),
                [n] if *n >= 0 => Ok(true),
                _ => Err(failed(ACCESS)),
            },
            Err(error @ RedisSessionError::Lost(_)) => Err(error),
            Err(RedisSessionError::Failed(_)) => {
                // An ACL can hide HPTTL on a server that supports expiry.
                // Never assume a plain HSET is safe from that error alone.
                let info: String = self.query(conn, redis::cmd("INFO").arg("server")).await?;
                let version = info_field(&info, "redis_version").ok_or_else(|| failed(ACCESS))?;
                let mut parts = version.split('.').map(|n| n.parse::<u32>().ok());
                match (parts.next().flatten(), parts.next().flatten()) {
                    (Some(6), Some(2..)) | (Some(7), Some(0..=2)) => Ok(false),
                    (Some(8..), Some(_)) => Ok(true),
                    _ => Err(failed(
                        "Redis needs access to HPTTL to preserve field expiry",
                    )),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_inputs_are_unambiguous_and_preserve_line_endings() {
        for input in ["", "ab", "0x0", "0x+1", "0xあa", "0xzz"] {
            assert_eq!(decode(input, true), None);
        }
        assert_eq!(decode("0x", true), Some(vec![]));
        assert_eq!(decode("0xFF00", true), Some(vec![255, 0]));
        assert_eq!(decode("0xff", false), Some(b"0xff".to_vec()));
        let cell = Cell::new(vec![], &RedisValue::Text("a\r\nb".into())).unwrap();
        assert!(cell.hex);
        assert_eq!(decode(&cell.original, cell.hex).unwrap(), b"a\r\nb");
    }

    #[test]
    fn an_incomplete_string_is_never_an_editable_original() {
        let prefix = RedisKeyValue::String {
            value: RedisValue::Bytes("0xff".into()),
            total_bytes: 2,
        };
        assert!(Snapshot::capture(Uuid::new_v4(), 0, b"k", &prefix, None, 0).is_none());
    }

    #[test]
    fn review_binds_binary_fields_and_accounts_for_guard_overhead() {
        let source = Snapshot::capture(
            Uuid::new_v4(),
            2,
            b"\xff",
            &RedisKeyValue::Hash(vec![(
                RedisValue::Bytes("0x80".into()),
                RedisValue::Text("old".into()),
            )]),
            Some(1),
            0,
        )
        .unwrap();
        let mut review = RedisEntryReview {
            source,
            index: 0,
            old: b"old".to_vec(),
            new: b"n ew".to_vec(),
        };
        assert!(review
            .command()
            .lines()
            .any(|line| line == r#"HSET "\xff" "\x80" "n ew""#));
        assert!(review
            .command()
            .ends_with(r#"HSETEX "\xff" FXX KEEPTTL FIELDS 1 "\x80" "n ew""#));
        let policy = RedisPolicy {
            read_only: false,
            confirm_writes: true,
        };
        assert!(review.guarded(policy).is_ok());
        assert!(review
            .guarded(RedisPolicy {
                read_only: true,
                ..policy
            })
            .is_err());
        review.new = vec![b'x'; REDIS_COMMAND_BYTES - 32];
        assert!(review.guarded(policy).is_err());
    }
}
