//! Session-level routing. A console is serialized across all primaries.
//! Each node has a second, independently locked socket for scans, value
//! inspection and the bounds checks that must run outside transactions.
use super::*;
use routing::Target;
use std::time::Instant;

impl RedisSession {
    pub(super) fn topology_changed(&self, error: &redis::RedisError) -> bool {
        self.routes.is_some() && matches!(
            error.kind(),
            redis::ErrorKind::Moved | redis::ErrorKind::Ask | redis::ErrorKind::ClusterDown
                | redis::ErrorKind::MasterDown | redis::ErrorKind::ReadOnly
        )
    }

    async fn verify_slots(&self, routes: &cluster::Routes) -> Result<(), RedisSessionError> {
        let mut lane = self.browse[0].lock().await;
        let slots = self.query::<redis::Value>(&mut lane.connection, redis::cmd("CLUSTER").arg("SLOTS")).await?;
        if !routes.matches(&slots) {
            return Err(self.lose(cluster::CHANGED.into()));
        }
        Ok(())
    }

    async fn cluster_size(&self, routes: &cluster::Routes) -> Result<u64, RedisSessionError> {
        let mut size = 0u64;
        for lane in &self.browse {
            let mut lane = lane.lock().await;
            let count: i64 = self.query(&mut lane.connection, &redis::cmd("DBSIZE")).await?;
            size = u64::try_from(count).ok().and_then(|n| size.checked_add(n))
                .ok_or_else(|| RedisSessionError::Failed("Invalid Redis primary key count".into()))?;
        }
        // A reshard or failover can cause keys to be missed or counted twice.
        self.verify_slots(routes).await?;
        Ok(size)
    }

    async fn bounded_size(&self, routes: &cluster::Routes) -> Result<u64, RedisSessionError> {
        tokio::time::timeout(REDIS_COMMAND_TIMEOUT, self.cluster_size(routes)).await
            .map_err(|_| self.lose(timeout_message()))?
    }

    pub(super) async fn cluster_overview(&self, routes: &cluster::Routes) -> Result<RedisOverview, RedisSessionError> {
        let keys = self.bounded_size(routes).await?;
        let mut lane = self.browse[0].lock().await;
        let version = match self.query::<String>(&mut lane.connection, redis::cmd("INFO").arg("server")).await {
            Ok(server) => info_field(&server, "redis_version").or_else(|| info_field(&server, "valkey_version")),
            Err(RedisSessionError::Failed(_)) => None,
            Err(lost) => return Err(lost),
        };
        Ok(RedisOverview {
            cluster_node: false,
            cluster_primaries: Some(routes.count()),
            databases: vec![RedisDatabase { index: 0, keys }],
            default_db: 0,
            version,
        })
    }

    pub(super) fn parse_cursor(&self, cursor: &str) -> Result<(usize, String), RedisSessionError> {
        let invalid = || RedisSessionError::Failed("Invalid Redis scan cursor. Restart with 0".into());
        let (index, value) = if self.routes.is_some() && cursor != "0" {
            let (node, value) = cursor.split_once(':').ok_or_else(invalid)?;
            let index: usize = node.parse().map_err(|_| invalid())?;
            if index >= self.browse.len() { return Err(invalid()); }
            (index, value)
        } else {
            (0, cursor)
        };
        let value = value.parse::<u64>().map_err(|_| invalid())?;
        Ok((index, value.to_string()))
    }

    pub(super) async fn next_cursor(&self, node: usize, cursor: &str) -> Result<Option<String>, RedisSessionError> {
        let cursor = cursor.parse::<u64>()
            .map_err(|_| RedisSessionError::Failed("Redis returned an invalid scan cursor".into()))?;
        let Some(routes) = &self.routes else {
            return Ok((cursor != 0).then(|| cursor.to_string()));
        };
        if cursor != 0 {
            return Ok(Some(format!("{node}:{cursor}")));
        }
        if node + 1 < routes.count() {
            return Ok(Some(format!("{}:0", node + 1)));
        }
        // Never report a cluster scan as complete if ownership changed.
        self.verify_slots(routes).await?;
        Ok(None)
    }

    async fn console_scan(&self, args: &[Vec<u8>]) -> Result<redis::Value, RedisSessionError> {
        let invalid = || RedisSessionError::Failed("Use SCAN cursor [MATCH pattern] [COUNT 1..1000] [TYPE type]".into());
        let cursor = args.get(1).and_then(|v| std::str::from_utf8(v).ok()).ok_or_else(invalid)?;
        let (node, cursor) = self.parse_cursor(cursor)?;
        let mut command = redis::cmd("SCAN");
        command.arg(cursor);
        for option in args[2..].chunks(2) {
            let [name, value] = option else { return Err(invalid()); };
            if name.eq_ignore_ascii_case(b"COUNT") {
                let n = std::str::from_utf8(value).ok().and_then(|s| s.parse::<usize>().ok());
                if !n.is_some_and(|n| (1..=REDIS_PAGE_KEYS).contains(&n)) { return Err(invalid()); }
            } else if !name.eq_ignore_ascii_case(b"MATCH") && !name.eq_ignore_ascii_case(b"TYPE") {
                return Err(invalid());
            }
            command.arg(name.as_slice()).arg(value.as_slice());
        }
        let (next, keys): (String, Vec<Vec<u8>>) = {
            let mut lane = self.browse[node].lock().await;
            self.query(&mut lane.connection, &command).await?
        };
        if keys.len() > REDIS_PAGE_KEYS {
            return Err(RedisSessionError::Failed("Scan incomplete. Narrow the pattern or reduce COUNT".into()));
        }
        if self.routes.as_ref().is_some_and(|routes| keys.iter().any(|key| routes.owner(routing::slot(key)) != node)) {
            return Err(self.lose(cluster::CHANGED.into()));
        }
        let next = self.next_cursor(node, &next).await?.unwrap_or_else(|| "0".into());
        Ok(redis::Value::Array(vec![
            redis::Value::BulkString(next.into_bytes()),
            redis::Value::Array(keys.into_iter().map(redis::Value::BulkString).collect()),
        ]))
    }

    async fn command_keys(&self, tokens: &[Vec<u8>]) -> Result<Vec<Vec<u8>>, RedisSessionError> {
        let mut cmd = redis::cmd("COMMAND");
        cmd.arg("GETKEYS");
        for token in tokens { cmd.arg(token.as_slice()); }
        let mut lane = self.browse[0].lock().await;
        self.query(&mut lane.connection, &cmd).await
    }
}

/// Dropping the caller after dispatch must not leave the next command on
/// a socket with an unknown MULTI, WATCH, SELECT or write outcome.
struct InFlight<'a>(Option<&'a RedisSession>);
impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if let Some(session) = self.0 {
            session.lose("Redis command interrupted. Its outcome is unknown. Reconnect before continuing".into());
        }
    }
}

pub(super) struct Console {
    lanes: Vec<Lane>,
    in_multi: bool,
    // WATCH selects the slot. A bare MULTI stays local until the first
    // keyed command selects it. No user command is buffered or replayed.
    pin: Option<u16>,
    must_discard: bool,
}

type Outcome = Result<RedisConsoleOutcome, RedisSessionError>;

impl Console {
    pub(super) fn new(lanes: Vec<Lane>) -> Self {
        Self { lanes, in_multi: false, pin: None, must_discard: false }
    }

    fn reject(&mut self, reason: impl Into<String>) -> RedisConsoleOutcome {
        // A rejected command was never queued on Redis. Don't let a later
        // EXEC silently commit only the remaining part of the requested batch.
        if self.in_multi { self.must_discard = true; }
        RedisConsoleOutcome::Refused { reason: reason.into() }
    }

    fn reply(&self, value: redis::Value, started: Instant) -> RedisConsoleOutcome {
        let mut budget = Budget::default();
        let value = bound_reply(value, &mut budget);
        RedisConsoleOutcome::Reply {
            value, truncated: budget.truncated,
            elapsed_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            db: self.lanes[0].db,
        }
    }

    pub(super) async fn run(&mut self, session: &RedisSession, tokens: Vec<Vec<u8>>, confirmed: bool) -> Outcome {
        let confirmation = match admit(&tokens, confirmed, session.policy, self.in_multi) {
            Some(RedisConsoleOutcome::Refused { reason }) => return Ok(self.reject(reason)),
            other => other,
        };
        let started = Instant::now();
        let head = word(&tokens[0]);
        let mut node = 0;
        let mut slot = None;
        if let Some(routes) = &session.routes {
            if self.must_discard && head != "DISCARD" {
                return Ok(self.reject("Use DISCARD after a rejected transaction command"));
            }
            let mut target = match routing::target(&head, &tokens) {
                Ok(target) => target,
                Err(reason) => return Ok(self.reject(reason)),
            };
            if target == Target::Lookup {
                if let Some(outcome) = confirmation { return Ok(outcome); }
                let keys = match session.command_keys(&tokens).await {
                    Ok(keys) => keys,
                    Err(RedisSessionError::Failed(_)) => return Ok(self.reject(
                        "Cannot determine Redis Cluster keys. Check COMMAND GETKEYS access or use a direct node connection")),
                    Err(lost) => return Err(lost),
                };
                target = match routing::keys(keys.iter()) {
                    Ok(target) => target,
                    Err(reason) => return Ok(self.reject(reason)),
                };
            }
            if matches!(target, Target::Size | Target::Scan) {
                if self.in_multi || self.pin.is_some() {
                    return Ok(self.reject("Cluster-wide operations cannot run inside WATCH or MULTI"));
                }
                let result = if target == Target::Size {
                    let size = session.bounded_size(routes).await?;
                    redis::Value::Int(i64::try_from(size).map_err(|_| RedisSessionError::Failed("Cluster key count is too large".into()))?)
                } else {
                    session.console_scan(&tokens).await?
                };
                return Ok(self.reply(result, started));
            }
            if let Target::Slot(requested) = target {
                if self.pin.is_some_and(|pin| pin != requested) {
                    return Ok(self.reject(routing::CROSS_SLOT));
                }
                slot = Some(requested);
            }
            if !self.in_multi && matches!(head.as_str(), "EXEC" | "DISCARD") {
                return Ok(self.reject("Start a transaction with MULTI first"));
            }
            if self.in_multi && matches!(head.as_str(), "MULTI" | "WATCH") {
                return Ok(self.reject("MULTI and WATCH cannot be nested"));
            }
            if head == "MULTI" && self.pin.is_none() {
                self.in_multi = true;
                return Ok(self.reply(redis::Value::SimpleString("MULTI pending first key".into()), started));
            }
            if self.in_multi && self.pin.is_none() && slot.is_none() {
                if head == "DISCARD" {
                    self.in_multi = false;
                    self.must_discard = false;
                    return Ok(self.reply(redis::Value::SimpleString("Pending MULTI discarded".into()), started));
                }
                return Ok(self.reject("The first command after MULTI must identify a Redis Cluster key"));
            }
            node = self.pin.or(slot).map_or(0, |key| routes.owner(key));
        }
        if let Some(check) = preflight(&tokens) {
            if let Some(reason) = session.measure(&check, self.lanes[node].db, node).await? {
                return Ok(self.reject(reason));
            }
        }
        if let Some(outcome) = confirmation { return Ok(outcome); }
        session.check()?;
        let mut command = redis::Cmd::new();
        for token in &tokens { command.arg(token.as_slice()); }
        let mut guard = InFlight(Some(session));
        let lane = &mut self.lanes[node];
        if session.routes.is_some() && self.in_multi && self.pin.is_none() {
            let response = session.query::<redis::Value>(&mut lane.connection, &redis::cmd("MULTI")).await;
            if !matches!(response, Ok(redis::Value::Okay)) {
                self.in_multi = false;
                guard.0 = None;
                return Err(response.err().unwrap_or_else(|| session.lose("Unexpected Redis MULTI reply".into())));
            }
            self.pin = slot;
        }
        let reply = session.query::<redis::Value>(&mut lane.connection, &command).await;
        guard.0 = None;
        if let Err(lost @ RedisSessionError::Lost(_)) = reply {
            return Err(lost);
        }
        match head.as_str() {
            "MULTI" if matches!(reply, Ok(redis::Value::Okay)) => self.in_multi = true,
            "WATCH" if matches!(reply, Ok(redis::Value::Okay)) => self.pin = slot,
            "UNWATCH" if !self.in_multi && reply.is_ok() => self.pin = None,
            "EXEC" | "DISCARD" => {
                if reply.is_err() && self.in_multi && session.routes.is_some() {
                    return Err(session.lose("Redis transaction ended with an error. Check its outcome before reconnecting".into()));
                }
                self.in_multi = false;
                self.pin = None;
                self.must_discard = false;
            }
            "SELECT" if matches!(reply, Ok(redis::Value::Okay)) => {
                if let Some(db) = tokens.get(1).and_then(|db| database_index(db)) { lane.db = db; }
            }
            _ => {}
        }
        match reply {
            Ok(value) => Ok(self.reply(value, started)),
            Err(RedisSessionError::Failed(message)) => Ok(RedisConsoleOutcome::Reply {
                value: RedisValue::Error(message),
                truncated: false,
                elapsed_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                db: lane.db,
            }),
            Err(lost) => Err(lost),
        }
    }
}
