//! ClickHouse sorting keys are not unique. Edits use one whole-row predicate
//! per selected row and check all of their cardinalities in one scan, twice.
//! There is no lock between the last check and the mutation. Concurrent
//! writers can still affect the result, and cancellation cannot roll it back.
use super::*;
use crate::backend::grid_changes::{Action, Change, Outcome, Review, INSERT_BATCH};
use crate::clickhouse::temporal;
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use tokio::time::Instant;
use uuid::Uuid;

const STALE: &str =
    "The ClickHouse page, table or session changed. Reload the data and review again";
const UNSUPPORTED: &str =
    "Grid edits require a local MergeTree table with a UUID and complete, writable scalar columns";
const AMBIGUOUS: &str =
    "Each selected row must match exactly once. Reload the data and check for duplicates";
const LARGE: &str = "The ClickHouse statement exceeds 1 MiB. Select fewer rows";
const MAX_SQL: usize = 1024 * 1024;
const CHECK_SETTINGS: &str = " SETTINGS use_query_cache = 0, prefer_column_name_to_alias = 1, read_overflow_mode = 'throw', timeout_overflow_mode = 'throw', result_overflow_mode = 'throw'";

fn fingerprint<'a>(cells: impl IntoIterator<Item = Option<&'a str>>) -> [u8; 32] {
    let mut hash = Sha256::new();
    for value in cells {
        match value {
            Some(text) => {
                hash.update((text.len() as u64).to_le_bytes());
                hash.update(text.as_bytes());
            }
            None => hash.update(u64::MAX.to_le_bytes()),
        }
    }
    hash.finalize().into()
}

struct Page {
    database: String,
    table: String,
    columns: [u8; 32],
    types: [u8; 32],
    rows: HashSet<[u8; 32]>,
}

struct Snapshot {
    epoch: Uuid,
    pages: VecDeque<Page>,
}

pub(super) struct State {
    native: bool,
    // Both stateless HTTP and persistent transports use this fence. A browse
    // cannot republish rows while an editor or grid write is in progress.
    lane: RwLock<()>,
    snapshot: Mutex<Snapshot>,
}

impl State {
    pub(super) fn new(native: bool) -> Self {
        Self {
            native,
            lane: RwLock::new(()),
            snapshot: Mutex::new(Snapshot {
                epoch: Uuid::new_v4(),
                pages: VecDeque::new(),
            }),
        }
    }
    pub(super) async fn read(
        &self,
        timeout: Duration,
    ) -> Result<RwLockReadGuard<'_, ()>, ClickHouseError> {
        tokio::time::timeout(timeout, self.lane.read())
            .await
            .map_err(|_| ClickHouseError::refused("ClickHouse grid is busy"))
    }
    pub(super) async fn write(
        &self,
        timeout: Duration,
    ) -> Result<RwLockWriteGuard<'_, ()>, ClickHouseError> {
        tokio::time::timeout(timeout, self.lane.write())
            .await
            .map_err(|_| ClickHouseError::refused("ClickHouse grid is busy"))
    }
    fn invalidate(&self) {
        let mut snapshot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snapshot.epoch = Uuid::new_v4();
        snapshot.pages.clear();
    }
    pub(super) fn remember(&self, database: &str, table: &str, rows: &ClickHouseRows) {
        let page = (rows.truncated.is_none()
            && !database.is_empty()
            && database.len() <= 1024
            && table.len() <= 1024
            && rows.columns.len() <= 4096
            && rows.rows.len() <= BROWSE_PAGE_ROWS)
            .then(|| Page {
                database: database.to_owned(),
                table: table.to_owned(),
                columns: fingerprint(rows.columns.iter().map(|c| Some(c.name.as_str()))),
                types: fingerprint(rows.columns.iter().map(|c| Some(c.type_name.as_str()))),
                rows: rows
                    .rows
                    .iter()
                    .map(|row| fingerprint(row.iter().map(Option::as_deref)))
                    .collect(),
            });
        let mut snapshot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snapshot
            .pages
            .retain(|p| p.database != database || p.table != table);
        if let Some(page) = page {
            snapshot.pages.truncate(7);
            snapshot.pages.push_front(page);
        }
    }
    fn accepts(&self, change: &Change, columns: &[Column]) -> bool {
        if matches!(change.action, Action::Insert) {
            return true;
        }
        let names = fingerprint(change.columns.iter().map(|s| Some(s.as_str())));
        let types = fingerprint(columns.iter().map(|c| Some(c.ty.as_str())));
        let rows = change
            .rows
            .iter()
            .map(|row| fingerprint(row.iter().map(Option::as_deref)))
            .collect::<Vec<_>>();
        let snapshot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snapshot.pages.iter().any(|page| {
            page.database == change.namespace
                && page.table == change.table
                && page.columns == names
                && page.types == types
                && rows.iter().all(|hash| page.rows.contains(hash))
        })
    }
}

struct Column {
    ty: String,
    key: bool,
}

fn columns(change: &Change, data: &ClickHouseRows) -> Result<Vec<Column>, String> {
    if data.truncated.is_some() || data.rows.len() != change.columns.len() {
        return Err(UNSUPPORTED.into());
    }
    data.rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let cell = |i: usize| row.get(i).and_then(Option::as_deref).ok_or(UNSUPPORTED);
            if row.len() != 11
                || cell(0)? != "MergeTree"
                || !Uuid::parse_str(cell(1)?).is_ok_and(|uuid| !uuid.is_nil())
                || cell(2)?.len() != 64
                || !cell(2)?.bytes().all(|b| b.is_ascii_hexdigit())
                || row.get(..3) != data.rows[0].get(..3)
                || cell(3)? != change.columns[index]
                || !matches!(cell(5)?, "" | "DEFAULT")
                || cell(6)?.parse::<usize>().ok() != Some(index + 1)
            {
                return Err(UNSUPPORTED.into());
            }
            let mut key = false;
            for i in 7..11 {
                match cell(i)? {
                    "0" => {}
                    "1" => key = true,
                    _ => return Err(UNSUPPORTED.into()),
                }
            }
            let ty = cell(4)?;
            if ty.len() > 128 {
                return Err(UNSUPPORTED.into());
            }
            Ok(Column {
                ty: ty.to_owned(),
                key,
            })
        })
        .collect()
}

fn schema_sql(change: &Change) -> String {
    format!("SELECT t.engine, toString(t.uuid), hex(SHA256(t.create_table_query)), c.name, c.type, c.default_kind, c.position, c.is_in_partition_key, c.is_in_sorting_key, c.is_in_primary_key, c.is_in_sampling_key \
        FROM system.columns AS c INNER JOIN system.tables AS t ON t.database = c.database AND t.name = c.table \
        WHERE c.database = {} AND c.table = {} AND t.is_temporary = 0 AND notEmpty(t.create_table_query) ORDER BY c.position LIMIT 4097{CHECK_SETTINGS}",
        literal(&change.namespace),literal(&change.table))
}

struct Plan {
    schema: String,
    statements: Vec<String>,
    counts: Vec<usize>,
    check: Option<String>,
}

impl ClickHouseSession {
    pub fn data_epoch(&self) -> Uuid {
        self.0
            .grid
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .epoch
    }
    pub(super) fn invalidate_grid(&self) {
        self.0.grid.invalidate();
        if let Ok(mut cache) = self.0.sorting_keys.lock() {
            cache.clear();
        }
    }

    fn grid_policy(&self, confirmed: bool) -> Result<AuditDisposition, String> {
        match assert_permitted(&self.0.policy, &WriteIntent::RowMutation, confirmed) {
            Ok(auth) => Ok(auth.audit_disposition()),
            Err(SafetyRefusal::Blocked { reason, .. }) => Err(reason.into()),
            Err(SafetyRefusal::NeedsConfirmation { .. }) if !confirmed => {
                Ok(AuditDisposition::NotRequired)
            }
            Err(_) => Err("Review the ClickHouse changes before applying".into()),
        }
    }

    async fn grid_read(
        &self,
        sql: &str,
        id: &RequestId,
        deadline: Instant,
        rows: usize,
    ) -> Result<ClickHouseRows, ClickHouseError> {
        let result = bounded::run(
            self.admit()?,
            sql,
            Some(id),
            Limits {
                max_rows: rows,
                max_bytes: 4 * MAX_SQL,
                timeout: remaining(deadline)?,
            },
        )
        .await?;
        if result.truncated.is_some() {
            return Err(ClickHouseError::refused(
                "ClickHouse returned an incomplete edit check",
            ));
        }
        Ok(result)
    }

    async fn grid_plan(
        &self,
        change: &Change,
        id: &RequestId,
        deadline: Instant,
    ) -> Result<Plan, ClickHouseError> {
        let meta = self
            .grid_read(&schema_sql(change), id, deadline, 4097)
            .await?;
        let cols = columns(change, &meta).map_err(ClickHouseError::refused)?;
        if !self.0.grid.accepts(change, &cols) {
            return Err(ClickHouseError::refused(STALE));
        }
        let schema =
            serde_json::to_string(&meta.rows).map_err(|_| ClickHouseError::refused(UNSUPPORTED))?;
        let plan =
            build(change, &cols, schema, self.0.grid.native).map_err(ClickHouseError::refused)?;
        if let Some(sql) = &plan.check {
            let counts = self.grid_read(sql, id, deadline, 1).await?;
            check_counts(&counts, change.rows.len()).map_err(ClickHouseError::refused)?;
        }
        Ok(plan)
    }

    pub async fn review_rows(&self, change: Change) -> Result<Review, String> {
        change.validate()?;
        self.grid_policy(false)?;
        self.admit().map_err(|e| e.message)?;
        let deadline = Instant::now() + self.0.connection.browse_timeout(BROWSE_TIMEOUT);
        let id = Uuid::new_v4().to_string();
        let running = Running::new(&self.0, &id).map_err(|e| e.message)?;
        let id = running.wire.clone();
        running
            .wait(async {
                let _guard = self.0.grid.read(remaining(deadline)?).await?;
                let plan = self.grid_plan(&change, &id, deadline).await?;
                Review::new(self.data_epoch(), change, plan.schema, plan.statements)
                    .map_err(ClickHouseError::refused)
            })
            .await
            .map_err(|e| e.message)
    }

    pub async fn apply_rows(&self, review: Review, id: &str) -> Result<Outcome, String> {
        let audit = self.grid_policy(true)?;
        self.admit().map_err(|e| e.message)?;
        let deadline = Instant::now() + self.0.connection.query_timeout(QUERY_TIMEOUT);
        let running = Running::new(&self.0, id).map_err(|e| e.message)?;
        let id = running.wire.clone();
        let mut dispatched = false;
        let mut applied = 0;
        let total = review.count();
        let result = running
            .wait(async {
                let _guard = self.0.grid.write(remaining(deadline)?).await?;
                if !review.matches(self.data_epoch()) {
                    return Err(ClickHouseError::refused(STALE));
                }
                let plan = self.grid_plan(review.change(), &id, deadline).await?;
                if review.schema() != plan.schema || review.statements() != plan.statements {
                    return Err(ClickHouseError::refused(STALE));
                }
                self.invalidate_grid();
                // Never replay a batch. A timeout after dispatch leaves that
                // batch uncertain, even when the earlier counts are known.
                for (sql, count) in review.statements().iter().zip(plan.counts) {
                    let driver = self.admit()?;
                    let limits = Limits {
                        max_rows: 1,
                        max_bytes: MAX_SQL,
                        timeout: remaining(deadline)?,
                    };
                    dispatched = true;
                    let rows = bounded::run(driver, sql, Some(&id), limits).await?;
                    if rows.truncated.is_some()
                        || !rows.rows.is_empty()
                        || !rows.columns.is_empty()
                        || (matches!(review.change().action, Action::Insert)
                            && rows.written_rows.is_some_and(|n| n != count as u64))
                    {
                        return Err(ClickHouseError::new(
                            ClickHouseErrorKind::Protocol,
                            "Unexpected ClickHouse write response",
                        ));
                    }
                    applied += count;
                    dispatched = false;
                }
                Ok(())
            })
            .await;
        if (applied > 0 || dispatched) && audit == AuditDisposition::RequiredAfterSuccess {
            gate::record_override(
                &self.0.pool,
                &self.0.id,
                "clickhouse_grid_edit",
                &WriteIntent::RowMutation,
            )
            .await;
        }
        let error = match result {
            Err(error) if applied == 0 && !dispatched => return Err(error.message),
            Err(_) if dispatched => Some("ClickHouse could not confirm this write. Check the table and system.mutations before retrying".into()),
            Err(error) => Some(error.message),
            Ok(()) => None,
        };
        Ok(Outcome {
            applied,
            total,
            error,
            uncertain: dispatched,
        })
    }
}

const BAD_VALUE: &str = "A grid value cannot be represented exactly by its ClickHouse column";
const BAD_TYPE: &str = "Grid edits support exact integers, Decimal, Bool, text, UUID, IP addresses, dates, times and unambiguous timestamps. Use SQL for other ClickHouse types";

fn inner<'a>(ty: &'a str, name: &str) -> Option<&'a str> {
    ty.strip_prefix(name)?.strip_prefix('(')?.strip_suffix(')')
}

enum Scalar {
    Text(Option<usize>),
    Integer {
        signed: bool,
        bits: usize,
    },
    Decimal {
        precision: usize,
        scale: usize,
    },
    Bool,
    Uuid,
    Ip(bool),
    Date(bool),
    Timestamp {
        scale: Option<usize>,
        zone: Option<klickhouse::Tz>,
    },
    Clock(usize),
}

impl Scalar {
    fn parse(ty: &str) -> Option<Self> {
        match ty {
            "String" => Some(Self::Text(None)),
            "Bool" => Some(Self::Bool),
            "UUID" => Some(Self::Uuid),
            "IPv4" | "IPv6" => Some(Self::Ip(ty == "IPv4")),
            "Date" | "Date32" => Some(Self::Date(ty == "Date32")),
            "Time" => Some(Self::Clock(0)),
            "DateTime" => Some(Self::Timestamp {
                scale: None,
                zone: None,
            }),
            _ if ty.starts_with("Time64(") => {
                let scale = inner(ty, "Time64")?.parse().ok()?;
                (scale <= 9).then_some(Self::Clock(scale))
            }
            _ if ty.starts_with("DateTime(") => {
                let zone = inner(ty, "DateTime")?
                    .strip_prefix('\'')?
                    .strip_suffix('\'')?
                    .parse()
                    .ok()?;
                Some(Self::Timestamp {
                    scale: None,
                    zone: Some(zone),
                })
            }
            _ if ty.starts_with("FixedString(") => {
                let size = inner(ty, "FixedString")?.parse::<usize>().ok()?;
                (1..=65536)
                    .contains(&size)
                    .then_some(Self::Text(Some(size)))
            }
            _ if ty.starts_with("Decimal(") => {
                let (precision, scale) = inner(ty, "Decimal")?.split_once(',')?;
                let precision = precision.parse::<usize>().ok()?;
                let scale = scale.trim().parse::<usize>().ok()?;
                ((1..=76).contains(&precision) && scale <= precision)
                    .then_some(Self::Decimal { precision, scale })
            }
            _ if ty.starts_with("Decimal") => {
                let (name, args) = ty.split_once('(')?;
                let precision = match name {
                    "Decimal32" => 9,
                    "Decimal64" => 18,
                    "Decimal128" => 38,
                    "Decimal256" => 76,
                    _ => return None,
                };
                let scale = args.strip_suffix(')')?.parse::<usize>().ok()?;
                (scale <= precision).then_some(Self::Decimal { precision, scale })
            }
            _ if ty.starts_with("DateTime64(") => {
                let args = inner(ty, "DateTime64")?;
                let (scale, zone) = match args.split_once(',') {
                    None => (args, None),
                    Some((scale, zone)) => (
                        scale,
                        Some(
                            zone.trim()
                                .strip_prefix('\'')?
                                .strip_suffix('\'')?
                                .parse()
                                .ok()?,
                        ),
                    ),
                };
                let scale = scale.parse::<usize>().ok()?;
                (scale <= 9).then_some(Self::Timestamp {
                    scale: Some(scale),
                    zone,
                })
            }
            _ => {
                let signed = ty.starts_with("Int");
                let bits = ty
                    .strip_prefix(if signed { "Int" } else { "UInt" })?
                    .parse::<usize>()
                    .ok()?;
                matches!(bits, 8 | 16 | 32 | 64 | 128 | 256)
                    .then_some(Self::Integer { signed, bits })
            }
        }
    }

    fn validate(&self, value: &str, original: bool, native: bool) -> Result<String, String> {
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        match *self {
            Self::Text(size) => {
                // The native viewer renders binary as 0x..., while JSON may
                // replace invalid UTF-8. Neither is a reliable row identity.
                let possible_binary = if native {
                    value.strip_prefix("0x").is_some_and(|s| {
                        !s.is_empty()
                            && s.len().is_multiple_of(2)
                            && s.bytes().all(|b| b.is_ascii_hexdigit())
                    })
                } else {
                    value.contains('\u{fffd}')
                };
                if size.is_some_and(|n| n != value.len()) || original && possible_binary {
                    return Err(BAD_VALUE.into());
                }
            }
            Self::Integer { signed, bits } => {
                use num_bigint::BigInt;
                let unsigned = if signed {
                    value.strip_prefix('-').unwrap_or(value)
                } else {
                    value
                };
                if value.len() > 80 || !digits(unsigned) {
                    return Err(BAD_VALUE.into());
                }
                let number = value.parse::<BigInt>().map_err(|_| BAD_VALUE)?;
                let limit = BigInt::from(1) << (bits - usize::from(signed));
                if number >= limit || (signed && number < -limit) {
                    return Err(BAD_VALUE.into());
                }
            }
            Self::Decimal { precision, scale } => {
                // HTTP keeps the original JSON token and TCP decodes the
                // scaled integer. Neither path rounds through floating point.
                let unsigned = value.strip_prefix('-').unwrap_or(value);
                let (whole, frac) = unsigned.split_once('.').unwrap_or((unsigned, ""));
                if !digits(whole)
                    || whole.trim_start_matches('0').len() > precision - scale
                    || frac.len() > scale
                    || (!frac.is_empty() && !digits(frac))
                    || unsigned.ends_with('.')
                {
                    return Err(BAD_VALUE.into());
                }
            }
            Self::Bool => {
                return match value {
                    "true" | "1" => Ok("1".into()),
                    "false" | "0" => Ok("0".into()),
                    _ => Err(BAD_VALUE.into()),
                }
            }
            Self::Uuid => {
                return Uuid::parse_str(value)
                    .map(|v| v.to_string())
                    .map_err(|_| BAD_VALUE.into())
            }
            Self::Ip(v4) => {
                let ip = value.parse::<std::net::IpAddr>().map_err(|_| BAD_VALUE)?;
                if ip.is_ipv4() != v4 {
                    return Err(BAD_VALUE.into());
                }
                return Ok(ip.to_string());
            }
            Self::Date(wide) => {
                if !temporal::date(value, wide) {
                    return Err(BAD_VALUE.into());
                }
            }
            Self::Timestamp { scale, zone } => {
                return temporal::utc(value, scale, zone).ok_or_else(|| BAD_VALUE.into());
            }
            Self::Clock(scale) => {
                if !temporal::clock(value, scale, original && !native) {
                    return Err(BAD_VALUE.into());
                }
            }
        }
        Ok(value.to_owned())
    }
}

fn typed(
    column: &Column,
    value: Option<&str>,
    original: bool,
    native: bool,
) -> Result<String, String> {
    let ty = inner(&column.ty, "LowCardinality").unwrap_or(&column.ty);
    let nullable = inner(ty, "Nullable");
    let kind = Scalar::parse(nullable.unwrap_or(ty)).ok_or(BAD_TYPE)?;
    let text = match value {
        Some(s) => {
            let normalized = kind.validate(s, original, native)?;
            match kind {
                Scalar::Timestamp {
                    scale: Some(scale), ..
                } => temporal::datetime64_expr(&normalized, scale).ok_or(BAD_VALUE)?,
                Scalar::Timestamp { scale: None, .. } => {
                    format!("toDateTime('{normalized}', 'UTC')")
                }
                _ => literal(&normalized)
                    .replace('\n', "\\n")
                    .replace('\r', "\\r")
                    .replace('\t', "\\t"),
            }
        }
        None if nullable.is_some() => "NULL".into(),
        None => return Err("NULL requires a Nullable ClickHouse column".into()),
    };
    Ok(format!("CAST({text}, {})", literal(ty)))
}

fn append(sql: &mut String, text: &str) -> Result<(), String> {
    if sql.len() + text.len() >= MAX_SQL {
        return Err(LARGE.into());
    }
    sql.push_str(text);
    Ok(())
}

fn build(
    change: &Change,
    columns: &[Column],
    schema: String,
    native: bool,
) -> Result<Plan, String> {
    let source = object_source(&change.namespace, &change.table);
    let names = change
        .columns
        .iter()
        .map(|s| quote_identifier(s))
        .collect::<Vec<_>>();
    if matches!(change.action, Action::Insert) {
        // An INSERT SELECT is identical on HTTP and native TCP. Explicit
        // casts preserve large integers and decimal scale in mixed batches.
        let mut sql = format!("INSERT INTO {source} (");
        for (i, name) in names.iter().enumerate() {
            if i > 0 {
                append(&mut sql, ", ")?;
            }
            append(&mut sql, name)?;
        }
        append(&mut sql, ") SELECT ")?;
        for i in 1..=names.len() {
            if i > 1 {
                append(&mut sql, ", ")?;
            }
            append(&mut sql, &format!("tupleElement(r, {i})"))?;
        }
        append(&mut sql, " FROM (SELECT arrayJoin([")?;
        let prefix = sql;
        let suffix = "]) AS r) SETTINGS async_insert = 0, insert_null_as_default = 0, timeout_overflow_mode = 'throw'";
        let mut statements = Vec::new();
        let mut counts = Vec::new();
        let mut bytes = 0;
        let mut remaining_rows = change.rows.as_slice();
        while !remaining_rows.is_empty() {
            let mut sql = prefix.clone();
            let mut count = 0;
            for row in remaining_rows.iter().take(INSERT_BATCH) {
                let mut tuple = String::from("tuple(");
                for (j, (column, value)) in columns.iter().zip(row).enumerate() {
                    if j > 0 {
                        append(&mut tuple, ", ")?;
                    }
                    append(&mut tuple, &typed(column, value.as_deref(), false, native)?)?;
                }
                append(&mut tuple, ")")?;
                if count > 0 {
                    if sql.len() + tuple.len() + suffix.len() + 2 > 192 * 1024 {
                        break;
                    }
                    append(&mut sql, ", ")?;
                }
                append(&mut sql, &tuple)?;
                count += 1;
            }
            append(&mut sql, suffix)?;
            bytes += sql.len() + 1;
            if bytes > change.sql_limit() {
                return Err("ClickHouse insert review exceeds 8 MiB".into());
            }
            statements.push(sql);
            counts.push(count);
            remaining_rows = &remaining_rows[count..];
        }
        return Ok(Plan {
            schema,
            statements,
            counts,
            check: None,
        });
    }
    if change
        .action
        .updates()
        .flatten()
        .any(|(i, _)| columns[*i].key)
    {
        return Err(
            "ClickHouse sorting, partition, primary and sampling keys cannot be updated".into(),
        );
    }
    let db = literal(&change.namespace);
    let table = literal(&change.table);
    let mut check = format!(
        "SELECT (SELECT count() FROM system.row_policies WHERE database IN ('', {db}) AND table IN ('', {table})) AS policy_count, \
          (SELECT count() FROM system.mutations WHERE database = {db} AND table = {table} AND is_done = 0) AS pending_count, count() AS matched_count"
    );
    let mut predicates = Vec::with_capacity(change.rows.len());
    for (row_index, row) in change.rows.iter().enumerate() {
        let mut predicate = String::from("(");
        for (i, (column, value)) in columns.iter().zip(row).enumerate() {
            if i > 0 {
                append(&mut predicate, " AND ")?;
            }
            let scalar = typed(column, value.as_deref(), true, native)?;
            let name = &names[i];
            if value.is_none() {
                append(&mut predicate, &format!("isNull({name})"))?;
            } else {
                append(&mut predicate, &format!("{name} = {scalar}"))?;
            }
        }
        append(&mut predicate, ")")?;
        append(
            &mut check,
            &format!(", countIf({predicate}) AS matched_{row_index}"),
        )?;
        predicates.push(predicate);
    }
    let filter = predicates.join(" OR ");
    append(
        &mut check,
        &format!(" FROM {source} WHERE {filter}{CHECK_SETTINGS}"),
    )?;
    let mut sql = format!("ALTER TABLE {source} ");
    match &change.action {
        Action::Update { values } => {
            append(&mut sql, "UPDATE ")?;
            for (i, (index, value)) in values.iter().enumerate() {
                if i > 0 {
                    append(&mut sql, ", ")?;
                }
                let scalar = typed(&columns[*index], value.as_deref(), false, native)?;
                append(&mut sql, &format!("{} = {scalar}", names[*index]))?;
            }
        }
        Action::UpdateEach { rows } => {
            // A single mutation evaluates every branch against the same original
            // row. Keep columns absent from a particular row's patch unchanged.
            let mut targets = vec![Vec::new(); columns.len()];
            for (predicate, values) in predicates.iter().zip(rows) {
                for (index, value) in values {
                    targets[*index].push((predicate, value.as_deref()));
                }
            }
            let mut separator = "UPDATE ";
            for (i, branches) in targets.into_iter().enumerate() {
                if branches.is_empty() {
                    continue;
                }
                let name = &names[i];
                append(&mut sql, &format!("{separator}{name} = multiIf("))?;
                for (predicate, value) in branches {
                    append(&mut sql, predicate)?;
                    append(&mut sql, ", ")?;
                    append(&mut sql, &typed(&columns[i], value, false, native)?)?;
                    append(&mut sql, ", ")?;
                }
                append(&mut sql, &format!("{name})"))?;
                separator = ", ";
            }
        }
        Action::Delete => append(&mut sql, "DELETE")?,
        Action::Insert => unreachable!("inserts return before the mutation checks"),
    }
    append(
        &mut sql,
        &format!(" WHERE {filter} SETTINGS mutations_sync = 2"),
    )?;
    Ok(Plan {
        schema,
        statements: vec![sql],
        counts: vec![if matches!(change.action, Action::UpdateEach { .. }) {
            change.rows.len()
        } else {
            1
        }],
        check: Some(check),
    })
}

fn check_counts(rows: &ClickHouseRows, expected: usize) -> Result<(), String> {
    let [row] = rows.rows.as_slice() else {
        return Err(AMBIGUOUS.into());
    };
    if rows.truncated.is_some() || row.len() != expected + 3 {
        return Err(AMBIGUOUS.into());
    }
    if row[0].as_deref() != Some("0") {
        return Err("Row policies prevent a complete ClickHouse match check".into());
    }
    if row[1].as_deref() != Some("0") {
        return Err("Wait for pending ClickHouse mutations to finish before editing".into());
    }
    // A count per predicate also needs the size of their union. Two inputs
    // that describe the same stored row must never pass as separate matches.
    if row[2].as_deref().and_then(|s| s.parse::<usize>().ok()) != Some(expected)
        || row[3..].iter().any(|cell| cell.as_deref() != Some("1"))
    {
        return Err(AMBIGUOUS.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(action: Action) -> Change {
        Change {
            namespace: "sales".into(),
            table: "odd`name".into(),
            columns: vec!["id".into(), "label".into()],
            rows: vec![
                vec![Some("18446744073709551615".into()), None],
                vec![Some("2".into()), Some("it's \\ snow 雪".into())],
            ],
            action,
        }
    }

    fn row(cells: &[&str]) -> Vec<Option<String>> {
        cells.iter().map(|s| Some((*s).to_owned())).collect()
    }
    fn metadata() -> ClickHouseRows {
        let uuid = Uuid::new_v4().to_string();
        let digest = "a".repeat(64);
        ClickHouseRows {
            rows: vec![
                row(&[
                    "MergeTree",
                    &uuid,
                    &digest,
                    "id",
                    "UInt64",
                    "",
                    "1",
                    "0",
                    "1",
                    "1",
                    "0",
                ]),
                row(&[
                    "MergeTree",
                    &uuid,
                    &digest,
                    "label",
                    "Nullable(String)",
                    "DEFAULT",
                    "2",
                    "0",
                    "0",
                    "0",
                    "0",
                ]),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn one_mutation_matches_complete_original_rows_including_null() {
        let change = change(Action::Update {
            values: vec![(1, Some("O'Brien".into()))],
        });
        let cols = columns(&change, &metadata()).unwrap();
        let plan = build(&change, &cols, String::new(), true).unwrap();
        assert!(plan.statements[0].starts_with("ALTER TABLE `sales`.`odd\\`name` UPDATE `label` = CAST('O\\'Brien', 'Nullable(String)') WHERE "));
        assert!(plan.statements[0]
            .contains("(`id` = CAST('18446744073709551615', 'UInt64') AND isNull(`label`)) OR "));
        assert!(plan.statements[0].contains("it\\'s \\\\ snow 雪"));
        assert!(plan.statements[0].ends_with("SETTINGS mutations_sync = 2"));
        let check = plan.check.unwrap();
        assert_eq!(check.matches("countIf(").count(), 2);
        assert!(check.contains("system.row_policies") && check.contains("system.mutations"));
        assert!(check.contains(
            plan.statements[0]
                .split_once(" WHERE ")
                .unwrap()
                .1
                .split_once(" SETTINGS ")
                .unwrap()
                .0
        ));
    }

    #[test]
    fn per_row_changes_guard_each_branch_and_leave_other_columns_untouched() {
        let mut edit = change(Action::UpdateEach {
            rows: vec![
                vec![(1, Some("first".into())), (2, Some("7".into()))],
                vec![(1, None)],
            ],
        });
        let mut cols = columns(&edit, &metadata()).unwrap();
        cols.push(Column {
            ty: "UInt8".into(),
            key: false,
        });
        edit.columns.push("qty".into());
        edit.rows[0].push(Some("4".into()));
        edit.rows[1].push(Some("8".into()));
        edit.validate().unwrap();
        let plan = build(&edit, &cols, String::new(), true).unwrap();
        assert_eq!(plan.counts, [2]);
        assert_eq!(plan.statements.len(), 1);
        let (update, filter) = plan.statements[0].split_once(" WHERE ").unwrap();
        let filter = filter.split_once(" SETTINGS ").unwrap().0;
        let (first, second) = filter.split_once(" OR ").unwrap();
        let check = plan.check.unwrap();
        for predicate in [first, second] {
            assert!(check.contains(&format!("countIf({predicate})")));
        }
        assert!(update.ends_with(&format!(
            "`label` = multiIf({first}, CAST('first', 'Nullable(String)'), {second}, CAST(NULL, 'Nullable(String)'), `label`), `qty` = multiIf({first}, CAST('7', 'UInt8'), `qty`)"
        )));
        cols[2].key = true;
        assert!(build(&edit, &cols, String::new(), true).is_err());
    }

    #[test]
    fn per_row_mutation_budget_includes_every_repeated_predicate() {
        let mut edit = change(Action::UpdateEach {
            rows: vec![vec![(1, Some("new".into())), (2, Some("0".into()))]; 6],
        });
        let mut cols = columns(&edit, &metadata()).unwrap();
        cols.push(Column {
            ty: "UInt8".into(),
            key: false,
        });
        edit.columns.push("qty".into());
        edit.rows = (1..=6)
            .map(|i| {
                vec![
                    Some(i.to_string()),
                    Some("a".repeat(65536)),
                    Some("1".into()),
                ]
            })
            .collect();
        edit.validate().unwrap();
        assert_eq!(
            build(&edit, &cols, String::new(), false).err().as_deref(),
            Some(LARGE)
        );
    }

    #[test]
    fn refuses_hidden_pending_duplicate_overlapping_and_missing_rows() {
        for (values, ok) in [
            (["0", "0", "2", "1", "1"], true),
            (["1", "0", "2", "1", "1"], false),
            (["0", "1", "2", "1", "1"], false),
            (["0", "0", "2", "2", "0"], false),
            (["0", "0", "1", "1", "1"], false),
            (["0", "0", "1", "1", "0"], false),
        ] {
            let result = ClickHouseRows {
                rows: vec![row(&values)],
                ..Default::default()
            };
            assert_eq!(check_counts(&result, 2).is_ok(), ok);
        }
    }

    #[test]
    fn engine_generated_columns_changed_shape_and_partition_keys_fail_closed() {
        let edit = change(Action::Update {
            values: vec![(1, Some("edit".into()))],
        });
        for (index, value) in [
            (0, "Distributed"),
            (0, "ReplacingMergeTree"),
            (1, "00000000-0000-0000-0000-000000000000"),
            (3, "other"),
            (5, "MATERIALIZED"),
            (6, "3"),
        ] {
            let mut meta = metadata();
            for row in &mut meta.rows {
                row[index] = Some(value.into());
            }
            assert!(columns(&edit, &meta).is_err());
        }
        for index in 7..11 {
            let mut meta = metadata();
            meta.rows[1][index] = Some("1".into());
            let cols = columns(&edit, &meta).unwrap();
            assert!(build(&edit, &cols, String::new(), true).is_err());
        }
    }

    #[test]
    fn scalar_validation_prevents_coercion_and_lossy_matches() {
        for (ty, text) in [
            ("UInt8", "256"),
            ("UInt8", "-1"),
            ("Int8", "-129"),
            ("UInt64", "1 OR 1"),
            ("Decimal(5, 2)", "1000.00"),
            ("Decimal(5, 2)", "12.345"),
            ("Date", "2023-02-29"),
            ("DateTime64(3, 'UTC')", "2025-03-20 13:15:16.1234"),
            ("Float64", "NaN"),
            ("Array(String)", "[]"),
            ("UUID", "oops"),
            ("String", "0xfffe"),
        ] {
            let col = Column {
                ty: ty.into(),
                key: false,
            };
            assert!(typed(&col, Some(text), true, true).is_err(), "{ty}");
        }
        let col = Column {
            ty: "Decimal(38, 9)".into(),
            key: false,
        };
        let exact = "123456789012345678901.123456789";
        assert!(typed(&col, Some(exact), true, true)
            .unwrap()
            .contains(exact));
        assert!(typed(&col, Some(exact), true, false)
            .unwrap()
            .contains(exact));
        assert!(typed(&col, None, false, true).is_err());
        let edit = change(Action::Insert);
        let cols = columns(&edit, &metadata()).unwrap();
        let plan = build(&edit, &cols, String::new(), false).unwrap();
        assert!(plan.statements[0].contains("CAST(NULL, 'Nullable(String)')"));
        assert!(plan.statements[0].contains("arrayJoin([tuple("));
        assert!(plan.statements[0].contains("async_insert = 0"));
        assert!(plan.check.is_none());
        let mut large = edit;
        large.rows.resize(1001, large.rows[0].clone());
        let plan = build(&large, &cols, String::new(), false).unwrap();
        assert_eq!(plan.counts, [500, 500, 1]);
        let review = Review::new(Uuid::new_v4(), large, plan.schema, plan.statements).unwrap();
        assert_eq!(review.count(), 1001);
    }

    #[test]
    fn originals_are_bound_to_the_current_page_and_epoch() {
        let mut edit = change(Action::Delete);
        let cols = columns(&edit, &metadata()).unwrap();
        let state = State::new(false);
        let page = ClickHouseRows {
            rows: edit.rows.clone(),
            columns: edit
                .columns
                .iter()
                .zip(&cols)
                .map(|(name, col)| ClickHouseColumn {
                    name: name.clone(),
                    type_name: col.ty.clone(),
                })
                .collect(),
            ..Default::default()
        };
        assert!(!state.accepts(&edit, &cols));
        state.remember(&edit.namespace, &edit.table, &page);
        assert!(state.accepts(&edit, &cols));
        edit.rows[0][1] = Some(String::new());
        assert!(!state.accepts(&edit, &cols));
        edit.rows[0][1] = None;
        let epoch = state.snapshot.lock().unwrap().epoch;
        state.invalidate();
        assert_ne!(epoch, state.snapshot.lock().unwrap().epoch);
        assert!(!state.accepts(&edit, &cols));
    }

    #[test]
    fn temporal_edits_preserve_instants_and_refuse_ambiguous_local_values() {
        let render = |ty: &str, value: &str, native| {
            typed(
                &Column {
                    ty: ty.to_owned(),
                    key: false,
                },
                Some(value),
                true,
                native,
            )
        };
        let ty = "DateTime64(4, 'America/New_York')";
        let earlier = render(ty, "2024-11-03T01:30:00.0030-04:00", true).unwrap();
        let later = render(ty, "2024-11-03T01:30:00.0030-05:00", true).unwrap();
        assert!(earlier.contains("toDateTime64('2024-11-03 05:30:00.0030',4,'UTC')"));
        assert!(later.contains("toDateTime64('2024-11-03 06:30:00.0030',4,'UTC')"));
        assert!(render(ty, "2024-11-03 01:30:00", false).is_err());
        assert!(render(ty, "2024-03-10 02:30:00", false).is_err());
        assert!(render("DateTime64(3)", "2025-03-20 00:00:00", false).is_err());
        assert!(render("Time64(6)", "-25:00:01.000001", true).is_ok());
        assert!(render("Time64(6)", "-25:00:01.0000001", true).is_err());
        assert!(render("Time", "25:60:00", true).is_err());
        assert!(render("Time", "999:59:59", false).is_err());
        assert!(render("Time", "999:59:59", true).is_ok());
        assert!(render("Decimal128(3)", "12345678901234567890.100", false).is_ok());
    }
}
