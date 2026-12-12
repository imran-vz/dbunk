//! Only proven single reads bypass write review. SQL Server accepts batches
//! without semicolons, and SELECT INTO and NEXT VALUE FOR have side effects.
use crate::{postgres::sql_class::StatementClass, DatabaseEngine};
use sqlparser::{
    ast::Statement,
    dialect::{AnsiDialect, Dialect, MsSqlDialect},
    parser::Parser,
    tokenizer::{Token, Tokenizer},
};

/// Only run a complete, unambiguous statement from an unselected editor.
/// A PostgreSQL semicolon splitter could execute one write from inside a CQL
/// batch or a T-SQL control block. Explicit selections pass through verbatim.
pub fn single_editor_statement(sql: &str, engine: &str) -> bool {
    if sql.trim().is_empty() || sql.len() > 1024 * 1024 {
        return false;
    }
    match engine {
        "SQL Server" => {
            if sql
                .lines()
                .any(|line| line.trim().eq_ignore_ascii_case("go"))
            {
                return false;
            }
            Parser::parse_sql(&MsSqlDialect {}, sql).is_ok_and(|statements| statements.len() == 1)
        }
        "Cassandra" => {
            let Ok(tokens) = Tokenizer::new(&AnsiDialect {}, sql).tokenize() else {
                return false;
            };
            let mut end = false;
            let mut seen = false;
            for token in tokens
                .into_iter()
                .filter(|t| !matches!(t, Token::Whitespace(_)))
            {
                if end {
                    return false;
                }
                if !seen {
                    let Token::Word(head) = &token else {
                        return false;
                    };
                    if head.value.eq_ignore_ascii_case("begin") {
                        return false;
                    }
                }
                seen = true;
                end = matches!(token, Token::SemiColon);
            }
            seen
        }
        _ => false,
    }
}

pub(super) fn classify(engine: DatabaseEngine, sql: &str) -> Result<Vec<StatementClass>, String> {
    if sql.trim().is_empty() {
        return Err("Nothing to run".into());
    }
    if sql.len() > 1024 * 1024 {
        return Err("Statement exceeds 1 MiB".into());
    }
    let tds = engine == DatabaseEngine::SqlServer;
    // Treat the whole script as a write if it crosses a batch boundary.
    if tds && super::sql_server::batches::split(sql)?.len() > 1 {
        return Ok(vec![StatementClass::Unknown]);
    }
    let dialect: &dyn Dialect = if tds {
        &MsSqlDialect {}
    } else {
        &AnsiDialect {}
    };
    let unknown = || Ok(vec![StatementClass::Unknown]);
    let Ok(tokens) = Tokenizer::new(dialect, sql).tokenize() else {
        return unknown();
    };
    let mut tokens = tokens
        .into_iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .peekable();
    let Some(Token::Word(head)) = tokens.next() else {
        return unknown();
    };
    if head.quote_style.is_some() || !head.value.eq_ignore_ascii_case("select") {
        return unknown();
    }
    while let Some(token) = tokens.next() {
        match token {
            Token::SemiColon if tokens.peek().is_some() => return unknown(),
            Token::Word(w)
                if w.quote_style.is_none()
                    && matches!(
                        w.value.to_ascii_uppercase().as_str(),
                        "INTO"
                            | "NEXT"
                            | "OPENQUERY"
                            | "OPENROWSET"
                            | "OPENDATASOURCE"
                            | "EXEC"
                            | "EXECUTE"
                            | "DELETE"
                            | "UPDATE"
                            | "INSERT"
                            | "MERGE"
                            | "TRUNCATE"
                            | "DROP"
                            | "CREATE"
                            | "ALTER"
                            | "GRANT"
                            | "REVOKE"
                            | "BEGIN"
                            | "APPLY"
                    ) =>
            {
                return unknown()
            }
            _ => {}
        }
    }
    if tds {
        let Ok(statements) = Parser::parse_sql(dialect, sql) else {
            return unknown();
        };
        if !matches!(statements.as_slice(), [Statement::Query(_)]) {
            return unknown();
        }
    }
    Ok(vec![StatementClass::Read])
}

#[cfg(test)]
mod tests {
    use super::*;
    use DatabaseEngine::{Cassandra, SqlServer};

    #[test]
    fn ambiguous_editor_blocks_require_selection() {
        assert!(single_editor_statement(
            "SELECT [a;b] FROM dbo.t;",
            "SQL Server"
        ));
        assert!(!single_editor_statement(
            "SELECT 1; DELETE FROM t;",
            "SQL Server"
        ));
        assert!(!single_editor_statement(
            "SELECT 1\nGO\nDROP TABLE t",
            "SQL Server"
        ));
        assert!(single_editor_statement(
            "SELECT * FROM ks.t WHERE k = 'a;b' ALLOW FILTERING;",
            "Cassandra"
        ));
        assert!(!single_editor_statement(
            "BEGIN BATCH INSERT INTO k (x) VALUES(1); APPLY BATCH;",
            "Cassandra"
        ));
    }

    #[test]
    fn only_single_side_effect_free_selects_are_reads() {
        for (engine, sql) in [
            (SqlServer, "SELECT TOP 1 [into] FROM [dbo].[orders];"),
            (
                Cassandra,
                "SELECT json * FROM ks.t WHERE id='a;b' ALLOW FILTERING;",
            ),
        ] {
            assert_eq!(classify(engine, sql).unwrap(), [StatementClass::Read]);
        }
        for (engine, sql) in [
            (SqlServer, "SELECT 1\nGO\nTRUNCATE TABLE orders"),
            (SqlServer, "SELECT 1 DELETE FROM orders"),
            (SqlServer, "SELECT * INTO archive FROM orders"),
            (SqlServer, "SELECT NEXT VALUE FOR ticket"),
            (SqlServer, "EXEC sys.sp_who"),
            (Cassandra, "SELECT * FROM t; TRUNCATE t"),
            (
                Cassandra,
                "BEGIN BATCH INSERT INTO t (id) VALUES (1); APPLY BATCH",
            ),
        ] {
            assert_eq!(classify(engine, sql).unwrap(), [StatementClass::Unknown]);
        }
    }
}
