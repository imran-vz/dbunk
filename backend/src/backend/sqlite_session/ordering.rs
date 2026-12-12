//! Resolve the selected column on the owning connection. SQLite may treat
//! an unknown double-quoted name as a constant, silently leaving rows unsorted.
use super::*;

const MISSING: &str =
    "The SQLite sort column is unavailable. Reload the table and choose a visible column";
const LARGE: &str = "The SQLite table projection exceeds the statement limit";

pub(super) async fn select(
    db: &mut SqliteConnection,
    schema: &str,
    table: &str,
    sort: Option<(String, bool)>,
) -> Result<(String, Vec<String>), String> {
    let pragma = |what: &str| {
        format!(
            "PRAGMA {}.{what}({})",
            quote_double(schema),
            quote_double(table)
        )
    };
    let mut aliases = vec!["_rowid_", "rowid", "oid"];
    let mut names = Vec::new();
    let mut keys = Vec::new();
    let mut select = String::from("SELECT ");
    let columns_sql = pragma("table_xinfo");
    let mut columns = sqlx::query(&columns_sql).persistent(false).fetch(&mut *db);
    while let Some(row) = columns.try_next().await.map_err(database_error)? {
        let name: String = row.try_get(1).map_err(database_error)?;
        if sort.is_some() {
            aliases.retain(|alias| !name.eq_ignore_ascii_case(alias));
        }
        // Hidden virtual-table columns do not participate in SELECT *.
        // Both stored and virtual generated columns do.
        if row.try_get::<i64, _>(6).map_err(database_error)? == 1 {
            continue;
        }
        if name.len() > SQLITE_MAX_SQL_BYTES || names.len() >= MAX_STRUCTURE_ROWS {
            return Err(LARGE.into());
        }
        let ident = quote_double(&name);
        let pk: i64 = row.try_get(5).map_err(database_error)?;
        if sort.is_some() && pk > 0 {
            keys.push((pk, ident.clone()));
        }
        if !names.is_empty() {
            select.push_str(", ");
        }
        // A fixed, qualified projection preserves SQLx row metadata if an
        // external writer alters the table between lookup and execution.
        select.push_str(&format!("t.{ident} AS {ident}"));
        if select.len() > SQLITE_MAX_SQL_BYTES {
            return Err(LARGE.into());
        }
        names.push(name);
    }
    drop(columns);
    if names.is_empty() {
        return Err("No visible SQLite columns. Reload the table".into());
    }
    select.push_str(&format!(" FROM {} AS t", qualified(schema, table)));
    if let Some((column, descending)) = sort {
        if !names.contains(&column) {
            return Err(MISSING.into());
        }
        let direction = if descending { "DESC" } else { "ASC" };
        select.push_str(&format!(
            " ORDER BY t.{} {direction}",
            quote_double(&column)
        ));
        let listing = sqlx::query(&pragma("table_list"))
            .persistent(false)
            .fetch_optional(&mut *db)
            .await
            .map_err(database_error)?
            .ok_or(MISSING)?;
        let rowid_table = listing.try_get::<&str, _>(2).map_err(database_error)? == "table"
            && listing.try_get::<i64, _>(4).map_err(database_error)? == 0;
        // A real rowid is unique even if a declared primary key allows NULL.
        // WITHOUT ROWID tables instead use their entire primary key in key order.
        if let Some(alias) = aliases.first().filter(|_| rowid_table) {
            select.push_str(&format!(", t.{alias} ASC"));
        } else {
            keys.sort_unstable_by_key(|(position, _)| *position);
            for (_, key) in keys {
                select.push_str(&format!(", t.{key} COLLATE BINARY ASC"));
            }
        }
    }
    if select.len() > SQLITE_MAX_SQL_BYTES - 64 {
        return Err(LARGE.into());
    }
    Ok((select, names))
}
