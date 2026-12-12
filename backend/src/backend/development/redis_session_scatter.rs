//! A confirmed, non-transactional read may span several hash slots, even
//! several on the same primary. One operation deadline and one reply budget
//! cover them all. Never expose a partial read as a Redis reply.
use super::*;
use redis::Value;
use routing::Read;
use std::collections::BTreeMap;

const MAX_SLOTS: usize = 64;
const INVALID: &str = "Unexpected reply for a Redis Cluster read";
const TOO_LARGE: &str = "MGET covers more than 1 MiB. Use fewer keys or read slices with GETRANGE";

pub(super) struct Plan<'a> {
    command: Read,
    keys: &'a [Vec<u8>],
    indices: BTreeMap<u16, Vec<usize>>,
}

impl<'a> Plan<'a> {
    pub(super) fn new(command: Read, keys: &'a [Vec<u8>]) -> Result<Self, &'static str> {
        let mut indices = BTreeMap::<u16, Vec<usize>>::new();
        for (i, key) in keys.iter().enumerate() {
            indices.entry(routing::slot(key)).or_default().push(i);
            if indices.len() > MAX_SLOTS {
                return Err("Read at most 64 Redis Cluster slots at a time");
            }
        }
        Ok(Self {
            command,
            keys,
            indices,
        })
    }

    pub(super) async fn execute(
        &self,
        session: &Connections,
        routes: &cluster::Routes,
        attempt: &mut Attempt,
    ) -> Result<Value, RedisSessionError> {
        let asking = attempt.slot.zip(attempt.asking);
        let route = |slot: u16, attempt: &mut Attempt| {
            // A temporary ASK authorizes only its original slot, even
            // when other slots in this command use the same primary.
            attempt.slot = Some(slot);
            attempt.asking = asking.filter(|(key, _)| *key == slot).map(|(_, node)| node);
            attempt.asking.unwrap_or_else(|| routes.owner(slot))
        };

        if self.command == Read::Mget {
            let mut bytes = 0u64;
            for (&slot, indices) in &self.indices {
                let node = route(slot, attempt);
                let mut lane = session.browse[node].lock().await;
                let keys = indices
                    .iter()
                    .map(|&i| self.keys[i].as_slice())
                    .collect::<Vec<_>>();
                let size = session
                    .mget_size(&mut lane.connection, &keys, attempt)
                    .await?;
                bytes = bytes.saturating_add(size);
                if bytes > REDIS_CONSOLE_STRING_BYTES {
                    return Err(RedisSessionError::Failed(TOO_LARGE.into()));
                }
            }
        }

        let mut result = Collected::new(self.command, self.keys.len());
        for (&slot, indices) in &self.indices {
            let node = route(slot, attempt);
            let mut lane = session.browse[node].lock().await;
            let mut command = redis::cmd(self.command.command());
            for &i in indices {
                command.arg(self.keys[i].as_slice());
            }
            let reply = session
                .query(&mut attempt.wire(&mut lane.connection), &command)
                .await?;
            result
                .add(indices, reply)
                .map_err(|reason| RedisSessionError::Failed(reason.into()))?;
        }
        session.verify_slots(routes).await?;
        Ok(result.finish())
    }
}

enum Collected {
    Values(Vec<Value>, u64),
    Count(i64),
}

impl Collected {
    fn new(command: Read, n: usize) -> Self {
        match command {
            Read::Mget => Self::Values(vec![Value::Nil; n], 0),
            Read::Exists => Self::Count(0),
        }
    }

    fn add(&mut self, indices: &[usize], reply: Value) -> Result<(), &'static str> {
        match (self, reply) {
            (Self::Count(total), Value::Int(n)) if (0..=indices.len() as i64).contains(&n) => {
                // EXISTS counts duplicate input keys separately.
                *total += n;
            }
            (Self::Values(values, bytes), Value::Array(items)) if items.len() == indices.len() => {
                for (&i, value) in indices.iter().zip(items) {
                    match &value {
                        Value::Nil => {}
                        Value::BulkString(data) => {
                            // A key can grow after STRLEN. Do not accumulate
                            // over-budget values from several servers.
                            *bytes = bytes.saturating_add(data.len() as u64);
                            if *bytes > REDIS_CONSOLE_STRING_BYTES {
                                return Err(TOO_LARGE);
                            }
                        }
                        _ => return Err(INVALID),
                    }
                    values[i] = value;
                }
            }
            _ => return Err(INVALID),
        }
        Ok(())
    }

    fn finish(self) -> Value {
        match self {
            Self::Values(values, _) => Value::Array(values),
            Self::Count(n) => Value::Int(n),
        }
    }
}

impl Connections {
    /// MGET returns nil for non-string values. A STRLEN error for one such
    /// key must not bypass the size check on all other keys in the pipeline.
    pub(super) async fn mget_size(
        &self,
        connection: &mut MultiplexedConnection,
        keys: &[&[u8]],
        attempt: &mut Attempt,
    ) -> Result<u64, RedisSessionError> {
        let asking = attempt.asking.is_some();
        let mut pipeline = redis::pipe();
        for &key in keys {
            if asking {
                pipeline.cmd("ASKING");
            }
            pipeline.cmd("STRLEN").arg(key);
        }
        let count = keys.len() * if asking { 2 } else { 1 };
        let replies = tokio::time::timeout(
            self.timeouts.command,
            connection.send_packed_commands(&pipeline, 0, count),
        )
        .await
        .map_err(|_| self.lose(self.timeouts.message()))?
        .map_err(|err| self.lose(redis_connection::redis_err(err)))?;
        if replies.len() != count {
            return Err(self.lose(INVALID.into()));
        }
        let mut total = 0u64;
        for (i, value) in replies.into_iter().enumerate() {
            if asking && i % 2 == 0 {
                if !matches!(value, Value::Okay) {
                    return Err(self.lose(cluster::CHANGED.into()));
                }
                continue;
            }
            match value {
                Value::Int(n) if n >= 0 => total = total.saturating_add(n as u64),
                Value::ServerError(error) if error.code() == "WRONGTYPE" => {}
                Value::ServerError(error) => {
                    let error = redis::RedisError::from(error);
                    if attempt.capture(&error) {
                        return Err(attempt.interrupted());
                    }
                    if self.topology_changed(&error) {
                        return Err(self.lose(cluster::CHANGED.into()));
                    }
                    return Err(RedisSessionError::Failed(
                        "MGET requires STRLEN access to check the total size".into(),
                    ));
                }
                _ => return Err(RedisSessionError::Failed(INVALID.into())),
            }
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouping_is_binary_safe_and_bounded_even_when_all_slots_share_a_primary() {
        let keys = vec![b"\xff{foo}".to_vec(), b"bar".to_vec(), b"{foo}\0".to_vec()];
        let plan = Plan::new(Read::Mget, &keys).unwrap();
        assert_eq!(plan.indices[&routing::slot(b"foo")], vec![0, 2]);
        let many = (0..200)
            .map(|n| format!("key-{n}").into_bytes())
            .collect::<Vec<_>>();
        assert!(Plan::new(Read::Exists, &many).is_err());
    }

    #[test]
    fn malformed_or_overgrown_slot_replies_do_not_pass_as_partial_results() {
        let mut values = Collected::new(Read::Mget, 3);
        assert!(values.add(&[1, 2], Value::Array(vec![Value::Nil])).is_err());
        assert!(values.add(&[0], Value::Array(vec![Value::Int(1)])).is_err());
        let mut values = Collected::Values(vec![Value::Nil; 2], REDIS_CONSOLE_STRING_BYTES);
        assert_eq!(
            values.add(&[0], Value::Array(vec![Value::BulkString(vec![42])])),
            Err(TOO_LARGE)
        );
        for count in [-1, 3] {
            assert!(Collected::new(Read::Exists, 2)
                .add(&[0, 1], Value::Int(count))
                .is_err());
        }
    }
}
