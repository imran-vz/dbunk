//! Per-key inspection — metadata + per-type value fetchers.
//!
//! The frontend's `KeyInspectorTab` pipelines `fetch_key_metadata`
//! (TTL + encoding + size + element count) with a type-specific
//! `fetch_*` call (`fetch_string`, `fetch_hash`, etc.). Each fetcher
//! returns paginated data where applicable; the inspector's
//! preliminary count drives full-fetch vs SCAN-mode selection (Q15).

use redis::AsyncCommands;
use serde::{Deserialize, Serialize};

use crate::redis::connection;
use crate::redis::value::{self, SerializedValue};
use crate::RedisStoredConnection;

pub(crate) mod modules;

// ---------------------------------------------------------------------------
// Metadata
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyPayload<K = String> {
    pub connection_id: String,
    pub key: K,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyMetadata {
    /// Built-in or module type name, or `none` when the key doesn't exist.
    pub r#type: String,
    /// Seconds until expiry. `-1` = no expiry; `-2` = key missing.
    pub ttl_seconds: i64,
    /// Internal Redis encoding (`embstr`/`raw`/`listpack`/etc.).
    /// `None` when `OBJECT ENCODING` errors (managed Redis sometimes
    /// blocks `OBJECT`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
    /// Element count for collections / string length in bytes for
    /// strings. `None` when not applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub element_count: Option<u64>,
    /// `MEMORY USAGE` result in bytes. Gated for large keys by the
    /// frontend — `None` when not measured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
}

pub async fn fetch_key_metadata(
    connection: &RedisStoredConnection,
    payload: &KeyPayload,
) -> Result<KeyMetadata, String> {
    let mut conn = connection::manager_for(connection).await?;
    fetch_key_metadata_on(&mut conn, payload).await
}

/// [`fetch_key_metadata`] on a caller-owned connection (the native session).
pub async fn fetch_key_metadata_on<C: redis::aio::ConnectionLike + Send>(
    conn: &mut C,
    payload: &KeyPayload<impl AsRef<[u8]> + Sync>,
) -> Result<KeyMetadata, String> {
    let key_type: String = conn
        .key_type(payload.key.as_ref())
        .await
        .map_err(connection::redis_err)?;
    let ttl: i64 = redis::cmd("TTL")
        .arg(payload.key.as_ref())
        .query_async(&mut *conn)
        .await
        .map_err(connection::redis_err)?;
    let encoding: Option<String> = redis::cmd("OBJECT")
        .arg("ENCODING")
        .arg(payload.key.as_ref())
        .query_async(&mut *conn)
        .await
        .ok();

    let element_count = match key_type.as_str() {
        "string" => redis::cmd("STRLEN")
            .arg(payload.key.as_ref())
            .query_async::<i64>(&mut *conn)
            .await
            .ok()
            .map(|n| n.max(0) as u64),
        "hash" => conn
            .hlen::<_, i64>(payload.key.as_ref())
            .await
            .ok()
            .map(|n| n as u64),
        "list" => conn
            .llen::<_, i64>(payload.key.as_ref())
            .await
            .ok()
            .map(|n| n as u64),
        "set" => conn
            .scard::<_, i64>(payload.key.as_ref())
            .await
            .ok()
            .map(|n| n as u64),
        "zset" => conn
            .zcard::<_, i64>(payload.key.as_ref())
            .await
            .ok()
            .map(|n| n as u64),
        "stream" => redis::cmd("XLEN")
            .arg(payload.key.as_ref())
            .query_async::<i64>(&mut *conn)
            .await
            .ok()
            .map(|n| n.max(0) as u64),
        _ => None,
    };

    Ok(KeyMetadata {
        r#type: key_type,
        ttl_seconds: ttl,
        encoding,
        element_count,
        memory_bytes: None,
    })
}

// ---------------------------------------------------------------------------
// String
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchStringPayload<K = String> {
    pub connection_id: String,
    pub key: K,
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u32,
}

fn default_max_bytes() -> u32 {
    1024 * 1024
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StringValuePayload {
    pub value: SerializedValue,
    pub total_bytes: u64,
    pub truncated: bool,
}

pub async fn fetch_string(
    connection: &RedisStoredConnection,
    payload: &FetchStringPayload,
) -> Result<StringValuePayload, String> {
    let mut conn = connection::manager_for(connection).await?;
    fetch_string_on(&mut conn, payload).await
}

/// [`fetch_string`] on a caller-owned connection (the native session).
pub async fn fetch_string_on<C: redis::aio::ConnectionLike + Send>(
    conn: &mut C,
    payload: &FetchStringPayload<impl AsRef<[u8]> + Sync>,
) -> Result<StringValuePayload, String> {
    let total: i64 = conn
        .strlen(payload.key.as_ref())
        .await
        .map_err(connection::redis_err)?;
    let total_bytes = total.max(0) as u64;
    if payload.max_bytes == 0 {
        // `GETRANGE k 0 -1` would be the whole value.
        return Ok(StringValuePayload {
            value: value::encode_string(Vec::new()),
            total_bytes,
            truncated: total_bytes > 0,
        });
    }
    // Always a bounded prefix: the value can grow between STRLEN and the
    // read, so a plain GET could still return an unbounded reply.
    let bytes: Vec<u8> = redis::cmd("GETRANGE")
        .arg(payload.key.as_ref())
        .arg(0)
        .arg(i64::from(payload.max_bytes) - 1)
        .query_async(&mut *conn)
        .await
        .map_err(connection::redis_err)?;
    let (total_bytes, truncated) = prefix_extent(total_bytes, bytes.len(), payload.max_bytes);
    Ok(StringValuePayload {
        value: value::encode_string(bytes),
        total_bytes,
        truncated,
    })
}

/// Total length and truncation for a `GETRANGE 0 max-1` prefix read after
/// `STRLEN`. A read shorter than the cap is the whole value (it may have
/// shrunk since `STRLEN`); a full one is cut if the value was longer, or
/// grew in between.
fn prefix_extent(measured: u64, read: usize, max_bytes: u32) -> (u64, bool) {
    let read = read as u64;
    if read < u64::from(max_bytes) {
        return (read, false);
    }
    (measured.max(read), measured > read || read > measured)
}

// ---------------------------------------------------------------------------
// Hash
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchHashPayload<K = String> {
    pub connection_id: String,
    pub key: K,
    /// `full` or `scan`. The inspector picks `full` when HLEN is
    /// below the threshold (default 500), else `scan`.
    #[serde(default)]
    pub mode: HashMode,
    #[serde(default = "default_scan_count")]
    pub count: u32,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub pattern: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum HashMode {
    #[default]
    Full,
    Scan,
}

fn default_scan_count() -> u32 {
    200
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HashValuePayload {
    pub entries: Vec<(SerializedValue, SerializedValue)>,
    pub next_cursor: Option<String>,
}

pub async fn fetch_hash(
    connection: &RedisStoredConnection,
    payload: &FetchHashPayload,
) -> Result<HashValuePayload, String> {
    let mut conn = connection::manager_for(connection).await?;
    fetch_hash_on(&mut conn, payload).await
}

/// [`fetch_hash`] on a caller-owned connection (the native session).
pub async fn fetch_hash_on<C: redis::aio::ConnectionLike + Send>(
    conn: &mut C,
    payload: &FetchHashPayload<impl AsRef<[u8]> + Sync>,
) -> Result<HashValuePayload, String> {
    match payload.mode {
        HashMode::Full => {
            let raw: redis::Value = redis::cmd("HGETALL")
                .arg(payload.key.as_ref())
                .query_async(&mut *conn)
                .await
                .map_err(connection::redis_err)?;
            Ok(HashValuePayload {
                entries: pair_up(raw)?,
                next_cursor: None,
            })
        }
        HashMode::Scan => {
            let cursor = payload.cursor.clone().unwrap_or_else(|| "0".to_string());
            let mut cmd = redis::cmd("HSCAN");
            cmd.arg(payload.key.as_ref())
                .arg(&cursor)
                .arg("COUNT")
                .arg(payload.count);
            if let Some(pattern) = payload.pattern.as_deref() {
                cmd.arg("MATCH").arg(pattern);
            }
            let (next, raw): (String, redis::Value) = cmd
                .query_async(&mut *conn)
                .await
                .map_err(connection::redis_err)?;
            Ok(HashValuePayload {
                entries: pair_up(raw)?,
                next_cursor: if next == "0" { None } else { Some(next) },
            })
        }
    }
}

/// RESP2 uses flat arrays and RESP3 can use a map. Reject odd arrays
/// instead of presenting an incomplete set of fields.
fn pair_up(values: redis::Value) -> Result<Vec<(SerializedValue, SerializedValue)>, String> {
    Ok(values
        .into_map_iter()
        .map_err(|_| "Invalid Redis field/value pairs".to_string())?
        .map(|(k, v)| (value::serialize(k), value::serialize(v)))
        .collect())
}

// ---------------------------------------------------------------------------
// List
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchListPayload<K = String> {
    pub connection_id: String,
    pub key: K,
    #[serde(default)]
    pub start: i64,
    #[serde(default = "default_list_stop")]
    pub stop: i64,
    #[serde(default)]
    pub reverse: bool,
}

fn default_list_stop() -> i64 {
    199
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListValuePayload {
    pub items: Vec<SerializedValue>,
}

pub async fn fetch_list(
    connection: &RedisStoredConnection,
    payload: &FetchListPayload,
) -> Result<ListValuePayload, String> {
    let mut conn = connection::manager_for(connection).await?;
    fetch_list_on(&mut conn, payload).await
}

/// [`fetch_list`] on a caller-owned connection (the native session).
pub async fn fetch_list_on<C: redis::aio::ConnectionLike + Send>(
    conn: &mut C,
    payload: &FetchListPayload<impl AsRef<[u8]> + Sync>,
) -> Result<ListValuePayload, String> {
    let (lrange_start, lrange_stop) = if payload.reverse {
        // Tail-first paging needs head-indexed LRANGE bounds derived
        // from LLEN — otherwise the displayed `absIndex` and the
        // negative index the UI sends back on Save target different
        // elements (see review 2026-05-14 P0-2).
        let len: i64 = redis::cmd("LLEN")
            .arg(payload.key.as_ref())
            .query_async(&mut *conn)
            .await
            .map_err(connection::redis_err)?;
        match tail_lrange_args(len, payload.start, payload.stop) {
            Some(bounds) => bounds,
            None => return Ok(ListValuePayload { items: vec![] }),
        }
    } else {
        (payload.start, payload.stop)
    };
    let raw: Vec<redis::Value> = redis::cmd("LRANGE")
        .arg(payload.key.as_ref())
        .arg(lrange_start)
        .arg(lrange_stop)
        .query_async(&mut *conn)
        .await
        .map_err(connection::redis_err)?;
    let mut items: Vec<SerializedValue> = raw.into_iter().map(value::serialize).collect();
    if payload.reverse {
        items.reverse();
    }
    Ok(ListValuePayload { items })
}

/// Translate page-relative `[start..=stop]` indices (0 = tail-most when
/// reversed) to head-indexed LRANGE bounds. Returns `None` when the
/// page is entirely past the list end.
fn tail_lrange_args(len: i64, page_start: i64, page_stop: i64) -> Option<(i64, i64)> {
    if len <= 0 || page_start >= len {
        return None;
    }
    let start = (len - 1 - page_stop).max(0);
    let stop = (len - 1 - page_start).max(0);
    Some((start, stop))
}

// ---------------------------------------------------------------------------
// Set
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchSetPayload<K = String> {
    pub connection_id: String,
    pub key: K,
    #[serde(default)]
    pub mode: SetMode,
    #[serde(default = "default_scan_count")]
    pub count: u32,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub pattern: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SetMode {
    #[default]
    Full,
    Scan,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetValuePayload {
    pub members: Vec<SerializedValue>,
    pub next_cursor: Option<String>,
}

pub async fn fetch_set(
    connection: &RedisStoredConnection,
    payload: &FetchSetPayload,
) -> Result<SetValuePayload, String> {
    let mut conn = connection::manager_for(connection).await?;
    fetch_set_on(&mut conn, payload).await
}

/// [`fetch_set`] on a caller-owned connection (the native session).
pub async fn fetch_set_on<C: redis::aio::ConnectionLike + Send>(
    conn: &mut C,
    payload: &FetchSetPayload<impl AsRef<[u8]> + Sync>,
) -> Result<SetValuePayload, String> {
    match payload.mode {
        SetMode::Full => {
            let raw: Vec<redis::Value> = redis::cmd("SMEMBERS")
                .arg(payload.key.as_ref())
                .query_async(&mut *conn)
                .await
                .map_err(connection::redis_err)?;
            Ok(SetValuePayload {
                members: raw.into_iter().map(value::serialize).collect(),
                next_cursor: None,
            })
        }
        SetMode::Scan => {
            let cursor = payload.cursor.clone().unwrap_or_else(|| "0".to_string());
            let mut cmd = redis::cmd("SSCAN");
            cmd.arg(payload.key.as_ref())
                .arg(&cursor)
                .arg("COUNT")
                .arg(payload.count);
            if let Some(pattern) = payload.pattern.as_deref() {
                cmd.arg("MATCH").arg(pattern);
            }
            let (next, raw): (String, Vec<redis::Value>) = cmd
                .query_async(&mut *conn)
                .await
                .map_err(connection::redis_err)?;
            Ok(SetValuePayload {
                members: raw.into_iter().map(value::serialize).collect(),
                next_cursor: if next == "0" { None } else { Some(next) },
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Sorted set
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchSortedSetPayload<K = String> {
    pub connection_id: String,
    pub key: K,
    #[serde(default)]
    pub mode: ZsetMode,
    #[serde(default)]
    pub start: i64,
    #[serde(default = "default_list_stop")]
    pub stop: i64,
    #[serde(default)]
    pub reverse: bool,
    /// For `byscore` mode — `-inf` and `+inf` accepted.
    #[serde(default)]
    pub score_min: Option<String>,
    #[serde(default)]
    pub score_max: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ZsetMode {
    #[default]
    Rank,
    Byscore,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SortedSetValuePayload {
    pub entries: Vec<(SerializedValue, f64)>,
}

pub async fn fetch_sorted_set(
    connection: &RedisStoredConnection,
    payload: &FetchSortedSetPayload,
) -> Result<SortedSetValuePayload, String> {
    let mut conn = connection::manager_for(connection).await?;
    fetch_sorted_set_on(&mut conn, payload).await
}

/// [`fetch_sorted_set`] on a caller-owned connection (the native session).
pub async fn fetch_sorted_set_on<C: redis::aio::ConnectionLike + Send>(
    conn: &mut C,
    payload: &FetchSortedSetPayload<impl AsRef<[u8]> + Sync>,
) -> Result<SortedSetValuePayload, String> {
    match payload.mode {
        ZsetMode::Rank => {
            let cmd_name = if payload.reverse {
                "ZREVRANGE"
            } else {
                "ZRANGE"
            };
            let raw: Vec<redis::Value> = redis::cmd(cmd_name)
                .arg(payload.key.as_ref())
                .arg(payload.start)
                .arg(payload.stop)
                .arg("WITHSCORES")
                .query_async(&mut *conn)
                .await
                .map_err(connection::redis_err)?;
            Ok(SortedSetValuePayload {
                entries: parse_zset_entries(raw)?,
            })
        }
        ZsetMode::Byscore => {
            let min = payload
                .score_min
                .clone()
                .unwrap_or_else(|| "-inf".to_string());
            let max = payload
                .score_max
                .clone()
                .unwrap_or_else(|| "+inf".to_string());
            let cmd_name = if payload.reverse {
                "ZREVRANGEBYSCORE"
            } else {
                "ZRANGEBYSCORE"
            };
            let raw: Vec<redis::Value> = redis::cmd(cmd_name)
                .arg(payload.key.as_ref())
                .arg(if payload.reverse { &max } else { &min })
                .arg(if payload.reverse { &min } else { &max })
                .arg("WITHSCORES")
                .query_async(&mut *conn)
                .await
                .map_err(connection::redis_err)?;
            Ok(SortedSetValuePayload {
                entries: parse_zset_entries(raw)?,
            })
        }
    }
}

fn parse_zset_entries(values: Vec<redis::Value>) -> Result<Vec<(SerializedValue, f64)>, String> {
    use redis::Value;
    const INVALID: &str = "Invalid Redis sorted-set reply";
    let mut iter = values.into_iter();
    let mut out = Vec::new();
    while let Some(item) = iter.next() {
        let (member, score) = match item {
            // WITHSCORES returns nested pairs and doubles in RESP3.
            Value::Array(pair) => {
                let [member, score]: [Value; 2] = pair.try_into().map_err(|_| INVALID)?;
                (member, score)
            }
            member => (member, iter.next().ok_or(INVALID)?),
        };
        let score = redis::from_owned_redis_value::<f64>(score).map_err(|_| INVALID)?;
        out.push((value::serialize(member), score));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Stream
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchStreamPayload<K = String> {
    pub connection_id: String,
    pub key: K,
    #[serde(default = "default_stream_start")]
    pub start: String,
    #[serde(default = "default_stream_end")]
    pub end: String,
    #[serde(default = "default_scan_count")]
    pub count: u32,
    #[serde(default)]
    pub reverse: bool,
}

fn default_stream_start() -> String {
    "-".to_string()
}
fn default_stream_end() -> String {
    "+".to_string()
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamValuePayload {
    pub entries: Vec<StreamEntry>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamEntry {
    pub id: String,
    pub fields: Vec<(SerializedValue, SerializedValue)>,
}

pub async fn fetch_stream(
    connection: &RedisStoredConnection,
    payload: &FetchStreamPayload,
) -> Result<StreamValuePayload, String> {
    let mut conn = connection::manager_for(connection).await?;
    fetch_stream_on(&mut conn, payload).await
}

/// [`fetch_stream`] on a caller-owned connection (the native session).
pub async fn fetch_stream_on<C: redis::aio::ConnectionLike + Send>(
    conn: &mut C,
    payload: &FetchStreamPayload<impl AsRef<[u8]> + Sync>,
) -> Result<StreamValuePayload, String> {
    let cmd_name = if payload.reverse {
        "XREVRANGE"
    } else {
        "XRANGE"
    };
    let raw: Vec<redis::Value> = redis::cmd(cmd_name)
        .arg(payload.key.as_ref())
        .arg(if payload.reverse {
            &payload.end
        } else {
            &payload.start
        })
        .arg(if payload.reverse {
            &payload.start
        } else {
            &payload.end
        })
        .arg("COUNT")
        .arg(payload.count)
        .query_async(&mut *conn)
        .await
        .map_err(connection::redis_err)?;

    let mut entries = Vec::with_capacity(raw.len());
    for entry in raw {
        let parts = match entry {
            redis::Value::Array(parts) => parts,
            _ => continue,
        };
        let mut iter = parts.into_iter();
        let id_value = iter.next().unwrap_or(redis::Value::Nil);
        let id = match value::serialize(id_value) {
            SerializedValue::String { value, .. } => value,
            SerializedValue::Status { value } => value,
            _ => "?".to_string(),
        };
        let fields_value = iter.next().unwrap_or(redis::Value::Array(vec![]));
        let field_pairs = pair_up(fields_value)?;
        entries.push(StreamEntry {
            id,
            fields: field_pairs,
        });
    }

    Ok(StreamValuePayload { entries })
}

// ---------------------------------------------------------------------------
// Stream consumer groups (XINFO GROUPS / XINFO CONSUMERS)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchStreamGroupsPayload {
    pub connection_id: String,
    pub key: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamGroupInfo {
    pub name: String,
    /// Total consumers in the group.
    pub consumers: u64,
    /// Pending entries (PEL size).
    pub pending: u64,
    /// Last-delivered stream id ("0-0" when none).
    pub last_delivered_id: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamConsumerInfo {
    pub group: String,
    pub name: String,
    pub pending: u64,
    /// Milliseconds since the consumer last interacted (XREADGROUP etc.).
    pub idle_ms: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamGroupsPayload {
    pub groups: Vec<StreamGroupInfo>,
    pub consumers: Vec<StreamConsumerInfo>,
}

pub async fn fetch_stream_groups(
    connection: &RedisStoredConnection,
    payload: &FetchStreamGroupsPayload,
) -> Result<StreamGroupsPayload, String> {
    let mut conn = connection::manager_for(connection).await?;
    let raw_groups: redis::Value = redis::cmd("XINFO")
        .arg("GROUPS")
        .arg(&payload.key)
        .query_async(&mut conn)
        .await
        .map_err(connection::redis_err)?;
    let group_rows = match raw_groups {
        redis::Value::Array(rows) => rows,
        _ => return Ok(StreamGroupsPayload::empty()),
    };
    let mut groups: Vec<StreamGroupInfo> = Vec::with_capacity(group_rows.len());
    for row in group_rows {
        let attrs = match row {
            redis::Value::Array(fields) => stream_attrs(fields),
            _ => continue,
        };
        let name = attrs
            .get("name")
            .and_then(redis_value_to_string)
            .unwrap_or_default();
        groups.push(StreamGroupInfo {
            name,
            consumers: attrs
                .get("consumers")
                .and_then(redis_value_to_u64)
                .unwrap_or(0),
            pending: attrs
                .get("pending")
                .and_then(redis_value_to_u64)
                .unwrap_or(0),
            last_delivered_id: attrs
                .get("last-delivered-id")
                .and_then(redis_value_to_string)
                .unwrap_or_else(|| "0-0".to_string()),
        });
    }
    // Pipeline `XINFO CONSUMERS` per group into one round trip — was
    // N serial awaits, see review 2026-05-14 P1-4.
    let mut consumers: Vec<StreamConsumerInfo> = Vec::new();
    if !groups.is_empty() {
        let mut pipe = redis::pipe();
        for group in &groups {
            pipe.cmd("XINFO")
                .arg("CONSUMERS")
                .arg(&payload.key)
                .arg(&group.name);
        }
        let responses: Vec<redis::Value> = pipe
            .query_async(&mut conn)
            .await
            .map_err(connection::redis_err)?;
        for (group, response) in groups.iter().zip(responses) {
            let redis::Value::Array(rows) = response else {
                continue;
            };
            for consumer_row in rows {
                let redis::Value::Array(fields) = consumer_row else {
                    continue;
                };
                let attrs = stream_attrs(fields);
                consumers.push(StreamConsumerInfo {
                    group: group.name.clone(),
                    name: attrs
                        .get("name")
                        .and_then(redis_value_to_string)
                        .unwrap_or_default(),
                    pending: attrs
                        .get("pending")
                        .and_then(redis_value_to_u64)
                        .unwrap_or(0),
                    idle_ms: attrs.get("idle").and_then(redis_value_to_u64).unwrap_or(0),
                });
            }
        }
    }
    Ok(StreamGroupsPayload { groups, consumers })
}

impl StreamGroupsPayload {
    fn empty() -> Self {
        Self {
            groups: vec![],
            consumers: vec![],
        }
    }
}

fn stream_attrs(values: Vec<redis::Value>) -> std::collections::HashMap<String, redis::Value> {
    let mut map = std::collections::HashMap::with_capacity(values.len() / 2);
    let mut iter = values.into_iter();
    while let (Some(key), Some(value)) = (iter.next(), iter.next()) {
        if let Some(name) = match key {
            redis::Value::BulkString(bytes) => String::from_utf8(bytes).ok(),
            redis::Value::SimpleString(text) => Some(text),
            _ => None,
        } {
            map.insert(name, value);
        }
    }
    map
}

fn redis_value_to_string(value: &redis::Value) -> Option<String> {
    match value {
        redis::Value::BulkString(bytes) => String::from_utf8(bytes.clone()).ok(),
        redis::Value::SimpleString(text) => Some(text.clone()),
        redis::Value::Int(n) => Some(n.to_string()),
        _ => None,
    }
}

fn redis_value_to_u64(value: &redis::Value) -> Option<u64> {
    match value {
        redis::Value::Int(n) => u64::try_from(*n).ok(),
        redis::Value::BulkString(bytes) => std::str::from_utf8(bytes).ok()?.parse().ok(),
        redis::Value::SimpleString(text) => text.parse().ok(),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// JSON (RedisJSON / ReJSON)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchJsonPayload {
    pub connection_id: String,
    pub key: String,
    /// JSONPath (`$` for the full document).
    #[serde(default = "default_json_path")]
    pub path: String,
}

fn default_json_path() -> String {
    "$".to_string()
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonValuePayload {
    /// The raw JSON text returned by `JSON.GET`. The frontend parses
    /// it for tree rendering.
    pub value: String,
}

pub async fn fetch_json(
    connection: &RedisStoredConnection,
    payload: &FetchJsonPayload,
) -> Result<JsonValuePayload, String> {
    let mut conn = connection::manager_for(connection).await?;
    let raw: redis::Value = redis::cmd("JSON.GET")
        .arg(&payload.key)
        .arg(&payload.path)
        .query_async(&mut conn)
        .await
        .map_err(connection::redis_err)?;
    let text = match value::serialize(raw) {
        SerializedValue::String { value, .. } => value,
        SerializedValue::Status { value } => value,
        SerializedValue::Nil => "null".to_string(),
        other => serde_json::to_string(&other).unwrap_or_else(|_| "null".to_string()),
    };
    Ok(JsonValuePayload { value: text })
}

#[cfg(test)]
mod tests {
    use super::{pair_up, parse_zset_entries, prefix_extent, tail_lrange_args};

    #[test]
    fn resp3_and_resp2_collections_are_equivalent_without_fabricating_scores() {
        use redis::Value;
        let field = Value::BulkString(vec![0, 255]);
        let text = Value::BulkString(b"-1.25".to_vec());
        assert_eq!(
            pair_up(Value::Array(vec![field.clone(), text.clone()])).unwrap(),
            pair_up(Value::Map(vec![(field.clone(), text.clone())])).unwrap()
        );
        let pairs = parse_zset_entries(vec![Value::Array(vec![
            field.clone(),
            Value::Double(-1.25),
        ])])
        .unwrap();
        assert_eq!(
            pairs,
            parse_zset_entries(vec![field.clone(), text]).unwrap()
        );
        assert_eq!(pairs[0].1, -1.25);
        assert!(parse_zset_entries(vec![field.clone(), Value::Nil]).is_err());
        assert!(pair_up(Value::Array(vec![field])).is_err());
    }

    #[test]
    fn string_prefix_reports_growth_after_strlen() {
        // Fits: whole value read.
        assert_eq!(prefix_extent(10, 10, 64), (10, false));
        // Longer than the cap: prefix only.
        assert_eq!(prefix_extent(100, 64, 64), (100, true));
        // Grew past the cap between STRLEN and GETRANGE.
        assert_eq!(prefix_extent(10, 64, 64), (64, true));
        // Exactly the cap.
        assert_eq!(prefix_extent(64, 64, 64), (64, false));
        // Shrank or vanished in between: what was read is the value.
        assert_eq!(prefix_extent(10, 0, 64), (0, false));
    }

    // Page-0 of a 500-elt list with pageSize=200: we want the LAST 200
    // entries (indices 300..=499) so that reversing the response yields
    // [499, 498, …, 300] — which aligns with the UI's
    // `toRedisIndex(absIndex) = -(absIndex + 1)` formula on Save.
    #[test]
    fn first_page_targets_tail_window() {
        assert_eq!(tail_lrange_args(500, 0, 199), Some((300, 499)));
    }

    #[test]
    fn second_page_targets_next_window() {
        assert_eq!(tail_lrange_args(500, 200, 399), Some((100, 299)));
    }

    // Last page that doesn't fill a full window — LRANGE must clamp to
    // 0 rather than slip negative (negative LRANGE bounds re-enter
    // tail-relative addressing and we'd return the wrong slice).
    #[test]
    fn page_overlapping_head_clamps_to_zero() {
        assert_eq!(tail_lrange_args(150, 0, 199), Some((0, 149)));
    }

    #[test]
    fn page_entirely_past_end_returns_none() {
        assert_eq!(tail_lrange_args(100, 200, 399), None);
    }

    #[test]
    fn empty_list_returns_none() {
        assert_eq!(tail_lrange_args(0, 0, 199), None);
    }
}
