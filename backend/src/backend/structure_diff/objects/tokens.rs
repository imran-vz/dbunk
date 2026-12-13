//! A small closed grammar for catalog identifiers, keywords and punctuation.
//! No comments, operators in identifiers, function calls or fallback to raw SQL.
use super::{Dialect, MAX_TEXT};

#[derive(Clone, Copy)]
pub(super) struct Tokens<'a> {
    text: &'a str,
    db: Dialect,
}

impl<'a> Tokens<'a> {
    pub(super) fn new(db: Dialect, text: &'a str) -> Option<Self> {
        (text.len() <= MAX_TEXT).then_some(Self { text, db })
    }
    pub(super) fn end(&self) -> bool {
        self.text.trim().is_empty()
    }
    pub(super) fn take(&mut self, token: &str) -> bool {
        if let Some(tail) = self.text.trim_start().strip_prefix(token) {
            self.text = tail;
            true
        } else {
            false
        }
    }
    pub(super) fn require(&mut self, token: &str) -> Option<()> {
        self.take(token).then_some(())
    }
    fn bare(&mut self) -> Option<&'a str> {
        let text = self.text.trim_start();
        let size = text
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'))
            .count();
        if size == 0 {
            return None;
        }
        self.text = &text[size..];
        Some(&text[..size])
    }
    pub(super) fn keyword(&mut self, expected: &str) -> bool {
        let prior = self.text;
        if self
            .bare()
            .is_some_and(|s| s.eq_ignore_ascii_case(expected))
        {
            true
        } else {
            self.text = prior;
            false
        }
    }
    pub(super) fn identifier(&mut self) -> Option<String> {
        let (left, right) = match self.db {
            Dialect::SqlServer => ("[", ']'),
            Dialect::Mysql | Dialect::ClickHouse => ("`", '`'),
            _ => ("\"", '"'),
        };
        if self.take(left) {
            return self.quoted(right);
        }
        let name = self.bare()?;
        let first = name.as_bytes()[0];
        if !first.is_ascii_alphabetic() && first != b'_' {
            return None;
        }
        Some(
            if matches!(self.db, Dialect::Cassandra | Dialect::Postgres) {
                name.to_ascii_lowercase()
            } else {
                name.into()
            },
        )
    }
    pub(super) fn quoted(&mut self, quote: char) -> Option<String> {
        let mut out = String::new();
        loop {
            let (part, tail) = self.text.split_once(quote)?;
            out.push_str(part);
            if let Some(tail) = tail.strip_prefix(quote) {
                out.push(quote);
                self.text = tail;
            } else {
                self.text = tail;
                return Some(out);
            }
        }
    }
    pub(super) fn number(&mut self, decimal: bool) -> Option<String> {
        let sign = if self.take("-") { "-" } else { "" };
        let whole = self.bare()?;
        if !whole.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if !decimal || !self.text.starts_with('.') {
            let n = format!("{sign}{whole}").parse::<i64>().ok()?;
            return Some(n.to_string());
        }
        // Keep scale and significant digits intact. Exponents, expressions
        // and floating-point conversions are never used for fixed decimals.
        self.text = &self.text[1..];
        if !self.text.as_bytes().first()?.is_ascii_digit() {
            return None;
        }
        let fraction = self.bare()?;
        let (precision, scale) = match self.db {
            Dialect::Postgres => (1000, 1000),
            Dialect::Mysql => (65, 30),
            Dialect::SqlServer => (38, 38),
            _ => return None,
        };
        if whole.len() + fraction.len() > precision
            || fraction.len() > scale
            || !fraction.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        Some(format!("{sign}{whole}.{fraction}"))
    }
}
