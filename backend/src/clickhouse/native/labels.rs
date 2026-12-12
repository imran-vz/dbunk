//! ClickHouse quotes enum labels, including whitespace, punctuation and
//! escapes. The generic type parser trims labels and splits on the first '='.
use super::{protocol, Error};

fn invalid() -> Error {
    protocol("Invalid native ClickHouse enum label or code")
}

fn label(source: &str) -> Result<String, Error> {
    let raw = source
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .ok_or_else(invalid)?;
    let mut decoded = Vec::with_capacity(raw.len());
    let mut bytes = raw.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(match byte {
            b'\'' if bytes.next() == Some(b'\'') => b'\'',
            b'\'' => return Err(invalid()),
            b'\\' => match bytes.next().ok_or_else(invalid)? {
                b'x' => {
                    let mut digit = || {
                        bytes
                            .next()
                            .and_then(|b| char::from(b).to_digit(16))
                            .map(|d| d as u8)
                            .ok_or_else(invalid)
                    };
                    (digit()? << 4) | digit()?
                }
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'0' => 0,
                b'a' => 7,
                b'b' => 8,
                b'e' => 27,
                b'f' => 12,
                b'v' => 11,
                c @ (b'\\' | b'\'' | b'"' | 96) => c,
                _ => return Err(invalid()),
            },
            other => other,
        });
    }
    String::from_utf8(decoded).map_err(|_| invalid())
}

pub(super) fn parse<N: std::str::FromStr + Eq + std::hash::Hash + Copy>(
    entries: &[&str],
) -> Result<Vec<(String, N)>, Error> {
    use std::collections::HashSet;
    if entries.is_empty() {
        return Err(invalid());
    }
    let mut names = HashSet::new();
    let mut codes = HashSet::new();
    let mut output = Vec::with_capacity(entries.len());
    for entry in entries {
        let (name, code) = entry.rsplit_once('=').ok_or_else(invalid)?;
        let name = label(name.trim())?;
        let code = code.trim().parse::<N>().map_err(|_| invalid())?;
        if !names.insert(name.clone()) || !codes.insert(code) {
            return Err(invalid());
        }
        output.push((name, code));
    }
    Ok(output)
}
