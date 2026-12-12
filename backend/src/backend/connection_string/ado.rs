//! Strict ADO.NET and JDBC key/value subset. Quoted passwords may contain
//! delimiters. Consume the whole value before advancing to the next key.
use super::{Params, INVALID};

pub(super) fn parse(mut rest: &str, out: &mut Params) -> Result<(), String> {
    loop {
        rest = rest.trim_start_matches(|c: char| c == ';' || c.is_whitespace());
        if rest.is_empty() {
            return Ok(());
        }
        let (key, input) = rest.split_once('=').ok_or(INVALID)?;
        let input = input.trim_start();
        let value = match input.chars().next() {
            Some(first @ ('\'' | '"' | '{')) => {
                let close = if first == '{' { '}' } else { first };
                let mut body = &input[1..];
                let mut value = String::new();
                loop {
                    let (part, tail) = body.split_once(close).ok_or(INVALID)?;
                    value.push_str(part);
                    if let Some(next) = tail.strip_prefix(close) {
                        value.push(close);
                        body = next;
                    } else {
                        let tail = tail.trim_start();
                        if !tail.is_empty() && !tail.starts_with(';') {
                            return Err(INVALID.into());
                        }
                        rest = tail;
                        break;
                    }
                }
                value
            }
            _ => {
                let (value, tail) = input.split_once(';').unwrap_or((input, ""));
                rest = tail;
                value.trim_end().into()
            }
        };
        out.insert(key.trim(), value)?;
    }
}
