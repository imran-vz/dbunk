//! Opaque continuation for one collection and one session. Hold positions,
//! never the values from older pages. Scan cursors are not item offsets.
use super::*;
use std::sync::Arc;

#[derive(Clone, PartialEq)]
pub struct RedisKeyPage {
    pub(super) epoch: uuid::Uuid,
    pub(super) db: u8,
    pub(super) key: Arc<[u8]>,
    pub(super) kind: String,
    pub(super) position: Position,
}

impl std::fmt::Debug for RedisKeyPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisKeyPage")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

#[derive(Default, Clone, PartialEq)]
pub(super) struct Position {
    pub(super) offset: usize,
    pub(super) cursor: Option<String>,
    skip: usize,
}

impl Position {
    pub(super) fn rank(&self) -> Result<i64, String> {
        i64::try_from(self.offset)
            .ok()
            .filter(|n| *n <= i64::MAX - i64::from(REDIS_INSPECT_ITEMS))
            .ok_or_else(|| "Redis collection offset is too large".to_owned())
    }

    pub(super) fn string(&self, bytes: &mut Vec<u8>) -> Option<Self> {
        let limit = REDIS_INSPECT_STRING_BYTES as usize;
        if bytes.len() <= limit {
            return None;
        }
        bytes.truncate(limit);
        // Don't turn valid UTF-8 into two binary previews at a page edge.
        if let Err(error) = std::str::from_utf8(bytes) {
            if error.error_len().is_none() {
                bytes.truncate(error.valid_up_to());
            }
        }
        Some(Self {
            offset: self.offset + bytes.len(),
            ..Default::default()
        })
    }

    pub(super) fn range<T, R>(
        &self,
        raw: Vec<T>,
        budget: &mut Budget,
        convert: impl Fn(T, &mut Budget) -> R,
    ) -> (Vec<R>, Option<Self>) {
        let items = raw.len();
        let rows = collect(raw, 0, budget, convert);
        let next = (rows.len() < items).then(|| Self {
            offset: self.offset.saturating_add(rows.len()),
            ..Default::default()
        });
        (rows, next)
    }

    pub(super) fn scan<T, R>(
        &self,
        raw: Vec<T>,
        next_cursor: Option<String>,
        budget: &mut Budget,
        convert: impl Fn(T, &mut Budget) -> R,
    ) -> Result<(Vec<R>, Option<Self>), String> {
        // COUNT is a hint. A compact hash can arrive as a single batch of
        // hundreds of fields. Revisit that cursor until its suffix is read.
        let items = raw.len();
        if self.skip > items {
            return Err("The collection changed. Refresh the key".into());
        }
        let rows = collect(raw, self.skip, budget, convert);
        let consumed = self.skip + rows.len();
        let offset = self.offset.saturating_add(rows.len());
        let next = if consumed < items {
            Some(Self {
                offset,
                cursor: self.cursor.clone(),
                skip: consumed,
            })
        } else if let Some(cursor) = next_cursor {
            let cursor = cursor
                .parse::<u64>()
                .map_err(|_| "Invalid Redis scan cursor")?;
            (cursor != 0).then(|| Self {
                offset,
                cursor: Some(cursor.to_string()),
                skip: 0,
            })
        } else {
            None
        };
        Ok((rows, next))
    }
}

// A row straddling the byte budget starts the next page. One oversized row
// gets a read-only prefix on its own page so the cursor still advances.
fn collect<T, R>(
    raw: Vec<T>,
    skip: usize,
    budget: &mut Budget,
    convert: impl Fn(T, &mut Budget) -> R,
) -> Vec<R> {
    let mut rows = Vec::new();
    for item in raw
        .into_iter()
        .skip(skip)
        .take(REDIS_INSPECT_ITEMS as usize)
    {
        let row = convert(item, budget);
        if budget.truncated {
            if rows.is_empty() {
                rows.push(row);
            } else {
                budget.truncated = false;
            }
            break;
        }
        rows.push(row);
        if budget.nodes == 0 || budget.bytes == 0 {
            break;
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_scan_finishes_a_batch_before_advancing_the_cursor() {
        let batch = || (0..405).collect::<Vec<usize>>();
        let mut pos = Position::default();
        let mut values = Vec::new();
        for size in [200, 200, 5] {
            assert_eq!(pos.cursor, None);
            let (page, next) = pos
                .scan(batch(), Some("73".into()), &mut Budget::default(), |i, _| i)
                .unwrap();
            assert_eq!(page.len(), size);
            values.extend(page);
            pos = next.unwrap();
        }
        assert_eq!(values, batch());
        assert_eq!(pos.cursor.as_deref(), Some("73"));
        assert_eq!(pos.skip, 0);
    }

    #[test]
    fn byte_limits_defer_a_partial_value_and_progress_on_oversize_values() {
        let mut pos = Position::default();
        for (value, cut) in [("abc", false), ("defg…", true), ("x", false)] {
            let mut budget = Budget {
                bytes: 4,
                ..Default::default()
            };
            let (rows, next) = pos.range(
                vec!["abc", "defgh", "x"][pos.offset..].to_vec(),
                &mut budget,
                |s, b| cut_text(s.to_string(), b),
            );
            assert_eq!(rows, [value]);
            assert_eq!(budget.truncated, cut);
            if value == "x" {
                assert!(next.is_none());
            } else {
                pos = next.unwrap();
            }
        }
    }
}
