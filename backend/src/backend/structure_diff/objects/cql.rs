//! Rebuild secondary indexes from the CQL map in system_schema.indexes.
//! Only emit the built-in SAI provider. A schema must never select a class
//! to load on the destination or supply arbitrary index options.
use super::{tokens::Tokens, Dialect, Plan, Value};
use std::collections::BTreeMap;

fn options(value: &str) -> Option<BTreeMap<String, String>> {
    let mut tokens = Tokens::new(Dialect::Cassandra, value)?;
    let mut pairs = BTreeMap::new();
    tokens.require("{")?;
    loop {
        tokens.require("'")?;
        let key = tokens.quoted('\'')?;
        tokens.require(":")?;
        tokens.require("'")?;
        let value = tokens.quoted('\'')?;
        if pairs.len() == 5 || pairs.insert(key, value).is_some() {
            return None;
        }
        if !tokens.take(",") {
            break;
        }
    }
    tokens.require("}")?;
    tokens.end().then_some(pairs)
}

impl Plan<'_> {
    pub(super) fn cql_index(&self, ident: &str, data: &Value) -> Option<String> {
        let mut options = options(data.get("expression")?.as_str()?)?;
        let custom = match data.get("method")?.as_str()? {
            "COMPOSITES" => false,
            "CUSTOM"
                if matches!(
                    options.remove("class_name")?.as_str(),
                    "StorageAttachedIndex"
                        | "org.apache.cassandra.index.sai.StorageAttachedIndex"
                        | "sai"
                ) =>
            {
                true
            }
            _ => return None,
        };
        let value = options.remove("target")?;
        let mut target = Tokens::new(self.db, &value)?;
        let first = target.identifier()?;
        let (column, function) = if target.take("(") {
            let function = match first.as_str() {
                "keys" => "KEYS",
                "entries" => "ENTRIES",
                "values" => "VALUES",
                _ => return None,
            };
            let name = target.identifier()?;
            target.require(")")?;
            (name, Some(function))
        } else {
            (first, None)
        };
        let info = self.columns.get(column.as_str())?;
        if !target.end() || info.key_member || info.data_type.ends_with(" STATIC") {
            return None;
        }
        let ty = info.data_type.as_str();
        let quoted = self.column(&column)?;
        let target = match function {
            Some(f) if ty.starts_with("map<") => format!("{f}({quoted})"),
            Some("VALUES") if ty.starts_with("list<") || ty.starts_with("set<") => {
                format!("VALUES({quoted})")
            }
            None if !ty.contains('<') => quoted,
            _ => return None,
        };
        let table = &self.qualified;
        if !custom {
            return options
                .is_empty()
                .then(|| format!("CREATE INDEX {ident} ON {table} ({target});"));
        }
        let mut sql = format!(
            "CREATE CUSTOM INDEX {ident} ON {table} ({target}) USING 'StorageAttachedIndex'"
        );
        if !options.is_empty() {
            if !matches!(ty, "text" | "varchar" | "ascii") {
                return None;
            }
            let mut clauses = Vec::new();
            for (key, value) in options {
                if !matches!(key.as_str(), "case_sensitive" | "normalize" | "ascii")
                    || !matches!(value.as_str(), "true" | "false")
                {
                    return None;
                }
                clauses.push(format!("'{key}': '{value}'"));
            }
            sql.push_str(&format!(" WITH OPTIONS = {{{}}}", clauses.join(", ")));
        }
        sql.push(';');
        Some(sql)
    }
}
