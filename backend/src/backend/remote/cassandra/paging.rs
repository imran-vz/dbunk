//! Paging states are opaque and valid only for the exact original CQL.
//! Keep them in the connected client, never in a document or saved profile.
use super::{PagingState, Rows};
use std::collections::VecDeque;
use std::future::Future;

const MAX_ENTRIES: usize = 256;
const MAX_BYTES: usize = 1024 * 1024;

struct Entry {
    sql: String,
    offset: u64,
    width: usize,
    state: PagingState,
}

impl Entry {
    fn bytes(&self) -> usize {
        self.sql.len() + self.state.as_bytes_slice().map_or(0, |bytes| bytes.len())
    }
}

#[derive(Default)]
pub(super) struct Cache(VecDeque<Entry>);

impl Cache {
    fn start(&self, sql: &str, offset: u64, width: usize) -> Result<PagingState, String> {
        if offset == 0 {
            return Ok(PagingState::start());
        }
        self.0
            .iter()
            .find(|entry| entry.sql == sql && entry.width == width && entry.offset == offset)
            .map(|entry| entry.state.clone())
            .ok_or_else(|| {
                "Cassandra page is no longer available. Reopen the table from the first page".into()
            })
    }

    /// A refreshed page replaces all subsequent positions for this statement.
    /// Never silently fall back to a different cursor after eviction.
    fn remember(
        &mut self,
        sql: &str,
        offset: u64,
        width: usize,
        next: Option<PagingState>,
    ) -> Result<(), String> {
        self.0
            .retain(|entry| entry.sql != sql || entry.width != width || entry.offset <= offset);
        let Some(state) = next else {
            return Ok(());
        };
        let entry = Entry {
            sql: sql.into(),
            offset: offset
                .checked_add(width as u64)
                .ok_or("Cassandra page offset overflow")?,
            width,
            state,
        };
        let mut bytes = entry.bytes();
        if bytes > MAX_BYTES {
            return Err("Cassandra returned an oversized paging state".into());
        }
        bytes += self.0.iter().map(Entry::bytes).sum::<usize>();
        while self.0.len() >= MAX_ENTRIES || bytes > MAX_BYTES {
            let Some(oldest) = self.0.pop_front() else {
                break;
            };
            bytes -= oldest.bytes();
        }
        self.0.push_back(entry);
        Ok(())
    }

    /// Fill the visible rows, then request exactly one extra row to prove
    /// there is another page. Save the token *before* the lookahead read so
    /// the row is the first row of the next page. Empty and short server
    /// pages may precede more data, especially around tombstones.
    pub(super) async fn read<
        F: Future<Output = Result<(Rows, Option<PagingState>), String>> + Send,
    >(
        &mut self,
        sql: &str,
        offset: u64,
        limit: usize,
        mut fetch: impl FnMut(PagingState, i32, Rows) -> F,
    ) -> Result<Rows, String> {
        if !(2..=crate::backend::clickhouse::BROWSE_PAGE_ROWS).contains(&limit) {
            return Err("Cassandra browsing requires a page and one lookahead row".into());
        }
        let width = limit - 1;
        let mut state = self.start(sql, offset, width)?;
        let mut rows = Rows::default();
        let mut empty_pages = 0;
        let next = loop {
            let before = rows.rows.len();
            let size = (width - before).max(1);
            let following;
            (rows, following) = fetch(state.clone(), size as i32, rows).await?;
            if rows.truncated {
                return Ok(rows);
            }
            let received = rows
                .rows
                .len()
                .checked_sub(before)
                .ok_or("Inconsistent Cassandra page")?;
            if received > size {
                return Err("Cassandra returned more rows than the requested page size".into());
            }
            if rows.rows.len() == limit {
                break Some(state);
            }
            let Some(cursor) = following else {
                break None;
            };
            empty_pages = if received == 0 { empty_pages + 1 } else { 0 };
            if empty_pages > 32 || cursor == state {
                return Err("Cassandra paging stopped before making progress".into());
            }
            state = cursor;
        };
        self.remember(sql, offset, width, next)?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(n: u8) -> PagingState {
        PagingState::new_from_raw_bytes(vec![n])
    }

    #[tokio::test]
    async fn short_and_empty_pages_do_not_skip_the_lookahead_row() {
        let mut cache = Cache::default();
        let mut calls = Vec::new();
        // Six records. Each protocol page carries at most two, and one
        // intermediate page is empty even though more records follow.
        let mut fetch = |state: PagingState, size: i32, mut rows: Rows| {
            let start = state.as_bytes_slice().map_or(0, |bytes| bytes[0]);
            calls.push((start, size));
            if start == 3 {
                return std::future::ready(Ok((rows, Some(token(33)))));
            }
            let first = if start == 33 { 3 } else { start };
            let end = (first + size.min(2) as u8).min(6);
            for i in first..end {
                rows.rows.push(vec![Some(i.to_string())]);
            }
            std::future::ready(Ok((rows, (end < 6).then(|| token(end)))))
        };
        let first = cache.read("a", 0, 4, &mut fetch).await.unwrap();
        let second = cache.read("a", 3, 4, &mut fetch).await.unwrap();
        assert_eq!(first.rows[3], second.rows[0]);
        assert_eq!(second.rows.len(), 3);
        assert!(cache.start("a", 6, 3).is_err());
        assert!(cache.start("b", 3, 3).is_err());
        assert!(cache.start("a", 3, 2).is_err());
        assert_eq!(calls, [(0, 3), (2, 1), (3, 1), (33, 1), (33, 3), (5, 1)]);
    }

    #[test]
    fn previous_pages_survive_but_restarting_and_eviction_invalidate_stale_positions() {
        let mut cache = Cache::default();
        cache.remember("a", 0, 10, Some(token(1))).unwrap();
        cache.remember("a", 10, 10, Some(token(2))).unwrap();
        assert_eq!(cache.start("a", 10, 10).unwrap(), token(1));
        cache.remember("a", 0, 10, Some(token(3))).unwrap();
        assert_eq!(cache.start("a", 10, 10).unwrap(), token(3));
        assert!(cache.start("a", 20, 10).is_err());
        let large = PagingState::new_from_raw_bytes(vec![1u8; MAX_BYTES - 1]);
        cache.remember("b", 0, 10, Some(large)).unwrap();
        assert!(cache.start("a", 10, 10).is_err());
        for offset in 0..=MAX_ENTRIES as u64 {
            cache
                .remember("a", offset * 10, 10, Some(token(1)))
                .unwrap();
        }
        assert!(cache.start("a", 10, 10).is_err());
        assert_eq!(cache.0.len(), MAX_ENTRIES);
    }
}
