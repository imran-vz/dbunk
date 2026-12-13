//! Only the worker knows the original SQLite storage classes. A displayed
//! "1" might be TEXT or INTEGER, and x'00' might be a string or a BLOB.
//! Keep a small type witness for each exact row on the latest browse page.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use uuid::Uuid;

mod statement;
use statement::{Kind, Statement};

const STALE: &str =
    "The SQLite table, page or session changed. Reload the table and review the rows again";
const UNSAFE: &str = "Choose an ordinary SQLite table with complete, unambiguous values";
const LOCKED: &str =
    "Omit generated columns from inserts. Primary keys and generated columns cannot be changed";
const CONFLICT: &str = "An original row changed or disappeared. Reload the table";
const UNSOUND: &str = "Could not confirm the SQLite transaction outcome. Reconnect and check the rows before retrying";

type Cells = [Option<String>];
type Reply = oneshot::Sender<Result<Outcome, SqliteSessionError>>;

pub(super) struct Page {
    epoch: Uuid,
    namespace: String,
    table: String,
    version: i64,
    rows: HashMap<[u8; 32], Vec<Kind>>,
}

fn fingerprint(row: &Cells) -> [u8; 32] {
    let mut digest = Sha256::new();
    for cell in row {
        match cell {
            None => digest.update(u64::MAX.to_le_bytes()),
            Some(text) => {
                digest.update((text.len() as u64).to_le_bytes());
                digest.update(text.as_bytes());
            }
        }
    }
    digest.finalize().into()
}

pub(super) async fn version(db: &mut SqliteConnection, namespace: &str) -> Result<i64, String> {
    sqlx::query_scalar(&format!(
        "PRAGMA {}.schema_version",
        quote_double(namespace)
    ))
    .persistent(false)
    .fetch_one(db)
    .await
    .map_err(database_error)
}

impl Page {
    pub(super) async fn begin(
        db: &mut SqliteConnection,
        namespace: &str,
        table: &str,
    ) -> Option<Self> {
        Some(Self {
            epoch: Uuid::new_v4(),
            namespace: namespace.to_owned(),
            table: table.to_owned(),
            version: version(db, namespace).await.ok()?,
            rows: HashMap::new(),
        })
    }

    pub(super) fn remember(&mut self, row: &SqliteRow, cells: &Cells) {
        if cells.len() > statement::MAX_COLUMNS {
            return;
        }
        let kinds: Option<Vec<_>> = cells
            .iter()
            .enumerate()
            .map(|(i, cell)| Kind::capture(row, i, cell))
            .collect();
        // Identical displays with distinct storage classes are ambiguous,
        // including composite keys in a table with no declared affinity.
        self.rows
            .entry(fingerprint(cells))
            .and_modify(Vec::clear)
            .or_insert_with(|| kinds.unwrap_or_default());
    }
}

struct ColumnInfo {
    name: String,
    declared: String,
    key: bool,
    not_null: bool,
    generated: bool,
}

struct Table {
    name: String,
    schema: String,
    columns: Vec<ColumnInfo>,
}

impl Table {
    async fn read(db: &mut SqliteConnection, page: &Page, change: &Change) -> Result<Self, String> {
        if change.namespace != page.namespace
            || change.table != page.table
            || version(db, &page.namespace).await? != page.version
        {
            return Err(STALE.into());
        }
        let namespace = quote_double(&page.namespace);
        let name = quote_double(&page.table);
        let pragma = |what: &str| format!("PRAGMA {namespace}.{what}({name})");
        let listing = sqlx::query(&pragma("table_list"))
            .persistent(false)
            .fetch_one(&mut *db)
            .await
            .map_err(database_error)?;
        if listing.try_get::<String, _>(1).map_err(database_error)? != page.table
            || listing.try_get::<String, _>(2).map_err(database_error)? != "table"
            || page.table.to_ascii_lowercase().starts_with("sqlite_")
        {
            return Err(UNSAFE.into());
        }
        let journal: String = sqlx::query_scalar(&format!("PRAGMA {namespace}.journal_mode"))
            .persistent(false)
            .fetch_one(&mut *db)
            .await
            .map_err(database_error)?;
        if journal.eq_ignore_ascii_case("off") {
            return Err("Enable SQLite rollback journaling before editing rows".into());
        }
        for setting in ["query_only", "writable_schema", "ignore_check_constraints"] {
            let value: i64 = sqlx::query_scalar(&format!("PRAGMA {setting}"))
                .persistent(false)
                .fetch_one(&mut *db)
                .await
                .map_err(database_error)?;
            if value != 0 {
                return Err(format!(
                    "Cannot edit rows while PRAGMA {setting} is enabled"
                ));
            }
        }
        let (root, definition): (i64, String) = sqlx::query_as(&format!(
            "SELECT rootpage, sql FROM {namespace}.sqlite_schema WHERE type='table' AND name=?1 AND length(CAST(sql AS BLOB)) <= ?2"
        )).bind(&page.table).bind(MAX_DEFINITION_BYTES as i64).persistent(false)
            .fetch_optional(&mut *db).await.map_err(database_error)?.ok_or(UNSAFE)?;
        let mut all = Vec::new();
        let columns_sql = pragma("table_xinfo");
        let mut rows = sqlx::query(&columns_sql).persistent(false).fetch(&mut *db);
        while let Some(row) = rows.try_next().await.map_err(database_error)? {
            if all.len() >= statement::MAX_COLUMNS {
                return Err("This table is too wide for exact SQLite row guards".into());
            }
            all.push(ColumnInfo {
                name: row.try_get(1).map_err(database_error)?,
                declared: row.try_get(2).map_err(database_error)?,
                not_null: row.try_get::<i64, _>(3).map_err(database_error)? != 0,
                key: row.try_get::<i64, _>(5).map_err(database_error)? != 0,
                generated: row.try_get::<i64, _>(6).map_err(database_error)? != 0,
            });
        }
        let columns = if matches!(change.action, Action::Insert) {
            let mut index: HashMap<_, _> = all.into_iter().map(|c| (c.name.clone(), c)).collect();
            let mut selected = Vec::new();
            for name in &change.columns {
                let column = index.remove(name).ok_or(STALE)?;
                if column.generated {
                    return Err(LOCKED.into());
                }
                selected.push(column);
            }
            selected
        } else {
            if !all.iter().map(|c| &c.name).eq(&change.columns) {
                return Err(STALE.into());
            }
            if !all.iter().any(|c| c.key) {
                return Err("Updates and deletes require a declared primary key".into());
            }
            for values in change.action.updates() {
                if values.iter().any(|(i, _)| all[*i].key || all[*i].generated) {
                    return Err(LOCKED.into());
                }
            }
            all
        };
        Ok(Self {
            name: qualified(&page.namespace, &page.table),
            schema: format!("{}:{root}:{definition}", page.version),
            columns,
        })
    }

    fn plan(&self, page: &Page, change: &Change) -> Result<Vec<Statement>, String> {
        let mut seen = HashSet::new();
        let mut bytes = 0;
        let mut statements = Vec::new();
        for (index, row) in change.rows.iter().enumerate() {
            let kinds = if matches!(change.action, Action::Insert) {
                &[][..]
            } else {
                let id = fingerprint(row);
                if !seen.insert(id) {
                    return Err("The same original row was selected twice".into());
                }
                page.rows
                    .get(&id)
                    .filter(|k| k.len() == row.len())
                    .ok_or(STALE)?
                    .as_slice()
            };
            let Some(statement) = Statement::new(self, row, kinds, &change.action, index)? else {
                if matches!(change.action, Action::UpdateEach { .. }) {
                    return Err("Each selected row must have a change".into());
                }
                continue;
            };
            bytes += statement.preview.len() + 1;
            if statement.preview.len() > SQLITE_MAX_SQL_BYTES || bytes > change.sql_limit() {
                return Err("Review fewer SQLite rows at a time".into());
            }
            statements.push(statement);
        }
        Ok(statements)
    }
}

fn authorize(config: &SqliteSessionConfig) -> Result<AuditDisposition, String> {
    if config.read_only {
        return Err("This connection is read-only".into());
    }
    assert_permitted(&config.policy, &WriteIntent::RowMutation, true)
        .map(|auth| auth.audit_disposition())
        .map_err(|_| "This connection does not permit row changes".into())
}

pub(super) async fn review(
    db: &mut SqliteConnection,
    config: &SqliteSessionConfig,
    page: Option<&mut Page>,
    change: Change,
) -> Result<Review, String> {
    authorize(config)?;
    let page = page.ok_or(STALE)?;
    let table = Table::read(db, page, &change).await?;
    let statements = table
        .plan(page, &change)?
        .into_iter()
        .map(|s| s.preview)
        .collect();
    page.epoch = Uuid::new_v4();
    Review::new(page.epoch, change, table.schema, statements)
}

pub(super) fn unknown(total: usize) -> Outcome {
    Outcome {
        applied: 0,
        total,
        error: Some(UNSOUND.into()),
        uncertain: true,
    }
}

async fn write(
    db: &mut SqliteConnection,
    page: &Page,
    review: &mut Review,
    shared: &Shared,
    reply: &Reply,
) -> Result<(), String> {
    // BEGIN IMMEDIATE holds the schema and writer lock through the last page.
    let table = Table::read(db, page, review.change()).await?;
    if table.schema != review.schema() {
        return Err(STALE.into());
    }
    let total = review.count();
    let mut import = review.import.take();
    let before = total_changes(db).await?;
    loop {
        let batch = if let Some(stream) = &mut import {
            let Some(batch) = stream.next().await? else {
                break;
            };
            Some(batch)
        } else {
            None
        };
        let (change, sql) = batch.as_ref().map_or((review.change(), review.sql()), |b| {
            (&b.change, b.sql.as_str())
        });
        let statements = table.plan(page, change)?;
        if statements
            .iter()
            .map(|s| s.preview.as_str())
            .collect::<Vec<_>>()
            .join("\n")
            != sql
        {
            return Err(STALE.into());
        }
        for (i, statement) in statements.into_iter().enumerate() {
            if !shared.keep_running()
                || reply.is_closed()
                || import.as_ref().is_some_and(|i| i.cancelled())
            {
                return Err("Cancelled".into());
            }
            if let Err(reason) = statement.execute(db).await {
                return Err(match &batch {
                    Some(b) => format!("Data row {}. {reason}", b.first + i),
                    None => reason,
                });
            }
        }
        if import.is_none() {
            break;
        }
    }
    if total_changes(db).await? - before != total as i64 {
        return Err("A trigger or foreign-key action would change additional rows".into());
    }
    if !shared.keep_running() || reply.is_closed() || import.as_ref().is_some_and(|i| i.cancelled())
    {
        return Err("Cancelled".into());
    }
    db.execute("COMMIT").await.map_err(database_error)?;
    Ok(())
}

pub(super) async fn apply(
    db: &mut SqliteConnection,
    config: &SqliteSessionConfig,
    page: &mut Option<Page>,
    mut review: Review,
    shared: &Shared,
    reply: &Reply,
) -> Result<Outcome, String> {
    let audit = authorize(config)?;
    if !page.as_ref().is_some_and(|p| review.matches(p.epoch)) {
        return Err(STALE.into());
    }
    let mut original = page.take().ok_or(STALE)?;
    let total = review.count();
    // Never join, commit or roll back a transaction owned by the SQL editor.
    // A nested BEGIN fails without disturbing the user's transaction.
    db.execute("BEGIN IMMEDIATE")
        .await
        .map_err(database_error)?;
    let outcome = match write(db, &original, &mut review, shared, reply).await {
        Ok(()) => Outcome {
            applied: total,
            total,
            error: None,
            uncertain: false,
        },
        Err(reason) => {
            // Don't interrupt rollback because the user cancelled a statement.
            *lock(&shared.current) = None;
            if db.execute("ROLLBACK").await.is_err() {
                unknown(total)
            } else {
                Outcome {
                    applied: 0,
                    total,
                    error: Some(reason),
                    uncertain: false,
                }
            }
        }
    };
    // A committed insert leaves the same checked destination available for
    // another batch. No original row or prior review stays valid.
    if outcome.error.is_none() && matches!(review.change().action, Action::Insert) {
        original.epoch = Uuid::new_v4();
        original.rows.clear();
        *page = Some(original);
    }
    if (outcome.applied > 0 || outcome.uncertain) && audit == AuditDisposition::RequiredAfterSuccess
    {
        if let Some(pool) = &config.audit {
            crate::safety::gate::record_override(
                pool,
                &config.connection_id,
                "sqlite_grid_rows",
                &WriteIntent::RowMutation,
            )
            .await;
        }
    }
    Ok(outcome)
}
