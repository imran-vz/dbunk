use super::{quote, tokens::Tokens, Dialect, Kind, Plan, Value, MAX_PARTS};
use std::collections::BTreeSet;

struct PgIndex {
    method: &'static str,
    unique: bool,
    predicate: Option<String>,
}

#[derive(Default)]
struct Keys {
    names: BTreeSet<String>,
    keys: Vec<String>,
    include: Vec<String>,
}

impl Keys {
    fn add(
        &mut self,
        plan: &Plan<'_>,
        column: &str,
        desc: bool,
        included: bool,
        collation: Option<&str>,
    ) -> Option<()> {
        if self.names.len() >= MAX_PARTS || !self.names.insert(column.into()) {
            return None;
        }
        let mut part = plan.column(column)?;
        if included {
            if desc || collation.is_some() {
                return None;
            }
            self.include.push(part);
            return Some(());
        }
        if let Some(collation) = collation {
            let safe = match collation.to_ascii_uppercase().as_str() {
                "BINARY" => "BINARY",
                "NOCASE" => "NOCASE",
                "RTRIM" => "RTRIM",
                _ => return None,
            };
            part.push_str(" COLLATE ");
            part.push_str(safe);
        }
        if desc {
            part.push_str(" DESC");
        }
        self.keys.push(part);
        Some(())
    }
    fn sql(&self) -> Option<String> {
        if self.keys.is_empty() {
            return None;
        }
        let mut sql = format!("({})", self.keys.join(", "));
        if !self.include.is_empty() {
            sql.push_str(&format!(" INCLUDE ({})", self.include.join(", ")));
        }
        Some(sql)
    }
}

impl Plan<'_> {
    pub(super) fn index(&self, name: &str, data: &Value) -> Option<String> {
        let ident = quote(self.db, name);
        let table = &self.qualified;
        let mut keys = Keys::default();
        match self.db {
            Dialect::Postgres => {
                if data.get("constraint_backed")?.as_bool()? {
                    return None;
                }
                let index = self.pg_keys(name, data, &mut keys)?;
                let prefix = if index.unique { "UNIQUE " } else { "" };
                let method = index.method;
                let predicate = index
                    .predicate
                    .map(|s| format!(" WHERE {s}"))
                    .unwrap_or_default();
                Some(format!(
                    "CREATE {prefix}INDEX {ident} ON {table} USING {method} {}{predicate};",
                    keys.sql()?
                ))
            }
            Dialect::Sqlite | Dialect::Mysql => {
                if data.get("primary")?.as_bool()? {
                    return None;
                }
                let prefix = if data.get("unique")?.as_bool()? {
                    "UNIQUE "
                } else {
                    ""
                };
                let columns = data.get("columns")?.as_array()?;
                if self.db == Dialect::Sqlite {
                    if data.get("origin")? != "c"
                        || data.get("partial")?.as_bool()?
                        || name.to_ascii_lowercase().starts_with("sqlite_")
                    {
                        return None;
                    }
                    let options = data.get("key_options")?.as_array()?;
                    if options.len() != columns.len() {
                        return None;
                    }
                    for (column, opt) in columns.iter().zip(options) {
                        let column = column.as_str()?;
                        if column == "<expression>" {
                            return None;
                        }
                        keys.add(
                            self,
                            column,
                            opt.get(0)?.as_bool()?,
                            false,
                            Some(opt.get(1)?.as_str()?),
                        )?;
                    }
                    // SQLite qualifies the index, not the table, in CREATE INDEX.
                    let namespace = &self.namespace;
                    Some(format!(
                        "CREATE {prefix}INDEX {namespace}.{ident} ON {} {};",
                        self.table,
                        keys.sql()?
                    ))
                } else {
                    if data.get("method")? != "BTREE"
                        || columns.len() > 16
                        || name.eq_ignore_ascii_case("primary")
                    {
                        return None;
                    }
                    for column in columns {
                        keys.add(self, column.as_str()?, false, false, None)?;
                    }
                    Some(format!(
                        "CREATE {prefix}INDEX {ident} USING BTREE ON {table} {};",
                        keys.sql()?
                    ))
                }
            }
            Dialect::SqlServer => {
                let details = data.get("sql_server")?;
                for flag in ["disabled", "filtered", "partitioned", "ignore_dup_key"] {
                    if details.get(flag)?.as_bool()? {
                        return None;
                    }
                }
                let unique = match data.get("method")?.as_str()? {
                    "NONCLUSTERED" => false,
                    "UNIQUE NONCLUSTERED" => true,
                    _ => return None,
                };
                for key in details.get("keys")?.as_array()? {
                    keys.add(
                        self,
                        key.get(0)?.as_str()?,
                        key.get(1)?.as_bool()?,
                        false,
                        None,
                    )?;
                }
                for column in details.get("include")?.as_array()? {
                    keys.add(self, column.as_str()?, false, true, None)?;
                }
                if details.get("unique_constraint")?.as_bool()? {
                    if !unique || !keys.include.is_empty() {
                        return None;
                    }
                    return Some(format!(
                        "ALTER TABLE {table} ADD CONSTRAINT {ident} UNIQUE NONCLUSTERED {};",
                        keys.sql()?
                    ));
                }
                let prefix = if unique { "UNIQUE " } else { "" };
                Some(format!(
                    "CREATE {prefix}NONCLUSTERED INDEX {ident} ON {table} {};",
                    keys.sql()?
                ))
            }
            Dialect::Cassandra => {
                if data.get("method")? != "COMPOSITES" {
                    return None;
                }
                let mut options = Tokens::new(self.db, data.get("expression")?.as_str()?)?;
                options.require("{")?;
                options.require("'target'")?;
                options.require(":")?;
                options.require("'")?;
                let value = options.quoted('\'')?;
                options.require("}")?;
                if !options.end() {
                    return None;
                }
                let mut target = Tokens::new(self.db, &value)?;
                let column = target.identifier()?;
                let info = self.columns.get(column.as_str())?;
                if !target.end()
                    || info.key_member
                    || info.data_type.ends_with(" STATIC")
                    || info.data_type.contains('<')
                {
                    return None;
                }
                Some(format!(
                    "CREATE INDEX {ident} ON {table} ({});",
                    self.column(&column)?
                ))
            }
            Dialect::ClickHouse => {
                let engine = &self.source.items.get(&Kind::Table)?.get("kind")?.data;
                if !serde_json::from_slice::<String>(engine)
                    .ok()?
                    .ends_with("MergeTree")
                {
                    return None;
                }
                let (kind, n) = data.get("method")?.as_str()?.split_once(" GRANULARITY ")?;
                let n = n.parse::<u32>().ok().filter(|n| *n > 0)?;
                let kind = match kind {
                    "minmax" | "bloom_filter" => kind.to_owned(),
                    _ => {
                        let size = kind
                            .strip_prefix("set(")?
                            .strip_suffix(')')?
                            .parse::<u32>()
                            .ok()?;
                        format!("set({size})")
                    }
                };
                let mut expr = Tokens::new(self.db, data.get("expression")?.as_str()?)?;
                let column = expr.identifier()?;
                if !expr.end() || column.contains('.') {
                    return None;
                }
                Some(format!(
                    "ALTER TABLE {table} ADD INDEX {ident} {} TYPE {kind} GRANULARITY {n};",
                    self.column(&column)?
                ))
            }
        }
    }

    // pg_get_indexdef(index, position) can omit order, opclass and null
    // ordering. Require the whole definition to agree with typed key facts.
    fn pg_keys(&self, name: &str, data: &Value, keys: &mut Keys) -> Option<PgIndex> {
        if !data.get("valid")?.as_bool()?
            || !data.get("ready")?.as_bool()?
            || data.get("primary")?.as_bool()?
        {
            return None;
        }
        let method = ["btree", "hash", "gin", "brin", "gist", "spgist"]
            .into_iter()
            .find(|&m| data["method"] == m)?;
        let unique = data.get("unique")?.as_bool()?;
        if unique && method != "btree" {
            return None;
        }
        let mut sql = Tokens::new(self.db, data.get("definition")?.as_str()?)?;
        if !sql.keyword("CREATE")
            || sql.keyword("UNIQUE") != unique
            || !sql.keyword("INDEX")
            || sql.identifier()? != name
            || !sql.keyword("ON")
        {
            return None;
        }
        let first = sql.identifier()?;
        let meta = &self.source.endpoint;
        let table = if sql.take(".") {
            if first != meta.namespace {
                return None;
            }
            sql.identifier()?
        } else {
            first
        };
        if table != meta.table || !sql.keyword("USING") || !sql.keyword(method) {
            return None;
        }
        sql.require("(")?;
        let mut included = false;
        for (i, key) in data.get("keys")?.as_array()?.iter().enumerate() {
            if key.get("position")?.as_u64()? != i as u64 + 1 {
                return None;
            }
            let include = key.get("included")?.as_bool()?;
            if include && !included {
                if !matches!(method, "btree" | "gist" | "spgist") {
                    return None;
                }
                sql.require(")")?;
                if !sql.keyword("INCLUDE") {
                    return None;
                }
                sql.require("(")?;
                included = true;
            } else if i > 0 {
                sql.require(",")?;
            }
            let column = key.get("column_name")?.as_str()?;
            if included != include || sql.identifier()? != column {
                return None;
            }
            let desc = !included && method == "btree" && sql.keyword("DESC");
            if !desc && !included && method == "btree" {
                sql.keyword("ASC");
            }
            keys.add(self, column, desc, included, None)?;
        }
        sql.require(")")?;
        if matches!(method, "hash" | "spgist") && keys.keys.len() != 1 {
            return None;
        }
        // Rebuild a simple partial index only when its independent predicate
        // and CREATE INDEX definition describe the same typed condition.
        let predicate = match data.get("predicate")? {
            Value::Null if sql.end() => None,
            Value::String(value) if sql.keyword("WHERE") => {
                let test = self.predicate(Tokens::new(self.db, value)?)?;
                if self.predicate(sql)? != test {
                    return None;
                }
                Some(test)
            }
            _ => return None,
        };
        Some(PgIndex {
            method,
            unique,
            predicate,
        })
    }
}

impl Plan<'_> {
    pub(super) fn pg_unique(&self, name: &str, mut constraint: Tokens<'_>) -> Option<String> {
        let fact = self.source.items.get(&Kind::Index)?.get(name)?;
        if fact.data.len() > super::MAX_TEXT {
            return None;
        }
        let index: Value = serde_json::from_slice(&fact.data).ok()?;
        if !index.get("constraint_backed")?.as_bool()? || !constraint.keyword("UNIQUE") {
            return None;
        }
        let mut keys = Keys::default();
        let details = self.pg_keys(name, &index, &mut keys)?;
        if !details.unique || details.predicate.is_some() || !keys.include.is_empty() {
            return None;
        }
        constraint.require("(")?;
        for (i, key) in keys.keys.iter().enumerate() {
            if i != 0 {
                constraint.require(",")?;
            }
            if &self.column(&constraint.identifier()?)? != key {
                return None;
            }
        }
        constraint.require(")")?;
        if !constraint.end() {
            return None;
        }
        Some(format!(
            "ALTER TABLE ONLY {} ADD CONSTRAINT {} UNIQUE {};",
            self.qualified,
            quote(self.db, name),
            keys.sql()?
        ))
    }
}
