//! Whole-document RedisJSON inspection and optimistic replacement on an
//! owned lane. No scripts, automatic write retries or relative TTL resets.
use super::*;
use redis::Value;
use uuid::Uuid;

const STALE: &str = "The JSON document or Redis session changed. Refresh the key before editing";
const UNKNOWN: &str =
    "Redis could not confirm the JSON edit. Check the key and expiry before retrying";
const UNAVAILABLE: &str =
    "RedisJSON is unavailable or access to JSON.DEBUG MEMORY or JSON.GET is denied";
const LARGE: &str = "This JSON document exceeds the 256 KiB inspection limit";
const EXPIRY: &str =
    "Editing expiring documents requires Redis 7 or later and access to PEXPIRETIME and PEXPIREAT";

#[derive(Clone, PartialEq, Eq)]
pub struct RedisJsonDocument {
    epoch: Uuid,
    db: u8,
    key: String,
    raw: String,
}

impl std::fmt::Debug for RedisJsonDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisJsonDocument")
            .field("bytes", &self.raw.len())
            .finish_non_exhaustive()
    }
}

impl RedisJsonDocument {
    pub fn text(&self) -> &str {
        &self.raw
    }

    /// The command budget includes the name, key, root path and XX.
    pub fn edit_limit(&self) -> usize {
        REDIS_COMMAND_BYTES.saturating_sub(self.key.len() + "JSON.SET.XX".len())
    }
}

/// No public constructor or mutable fields. Confirming consumes this
/// document-specific review and sends exactly the text that was reviewed.
pub struct RedisJsonReview {
    original: RedisJsonDocument,
    replacement: String,
}

impl RedisJsonReview {
    pub fn replacement(&self) -> &str {
        &self.replacement
    }
}

pub(super) fn is_json(kind: &str) -> bool {
    ["ReJSON-RL", "ReJSON", "json"]
        .iter()
        .any(|name| kind.eq_ignore_ascii_case(name))
}

fn failed(message: impl Into<String>) -> RedisSessionError {
    RedisSessionError::Failed(message.into())
}

fn unavailable(error: redis::RedisError) -> Result<RedisKeyValue, String> {
    match error.kind() {
        redis::ErrorKind::ResponseError | redis::ErrorKind::ExtensionError => {
            Ok(RedisKeyValue::Unsupported(UNAVAILABLE.into()))
        }
        _ => Err("Could not inspect the RedisJSON document".into()),
    }
}

pub(super) async fn read(
    connection: &mut (impl redis::aio::ConnectionLike + Send),
    epoch: Uuid,
    db: u8,
    key: String,
) -> Result<RedisKeyValue, String> {
    // The module's memory estimate and the serialized size differ. Check
    // both, and never offer a truncated document to the editor.
    match redis::cmd("JSON.DEBUG")
        .arg("MEMORY")
        .arg(&key)
        .query_async::<Value>(connection)
        .await
    {
        Ok(Value::Int(n)) if n >= 0 && n <= REDIS_REPLY_BYTES as i64 => {}
        Ok(Value::Int(n)) if n > 0 => return Ok(RedisKeyValue::Unsupported(LARGE.into())),
        Ok(Value::Nil) => return Ok(RedisKeyValue::Missing),
        Err(error) => return unavailable(error),
        _ => return Err("Unexpected RedisJSON size reply".into()),
    }
    // Omitting the path returns the actual document. The JSONPath "$"
    // instead wraps its matches in an array, even for scalar roots.
    let bytes = match redis::cmd("JSON.GET")
        .arg(&key)
        .query_async::<Value>(connection)
        .await
    {
        Ok(Value::BulkString(bytes)) => bytes,
        Ok(Value::Nil) => return Ok(RedisKeyValue::Missing),
        Err(error) => return unavailable(error),
        _ => return Err("Unexpected RedisJSON document reply".into()),
    };
    if bytes.len() > REDIS_REPLY_BYTES {
        return Ok(RedisKeyValue::Unsupported(LARGE.into()));
    }
    let raw = String::from_utf8(bytes).map_err(|_| "Invalid RedisJSON text")?;
    if serde_json::from_str::<serde_json::Value>(&raw).is_err() {
        return Ok(RedisKeyValue::Unsupported(
            "Unsupported JSON nesting or number range".into(),
        ));
    }
    Ok(RedisKeyValue::Json(RedisJsonDocument {
        epoch,
        db,
        key,
        raw,
    }))
}

fn authorized(policy: RedisPolicy, key: &str, replacement: &str) -> Result<(), RedisSessionError> {
    if policy.read_only {
        return Err(failed("This connection is read-only"));
    }
    if key.len().saturating_add(replacement.len()) > REDIS_COMMAND_BYTES {
        return Err(failed("JSON edits must fit the 64 KiB command limit"));
    }
    let command = [
        b"JSON.SET".to_vec(),
        key.as_bytes().to_vec(),
        b".".to_vec(),
        replacement.as_bytes().to_vec(),
        b"XX".to_vec(),
    ];
    match admit(&command, true, policy, false) {
        None => Ok(()),
        Some(RedisConsoleOutcome::Refused { reason }) => Err(failed(reason)),
        _ => Err(failed("JSON edits are not allowed on this connection")),
    }
}

impl RedisSession {
    /// Preparing a review never contacts the server. The original bytes
    /// will be checked on the same session, database and key during apply.
    pub fn review_json(
        &self,
        original: &RedisJsonDocument,
        replacement: String,
    ) -> Result<RedisJsonReview, RedisSessionError> {
        authorized(self.policy, &original.key, &replacement)?;
        let active = self
            .active
            .try_read()
            .map_err(|_| failed("Redis is busy. Try reviewing again"))?;
        active.check()?;
        if original.epoch != active.epoch {
            return Err(failed(STALE));
        }
        validate(&replacement)?;
        if replacement == original.raw {
            return Err(failed("The document has not changed"));
        }
        Ok(RedisJsonReview {
            original: original.clone(),
            replacement,
        })
    }

    pub async fn apply_json(&self, review: RedisJsonReview) -> Result<(), RedisSessionError> {
        let document = &review.original;
        authorized(self.policy, &document.key, &review.replacement)?;
        let active = if self.sentinel {
            self.checked_sentinel(true).await?
        } else {
            tokio::time::timeout(REDIS_COMMAND_TIMEOUT, self.active.write())
                .await
                .map_err(|_| failed("Redis is busy. No changes were sent"))?
        };
        active.check()?;
        if document.epoch != active.epoch || active.stale.load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(failed(STALE));
        }
        // Never hide edits in the console's transaction, bypass an AUTH
        // or invalidate the user's WATCH from the inspector.
        if active.console.lock().await.portable_db().is_err() {
            return Err(failed(
                "Finish WATCH or MULTI, or reconnect after a client-specific command",
            ));
        }
        let node = active.routes.as_ref().map_or(0, |routes| {
            routes.owner(routing::slot(document.key.as_bytes()))
        });
        let mut lane = active.browse[node].lock().await;
        let mut guard = cluster_session::InFlight(Some(&active));
        let result = tokio::time::timeout(REDIS_COMMAND_TIMEOUT, async {
            active.switch_db(&mut lane, document.db).await?;
            active.replace_json(&mut lane.connection, &review).await
        })
        .await
        .map_err(|_| active.lose(UNKNOWN.into()))?;
        guard.0 = None;
        result
    }
}

impl Connections {
    async fn replace_json(
        &self,
        connection: &mut MultiplexedConnection,
        review: &RedisJsonReview,
    ) -> Result<(), RedisSessionError> {
        let doc = &review.original;
        let watched = self
            .query::<Value>(connection, redis::cmd("WATCH").arg(&doc.key))
            .await?;
        if watched != Value::Okay {
            return Err(self.lose(UNKNOWN.into()));
        }
        let check = async {
            let current = read(connection, self.epoch, doc.db, doc.key.clone())
                .await
                .map_err(|_| self.lose("Could not verify the original JSON document".into()))?;
            match current {
                RedisKeyValue::Json(current) if current == *doc => {}
                RedisKeyValue::Unsupported(reason) => return Err(failed(reason)),
                _ => return Err(failed(STALE)),
            }
            let ttl: i64 = self
                .query(connection, redis::cmd("PTTL").arg(&doc.key))
                .await?;
            let expiry = match ttl {
                -1 => None,
                n if n > 0 => {
                    // The absolute deadline comes from Redis, never the
                    // workstation clock or an old inspection snapshot.
                    match self
                        .query::<i64>(connection, redis::cmd("PEXPIRETIME").arg(&doc.key))
                        .await
                    {
                        Ok(at) if at > 0 => Some(at),
                        Ok(_) => return Err(failed(STALE)),
                        Err(RedisSessionError::Failed(_)) => return Err(failed(EXPIRY)),
                        Err(lost) => return Err(lost),
                    }
                }
                _ => return Err(failed(STALE)),
            };
            // Wait for MULTI itself. Pipelining it with JSON.SET can
            // execute a write outside a transaction if MULTI is denied.
            if self
                .query::<Value>(connection, &redis::cmd("MULTI"))
                .await?
                != Value::Okay
            {
                return Err(self.lose(UNKNOWN.into()));
            }
            Ok(expiry)
        }
        .await;
        let expiry = match check {
            Ok(expiry) => expiry,
            Err(error @ RedisSessionError::Failed(_)) => {
                self.end_json_edit(connection, "UNWATCH").await?;
                return Err(error);
            }
            Err(lost) => return Err(lost),
        };

        let mut set = redis::cmd("JSON.SET");
        set.arg(&doc.key)
            .arg(".")
            .arg(&review.replacement)
            .arg("XX");
        let mut commands = vec![set];
        if let Some(at) = expiry {
            let mut expire = redis::cmd("PEXPIREAT");
            expire.arg(&doc.key).arg(at);
            commands.push(expire);
        }
        for command in &commands {
            match self.query::<Value>(connection, command).await {
                Ok(Value::SimpleString(status)) if status == "QUEUED" => {}
                Err(RedisSessionError::Failed(_)) => {
                    self.end_json_edit(connection, "DISCARD").await?;
                    return Err(failed(
                        "Redis refused to queue JSON.SET or preserve expiry. No changes were sent",
                    ));
                }
                Err(lost) => return Err(lost),
                _ => return Err(self.lose(UNKNOWN.into())),
            }
        }
        // EXEC, including a nested command error or a lost reply, is
        // never a source for MOVED/ASK retry or Sentinel rediscovery.
        let reply = self.query::<Value>(connection, &redis::cmd("EXEC")).await;
        match reply {
            Ok(Value::Nil) => Err(failed(STALE)),
            Ok(Value::Array(values)) if acknowledged(&values, expiry.is_some()) => Ok(()),
            _ => Err(self.lose(UNKNOWN.into())),
        }
    }

    async fn end_json_edit(
        &self,
        connection: &mut MultiplexedConnection,
        command: &str,
    ) -> Result<(), RedisSessionError> {
        match self.query::<Value>(connection, &redis::cmd(command)).await {
            Ok(Value::Okay) => Ok(()),
            _ => Err(self
                .lose("Could not clear the Redis transaction. Reconnect before continuing".into())),
        }
    }
}

fn acknowledged(values: &[Value], expires: bool) -> bool {
    matches!(
        (values, expires),
        ([Value::Okay], false) | ([Value::Okay, Value::Int(1)], true)
    )
}

fn validate(raw: &str) -> Result<(), RedisSessionError> {
    serde_json::from_str::<serde_json::Value>(raw)
        .map(drop)
        .map_err(|error| {
            failed(format!(
                "Invalid JSON at line {}, column {}",
                error.line(),
                error.column()
            ))
        })
}

#[cfg(test)]
#[path = "redis_session_json_tests.rs"]
mod tests;
