//! Bounded ClickHouse HTTP reads for native sessions (Plan 031 step 4).
//!
//! [`super::run_query`] buffers the whole `JSONCompact` body with no deadline.
//! Native documents instead stream `JSONCompactEachRowWithNamesAndTypes`, one
//! JSON array per line, and stop reading at a row cap, a byte cap or a
//! deadline. Stopping drops the HTTP connection; nothing is retried.
//!
//! Generated exports use escaped TSV with a leading NULL on each row.
//! This preserves non-finite numbers without forcing a format setting
//! on read-only accounts. Limits are enforced by this client.

mod fields;

use std::time::{Duration, Instant};

use serde::Serialize;

use crate::StoredConnection;

/// Client-side bounds for one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub max_rows: usize,
    pub max_bytes: usize,
    pub timeout: Duration,
}

/// Why a result stopped before the server finished sending it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ClickHouseTruncation {
    Rows,
    Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClickHouseColumn {
    pub name: String,
    /// ClickHouse type name, e.g. `Nullable(String)`; empty when unknown.
    pub type_name: String,
}

/// One bounded result. Cells are `None` for SQL `NULL`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClickHouseRows {
    pub columns: Vec<ClickHouseColumn>,
    pub rows: Vec<Vec<Option<String>>>,
    pub truncated: Option<ClickHouseTruncation>,
    pub runtime_ms: u64,
    /// From `X-ClickHouse-Summary` when the server reports writes.
    pub written_rows: Option<u64>,
    /// Set on a table-browse page that has no stable order (no chosen sort
    /// and no sorting key): offset pages may repeat or skip rows.
    pub approximate_order: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ClickHouseErrorKind {
    /// The endpoint could not be reached or the connection dropped. The
    /// session is no longer trusted; reconnecting is an explicit user action.
    Lost,
    Timeout,
    /// ClickHouse answered with an exception.
    Server,
    /// Refused before any request: closed session, policy, invalid input.
    Refused,
    /// The response could not be decoded.
    Protocol,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClickHouseError {
    pub kind: ClickHouseErrorKind,
    pub message: String,
}

impl ClickHouseError {
    pub(crate) fn new(kind: ClickHouseErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
    pub(crate) fn refused(message: impl Into<String>) -> Self {
        Self::new(ClickHouseErrorKind::Refused, message)
    }
}

impl std::fmt::Display for ClickHouseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Longest server error body kept for display.
const ERROR_BODY_LIMIT: usize = 16 * 1024;
const FORMAT: &str = "JSONCompactEachRowWithNamesAndTypes";

fn transport(error: reqwest::Error) -> ClickHouseError {
    // `without_url` keeps hosts and query ids out of the message; credentials
    // travel in a header and never appear in either.
    if error.is_timeout() {
        return ClickHouseError::new(ClickHouseErrorKind::Timeout, "ClickHouse request timed out");
    }
    ClickHouseError::new(
        ClickHouseErrorKind::Lost,
        format!("ClickHouse connection failed: {}", error.without_url()),
    )
}

/// Bounded, generated catalog or browse statement. Editor-only settings do
/// not affect metadata, the safety controls or cancellation.
pub(crate) async fn run(
    driver: &super::driver::Driver,
    query: &str,
    query_id: Option<&super::driver::RequestId>,
    limits: Limits,
) -> Result<ClickHouseRows, ClickHouseError> {
    driver.run(query, query_id, limits, false).await
}

fn request_url(
    connection: &StoredConnection,
    query_id: Option<&str>,
    user: bool,
    session: Option<(&str, bool)>,
) -> Result<reqwest::Url, ClickHouseError> {
    let ch = super::as_ch(connection).map_err(ClickHouseError::refused)?;
    let mut url = super::url(connection).map_err(ClickHouseError::refused)?;
    let pairs = url
        .query_pairs()
        .filter(|(key, _)| match key.as_ref() {
            "default_format" => false,
            "database" => !matches!(session, Some((_, true))),
            _ => user,
        })
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    {
        let mut query_pairs = url.query_pairs_mut();
        query_pairs.clear();
        query_pairs.extend_pairs(pairs);
        query_pairs.append_pair("default_format", FORMAT);
        if super::settings::compression(ch) == "gzip" {
            query_pairs.append_pair("enable_http_compression", "1");
        }
        if let Some(id) = query_id {
            query_pairs.append_pair("query_id", id);
        }
        if let Some((id, established)) = session {
            query_pairs.append_pair("session_id", id);
            if established {
                query_pairs.append_pair("session_check", "1");
            }
        }
        if user {
            for (key, value) in super::settings::parse(ch.options.clickhouse_settings.as_deref())
                .map_err(ClickHouseError::refused)?
            {
                query_pairs.append_pair(key, value);
            }
        }
    }
    Ok(url)
}

pub(super) async fn http(
    connection: &StoredConnection,
    query: &str,
    query_id: Option<&str>,
    limits: Limits,
    user: bool,
    session: Option<(&str, bool)>,
    output: &mut super::driver::Output,
) -> Result<ClickHouseRows, ClickHouseError> {
    let ch = super::as_ch(connection).map_err(ClickHouseError::refused)?;
    let url = request_url(connection, query_id, user, session)?;
    let started = Instant::now();
    let setup = ch
        .options
        .clickhouse_connect_timeout_ms
        .map(super::driver::millis)
        .unwrap_or(limits.timeout)
        .min(limits.timeout);
    let request = tokio::time::timeout(setup, super::http::request(ch, url))
        .await
        .map_err(|_| {
            ClickHouseError::new(
                ClickHouseErrorKind::Timeout,
                "Loading ClickHouse TLS files timed out",
            )
        })?
        .map_err(ClickHouseError::refused)?
        .timeout(limits.timeout.saturating_sub(started.elapsed()));
    let sql = if output.streaming() {
        // Only driver-generated SELECTs reach this path. The leading NULL
        // validates the server's null marker and detects late error lines,
        // including in a single text column.
        let select = query
            .strip_prefix("SELECT ")
            .ok_or_else(|| ClickHouseError::refused("Invalid ClickHouse export statement"))?;
        format!("SELECT NULL, {select} FORMAT TabSeparatedWithNamesAndTypes")
    } else {
        query.to_owned()
    };
    let request = if super::settings::compression(ch) == "gzip" {
        use std::io::Write;
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let bytes = gzip
            .write_all(sql.as_bytes())
            .and_then(|()| gzip.finish())
            .map_err(|_| ClickHouseError::refused("Could not compress ClickHouse HTTP request"))?;
        request
            .header(reqwest::header::CONTENT_ENCODING, "gzip")
            .body(bytes)
    } else {
        request.body(sql)
    };
    let mut response = request.send().await.map_err(transport)?;
    let status = response.status();
    let written_rows = response
        .headers()
        .get("x-clickhouse-summary")
        .and_then(|value| value.to_str().ok())
        .and_then(written_rows);
    if !status.is_success() {
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport)? {
            body.extend_from_slice(&chunk);
            if body.len() >= ERROR_BODY_LIMIT {
                body.truncate(ERROR_BODY_LIMIT);
                break;
            }
        }
        let text = String::from_utf8_lossy(&body).trim().to_string();
        if session.is_some()
            && (text.contains("SESSION_NOT_FOUND") || text.contains("SESSION_IS_LOCKED"))
        {
            return Err(ClickHouseError::new(
                ClickHouseErrorKind::Lost,
                "The ClickHouse HTTP session has expired or is busy. Reconnect to continue",
            ));
        }
        return Err(ClickHouseError::new(
            ClickHouseErrorKind::Server,
            if text.is_empty() {
                format!("ClickHouse returned HTTP {status}")
            } else {
                text
            },
        ));
    }
    let mut reader = RowReader::new(limits);
    reader.transfer = output.streaming();
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        if output.streaming() {
            for piece in chunk.chunks(16 * 1024) {
                if reader.push(piece)? == Flow::Stop || reader.stage == Stage::Text {
                    return Err(ClickHouseError::new(
                        ClickHouseErrorKind::Protocol,
                        "Invalid or oversized ClickHouse export response",
                    ));
                }
                if reader.stage == Stage::Rows
                    && (reader.result.rows.len() >= 128 || reader.consumed >= 1024 * 1024)
                {
                    output.flush(&mut reader.result).await?;
                    reader.consumed = 0;
                    reader.row_bytes = 0;
                }
            }
        } else if reader.push(&chunk)? == Flow::Stop {
            break;
        }
    }
    if output.streaming()
        && (reader.stage != Stage::Rows
            || !reader.pending.is_empty()
            || reader.result.columns.iter().any(|c| c.type_name.is_empty()))
    {
        return Err(ClickHouseError::new(
            ClickHouseErrorKind::Protocol,
            "Incomplete ClickHouse table export",
        ));
    }
    let mut rows = reader.finish()?;
    output.flush(&mut rows).await?;
    rows.runtime_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    rows.written_rows = written_rows;
    Ok(rows)
}

fn written_rows(summary: &str) -> Option<u64> {
    let value: serde_json::Value = serde_json::from_str(summary).ok()?;
    let written = value.get("written_rows")?;
    let count = written
        .as_u64()
        .or_else(|| written.as_str().and_then(|text| text.parse().ok()))?;
    (count > 0).then_some(count)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flow {
    Continue,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Names,
    Types,
    Rows,
    /// The statement chose its own `FORMAT`; lines are shown verbatim.
    Text,
}

/// Incremental line decoder. Pure, so the bounds are unit-tested without a
/// server.
pub(crate) struct RowReader {
    limits: Limits,
    stage: Stage,
    transfer: bool,
    pending: Vec<u8>,
    /// Bytes of `pending` already known to hold no newline, so a long line
    /// split across many chunks is scanned once, not once per chunk.
    scanned: usize,
    consumed: usize,
    // Small cells can have far more retained storage than wire bytes.
    row_bytes: usize,
    result: ClickHouseRows,
    done: bool,
}

impl RowReader {
    pub(crate) fn new(limits: Limits) -> Self {
        Self {
            limits,
            stage: Stage::Names,
            transfer: false,
            pending: Vec::new(),
            scanned: 0,
            consumed: 0,
            row_bytes: 0,
            result: ClickHouseRows::default(),
            done: false,
        }
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<Flow, ClickHouseError> {
        if self.done {
            return Ok(Flow::Stop);
        }
        self.pending.extend_from_slice(chunk);
        let mut start = 0;
        let mut search = self.scanned;
        while let Some(offset) = self.pending[search..].iter().position(|&b| b == b'\n') {
            let end = search + offset;
            if self.consumed + end + 1 > self.limits.max_bytes {
                return Ok(self.stop(ClickHouseTruncation::Bytes));
            }
            let line = std::mem::take(&mut self.pending);
            let flow = self.line(&line[start..end]);
            self.pending = line;
            if flow? == Flow::Stop {
                return Ok(Flow::Stop);
            }
            start = end + 1;
            search = start;
        }
        self.consumed += start;
        self.pending.drain(..start);
        self.scanned = self.pending.len();
        if self.consumed + self.pending.len() > self.limits.max_bytes {
            return Ok(self.stop(ClickHouseTruncation::Bytes));
        }
        Ok(Flow::Continue)
    }

    pub(crate) fn finish(mut self) -> Result<ClickHouseRows, ClickHouseError> {
        if !self.done && !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            self.line(&line)?;
        }
        Ok(self.result)
    }

    fn stop(&mut self, reason: ClickHouseTruncation) -> Flow {
        self.done = true;
        self.result.truncated = Some(reason);
        self.pending.clear();
        self.scanned = 0;
        Flow::Stop
    }

    fn line(&mut self, raw: &[u8]) -> Result<Flow, ClickHouseError> {
        if self.transfer {
            let values = fields::transfer(raw, self.stage, &self.result.columns)?;
            return self.values(values);
        }
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        if raw.iter().all(u8::is_ascii_whitespace) && self.stage != Stage::Text {
            return Ok(Flow::Continue);
        }
        let parsed = (self.stage != Stage::Text)
            .then(|| serde_json::from_slice::<fields::Fields>(raw).ok())
            .flatten();
        let Some(fields::Fields(values)) = parsed else {
            let text = String::from_utf8_lossy(raw);
            if text.contains("DB::Exception") || text.trim_start().starts_with("Code:") {
                return Err(ClickHouseError::new(
                    ClickHouseErrorKind::Server,
                    text.trim().to_string(),
                ));
            }
            return match self.stage {
                Stage::Names | Stage::Text => {
                    if self.stage == Stage::Names {
                        self.stage = Stage::Text;
                        self.result.columns = vec![ClickHouseColumn {
                            name: "result".into(),
                            type_name: String::new(),
                        }];
                    }
                    self.row(vec![Some(text.into_owned())])
                }
                Stage::Types | Stage::Rows => Err(ClickHouseError::new(
                    ClickHouseErrorKind::Protocol,
                    "ClickHouse sent a row that is not valid JSON",
                )),
            };
        };
        self.values(values)
    }

    fn values(&mut self, values: Vec<Option<String>>) -> Result<Flow, ClickHouseError> {
        if values.len() > fields::MAX_WIDTH
            || (self.stage != Stage::Names && values.len() != self.result.columns.len())
        {
            return Err(ClickHouseError::new(
                ClickHouseErrorKind::Protocol,
                "Invalid or inconsistent ClickHouse HTTP column count",
            ));
        }
        match self.stage {
            Stage::Names => {
                self.result.columns = values
                    .into_iter()
                    .map(|value| ClickHouseColumn {
                        name: value.unwrap_or_default(),
                        type_name: String::new(),
                    })
                    .collect();
                self.stage = Stage::Types;
                Ok(Flow::Continue)
            }
            Stage::Types => {
                for (column, value) in self.result.columns.iter_mut().zip(values) {
                    column.type_name = value.unwrap_or_default();
                }
                self.stage = Stage::Rows;
                Ok(Flow::Continue)
            }
            Stage::Rows => self.row(values),
            Stage::Text => unreachable!("text lines never parse as rows"),
        }
    }

    fn row(&mut self, row: Vec<Option<String>>) -> Result<Flow, ClickHouseError> {
        if self.result.rows.len() >= self.limits.max_rows {
            return Ok(self.stop(ClickHouseTruncation::Rows));
        }
        let retained = std::mem::size_of_val(&row)
            + row.capacity() * std::mem::size_of::<Option<String>>()
            + row.iter().flatten().map(String::capacity).sum::<usize>();
        self.row_bytes = self.row_bytes.saturating_add(retained);
        if self.row_bytes > self.limits.max_bytes {
            return Ok(self.stop(ClickHouseTruncation::Bytes));
        }
        self.result.rows.push(row);
        Ok(Flow::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(max_rows: usize, max_bytes: usize) -> Limits {
        Limits {
            max_rows,
            max_bytes,
            timeout: Duration::from_secs(1),
        }
    }

    fn read(chunks: &[&[u8]], limits: Limits) -> Result<ClickHouseRows, ClickHouseError> {
        let mut reader = RowReader::new(limits);
        for chunk in chunks {
            if reader.push(chunk)? == Flow::Stop {
                break;
            }
        }
        reader.finish()
    }

    #[test]
    fn transfer_preserves_escaped_text_null_and_nested_fields_across_chunks() {
        let mut reader = RowReader::new(limits(8, 4096));
        reader.transfer = true;
        let wire = b"NULL\ta\\tb\tb\tc\nNullable(Nothing)\tNullable(String)\tString\tArray(String)\n\\N\t\\N\t\t['a\\tb']\n\\N\t\\\\N\t\\'\\n\\t\\0\t[]\n";
        for piece in wire.chunks(3) {
            reader.push(piece).unwrap();
        }
        assert_eq!(reader.result.columns[0].name, "a\tb");
        assert_eq!(
            reader.result.rows[0],
            [None, Some("".into()), Some("['a\\tb']".into())]
        );
        assert_eq!(
            reader.result.rows[1],
            [
                Some("\\N".into()),
                Some("'\n\t\0".into()),
                Some("[]".into())
            ]
        );
        assert!(reader
            .push(b"Code: 99. DB::Exception: lost connection\n")
            .is_err());
    }

    #[test]
    fn transport_options_apply_to_generated_requests_without_overriding_server_settings() {
        let record:StoredConnection=serde_json::from_value(serde_json::json!({
            "engine":"ClickHouse","id":"h","name":"h","role":"","host":"db.local","port":8123,"user":"u","password":"","database":"events",
            "options":{"clickhouseCompression":"GZIP","clickhouseSettings":"connect_timeout=4","clickhouseConnectTimeoutMs":2500,"clickhouseQueryTimeoutMs":3500,"clickhouseBrowseTimeoutMs":1200}
        })).unwrap();
        let driver = crate::clickhouse::driver::Driver::new(record.clone()).unwrap();
        assert_eq!(
            driver.browse_timeout(Duration::from_secs(5)),
            Duration::from_millis(1200)
        );
        assert_eq!(
            driver.query_timeout(Duration::from_secs(5)),
            Duration::from_millis(3500)
        );
        for editor in [true, false] {
            let url = request_url(&record, None, editor, None).unwrap();
            let pairs = url
                .query_pairs()
                .collect::<std::collections::BTreeMap<_, _>>();
            assert_eq!(pairs["enable_http_compression"], "1");
            assert_eq!(pairs.contains_key("connect_timeout"), editor);
            assert!(!url.as_str().contains("2500"));
        }
    }

    #[test]
    fn http_session_checks_existing_state_without_overwriting_use_or_leaking_editor_settings() {
        let record=serde_json::from_value(serde_json::json!({
            "engine":"ClickHouse","id":"h","name":"h","role":"","host":"db.local","port":8123,"user":"u","password":"","database":"events",
            "options":{"clickhouseSettings":"join_use_nulls=1,session_timezone=Etc/GMT+5,prefer_column_name_to_alias=TrUe,join_algorithm='direct,hash'","maxThreads":3}
        })).unwrap();
        let pairs = |user, session| {
            request_url(&record, None, user, session)
                .unwrap()
                .query_pairs()
                .into_owned()
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let initial = pairs(true, Some(("session", false)));
        assert_eq!(initial["database"], "events");
        assert_eq!(initial["join_use_nulls"], "1");
        assert_eq!(initial["prefer_column_name_to_alias"], "1");
        assert_eq!(initial["join_algorithm"], "direct,hash");
        assert_eq!(initial["session_timezone"], "Etc/GMT+5");
        assert_eq!(initial["max_threads"], "3");
        assert!(!initial.contains_key("session_check"));
        let later = pairs(false, Some(("session", true)));
        assert_eq!(later["session_id"], "session");
        assert_eq!(later["session_check"], "1");
        for key in [
            "database",
            "join_use_nulls",
            "max_threads",
            "join_algorithm",
            "prefer_column_name_to_alias",
            "session_timezone",
        ] {
            assert!(!later.contains_key(key));
        }
        assert!(!pairs(false, None).contains_key("session_id"));
    }

    #[test]
    fn decodes_names_types_and_nulls_across_split_chunks() {
        let rows = read(
            &[
                b"[\"id\",\"name\",\"tags\"]\n[\"UInt64\",\"Nullable(Str",
                b"ing)\",\"Array(String)\"]\n[\"1\",null,[\"a\"]]\n[2,\"x\",[]]",
            ],
            limits(10, 1 << 20),
        )
        .unwrap();
        assert_eq!(rows.columns[1].name, "name");
        assert_eq!(rows.columns[1].type_name, "Nullable(String)");
        assert_eq!(
            rows.rows,
            vec![
                vec![Some("1".into()), None, Some("[\"a\"]".into())],
                vec![Some("2".into()), Some("x".into()), Some("[]".into())],
            ]
        );
        assert_eq!(rows.truncated, None);
    }

    #[test]
    fn row_cap_stops_reading_and_marks_truncation() {
        let mut body = b"[\"n\"]\n[\"UInt8\"]\n".to_vec();
        for n in 0..10 {
            body.extend_from_slice(format!("[{n}]\n").as_bytes());
        }
        let rows = read(&[&body], limits(3, 1 << 20)).unwrap();
        assert_eq!(rows.rows.len(), 3);
        assert_eq!(rows.truncated, Some(ClickHouseTruncation::Rows));
        // Exactly the cap is not a truncation.
        let exact = read(&[b"[\"n\"]\n[\"UInt8\"]\n[1]\n[2]\n"], limits(2, 1 << 20)).unwrap();
        assert_eq!(exact.rows.len(), 2);
        assert_eq!(exact.truncated, None);
    }

    #[test]
    fn byte_cap_holds_even_without_a_newline() {
        let header = b"[\"s\"]\n[\"String\"]\n[\"short\"]\n";
        let huge = vec![b'x'; 4096];
        let rows = read(&[header, b"[\"", &huge, &huge], limits(100, 1024)).unwrap();
        assert_eq!(rows.rows, vec![vec![Some("short".into())]]);
        assert_eq!(rows.truncated, Some(ClickHouseTruncation::Bytes));
    }

    #[test]
    fn a_line_split_across_many_chunks_is_scanned_once() {
        let value = "v".repeat(5_000);
        let body = format!("[\"s\"]\n[\"String\"]\n[\"{value}\"]\n[\"tail\"]\n");
        let mut reader = RowReader::new(limits(10, 1 << 20));
        for byte in body.as_bytes() {
            assert_eq!(
                reader.push(std::slice::from_ref(byte)).unwrap(),
                Flow::Continue
            );
            // Everything still pending was already searched for a newline.
            assert_eq!(reader.scanned, reader.pending.len());
        }
        let rows = reader.finish().unwrap();
        assert_eq!(
            rows.rows,
            vec![vec![Some(value)], vec![Some("tail".into())]]
        );
        assert_eq!(rows.truncated, None);

        // Uneven chunks that end mid-line and mid-newline-run still decode.
        let mut reader = RowReader::new(limits(10, 1 << 20));
        for chunk in body.as_bytes().chunks(7) {
            reader.push(chunk).unwrap();
        }
        assert_eq!(reader.finish().unwrap().rows.len(), 2);
    }

    #[test]
    fn exceptions_in_the_stream_are_server_errors() {
        let error = read(
            &[b"[\"n\"]\n[\"UInt8\"]\n[1]\nCode: 395. DB::Exception: boom\n"],
            limits(10, 1 << 20),
        )
        .unwrap_err();
        assert_eq!(error.kind, ClickHouseErrorKind::Server);
        assert!(error.message.contains("boom"));
    }

    #[test]
    fn explicit_formats_and_empty_bodies_are_kept_verbatim() {
        let text = read(&[b"a,b\n1,2\n"], limits(10, 1 << 20)).unwrap();
        assert_eq!(text.columns[0].name, "result");
        assert_eq!(
            text.rows,
            vec![vec![Some("a,b".into())], vec![Some("1,2".into())]]
        );
        let empty = read(&[], limits(10, 1 << 20)).unwrap();
        assert!(empty.columns.is_empty() && empty.rows.is_empty());
    }

    #[test]
    fn summary_reports_only_positive_writes() {
        assert_eq!(written_rows(r#"{"written_rows":"12"}"#), Some(12));
        assert_eq!(written_rows(r#"{"written_rows":"0"}"#), None);
        assert_eq!(written_rows("nope"), None);
    }

    #[test]
    fn keeps_numeric_tokens_and_duplicate_map_entries_across_chunks() {
        let wide = "115792089237316195423570985008687907853269984665640564039457584007913129639935";
        let decimal = "12345678901234567890123456789.123456700";
        let nested = format!(r#"{{"z":[{wide}],"z":{decimal},"a":-0.00}}"#);
        let body = format!(
            "[\"u\",\"price\",\"map\",\"text\"]\n[\"UInt256\",\"Decimal(38,9)\",\"Map(String,JSON)\",\"String\"]\n[{wide},{decimal},{nested},\"null\"]\n"
        );
        let chunks = body.as_bytes().chunks(13).collect::<Vec<_>>();
        let rows = read(&chunks, limits(10, 4096)).unwrap();
        assert_eq!(
            rows.rows[0],
            [
                Some(wide.into()),
                Some(decimal.into()),
                Some(nested),
                Some("null".into())
            ]
        );
    }

    #[test]
    fn malformed_widths_cannot_be_used_as_a_complete_page() {
        for bytes in [
            &b"[\"n\"]\n[\"UInt8\",\"String\"]\n"[..],
            &b"[\"n\"]\n[\"UInt8\"]\n[1,2]\n"[..],
        ] {
            assert_eq!(
                read(&[bytes], limits(10, 4096)).unwrap_err().kind,
                ClickHouseErrorKind::Protocol
            );
        }
    }
}
