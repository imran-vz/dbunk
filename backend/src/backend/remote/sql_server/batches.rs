//! GO is a client command. Split only standalone separators in selected editor
//! text, never generated SQL or a line inside a string, identifier or comment.
use super::{Client, Limits, Rows, MAX_RESULT_SETS};
use sqlparser::{
    dialect::MsSqlDialect,
    tokenizer::{Token, Tokenizer},
};

pub(in crate::backend::remote) fn split(sql: &str) -> Result<Vec<&str>, String> {
    let candidate = |line: &str| {
        line.split_whitespace()
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("go"))
    };
    if !sql.lines().any(candidate) {
        return Ok(vec![sql]);
    }
    let tokens = Tokenizer::new(&MsSqlDialect {}, sql)
        .tokenize_with_location()
        .map_err(|_| "Cannot identify SQL Server batch boundaries")?;
    let mut separators = tokens
        .iter()
        .filter_map(|token| {
            let Token::Word(word) = &token.token else {
                return None;
            };
            (word.quote_style.is_none() && word.value.eq_ignore_ascii_case("go"))
                .then_some(token.span.start.line as usize)
        })
        .peekable();
    let mut batches = Vec::new();
    let mut offset = 0;
    let mut start = 0;
    for (i, line) in sql.split_inclusive('\n').enumerate() {
        let end = offset + line.len();
        while separators.peek().is_some_and(|n| *n <= i) {
            separators.next();
        }
        if separators.peek() == Some(&(i + 1)) && candidate(line) {
            let separator = line.split_once("--").map_or(line, |(s, _)| s).trim();
            let mut parts = separator.split_whitespace().skip(1);
            let repeat = match parts.next() {
                None => 1,
                Some(count)
                    if count.bytes().all(|b| b.is_ascii_digit()) && parts.next().is_none() =>
                {
                    count.parse::<usize>().unwrap_or_default()
                }
                Some(_) => return Err("Use GO with an optional positive repeat count".into()),
            };
            if repeat == 0 || repeat > MAX_RESULT_SETS.saturating_sub(batches.len()) {
                return Err("Use 1 to 64 batches including GO repetitions".into());
            }
            let batch = &sql[start..offset];
            if !batch.trim().is_empty() {
                batches.extend(std::iter::repeat_n(batch, repeat));
            } else if repeat > 1 {
                return Err("GO requires a preceding batch to repeat".into());
            }
            start = end;
        }
        offset = end;
    }
    if !sql[start..].trim().is_empty() {
        batches.push(&sql[start..]);
    }
    if batches.is_empty() {
        return Err("Nothing to run".into());
    }
    if batches.len() > MAX_RESULT_SETS {
        return Err("Select at most 64 SQL Server batches".into());
    }
    Ok(batches)
}

impl Client {
    pub(in crate::backend::remote) async fn script(
        &mut self,
        sql: &str,
        mut limits: Limits,
    ) -> Result<Rows, String> {
        let batches = split(sql)?;
        let total = batches.len();
        let mut sets = Vec::new();
        for (index, batch) in batches.into_iter().enumerate() {
            if sets.len() >= MAX_RESULT_SETS || limits.max_rows == 0 || limits.max_bytes == 0 {
                return Err(format!(
                    "Result limit reached after {index} batches. Remaining batches were not sent."
                ));
            }
            let mut result = self.query(batch, limits).await.map_err(|error| {
                if total == 1 {
                    error
                } else {
                    format!(
                        "Batch {} of {total} failed. Earlier changes may have applied. {error}",
                        index + 1
                    )
                }
            })?;
            if total == 1 {
                return Ok(result);
            }
            if result.truncated
                || self.is_closed()
                || sets.len() + result.additional.len() >= MAX_RESULT_SETS
            {
                return Err(format!(
                    "Incomplete result for batch {} of {total}. Check the outcome before retrying.",
                    index + 1
                ));
            }
            let more = std::mem::take(&mut result.additional);
            for set in std::iter::once(result).chain(more) {
                limits.max_rows = limits.max_rows.saturating_sub(set.rows.len());
                limits.max_bytes = limits.max_bytes.saturating_sub(set.bytes);
                if !set.columns.is_empty() {
                    sets.push(set);
                }
            }
        }
        let mut sets = sets.into_iter();
        let mut first = sets.next().unwrap_or_default();
        first.additional = sets.collect();
        Ok(first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn go_separates_batches_only_outside_literals_comments_and_identifiers() {
        let text = "SELECT '🙂\nGO\nx';\r\ngO -- split\r\n/*\nGO\n*/ SELECT [a\nGO\nb];\nGO";
        assert_eq!(
            split(text).unwrap(),
            ["SELECT '🙂\nGO\nx';\r\n", "/*\nGO\n*/ SELECT [a\nGO\nb];\n"]
        );
        assert_eq!(
            split("SELECT 1\nGO 2 -- repeat\nSELECT 2").unwrap(),
            ["SELECT 1\n", "SELECT 1\n", "SELECT 2"]
        );
        for bad in ["0", "-1", "1 2", "65", "9999999999999999999999"] {
            assert!(split(&format!("SELECT 1\nGO {bad}")).is_err());
        }
        assert!(split("GO\n").is_err());
    }
}
