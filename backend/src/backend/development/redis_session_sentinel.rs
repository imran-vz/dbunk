//! A Sentinel switch is a new session boundary. Never transfer a transaction,
//! client-local configuration or a scan cursor to another Redis instance.
use super::*;

const SWITCHED: &str = "Redis Sentinel selected a new primary. Reconnected without sending this request. Refresh the keyspace and review the command before retrying";
const ROLE_FAILED: &str = "Could not verify the Redis primary with ROLE. Reconnect and check ROLE access before continuing";
const DEMOTED: &str = "The Redis connection is no longer a primary. The request was not sent. Reconnect through Sentinel";

impl RedisSession {
    /// Serialize Sentinel discovery, socket replacement and dispatch together.
    /// No other request can slip onto the old lane while its peer is replaced.
    pub(super) async fn checked_sentinel(
        &self,
        browse: bool,
    ) -> Result<tokio::sync::RwLockWriteGuard<'_, Connections>, RedisSessionError> {
        let mut active = tokio::time::timeout(REDIS_COMMAND_TIMEOUT, self.active.write())
            .await
            .map_err(|_| {
                RedisSessionError::Failed("Redis is busy. This request was not sent".into())
            })?;
        active.check()?;
        match tokio::time::timeout(REDIS_OPEN_TIMEOUT, active.refresh_sentinel()).await {
            Err(_) => {
                return Err(active.lose(
                    "Redis Sentinel verification timed out. Reconnect before continuing".into(),
                ))
            }
            Ok(Err(reason)) => {
                return Err(active.lose(format!(
                    "Redis Sentinel verification failed. {reason}. Reconnect before continuing"
                )))
            }
            Ok(Ok(true)) => return Err(RedisSessionError::Failed(SWITCHED.into())),
            Ok(Ok(false)) => {}
        }
        if browse {
            let mut lane = active.browse[0].lock().await;
            active.verify_primary(&mut lane).await?;
        }
        Ok(active)
    }
}

impl Connections {
    async fn refresh_sentinel(&mut self) -> Result<bool, String> {
        let monitor = self.sentinel.as_mut().ok_or("Missing primary monitor")?;
        let Some(mut primary) = monitor.replacement().await? else {
            return Ok(false);
        };
        // Initial SELECT on the new sockets must succeed before committing
        // either lane. Keep the configured default DB separate from SELECT.
        let db = self.console.get_mut().portable_db()?;
        primary.db_number = db;
        let [commands, reads] = monitor.install(&primary).await?;
        *self.console.get_mut() = Console::new(vec![Lane::new(commands, db)]);
        *self.browse[0].get_mut() = Lane::new(reads, db);
        self.epoch = uuid::Uuid::new_v4();
        Ok(true)
    }

    pub(super) async fn verify_primary(&self, lane: &mut Lane) -> Result<(), RedisSessionError> {
        let role = redis::cmd("ROLE");
        let reply = tokio::time::timeout(
            Duration::from_secs(3),
            role.query_async::<redis::Value>(&mut lane.connection),
        )
        .await;
        match reply {
            Ok(Ok(value)) if topology::verified_primary(&value) => Ok(()),
            Ok(Ok(_)) => Err(self.lose(DEMOTED.into())),
            _ => Err(self.lose(ROLE_FAILED.into())),
        }
    }
}

#[cfg(test)]
#[path = "redis_session_sentinel_tests.rs"]
mod tests;
