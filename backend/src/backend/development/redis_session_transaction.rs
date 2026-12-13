//! A watched edit holds the active session's write lock, one dedicated
//! browse lane and an InFlight guard until EXEC or verified cleanup.
use super::*;
use redis::Value;

impl Connections {
    pub(super) async fn watch_key(
        &self,
        connection: &mut MultiplexedConnection,
        key: &[u8],
        unknown: &str,
    ) -> Result<(), RedisSessionError> {
        match self
            .query::<Value>(connection, redis::cmd("WATCH").arg(key))
            .await?
        {
            Value::Okay => Ok(()),
            _ => Err(self.lose(unknown.into())),
        }
    }

    /// Wait for MULTI itself. Pipelining it with a write could run that
    /// write outside a transaction when MULTI is denied.
    pub(super) async fn begin_watched<T>(
        &self,
        connection: &mut MultiplexedConnection,
        check: Result<T, RedisSessionError>,
        unknown: &str,
    ) -> Result<T, RedisSessionError> {
        let result = match check {
            Ok(checked) => match self.query::<Value>(connection, &redis::cmd("MULTI")).await {
                Ok(Value::Okay) => Ok(checked),
                Err(error) => Err(error),
                _ => Err(self.lose(unknown.into())),
            },
            Err(error) => Err(error),
        };
        if matches!(&result, Err(RedisSessionError::Failed(_))) {
            self.end_edit(connection, "UNWATCH").await?;
        }
        result
    }

    pub(super) async fn exec_watched(
        &self,
        connection: &mut MultiplexedConnection,
        commands: &[redis::Cmd],
        stale: &str,
        refused: &str,
        unknown: &str,
    ) -> Result<Vec<Value>, RedisSessionError> {
        for command in commands {
            match self.query::<Value>(connection, command).await {
                Ok(Value::SimpleString(status)) if status == "QUEUED" => {}
                Err(RedisSessionError::Failed(_)) => {
                    self.end_edit(connection, "DISCARD").await?;
                    return Err(RedisSessionError::Failed(refused.into()));
                }
                Err(lost) => return Err(lost),
                _ => return Err(self.lose(unknown.into())),
            }
        }
        // An EXEC error can mean a nested command already ran. Never
        // replay it or let an uncertain transaction leak into other work.
        match self.query::<Value>(connection, &redis::cmd("EXEC")).await {
            Ok(Value::Nil) => Err(RedisSessionError::Failed(stale.into())),
            Ok(Value::Array(values)) if values.len() == commands.len() => Ok(values),
            _ => Err(self.lose(unknown.into())),
        }
    }

    async fn end_edit(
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
