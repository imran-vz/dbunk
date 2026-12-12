//! Console links for the last complete Redis Search reply. Names remain
//! opaque bytes until the user explicitly asks to edit a command.
use super::{REPLY_LINES, RedisValue, quote_key, reply_lines};
use dbunk_lib::backend::RedisSession;
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub enum Action {
    Run(Vec<Vec<u8>>),
    Edit(String),
    Inspect(Vec<u8>),
}

#[derive(Default)]
pub struct Reply {
    pub lines: Vec<String>,
    pub actions: BTreeMap<usize, Action>,
}

impl Reply {
    fn link(&mut self, label: String, action: Action) {
        self.actions.insert(self.lines.len(), action);
        self.lines.push(label);
    }
}

fn bytes(value: &RedisValue) -> Option<Vec<u8>> {
    match value {
        RedisValue::Text(name) | RedisValue::Status(name) => Some(name.as_bytes().to_vec()),
        RedisValue::Bytes(hex) => {
            let digits = hex.strip_prefix("0x")?;
            if !digits.len().is_multiple_of(2) || !digits.is_ascii() {
                return None;
            }
            (0..digits.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).ok())
                .collect()
        }
        _ => None,
    }
}

pub fn command(tokens: &[Vec<u8>]) -> String {
    tokens
        .iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(byte))
            {
                String::from_utf8_lossy(arg).into_owned()
            } else {
                quote_key(arg)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn format(tokens: &[Vec<u8>], value: &RedisValue, truncated: bool) -> Option<Reply> {
    // A clipped identifier may be a different, valid Redis key.
    if truncated {
        return None;
    }
    let RedisValue::Array(items) = value else {
        return None;
    };
    let head = tokens.first()?;
    let mut reply = Reply::default();
    if head.eq_ignore_ascii_case(b"FT._LIST") {
        if items.is_empty() {
            reply.lines.push("No search indexes".into());
        }
        for item in items.iter().take(REPLY_LINES - 1) {
            let name = bytes(item)?;
            reply.link(
                format!("Inspect index  {}", quote_key(&name)),
                Action::Run(vec![b"FT.INFO".to_vec(), name]),
            );
        }
        if items.len() > reply.lines.len() {
            reply.lines.push(format!(
                "… {} more indexes",
                items.len() - reply.lines.len()
            ));
        }
    } else if head.eq_ignore_ascii_case(b"FT.INFO") {
        reply.lines = reply_lines(value);
        let index = quote_key(tokens.get(1)?);
        reply.link(
            "Search documents…".into(),
            Action::Edit(format!(
                "FT.SEARCH {index} \"*\" NOCONTENT TIMEOUT 2000 LIMIT 0 50 DIALECT 2"
            )),
        );
    } else if head.eq_ignore_ascii_case(b"FT.SEARCH") {
        let [RedisValue::Int(total), keys @ ..] = items.as_slice() else {
            return None;
        };
        let total = u64::try_from(*total).ok()?;
        for key in keys {
            let name = bytes(key)?;
            reply.link(
                format!("Inspect key  {}", quote_key(&name)),
                Action::Inspect(name),
            );
        }
        reply.link(
            format!("{total} matches · Edit search…"),
            Action::Edit(command(tokens)),
        );
        for (next, label) in [(false, "Previous page"), (true, "Next page")] {
            if let Some(page) = RedisSession::search_page(tokens, total, keys.len(), next) {
                reply.link(label.into(), Action::Run(page));
            }
        }
    } else {
        return None;
    }
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redis_model::tokenize;

    #[test]
    fn index_names_stay_a_single_argument_in_details_and_search() {
        let name = "idx\"\nFLUSHDB";
        let value = RedisValue::Array(vec![RedisValue::Text(name.into())]);
        let list = format(&tokenize("FT._LIST").unwrap(), &value, false).unwrap();
        let Action::Run(tokens) = &list.actions[&0] else {
            panic!()
        };
        assert_eq!(tokens[1], name.as_bytes());
        let details = format(tokens, &value, false).unwrap();
        let Action::Edit(command) = details.actions.values().next().unwrap() else {
            panic!()
        };
        let parsed = tokenize(command).unwrap();
        assert_eq!(parsed[0], b"FT.SEARCH");
        assert_eq!(parsed[1], name.as_bytes());
        assert_eq!(parsed[2], b"*");
    }

    #[test]
    fn binary_keys_and_paging_round_trip_and_truncated_ids_are_inert() {
        let mut tokens =
            tokenize("FT.SEARCH idx * NOCONTENT LIMIT 0 1 PARAMS 2 v data DIALECT 2").unwrap();
        tokens[10] = vec![0, 255];
        let value = RedisValue::Array(vec![RedisValue::Int(2), RedisValue::Bytes("0x01ff".into())]);
        assert!(format(&tokens, &value, true).is_none());
        let reply = format(&tokens, &value, false).unwrap();
        assert!(matches!(&reply.actions[&0], Action::Inspect(key) if key==&[1,255]));
        let Action::Run(page) = &reply.actions[&2] else {
            panic!()
        };
        tokens[5] = b"1".to_vec();
        assert_eq!(tokenize(&command(page)).unwrap(), tokens);
    }
}
