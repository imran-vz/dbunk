//! A script-free append keeps the same endpoints, counters and absolute
//! deadline as the scripted review. WATCH covers the check-to-XADD gap.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

fn endpoint(
    value: &Value,
    expected: &str,
    empty: bool,
    digest: &mut Sha256,
) -> Result<(), RedisSessionError> {
    if empty && value == &Value::Nil {
        return Ok(());
    }
    let Value::Array(parts) = value else {
        return Err(failed(STALE));
    };
    let [Value::BulkString(id), Value::Array(cells)] = parts.as_slice() else {
        return Err(failed(STALE));
    };
    if empty
        || !std::str::from_utf8(id).is_ok_and(stream_id)
        || (!expected.is_empty() && expected.as_bytes() != id)
        || cells.is_empty()
        || cells.len() > 512
        || !cells.len().is_multiple_of(2)
    {
        return Err(failed(STALE));
    }
    digest.update((id.len() as u64).to_be_bytes());
    digest.update(id);
    digest.update((cells.len() as u64).to_be_bytes());
    let mut bytes = 0;
    for cell in cells {
        let Value::BulkString(data) = cell else {
            return Err(failed(STALE));
        };
        bytes += data.len();
        if bytes > 65536 {
            return Err(failed("Stream endpoint exceeds 64 KiB"));
        }
        digest.update((data.len() as u64).to_be_bytes());
        digest.update(data);
    }
    Ok(())
}

impl Connections {
    pub(super) async fn stream_stamp(
        &self,
        connection: &mut MultiplexedConnection,
        source: &Snapshot,
    ) -> Result<[u8; 32], RedisSessionError> {
        let info: HashMap<String, Value> = self
            .query(
                connection,
                redis::cmd("XINFO").arg("STREAM").arg(&source.key),
            )
            .await?;
        let expiry: i64 = self
            .query(connection, redis::cmd("PEXPIRETIME").arg(&source.key))
            .await?;
        if expiry < -1 || info.get("length") != Some(&Value::Int(source.metric)) {
            return Err(failed(STALE));
        }
        let Some(Value::Int(total)) = info.get("entries-added") else {
            return Err(failed(ACCESS));
        };
        if *total < source.metric || *total == i64::MAX {
            return Err(failed(STALE));
        }
        let mut digest = Sha256::new();
        for n in [source.metric, *total, expiry] {
            digest.update(n.to_be_bytes());
        }
        for field in ["last-generated-id", "max-deleted-entry-id"] {
            let Some(Value::BulkString(id)) = info.get(field) else {
                return Err(failed(ACCESS));
            };
            if (id != b"0-0" && !std::str::from_utf8(id).is_ok_and(stream_id))
                || id == b"18446744073709551615-18446744073709551615"
            {
                return Err(failed(STALE));
            }
            digest.update((id.len() as u64).to_be_bytes());
            digest.update(id);
        }
        let (head, tail) = source
            .latest_value
            .as_deref()
            .and_then(|v| v.split_once('/'))
            .ok_or_else(|| failed(STALE))?;
        for (key, expected) in [("first-entry", head), ("last-entry", tail)] {
            endpoint(
                info.get(key).ok_or_else(|| failed(STALE))?,
                expected,
                source.metric == 0,
                &mut digest,
            )?;
        }
        Ok(digest.finalize().into())
    }

    pub(super) async fn watched_append(
        &self,
        connection: &mut MultiplexedConnection,
        review: &RedisModuleReview,
        expected: [u8; 32],
    ) -> Result<Value, RedisSessionError> {
        self.watch_key(connection, &review.snapshot.key, UNKNOWN)
            .await?;
        let check = self
            .stream_stamp(connection, &review.snapshot)
            .await
            .and_then(|stamp| {
                if stamp == expected {
                    Ok(())
                } else {
                    Err(failed(STALE))
                }
            });
        self.begin_watched(connection, check, UNKNOWN).await?;
        let mut append = redis::Cmd::new();
        append.arg(&review.write);
        let values = self
            .exec_watched(connection, &[append], STALE, ACCESS, UNKNOWN)
            .await?;
        match values.into_iter().next() {
            Some(Value::BulkString(id)) if std::str::from_utf8(&id).is_ok_and(stream_id) => {
                Ok(Value::BulkString(id))
            }
            Some(Value::Nil) => Err(failed(STALE)),
            _ => Err(self.lose(UNKNOWN.into())),
        }
    }
}
