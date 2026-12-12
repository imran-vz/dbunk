use super::{number::Width, word, Token, LIMIT, MAX_BYTES, MAX_COLUMNS, UNSUPPORTED};
use std::fmt::Write;

const SHAPE: &str = "Each ClickHouse VALUES row and nested tuple must match its column count and have compatible literal types";
const MAX_DEPTH: usize = 24;
const MAX_TOKENS: usize = 100_000;

type Parsed<T> = Result<T, &'static str>;

#[derive(Default)]
enum Shape {
    #[default]
    Unknown,
    Null,
    Bool,
    Text,
    Number(Width),
    Typed(String),
    Array(Box<Shape>),
    Map(Box<Shape>, Box<Shape>),
    Tuple(Vec<Shape>),
}

enum Value<'a> {
    Null,
    Bool(bool),
    Text(&'a str),
    Number(String),
    Typed(String),
    Array(Vec<Self>),
    Map(Vec<(Self, Self)>),
    Tuple(Vec<Self>),
}

// The tokenizer runs with unescaping disabled. Preserve the actual SQL
// bytes so that e.g. a binary hex escape never undergoes a UTF-8 round trip.
// Validate all delimiters independently before copying a quoted token.
fn string(raw: &str) -> Parsed<&str> {
    let mut bytes = raw.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            0 => return Err(UNSUPPORTED),
            b'\'' if bytes.next() != Some(b'\'') => return Err(UNSUPPORTED),
            b'\\' => match bytes.next() {
                Some(b'x') => {
                    for _ in 0..2 {
                        if !bytes.next().is_some_and(|b| b.is_ascii_hexdigit()) {
                            return Err(UNSUPPORTED);
                        }
                    }
                }
                Some(
                    b'\\' | b'\'' | b'"' | b'`' | b'n' | b'r' | b't' | b'0' | b'a' | b'b' | b'e'
                    | b'f' | b'v',
                ) => {}
                _ => return Err(UNSUPPORTED),
            },
            _ => {}
        }
    }
    Ok(raw)
}

fn take(tokens: &mut &[Token], expected: Token) -> bool {
    if tokens.first() != Some(&expected) {
        return false;
    }
    *tokens = &tokens[1..];
    true
}

fn tuple<'a>(
    tokens: &mut &'a [Token],
    columns: &mut Vec<Shape>,
    depth: usize,
) -> Parsed<Vec<Value<'a>>> {
    let first = columns.is_empty();
    let mut items = Vec::new();
    loop {
        if items.len() == MAX_COLUMNS {
            return Err(LIMIT);
        }
        if first {
            columns.push(Shape::Unknown);
        }
        let column = columns.get_mut(items.len()).ok_or(SHAPE)?;
        items.push(value(tokens, column, depth)?);
        if !take(tokens, Token::Comma) {
            break;
        }
    }
    if !take(tokens, Token::RParen) || items.len() != columns.len() {
        return Err(SHAPE);
    }
    Ok(items)
}

fn value<'a>(tokens: &mut &'a [Token], shape: &mut Shape, depth: usize) -> Parsed<Value<'a>> {
    if depth > MAX_DEPTH {
        return Err(LIMIT);
    }
    let (first, rest) = tokens.split_first().ok_or(UNSUPPORTED)?;
    *tokens = rest;
    if word(first, "null") {
        match shape {
            Shape::Unknown => *shape = Shape::Null,
            Shape::Tuple(_) | Shape::Array(_) | Shape::Map(..) => return Err(SHAPE),
            _ => {}
        }
        return Ok(Value::Null);
    }
    if matches!(first, Token::LBrace) || word(first, "map") {
        let (separator, end) = if matches!(first, Token::LBrace) {
            (Token::Colon, Token::RBrace)
        } else if take(tokens, Token::LParen) {
            (Token::Comma, Token::RParen)
        } else {
            return Err(UNSUPPORTED);
        };
        if matches!(shape, Shape::Unknown) {
            *shape = Shape::Map(Box::default(), Box::default());
        }
        let Shape::Map(keys, values) = shape else {
            return Err(SHAPE);
        };
        // Preserve ordering and duplicate keys. ClickHouse maps are ordered
        // sequences of pairs, not dictionaries with a last-write-wins rule.
        let mut pairs = Vec::new();
        if tokens.first() != Some(&end) {
            loop {
                let key = value(tokens, keys, depth + 1)?;
                if !matches!(
                    key,
                    Value::Text(_) | Value::Number(_) | Value::Bool(_) | Value::Typed(_)
                ) || !take(tokens, separator.clone())
                {
                    return Err(SHAPE);
                }
                pairs.push((key, value(tokens, values, depth + 1)?));
                if !take(tokens, Token::Comma) {
                    break;
                }
            }
        }
        if !take(tokens, end) {
            return Err(UNSUPPORTED);
        }
        return Ok(Value::Map(pairs));
    }
    if matches!(first, Token::LBracket) || word(first, "array") {
        let end = if matches!(first, Token::LBracket) {
            Token::RBracket
        } else if take(tokens, Token::LParen) {
            Token::RParen
        } else {
            return Err(UNSUPPORTED);
        };
        if matches!(shape, Shape::Unknown) {
            *shape = Shape::Array(Box::default());
        }
        let Shape::Array(element) = shape else {
            return Err(SHAPE);
        };
        let mut elements = Vec::new();
        if tokens.first() != Some(&end) {
            loop {
                elements.push(value(tokens, element, depth + 1)?);
                if !take(tokens, Token::Comma) {
                    break;
                }
            }
        }
        if !take(tokens, end) {
            return Err(UNSUPPORTED);
        }
        return Ok(Value::Array(elements));
    }
    if matches!(first, Token::LParen) || word(first, "tuple") {
        let explicit = word(first, "tuple");
        if explicit && !take(tokens, Token::LParen) {
            return Err(UNSUPPORTED);
        }
        if matches!(shape, Shape::Unknown) {
            *shape = Shape::Tuple(Vec::new());
        }
        let Shape::Tuple(columns) = shape else {
            return Err(SHAPE);
        };
        let fields = tuple(tokens, columns, depth + 1)?;
        // (x) could also just group a scalar expression. Require tuple(x).
        if fields.len() == 1 && !explicit {
            return Err(UNSUPPORTED);
        }
        return Ok(Value::Tuple(fields));
    }
    match first {
        Token::SingleQuotedString(s)
            if matches!(shape, Shape::Unknown | Shape::Null | Shape::Text) =>
        {
            *shape = Shape::Text;
            Ok(Value::Text(string(s)?))
        }
        token if word(token, "true") || word(token, "false") => {
            if !matches!(shape, Shape::Unknown | Shape::Null | Shape::Bool) {
                return Err(SHAPE);
            }
            *shape = Shape::Bool;
            Ok(Value::Bool(word(token, "true")))
        }
        Token::Word(function) if function.quote_style.is_none() => {
            let (signature, expression) = super::typed::parse(&function.value, tokens)?;
            match shape {
                Shape::Unknown | Shape::Null => *shape = Shape::Typed(signature),
                Shape::Typed(existing) if *existing == signature => {}
                _ => return Err(SHAPE),
            }
            Ok(Value::Typed(expression))
        }
        Token::Number(_, false) | Token::Minus | Token::Plus => {
            let number = if matches!(first, Token::Minus | Token::Plus) {
                let (number, rest) = tokens.split_first().ok_or(UNSUPPORTED)?;
                *tokens = rest;
                number
            } else {
                first
            };
            let Token::Number(text, false) = number else {
                return Err(UNSUPPORTED);
            };
            if matches!(shape, Shape::Unknown | Shape::Null) {
                *shape = Shape::Number(Width::default());
            }
            let Shape::Number(width) = shape else {
                return Err(SHAPE);
            };
            Ok(Value::Number(
                width.include(text, matches!(first, Token::Minus))?,
            ))
        }
        _ => Err(UNSUPPORTED),
    }
}

fn render_tuple(out: &mut String, fields: &[Value<'_>], columns: &[Shape]) -> Parsed<()> {
    out.push_str("tuple(");
    for (i, (field, column)) in fields.iter().zip(columns).enumerate() {
        if i > 0 {
            out.push(',');
        }
        render(out, field, column)?;
    }
    out.push(')');
    Ok(())
}

fn render(out: &mut String, value: &Value<'_>, shape: &Shape) -> Parsed<()> {
    match (value, shape) {
        (Value::Null, _) => out.push_str("NULL"),
        (Value::Bool(flag), Shape::Bool) => out.push_str(if *flag { "true" } else { "false" }),
        (Value::Text(raw), Shape::Text) => {
            out.push('\'');
            out.push_str(raw);
            out.push('\'');
        }
        (Value::Number(n), Shape::Number(width)) => width.render(n, out),
        (Value::Typed(expression), Shape::Typed(_)) => out.push_str(expression),
        (Value::Array(items), Shape::Array(element)) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                render(out, item, element)?;
            }
            out.push(']');
        }
        (Value::Map(pairs), Shape::Map(keys, values)) => {
            out.push_str("map(");
            for (i, (key, value)) in pairs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                render(out, key, keys)?;
                out.push(',');
                render(out, value, values)?;
            }
            out.push(')');
        }
        (Value::Tuple(fields), Shape::Tuple(columns)) => render_tuple(out, fields, columns)?,
        _ => return Err(SHAPE),
    }
    if out.len() > MAX_BYTES {
        return Err(LIMIT);
    }
    Ok(())
}

pub(super) fn lower(target: &str, width: Option<usize>, mut tokens: &[Token]) -> Parsed<String> {
    if tokens.len() > MAX_TOKENS {
        return Err(LIMIT);
    }
    let mut rows = Vec::new();
    let mut columns = Vec::new();
    loop {
        if !take(&mut tokens, Token::LParen) {
            return Err(UNSUPPORTED);
        }
        let row = tuple(&mut tokens, &mut columns, 0)?;
        if width.is_some_and(|width| width != row.len()) {
            return Err(SHAPE);
        }
        rows.push(row);
        if tokens.is_empty() {
            break;
        }
        if !take(&mut tokens, Token::Comma) {
            return Err(UNSUPPORTED);
        }
    }
    // Expand exactly one array of row tuples. Project by ordinal so a
    // single nested tuple remains one column, and never flatten its fields.
    let mut out = format!("INSERT INTO {target} SELECT ");
    for i in 1..=columns.len() {
        if i > 1 {
            out.push(',');
        }
        write!(out, "tupleElement(_dbunk_row,{i})").unwrap();
    }
    out.push_str(" FROM (SELECT arrayJoin([");
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        render_tuple(&mut out, row, &columns)?;
    }
    out.push_str("]) AS _dbunk_row)");
    if out.len() > MAX_BYTES {
        return Err(LIMIT);
    }
    Ok(out)
}
