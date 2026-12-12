//! Reviewed replacement of one existing RedisTimeSeries sample. Never
//! derive a key, timestamp or expected value from editable UI fields.
use super::*;
use redis::Value;
use uuid::Uuid;

const EDIT: &str = include_str!("redis_session_sample.lua");
const STALE: &str = "The sample or Redis session changed. Refresh the key before editing";
const UNKNOWN: &str =
    "Redis could not confirm the edit. Check the sample and expiry before retrying";
const ACCESS: &str = "Sample edits require Redis 7 or later and access to EVAL, TS.INFO, TS.RANGE, TS.ADD and PEXPIRETIME";
const NUMBER_LIMIT: usize = 128;

#[derive(Clone, PartialEq)]
pub(super) struct Snapshot {
    epoch: Uuid,
    db: u8,
    key: String,
    points: Vec<Option<(i64, String)>>,
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TimeSeries")
            .field("samples", &self.points.len())
            .finish_non_exhaustive()
    }
}

impl Snapshot {
    pub(super) fn capture(
        epoch: Uuid,
        db: u8,
        key: String,
        rows: &[(RedisValue, RedisValue)],
    ) -> Option<Self> {
        // Older module versions may treat the key itself as a DEBUG option
        // of TS.INFO, which would enumerate every chunk.
        if key.len() + EDIT.len() + 2 * NUMBER_LIMIT + 32 > REDIS_COMMAND_BYTES
            || key.eq_ignore_ascii_case("DEBUG")
        {
            return None;
        }
        let points = rows
            .iter()
            .map(|(stamp, value)| {
                let RedisValue::Int(timestamp @ 0..) = stamp else {
                    return None;
                };
                let text = match value {
                    RedisValue::Text(v) | RedisValue::Status(v) => v.clone(),
                    RedisValue::Int(n) => n.to_string(),
                    _ => return None,
                };
                finite(&text)?;
                Some((*timestamp, text))
            })
            .collect();
        Some(Self {
            epoch,
            db,
            key,
            points,
        })
    }
}

impl RedisKeyInspection {
    /// An editable sample in the same newest-first order as the module view.
    pub fn sample(&self, index: usize) -> Option<(i64, &str)> {
        let (stamp, value) = self.series.as_ref()?.points.get(index)?.as_ref()?;
        Some((*stamp, value))
    }
}

/// Only the inspection that supplied this point can produce a review. A
/// confirmed review is consumed once and never appears in console history.
pub struct RedisSampleReview {
    epoch: Uuid,
    db: u8,
    key: String,
    timestamp: i64,
    original: String,
    replacement: String,
}

impl RedisSampleReview {
    pub fn timestamp(&self) -> i64 {
        self.timestamp
    }
    pub fn original(&self) -> &str {
        &self.original
    }
    pub fn replacement(&self) -> &str {
        &self.replacement
    }

    /// The exact write performed inside the guarded script.
    pub fn command(&self) -> String {
        format!(
            "TS.ADD {} {} {} ON_DUPLICATE LAST",
            quote_arg(self.key.as_bytes()),
            self.timestamp,
            self.replacement
        )
    }

    fn authorize(&self, policy: RedisPolicy) -> Result<(), RedisSessionError> {
        if policy.read_only {
            return Err(failed("This connection is read-only"));
        }
        let args = [
            b"EVAL".to_vec(),
            EDIT.as_bytes().to_vec(),
            b"1".to_vec(),
            self.key.as_bytes().to_vec(),
            self.timestamp.to_string().into_bytes(),
            self.original.as_bytes().to_vec(),
            self.replacement.as_bytes().to_vec(),
        ];
        match admit(&args, true, policy, false) {
            None => Ok(()),
            Some(RedisConsoleOutcome::Refused { reason }) => Err(RedisSessionError::Failed(reason)),
            _ => Err(failed(
                "Time series edits are not allowed on this connection",
            )),
        }
    }
}

fn failed(reason: &str) -> RedisSessionError {
    RedisSessionError::Failed(reason.into())
}

fn finite(text: &str) -> Option<f64> {
    if text.len() > NUMBER_LIMIT {
        return None;
    }
    let n = text.parse::<f64>().ok()?;
    n.is_finite().then_some(n)
}

impl RedisSession {
    pub fn review_sample(
        &self,
        inspection: &RedisKeyInspection,
        index: usize,
        replacement: String,
    ) -> Result<RedisSampleReview, RedisSessionError> {
        let series = inspection.series.as_ref().ok_or_else(|| failed(STALE))?;
        let (timestamp, original) = inspection.sample(index).ok_or_else(|| failed(STALE))?;
        let active = self
            .active
            .try_read()
            .map_err(|_| failed("Redis is busy. Try reviewing again"))?;
        active.check()?;
        if series.epoch != active.epoch || active.stale.load(std::sync::atomic::Ordering::Acquire) {
            return Err(failed(STALE));
        }
        let number =
            finite(&replacement).ok_or_else(|| failed("Enter a finite numeric sample value"))?;
        if Some(number) == finite(original) {
            return Err(failed("The sample has not changed"));
        }
        // Normalize to the exact double being submitted. RedisTimeSeries
        // versions differ in which alternate spellings they accept.
        let replacement = number.to_string();
        let review = RedisSampleReview {
            epoch: series.epoch,
            db: series.db,
            key: series.key.clone(),
            timestamp,
            original: original.into(),
            replacement: if replacement.len() > NUMBER_LIMIT {
                format!("{number:e}")
            } else {
                replacement
            },
        };
        review.authorize(self.policy)?;
        Ok(review)
    }

    pub async fn apply_sample(&self, review: RedisSampleReview) -> Result<(), RedisSessionError> {
        review.authorize(self.policy)?;
        let active = self.edit_guard(review.epoch, STALE).await?;
        let node = active.routes.as_ref().map_or(0, |routes| {
            routes.owner(routing::slot(review.key.as_bytes()))
        });
        let mut lane = active.browse[node].lock().await;
        let mut guard = cluster_session::InFlight(Some(&active));
        if let Err(error) = active.switch_db(&mut lane, review.db).await {
            guard.0 = None;
            return Err(error);
        }
        let mut command = redis::cmd("EVAL");
        command
            .arg(EDIT)
            .arg(1)
            .arg(&review.key)
            .arg(review.timestamp)
            .arg(&review.original)
            .arg(&review.replacement);

        // No redirection, replay or assumption of rollback. Only the fixed
        // script's pre-write guard results represent definite refusals.
        let reply = tokio::time::timeout(
            REDIS_COMMAND_TIMEOUT,
            command.query_async::<Value>(&mut lane.connection),
        )
        .await;
        guard.0 = None;
        match reply {
            Ok(Ok(Value::Int(1))) => Ok(()),
            Ok(Ok(Value::Int(0))) => Err(failed(STALE)),
            Ok(Ok(Value::Int(-1))) => Err(failed(ACCESS)),
            Ok(Ok(Value::Int(-2))) => Err(failed(
                "Cannot edit a series with compaction rules or an unverified source",
            )),
            Ok(Ok(Value::Int(-3))) => Err(failed("The latest sample has an active IGNORE filter")),
            Ok(Err(error)) if error.code() == Some("NOPERM") => Err(failed(ACCESS)),
            _ => Err(active.lose(UNKNOWN.into())),
        }
    }
}
