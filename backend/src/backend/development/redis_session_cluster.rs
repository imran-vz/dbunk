//! Session-level routing. A console is serialized across all primaries.
//! Each node has a second, independently locked socket for scans, value
//! inspection and the bounds checks that must run outside transactions.
use super::*;
use routing::Target;
use std::time::Instant;

impl Connections {
    pub(super) fn topology_changed(&self, error: &redis::RedisError) -> bool {
        self.routes.is_some()
            && matches!(
                error.kind(),
                redis::ErrorKind::Moved
                    | redis::ErrorKind::Ask
                    | redis::ErrorKind::ClusterDown
                    | redis::ErrorKind::MasterDown
                    | redis::ErrorKind::ReadOnly
            )
    }

    pub(super) async fn verify_slots(
        &self,
        routes: &cluster::Routes,
    ) -> Result<(), RedisSessionError> {
        let mut lane = self.browse[0].lock().await;
        let slots = self
            .query::<redis::Value>(&mut lane.connection, redis::cmd("CLUSTER").arg("SLOTS"))
            .await?;
        if !routes.matches(&slots) {
            return Err(self.invalidate_scan());
        }
        Ok(())
    }

    async fn cluster_size(&self, routes: &cluster::Routes) -> Result<u64, RedisSessionError> {
        let mut size = 0u64;
        for lane in &self.browse {
            let mut lane = lane.lock().await;
            let count: i64 = self
                .query(&mut lane.connection, &redis::cmd("DBSIZE"))
                .await?;
            size = u64::try_from(count)
                .ok()
                .and_then(|n| size.checked_add(n))
                .ok_or_else(|| {
                    RedisSessionError::Failed("Invalid Redis primary key count".into())
                })?;
        }
        // A reshard or failover can cause keys to be missed or counted twice.
        self.verify_slots(routes).await?;
        Ok(size)
    }

    async fn bounded_size(&self, routes: &cluster::Routes) -> Result<u64, RedisSessionError> {
        tokio::time::timeout(self.timeouts.command, self.cluster_size(routes))
            .await
            .map_err(|_| self.lose(self.timeouts.message()))?
    }

    pub(super) async fn cluster_overview(
        &self,
        routes: &cluster::Routes,
    ) -> Result<RedisOverview, RedisSessionError> {
        let keys = self.bounded_size(routes).await?;
        let mut lane = self.browse[0].lock().await;
        let version = match self
            .query::<String>(&mut lane.connection, redis::cmd("INFO").arg("server"))
            .await
        {
            Ok(server) => info_field(&server, "redis_version")
                .or_else(|| info_field(&server, "valkey_version")),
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
        let invalid =
            || RedisSessionError::Failed("Invalid Redis scan cursor. Restart with 0".into());
        let (index, value) = if (self.routes.is_some() || self.sentinel.is_some()) && cursor != "0"
        {
            let (epoch, value) = cursor.split_once(':').ok_or_else(invalid)?;
            if epoch.parse::<uuid::Uuid>().ok() != Some(self.epoch) {
                return Err(RedisSessionError::Failed(
                    if self.sentinel.is_some() {
                        "The Redis primary changed. Restart the scan with 0"
                    } else {
                        "Redis Cluster changed. Restart the scan with 0"
                    }
                    .into(),
                ));
            }
            let (node, value) = value.split_once(':').ok_or_else(invalid)?;
            let index: usize = node.parse().map_err(|_| invalid())?;
            if index >= self.browse.len() {
                return Err(invalid());
            }
            (index, value)
        } else {
            (0, cursor)
        };
        let value = value.parse::<u64>().map_err(|_| invalid())?;
        Ok((index, value.to_string()))
    }

    pub(super) async fn next_cursor(
        &self,
        node: usize,
        cursor: &str,
    ) -> Result<Option<String>, RedisSessionError> {
        let cursor = cursor.parse::<u64>().map_err(|_| {
            RedisSessionError::Failed("Redis returned an invalid scan cursor".into())
        })?;
        if self.sentinel.is_some() {
            return Ok((cursor != 0).then(|| format!("{}:0:{cursor}", self.epoch)));
        }
        let Some(routes) = &self.routes else {
            return Ok((cursor != 0).then(|| cursor.to_string()));
        };
        if cursor != 0 {
            return Ok(Some(format!("{}:{node}:{cursor}", self.epoch)));
        }
        if node + 1 < routes.count() {
            return Ok(Some(format!("{}:{}:0", self.epoch, node + 1)));
        }
        // Never report a cluster scan as complete if ownership changed.
        self.verify_slots(routes).await?;
        Ok(None)
    }

    async fn console_scan(&self, args: &[Vec<u8>]) -> Result<redis::Value, RedisSessionError> {
        let invalid = || {
            RedisSessionError::Failed(
                "Use SCAN cursor [MATCH pattern] [COUNT 1..1000] [TYPE type]".into(),
            )
        };
        let cursor = args
            .get(1)
            .and_then(|v| std::str::from_utf8(v).ok())
            .ok_or_else(invalid)?;
        let (node, cursor) = self.parse_cursor(cursor)?;
        let mut command = redis::cmd("SCAN");
        command.arg(cursor);
        for option in args[2..].chunks(2) {
            let [name, value] = option else {
                return Err(invalid());
            };
            if name.eq_ignore_ascii_case(b"COUNT") {
                let n = std::str::from_utf8(value)
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok());
                if !n.is_some_and(|n| (1..=REDIS_PAGE_KEYS).contains(&n)) {
                    return Err(invalid());
                }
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
            return Err(RedisSessionError::Failed(
                "Scan incomplete. Narrow the pattern or reduce COUNT".into(),
            ));
        }
        if self.routes.as_ref().is_some_and(|routes| {
            keys.iter()
                .any(|key| routes.owner(routing::slot(key)) != node)
        }) {
            return Err(self.invalidate_scan());
        }
        let next = self
            .next_cursor(node, &next)
            .await?
            .unwrap_or_else(|| "0".into());
        Ok(redis::Value::Array(vec![
            redis::Value::BulkString(next.into_bytes()),
            redis::Value::Array(keys.into_iter().map(redis::Value::BulkString).collect()),
        ]))
    }

    async fn command_keys(&self, tokens: &[Vec<u8>]) -> Result<Vec<Vec<u8>>, RedisSessionError> {
        let mut cmd = redis::cmd("COMMAND");
        cmd.arg("GETKEYS");
        for token in tokens {
            cmd.arg(token.as_slice());
        }
        let mut lane = self.browse[0].lock().await;
        self.query(&mut lane.connection, &cmd).await
    }
}

/// Dropping the caller after dispatch must not leave the next command on
/// a socket with an unknown MULTI, WATCH, SELECT or write outcome.
pub(super) struct InFlight<'a>(pub(super) Option<&'a Connections>);
impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if let Some(session) = self.0 {
            session.lose(
                "Redis command interrupted. Its outcome is unknown. Reconnect before continuing"
                    .into(),
            );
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
    watching: bool,
    client_state: bool,
}

type Outcome = Result<RedisConsoleOutcome, RedisSessionError>;

impl Console {
    pub(super) fn new(lanes: Vec<Lane>) -> Self {
        Self {
            lanes,
            in_multi: false,
            pin: None,
            must_discard: false,
            watching: false,
            client_state: false,
        }
    }

    pub(super) fn portable_db(&self) -> Result<u8, String> {
        if self.in_multi || self.watching || self.client_state {
            return Err("The primary changed with an active transaction, WATCH or connection-specific state. No commands were replayed".into());
        }
        Ok(self.lanes[0].db)
    }

    fn reject(&mut self, reason: impl Into<String>) -> RedisConsoleOutcome {
        // A rejected command was never queued on Redis. Don't let a later
        // EXEC silently commit only the remaining part of the requested batch.
        if self.in_multi {
            self.must_discard = true;
        }
        RedisConsoleOutcome::Refused {
            reason: reason.into(),
        }
    }

    fn reply(&self, value: redis::Value, started: Instant) -> RedisConsoleOutcome {
        let mut budget = Budget::default();
        let value = bound_reply(value, &mut budget);
        RedisConsoleOutcome::Reply {
            value,
            truncated: budget.truncated,
            elapsed_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            db: self.lanes[0].db,
        }
    }

    pub(super) async fn run(
        &mut self,
        session: &Connections,
        tokens: &[Vec<u8>],
        confirmed: bool,
        attempt: &mut Attempt,
    ) -> Outcome {
        let confirmation = match admit(tokens, confirmed, session.policy, self.in_multi) {
            Some(RedisConsoleOutcome::Refused { reason }) => return Ok(self.reject(reason)),
            other => other,
        };
        let started = Instant::now();
        let head = word(&tokens[0]);
        let mut node = 0;
        let mut slot = None;
        if (session.routes.is_some() || session.sentinel.is_some())
            && self.must_discard
            && head != "DISCARD"
        {
            return Ok(self.reject("Use DISCARD after a rejected transaction command"));
        }
        let search = match search::parse(tokens) {
            Ok(read) => read,
            Err(reason) => return Ok(self.reject(reason)),
        };
        if search.is_some() && (self.watching || self.client_state) {
            return Ok(self.reject("Run Redis Search outside WATCH and before changing the console identity or client state"));
        }
        if let Some(routes) = &session.routes {
            // An index is not a Redis key. Let the server coordinate its
            // own shards, without guessing a slot or replaying module calls.
            let mut target = if search.is_some() {
                Target::Node
            } else {
                match routing::target(&head, tokens) {
                    Ok(target) => target,
                    Err(reason) => return Ok(self.reject(reason)),
                }
            };
            if let Target::Scatter(read) = target {
                if self.in_multi
                    || self.watching
                    || self.pin.is_some()
                    || !tokens[0].eq_ignore_ascii_case(read.command().as_bytes())
                {
                    return Ok(self.reject(routing::CROSS_SLOT));
                }
                if let Some(outcome) = confirmation {
                    return Ok(outcome);
                }
                let plan = match scatter::Plan::new(read, &tokens[1..]) {
                    Ok(plan) => plan,
                    Err(reason) => return Ok(self.reject(reason)),
                };
                if !confirmed {
                    return Ok(RedisConsoleOutcome::NeedsConfirmation {
                        command: read.command().into(),
                        reason: "This read spans multiple Redis slots. Values may come from different points in time".into(),
                    });
                }
                let mut guard = InFlight(Some(session));
                let result = tokio::time::timeout(
                    session.timeouts.command,
                    plan.execute(session, routes, attempt),
                )
                .await;
                guard.0 = None;
                return match result {
                    Ok(Ok(value)) => Ok(self.reply(value, started)),
                    Ok(Err(RedisSessionError::Failed(reason))) => Ok(self.reject(reason)),
                    Ok(Err(lost)) => Err(lost),
                    Err(_) => Err(session.lose(session.timeouts.message())),
                };
            }
            // Scripts and modules can manufacture MOVED-like errors after
            // changing data. A watched or transactional socket cannot move.
            if !self.in_multi
                && self.pin.is_none()
                && !head.contains('.')
                && !matches!(
                    head.as_str(),
                    "WATCH" | "EVAL" | "EVAL_RO" | "EVALSHA" | "EVALSHA_RO" | "FCALL" | "FCALL_RO"
                )
            {
                if let Target::Slot(key) = target {
                    attempt.slot = Some(key);
                }
            }
            if target == Target::Lookup {
                if let Some(outcome) = confirmation {
                    return Ok(outcome);
                }
                let keys = match session.command_keys(tokens).await {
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
                    return Ok(
                        self.reject("Cluster-wide operations cannot run inside WATCH or MULTI")
                    );
                }
                let result = if target == Target::Size {
                    let size = session.bounded_size(routes).await?;
                    redis::Value::Int(i64::try_from(size).map_err(|_| {
                        RedisSessionError::Failed("Cluster key count is too large".into())
                    })?)
                } else {
                    session.console_scan(tokens).await?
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
                return Ok(self.reply(
                    redis::Value::SimpleString("MULTI pending first key".into()),
                    started,
                ));
            }
            if self.in_multi && self.pin.is_none() && slot.is_none() {
                if head == "DISCARD" {
                    self.in_multi = false;
                    self.must_discard = false;
                    return Ok(self.reply(
                        redis::Value::SimpleString("Pending MULTI discarded".into()),
                        started,
                    ));
                }
                return Ok(
                    self.reject("The first command after MULTI must identify a Redis Cluster key")
                );
            }
            node = attempt
                .asking
                .unwrap_or_else(|| self.pin.or(slot).map_or(0, |key| routes.owner(key)));
        }
        if let Some(check) = preflight(tokens) {
            match session
                .measure(&check, self.lanes[node].db, node, attempt)
                .await
            {
                Ok(Some(reason)) | Err(RedisSessionError::Failed(reason)) => {
                    return Ok(self.reject(reason))
                }
                Err(lost) => return Err(lost),
                Ok(None) => {}
            }
        }
        if let Some(outcome) = confirmation {
            return Ok(outcome);
        }
        session.check()?;
        let mut command = redis::Cmd::new();
        for token in tokens {
            command.arg(token.as_slice());
        }
        if session.sentinel.is_some() {
            // Never inject ROLE into the console's MULTI queue. Both lanes
            // were authenticated against the exact same pinned socket address.
            if self.in_multi {
                let mut reads = session.browse[0].lock().await;
                session.verify_primary(&mut reads).await?;
            } else {
                session.verify_primary(&mut self.lanes[node]).await?;
            }
        }
        let mut guard = InFlight(Some(session));
        let lane = &mut self.lanes[node];
        if session.routes.is_some() && self.in_multi && self.pin.is_none() {
            let response = session
                .query::<redis::Value>(&mut lane.connection, &redis::cmd("MULTI"))
                .await;
            if !matches!(response, Ok(redis::Value::Okay)) {
                self.in_multi = false;
                guard.0 = None;
                return Err(response
                    .err()
                    .unwrap_or_else(|| session.lose("Unexpected Redis MULTI reply".into())));
            }
            self.pin = slot;
        }
        let reply = session
            .query::<redis::Value>(&mut attempt.wire(&mut lane.connection), &command)
            .await;
        guard.0 = None;
        if let Err(lost @ RedisSessionError::Lost(_)) = reply {
            return Err(lost);
        }
        match head.as_str() {
            "MULTI" if matches!(reply, Ok(redis::Value::Okay)) => self.in_multi = true,
            "WATCH" if matches!(reply, Ok(redis::Value::Okay)) => {
                self.pin = slot;
                self.watching = true;
            }
            "UNWATCH" if !self.in_multi && reply.is_ok() => {
                self.pin = None;
                self.watching = false;
            }
            "EXEC" | "DISCARD" => {
                if reply.is_err()
                    && ((self.in_multi && session.routes.is_some())
                        || ((self.in_multi || self.watching) && session.sentinel.is_some()))
                {
                    return Err(session.lose("Redis transaction ended with an error. Check its outcome before reconnecting".into()));
                }
                self.in_multi = false;
                self.pin = None;
                self.watching = false;
                self.must_discard = false;
            }
            "AUTH" | "ASKING" | "READONLY" | "READWRITE" if reply.is_ok() => {
                self.client_state = true;
            }
            "CLIENT"
                if reply.is_ok()
                    && !matches!(
                        tokens.get(1).map(|arg| word(arg)).as_deref(),
                        Some("ID" | "GETNAME" | "LIST" | "INFO" | "HELP")
                    ) =>
            {
                self.client_state = true
            }
            "SELECT" if matches!(reply, Ok(redis::Value::Okay)) => {
                if let Some(db) = tokens.get(1).and_then(|db| database_index(db)) {
                    lane.db = db;
                }
            }
            _ => {}
        }
        match reply {
            Ok(value) => {
                let value = if let Some(read) = search {
                    match read.normalize(value) {
                        Ok(value) => value,
                        Err(reason) => return Ok(self.reject(reason)),
                    }
                } else {
                    value
                };
                Ok(self.reply(value, started))
            }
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

/// Per-attempt state, shared by the safety probes and the actual command.
/// The host retries the entire read/measurement path at most once.
#[derive(Default)]
pub(super) struct Attempt {
    pub(super) slot: Option<u16>,
    pub(super) redirect: Option<cluster::Redirect>,
    pub(super) asking: Option<usize>,
}

impl Attempt {
    pub(super) fn capture(&mut self, error: &redis::RedisError) -> bool {
        let Some(slot) = self.slot else { return false };
        self.redirect = cluster::Redirect::parse(error, slot);
        self.redirect.is_some()
    }

    pub(super) fn interrupted(&self) -> RedisSessionError {
        RedisSessionError::Failed("Redis Cluster redirect interrupted the request".into())
    }

    pub(super) fn wire<'a>(&'a mut self, socket: &'a mut MultiplexedConnection) -> Wire<'a> {
        Wire {
            socket,
            attempt: self,
        }
    }
}

/// Intercept a top-level error before redis-rs flattens nested errors (for
/// example a command inside EXEC), or an inspector turns it into text.
pub(super) struct Wire<'a> {
    socket: &'a mut MultiplexedConnection,
    attempt: &'a mut Attempt,
}

impl redis::aio::ConnectionLike for Wire<'_> {
    fn req_packed_command<'a>(
        &'a mut self,
        cmd: &'a redis::Cmd,
    ) -> redis::RedisFuture<'a, redis::Value> {
        Box::pin(async move {
            let interrupted =
                || redis::RedisError::from((redis::ErrorKind::ClientError, "Cluster redirect"));
            if self.attempt.redirect.is_some() {
                return Err(interrupted());
            }
            if self.attempt.asking.is_some() {
                let ok = redis::cmd("ASKING")
                    .query_async::<redis::Value>(self.socket)
                    .await?;
                if !matches!(ok, redis::Value::Okay) {
                    return Err(interrupted());
                }
            }
            let error = match self.socket.send_packed_command(cmd).await {
                Ok(redis::Value::ServerError(error)) => redis::RedisError::from(error),
                Err(error) => error,
                Ok(value) => return Ok(value),
            };
            if self.attempt.capture(&error) {
                Err(interrupted())
            } else {
                Err(error)
            }
        })
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        cmd: &'a redis::Pipeline,
        offset: usize,
        count: usize,
    ) -> redis::RedisFuture<'a, Vec<redis::Value>> {
        redis::aio::ConnectionLike::req_packed_commands(self.socket, cmd, offset, count)
    }

    fn get_db(&self) -> i64 {
        redis::aio::ConnectionLike::get_db(self.socket)
    }
}

impl Connections {
    pub(super) fn invalidate_scan(&self) -> RedisSessionError {
        self.stale.store(true, std::sync::atomic::Ordering::Release);
        RedisSessionError::Failed(
            "Redis Cluster topology changed. Refresh the keyspace and restart the scan".into(),
        )
    }

    async fn refresh(
        &mut self,
        seed: &RedisStoredConnection,
        moved: Option<&cluster::Redirect>,
    ) -> Result<(), RedisSessionError> {
        self.check()?;
        let console = self.console.get_mut();
        if console.in_multi || console.pin.is_some() {
            return Err(RedisSessionError::Failed(
                "Finish the pinned Redis transaction before refreshing the cluster".into(),
            ));
        }
        let Some(routes) = &self.routes else {
            return Ok(());
        };
        let source = moved.map_or(0, |r| routes.owner(r.slot));
        let reply = {
            let mut lane = self.browse[source].lock().await;
            self.query::<redis::Value>(&mut lane.connection, redis::cmd("CLUSTER").arg("SLOTS"))
                .await?
        };
        let next = routes
            .snapshot(source, &reply)
            .map_err(|_| self.lose(cluster::CHANGED.into()))?;
        if moved.is_some_and(|r| r.target(&next).is_none() || !routes.owner_changed(&next, r.slot))
        {
            return Err(self.lose(cluster::CHANGED.into()));
        }
        if routes.same_ownership(&next) {
            self.stale
                .store(false, std::sync::atomic::Ordering::Release);
            return Ok(());
        }
        if self
            .routes
            .as_mut()
            .is_some_and(|routes| routes.remap(&next))
        {
            self.epoch = uuid::Uuid::new_v4();
            self.stale
                .store(false, std::sync::atomic::Ordering::Release);
            return Ok(());
        }
        // A promoted replica has no authenticated lane yet. Rediscover from
        // the original user-provided seeds, verifying role and identity of
        // every new socket before atomically replacing the old set.
        let (verified, sockets) =
            tokio::time::timeout(self.timeouts.open, cluster::open::<2>(seed))
                .await
                .map_err(|_| self.lose(cluster::CHANGED.into()))?
                .map_err(|_| self.lose(cluster::CHANGED.into()))?;
        if !verified.same_ownership(&next) || moved.is_some_and(|r| r.target(&verified).is_none()) {
            return Err(self.lose(cluster::CHANGED.into()));
        }
        *self = Self::new(seed, self.policy, Some(verified), sockets);
        Ok(())
    }

    async fn follow(
        &mut self,
        seed: &RedisStoredConnection,
        redirect: &cluster::Redirect,
    ) -> Result<Attempt, RedisSessionError> {
        let mut retry = Attempt::default();
        if redirect.asking {
            // ASK is temporary. It never changes slot ownership and cannot
            // authorize even a single connection to an unknown endpoint.
            let Some(node) = self
                .routes
                .as_ref()
                .and_then(|routes| redirect.target(routes))
            else {
                return Err(self.lose(cluster::CHANGED.into()));
            };
            // A key in transit can disappear from either node during SCAN.
            // Existing cursors no longer describe a complete traversal.
            self.epoch = uuid::Uuid::new_v4();
            retry.asking = Some(node);
            retry.slot = Some(redirect.slot);
        } else {
            self.refresh(seed, Some(redirect)).await?;
        }
        Ok(retry)
    }
}

impl RedisSession {
    pub async fn overview(&self) -> Result<RedisOverview, RedisSessionError> {
        if self.sentinel {
            return self.checked_sentinel(true).await?.overview().await;
        }
        let Some(seed) = &self.cluster_seed else {
            return self.active.read().await.overview().await;
        };
        let mut active = self.active.write().await;
        let result = active.overview().await;
        if active.stale.load(std::sync::atomic::Ordering::Acquire) {
            active.refresh(seed, None).await?;
            return active.overview().await;
        }
        result
    }

    pub async fn scan(
        &self,
        db: u8,
        cursor: Option<String>,
        pattern: &str,
    ) -> Result<RedisScanPage, RedisSessionError> {
        if self.sentinel {
            return self
                .checked_sentinel(true)
                .await?
                .scan(db, cursor, pattern)
                .await;
        }
        let active = self.active.read().await;
        if active.stale.load(std::sync::atomic::Ordering::Acquire) {
            return Err(active.invalidate_scan());
        }
        active.scan(db, cursor, pattern).await
    }

    pub async fn run(&self, tokens: Vec<Vec<u8>>, confirmed: bool) -> Outcome {
        let mut attempt = Attempt::default();
        if self.sentinel {
            return self
                .checked_sentinel(false)
                .await?
                .run(&tokens, confirmed, &mut attempt)
                .await;
        }
        let Some(seed) = &self.cluster_seed else {
            return self
                .active
                .read()
                .await
                .run(&tokens, confirmed, &mut attempt)
                .await;
        };
        // The write lock keeps WATCH / MULTI and the topology fixed between
        // a rejected command and its one permitted follow-up.
        let mut active = self.active.write().await;
        let result = active.run(&tokens, confirmed, &mut attempt).await;
        let Some(redirect) = attempt.redirect else {
            return result;
        };
        let mut retry = active.follow(seed, &redirect).await?;
        let result = active.run(&tokens, confirmed, &mut retry).await;
        if retry.redirect.is_some() {
            return Err(active.lose(cluster::CHANGED.into()));
        }
        result
    }

    pub async fn inspect(
        &self,
        db: u8,
        key: String,
    ) -> Result<RedisKeyInspection, RedisSessionError> {
        self.inspect_bytes(db, key.as_bytes()).await
    }

    /// Redis key identity is the selected database and the exact bytes, even
    /// across a slot redirect. Only the UI escapes them for display.
    pub async fn inspect_bytes(
        &self,
        db: u8,
        key: &[u8],
    ) -> Result<RedisKeyInspection, RedisSessionError> {
        self.inspect_at(db, key, None).await
    }

    pub async fn inspect_page(
        &self,
        page: &RedisKeyPage,
    ) -> Result<RedisKeyInspection, RedisSessionError> {
        self.inspect_at(page.db, &page.key, Some(page)).await
    }

    async fn inspect_at(
        &self,
        db: u8,
        key: &[u8],
        page: Option<&RedisKeyPage>,
    ) -> Result<RedisKeyInspection, RedisSessionError> {
        let mut attempt = Attempt::default();
        if self.sentinel {
            return self
                .checked_sentinel(true)
                .await?
                .inspect(db, key, page, &mut attempt)
                .await;
        }
        let Some(seed) = &self.cluster_seed else {
            return self
                .active
                .read()
                .await
                .inspect(db, key, page, &mut attempt)
                .await;
        };
        let mut active = self.active.write().await;
        let result = active.inspect(db, key, page, &mut attempt).await;
        let Some(redirect) = attempt.redirect else {
            return result;
        };
        let mut retry = active.follow(seed, &redirect).await?;
        // Dropping an inspection after ASKING must not leave that flag armed
        // for an unrelated request on the browse lane.
        let mut guard = InFlight(Some(&active));
        let result = active.inspect(db, key, page, &mut retry).await;
        guard.0 = None;
        if retry.redirect.is_some() {
            return Err(active.lose(cluster::CHANGED.into()));
        }
        result
    }
}
