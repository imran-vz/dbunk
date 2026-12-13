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

    // Reconstruct numeric, null and same-type column tests joined by AND/OR.
    // Parenthesize every compound result so the same precedence survives
    // reconstruction in CHECK clauses and partial-index predicates.
    pub(super) fn predicate(&self, mut expr: Tokens<'_>) -> Option<String> {
        let mut budget = super::MAX_PARTS;
        let sql = self.condition(&mut expr, 0, &mut budget)?;
        expr.end().then_some(sql)
    }

    fn condition(
        &self,
        input: &mut Tokens<'_>,
        depth: usize,
        budget: &mut usize,
    ) -> Option<String> {
        if depth > 16 {
            return None;
        }
        let mut alternatives = Vec::new();
        loop {
            let mut terms = Vec::new();
            loop {
                // (id) > 0 and (id > 0) have different group boundaries.
                let mut trial = *input;
                let term = if let Some(name) = wrapped(&mut trial, |t| t.identifier()) {
                    *input = trial;
                    *budget = budget.checked_sub(1)?;
                    self.test(input, &name)?
                } else {
                    input.require("(")?;
                    let nested = self.condition(input, depth + 1, budget)?;
                    input.require(")")?;
                    nested
                };
                terms.push(term);
                if !input.keyword("AND") {
                    break;
                }
            }
            alternatives.push(join(terms, " AND ")?);
            if !input.keyword("OR") {
                break;
            }
        }
        join(alternatives, " OR ")
    }

    fn test(&self, expr: &mut Tokens<'_>, name: &str) -> Option<String> {
        let column = self.column(name)?;
        if expr.keyword("IS") {
            let not = if expr.keyword("NOT") { "NOT " } else { "" };
            return expr
                .keyword("NULL")
                .then(|| format!("{column} IS {not}NULL"));
        }
        let ty = self
            .columns
            .get(name)?
            .data_type
            .trim_end_matches(" NOT NULL");
        let normalized = ty
            .strip_prefix("Nullable(")
            .unwrap_or(ty)
            .to_ascii_lowercase();
        let base = normalized.split(['(', ')', ' ']).next()?;
        let decimal = matches!(base, "decimal" | "numeric");
        let numeric = decimal
            || matches!(
                base,
                "int"
                    | "integer"
                    | "tinyint"
                    | "smallint"
                    | "mediumint"
                    | "bigint"
                    | "int8"
                    | "int16"
                    | "int32"
                    | "int64"
                    | "uint8"
                    | "uint16"
                    | "uint32"
                    | "uint64"
            );
        if !numeric
            && !matches!(
                base,
                "date"
                    | "date32"
                    | "time"
                    | "timestamp"
                    | "datetime"
                    | "datetime2"
                    | "datetime64"
                    | "datetimeoffset"
            )
        {
            return None;
        }
        let mut trial = *expr;
        if let Some(op) = [">=", "<=", "<>", "!=", ">", "<", "="]
            .into_iter()
            .find(|op| trial.take(op))
        {
            *expr = trial;
            if let Some(other) = wrapped(&mut trial, |t| t.identifier()) {
                // Only use another resolved column with the same type. A
                // missing or manually changed column cannot be a dependency.
                if self
                    .columns
                    .get(other.as_str())?
                    .data_type
                    .trim_end_matches(" NOT NULL")
                    != ty
                {
                    return None;
                }
                *expr = trial;
                return Some(format!("{column} {op} {}", self.column(&other)?));
            }
            if !numeric {
                return None;
            }
            let value = wrapped(expr, |t| t.number(decimal))?;
            return Some(format!("{column} {op} {value}"));
        }
        if !numeric {
            return None;
        }
        let not = if expr.keyword("NOT") { "NOT " } else { "" };
        if expr.keyword("BETWEEN") {
            let min = wrapped(expr, |t| t.number(decimal))?;
            if !expr.keyword("AND") {
                return None;
            }
            let max = wrapped(expr, |t| t.number(decimal))?;
            return Some(format!("{column} {not}BETWEEN {min} AND {max}"));
        }
        if expr.keyword("IN") {
            expr.require("(")?;
            let mut values = Vec::new();
            loop {
                if values.len() >= super::MAX_PARTS {
                    return None;
                }
                values.push(wrapped(expr, |t| t.number(decimal))?);
                if !expr.take(",") {
                    break;
                }
            }
            expr.require(")")?;
            return Some(format!("{column} {not}IN ({})", values.join(", ")));
        }
        None
    }
}

fn wrapped<T>(
    input: &mut Tokens<'_>,
    read: impl FnOnce(&mut Tokens<'_>) -> Option<T>,
) -> Option<T> {
    let mut depth = 0;
    while input.take("(") {
        depth += 1;
        if depth > 16 {
            return None;
        }
    }
    let result = read(input)?;
    for _ in 0..depth {
        input.require(")")?;
    }
    Some(result)
}

fn join(mut terms: Vec<String>, op: &str) -> Option<String> {
    if terms.len() == 1 {
        terms.pop()
    } else {
        Some(format!("({})", terms.join(op)))
    }
}
