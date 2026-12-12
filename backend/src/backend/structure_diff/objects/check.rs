use super::{quote, tokens::Tokens, Dialect, Plan, Value};

impl Plan<'_> {
    pub(super) fn check(&self, name: &str, data: &Value) -> Option<String> {
        let kind = data.get("kind")?.as_str()?;
        let mut expr = Tokens::new(self.db, data.get("definition")?.as_str()?)?;
        let mut prefix = "";
        let mut validate = "";
        match self.db {
            Dialect::Postgres => {
                if !data.get("validated")?.as_bool()?
                    || data.get("deferrable")?.as_bool()?
                    || data.get("initially_deferred")?.as_bool()?
                {
                    return None;
                }
                if kind == "unique" {
                    return self.pg_unique(name, expr);
                }
                if kind != "check" || !expr.keyword("CHECK") {
                    return None;
                }
                prefix = "ONLY ";
            }
            Dialect::SqlServer => {
                let state = data.get("sql_server")?;
                if !state.get("trusted")?.as_bool()?
                    || !state.get("enabled")?.as_bool()?
                    || state.get("not_for_replication")?.as_bool()?
                {
                    return None;
                }
                validate = " WITH CHECK";
            }
            Dialect::Mysql | Dialect::ClickHouse if kind == "CHECK" => {}
            _ => return None,
        }
        let test = self.predicate(expr)?;
        Some(format!(
            "ALTER TABLE {prefix}{}{validate} ADD CONSTRAINT {} CHECK ({test});",
            self.qualified,
            quote(self.db, name)
        ))
    }

    // Recognize one column and one integer or null test. Rebuild the test
    // from typed pieces, discarding all original syntax and whitespace.
    pub(super) fn predicate(&self, mut expr: Tokens<'_>) -> Option<String> {
        let mut depth = 0usize;
        while expr.take("(") {
            depth += 1;
        }
        let name = expr.identifier()?;
        let column = self.column(&name)?;
        while expr.take(")") {
            depth = depth.checked_sub(1)?;
        }
        let test = if expr.keyword("IS") {
            let not = if expr.keyword("NOT") { "NOT " } else { "" };
            if !expr.keyword("NULL") {
                return None;
            }
            format!("{column} IS {not}NULL")
        } else {
            let op = [">=", "<=", "<>", "!=", ">", "<", "="]
                .into_iter()
                .find(|op| expr.take(op))?;
            while expr.take("(") {
                depth += 1;
            }
            let value = expr.integer()?;
            let ty = &self.columns.get(name.as_str())?.data_type;
            let ty = ty
                .strip_prefix("Nullable(")
                .unwrap_or(ty)
                .to_ascii_lowercase();
            if !matches!(
                ty.split(['(', ')', ' ']).next()?,
                "int"
                    | "integer"
                    | "tinyint"
                    | "smallint"
                    | "mediumint"
                    | "bigint"
                    | "decimal"
                    | "numeric"
                    | "int8"
                    | "int16"
                    | "int32"
                    | "int64"
                    | "uint8"
                    | "uint16"
                    | "uint32"
                    | "uint64"
            ) {
                return None;
            }
            format!("{column} {op} {value}")
        };
        for _ in 0..depth {
            expr.require(")")?;
        }
        expr.end().then_some(test)
    }
}
