//! Native INSERT VALUES expects binary data after a schema handshake. Ending
//! the request with an empty Data marker can report a zero-row success.
//! Convert a fully parsed literal set to a single INSERT SELECT instead.
//! Never retry an INSERT using another transport.
mod literals;
mod number;
mod typed;

use super::Error;
use sqlparser::{
    dialect::ClickHouseDialect,
    tokenizer::{Token, Tokenizer},
};
use std::borrow::Cow;

const MAX_BYTES: usize = 1024 * 1024;
const MAX_COLUMNS: usize = 4096;
const UNSUPPORTED: &str = "TCP supports INSERT SELECT, literal VALUES and FORMAT Values. Use HTTP for other INSERT formats or expressions";
const LIMIT: &str =
    "ClickHouse native INSERT exceeds the literal or query size limit. Use smaller batches or HTTP";

fn word(token: &Token, keyword: &str) -> bool {
    matches!(token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(keyword))
}

fn ident(tokens: &mut &[Token]) -> Result<String, Error> {
    let Some((Token::Word(w), tail)) = tokens.split_first() else {
        return Err(Error::refused(UNSUPPORTED));
    };
    *tokens = tail;
    // The tokenizer recognizes doubled identifier quotes, but not every
    // backslash-escaped delimiter. Never guess a different destination.
    if w.value.is_empty() || w.value.contains(['\\', '\0']) {
        return Err(Error::refused(UNSUPPORTED));
    }
    let value = match w.quote_style {
        None => w.value.clone(),
        Some('`') => w.value.replace("``", "`"),
        Some('"') => w.value.replace("\"\"", "\""),
        _ => return Err(Error::refused(UNSUPPORTED)),
    };
    Ok(format!("`{}`", value.replace('`', "\\`")))
}

pub(super) fn prepare(sql: &str) -> Result<Cow<'_, str>, Error> {
    if sql.len() > MAX_BYTES {
        return Err(Error::refused("ClickHouse query exceeds 1 MiB"));
    }
    let mut tokens = Tokenizer::new(&ClickHouseDialect {}, sql)
        // Preserve ClickHouse-specific escapes, including binary bytes.
        .with_unescape(false)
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
    let mut target = ident(&mut rest)?;
    if let Some(after_dot) = rest.strip_prefix(&[Token::Period]) {
        rest = after_dot;
        target.push('.');
        target.push_str(&ident(&mut rest)?);
    }
    let mut width = None;
    if let Some(columns) = rest.strip_prefix(&[Token::LParen]) {
        rest = columns;
        let mut count = 0;
        target.push('(');
        loop {
            if count == MAX_COLUMNS {
                return Err(Error::refused(LIMIT));
            }
            target.push_str(&ident(&mut rest)?);
            count += 1;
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
        width = Some(count);
    }
    let Some((source, values)) = rest.split_first() else {
        return Err(Error::refused(UNSUPPORTED));
    };
    if word(source, "select") || word(source, "with") {
        return Ok(Cow::Borrowed(sql));
    }
    let values = match values {
        _ if word(source, "values") => values,
        [format, rows @ ..] if word(source, "format") && word(format, "values") => rows,
        _ => return Err(Error::refused(UNSUPPORTED)),
    };
    literals::lower(&target, width, values)
        .map(Cow::Owned)
        .map_err(Error::refused)
}

#[cfg(test)]
mod tests;
