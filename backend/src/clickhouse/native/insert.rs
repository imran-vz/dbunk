//! A native INSERT VALUES expects binary input after a schema handshake.
//! An empty Data marker can otherwise produce a successful zero-row insert.
//! Lower a small, fully parsed literal subset to one INSERT SELECT using the
//! server's values() table function. Never fall back to another transport.
use super::Error;
use sqlparser::{
    dialect::ClickHouseDialect,
    tokenizer::{Token, Tokenizer},
};
use std::borrow::Cow;

const UNSUPPORTED: &str = "TCP supports INSERT SELECT or literal VALUES with integers, strings, booleans and NULL. Use HTTP for other INSERT formats";

fn word(token: &Token, keyword: &str) -> bool {
    matches!(token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(keyword))
}

fn literal(rows: &mut &[Token]) -> Option<String> {
    let (first, rest) = rows.split_first()?;
    *rows = rest;
    match first {
        Token::SingleQuotedString(s) => {
            Some(format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''")))
        }
        Token::Number(n, false) if n.bytes().all(|b| b.is_ascii_digit()) => {
            Some(n.parse::<u64>().ok()?.to_string())
        }
        Token::Minus => {
            let (Token::Number(n, false), rest) = rows.split_first()? else {
                return None;
            };
            *rows = rest;
            Some(format!("-{n}").parse::<i64>().ok()?.to_string())
        }
        token if word(token, "null") || word(token, "true") || word(token, "false") => {
            Some(token.to_string())
        }
        _ => None,
    }
}

fn tuples(mut tokens: &[Token]) -> Option<(String, usize)> {
    let mut width = None;
    let mut output = String::new();
    loop {
        tokens = tokens.strip_prefix(&[Token::LParen])?;
        if !output.is_empty() {
            output.push(',');
        }
        output.push_str("tuple(");
        let mut count = 0;
        loop {
            if count > 0 {
                output.push(',');
            }
            output.push_str(&literal(&mut tokens)?);
            count += 1;
            let Some(rest) = tokens.strip_prefix(&[Token::Comma]) else {
                break;
            };
            tokens = rest;
        }
        if *width.get_or_insert(count) != count {
            return None;
        }
        output.push(')');
        tokens = tokens.strip_prefix(&[Token::RParen])?;
        if tokens.is_empty() {
            return Some((output, count));
        }
        tokens = tokens.strip_prefix(&[Token::Comma])?;
    }
}

pub(super) fn prepare(sql: &str) -> Result<Cow<'_, str>, Error> {
    let mut tokens = Tokenizer::new(&ClickHouseDialect {}, sql)
        .tokenize()
        .map_err(|_| Error::refused("Could not parse ClickHouse native statement"))?;
    tokens.retain(|token| !matches!(token, Token::Whitespace(_)));
    if !tokens.first().is_some_and(|t| word(t, "insert")) {
        if tokens.iter().any(|token| word(token, "insert")) {
            return Err(Error::refused(UNSUPPORTED));
        }
        return Ok(Cow::Borrowed(sql));
    }
    if tokens.last() == Some(&Token::SemiColon) {
        tokens.pop();
    }
    if tokens.contains(&Token::SemiColon) {
        return Err(Error::refused(UNSUPPORTED));
    }
    let mut rest = &tokens[1..];
    if !rest.first().is_some_and(|t| word(t, "into")) {
        return Err(Error::refused(UNSUPPORTED));
    }
    rest = &rest[1..];
    if rest.first().is_some_and(|t| word(t, "table")) {
        rest = &rest[1..];
    }
    // Parse identifiers, never interpolate arbitrary input before the SELECT.
    let ident = |tokens: &mut &[Token]| -> Result<String, Error> {
        let Some((Token::Word(w), tail)) = tokens.split_first() else {
            return Err(Error::refused(UNSUPPORTED));
        };
        *tokens = tail;
        Ok(format!(
            "`{}`",
            w.value.replace('\\', "\\\\").replace('`', "\\`")
        ))
    };
    let mut target = ident(&mut rest)?;
    if let Some(after_dot) = rest.strip_prefix(&[Token::Period]) {
        rest = after_dot;
        target.push('.');
        target.push_str(&ident(&mut rest)?);
    }
    if let Some(columns) = rest.strip_prefix(&[Token::LParen]) {
        rest = columns;
        target.push('(');
        loop {
            target.push_str(&ident(&mut rest)?);
            let Some(after_comma) = rest.strip_prefix(&[Token::Comma]) else {
                break;
            };
            target.push(',');
            rest = after_comma;
        }
        rest = rest
            .strip_prefix(&[Token::RParen])
            .ok_or_else(|| Error::refused(UNSUPPORTED))?;
        target.push(')');
    }
    let Some((source, values)) = rest.split_first() else {
        return Err(Error::refused(UNSUPPORTED));
    };
    if word(source, "select") || word(source, "with") {
        return Ok(Cow::Borrowed(sql));
    }
    // ClickHouse has additional string escape sequences that the SQL
    // tokenizer does not preserve. Refuse them instead of changing data.
    if !word(source, "values") || sql.contains('\\') {
        return Err(Error::refused(UNSUPPORTED));
    }
    let (tuples, width) = tuples(values).ok_or_else(|| Error::refused(UNSUPPORTED))?;
    // values() treats a single-column tuple as a scalar column of type Tuple.
    // Explicitly unwrap the tuple, including when the first literal is a string.
    if width == 1 {
        return Ok(Cow::Owned(format!(
            "INSERT INTO {target} SELECT tupleElement(arrayJoin([{tuples}]), 1)"
        )));
    }
    Ok(Cow::Owned(format!(
        "INSERT INTO {target} SELECT * FROM values({tuples})"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lowers_exactly_one_statement_and_escapes_literal_text() {
        assert_eq!(prepare("INSERT INTO db.t(id, s) VALUES (1, 'it''s;ok'), (-2, NULL);").unwrap(),
            "INSERT INTO `db`.`t`(`id`,`s`) SELECT * FROM values(tuple(1,'it''s;ok'),tuple(-2,NULL))");
        assert_eq!(
            prepare("insert into t values ('x')").unwrap(),
            "INSERT INTO `t` SELECT tupleElement(arrayJoin([tuple('x')]), 1)"
        );
        let select = "INSERT INTO tbl SELECT * FROM incoming";
        assert_eq!(prepare(select).unwrap(), select);
        for unsafe_input in [
            "INSERT INTO t VALUES (1), (2,3)",
            "INSERT INTO t VALUES (now())",
            "INSERT INTO t VALUES (1.5)",
            "INSERT INTO t VALUES (1); SELECT 2",
            "INSERT INTO t FORMAT CSV",
            "INSERT INTO t VALUES",
            "INSERT INTO t VALUES ('x\\n')",
        ] {
            assert!(prepare(unsafe_input).is_err(), "{unsafe_input}");
        }
    }
}
