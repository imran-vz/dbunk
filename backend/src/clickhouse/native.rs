//! ClickHouse TCP at revision 54429, the first revision with string settings.
//! Own packet boundaries and EOF here. The high-level klickhouse client sends
//! a startup SET even for restricted accounts and does not expose the query id
//! or distinguish EndOfStream from a dropped response channel.
mod columns;
mod compression;
mod insert;
mod labels;
mod layout;

use super::bounded::{
    ClickHouseError as Error, ClickHouseErrorKind as Kind, ClickHouseRows, Limits,
};
use crate::ClickHouseStoredConnection;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, Take};
use tokio::net::TcpStream;

const REVISION: u64 = 54429;
const MAX_FIELD: usize = 65536;
trait Stream: AsyncRead + AsyncWrite + Send + Sync + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Sync + Unpin> Stream for T {}
pub(super) struct Socket {
    stream: BufReader<Box<dyn Stream>>,
    zone: Option<klickhouse::Tz>,
}
type Reader<'a> = Take<&'a mut (dyn AsyncRead + Send + Unpin)>;

fn reader(input: &mut (dyn AsyncRead + Send + Unpin), limit: u64) -> Reader<'_> {
    input.take(limit)
}

fn protocol(message: &str) -> Error {
    Error::new(Kind::Protocol, message)
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::InvalidData {
            return protocol("Malformed or oversized ClickHouse data");
        }
        Self::new(
            Kind::Lost,
            "ClickHouse TCP connection lost. Check the outcome before retrying",
        )
    }
}

fn put_var(output: &mut Vec<u8>, mut n: u64) {
    while n >= 128 {
        output.push((n as u8) | 0x80);
        n >>= 7;
    }
    output.push(n as u8);
}

fn put_text(output: &mut Vec<u8>, text: &str) {
    put_var(output, text.len() as u64);
    output.extend_from_slice(text.as_bytes());
}

async fn var(input: &mut Reader<'_>) -> Result<u64, Error> {
    let mut result = 0;
    for shift in (0..63).step_by(7) {
        let byte = input.read_u8().await?;
        result |= u64::from(byte & 0x7f) << shift;
        if byte < 128 {
            return Ok(result);
        }
    }
    Err(protocol("Invalid ClickHouse variable-length integer"))
}

async fn bytes(input: &mut Reader<'_>, size: u64) -> Result<Vec<u8>, Error> {
    if size > input.limit() {
        return Err(protocol("ClickHouse value exceeds the response budget"));
    }
    let mut value = vec![0; size as usize];
    input.read_exact(&mut value).await?;
    Ok(value)
}

async fn text(input: &mut Reader<'_>) -> Result<String, Error> {
    let len = var(input).await?;
    if len > MAX_FIELD as u64 {
        return Err(protocol("ClickHouse metadata field is too large"));
    }
    String::from_utf8(bytes(input, len).await?)
        .map_err(|_| protocol("Invalid UTF-8 in ClickHouse metadata"))
}

async fn exception(input: &mut Reader<'_>) -> Result<Error, Error> {
    let mut outer = None;
    for _ in 0..8 {
        let code = input.read_i32_le().await?;
        let _name = text(input).await?;
        let message = text(input).await?;
        let _trace = text(input).await?;
        let error = outer
            .get_or_insert_with(|| Error::new(Kind::Server, format!("Code: {code}. {message}")));
        if input.read_u8().await? == 0 {
            return Ok(error.clone());
        }
    }
    Err(protocol("ClickHouse sent too many nested exceptions"))
}

fn host(name: &str) -> &str {
    name.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(name)
}

pub(super) async fn connect(ch: &ClickHouseStoredConnection) -> Result<Socket, Error> {
    let port = match (ch.port, ch.use_https) {
        (0, true) => 9440,
        (0, false) => 9000,
        (port, _) => port,
    };
    let tls = if ch.use_https {
        let options = ch.options.clone();
        let name = host(
            options
                .server_name
                .as_deref()
                .or(options.tunnel_server_name.as_deref())
                .unwrap_or(&ch.host),
        )
        .to_owned();
        let server = rustls::pki_types::ServerName::try_from(name.clone())
            .map_err(|_| Error::refused("Invalid ClickHouse TLS name"))?;
        let config = tokio::task::spawn_blocking(move || {
            crate::dispatch::transport::verified_config(&name, &options)
        })
        .await
        .map_err(|_| Error::refused("Could not load ClickHouse TLS identity"))?
        .map_err(Error::refused)?;
        Some((server, tokio_rustls::TlsConnector::from(config)))
    } else {
        None
    };
    let stream = TcpStream::connect((host(&ch.host), port)).await?;
    stream.set_nodelay(true)?;
    let stream: Box<dyn Stream> = match tls {
        Some((server, connector)) => Box::new(
            connector
                .connect(server, stream)
                .await
                .map_err(|_| Error::new(Kind::Lost, "ClickHouse TLS handshake failed"))?,
        ),
        None => Box::new(stream),
    };
    let mut socket = Socket {
        stream: BufReader::new(stream),
        zone: None,
    };
    hello(&mut socket, ch).await?;
    Ok(socket)
}

async fn hello(socket: &mut Socket, ch: &ClickHouseStoredConnection) -> Result<(), Error> {
    if ch.password.len() > MAX_FIELD {
        return Err(Error::refused("ClickHouse password exceeds 64 KiB"));
    }
    let mut request = vec![0];
    put_text(&mut request, "dbunk");
    request.extend([1, 0]);
    put_var(&mut request, REVISION);
    put_text(&mut request, &ch.database);
    put_text(
        &mut request,
        if ch.user.is_empty() {
            "default"
        } else {
            &ch.user
        },
    );
    put_text(&mut request, &ch.password);
    socket.stream.write_all(&request).await?;
    socket.stream.flush().await?;
    let mut input = reader(&mut socket.stream, 256 * 1024);
    match var(&mut input).await? {
        0 => {}
        2 => return Err(exception(&mut input).await?),
        _ => return Err(protocol("Invalid ClickHouse TCP greeting")),
    }
    let _server = text(&mut input).await?;
    let _major = var(&mut input).await?;
    let _minor = var(&mut input).await?;
    if var(&mut input).await? < REVISION {
        return Err(protocol(
            "ClickHouse TCP requires protocol revision 54429 or newer",
        ));
    }
    socket.zone = text(&mut input).await?.parse().ok();
    let _display = text(&mut input).await?;
    let _patch = var(&mut input).await?;
    Ok(())
}

struct Request {
    bytes: Vec<u8>,
    timezone: Option<klickhouse::Tz>,
    compressed: bool,
}

fn request(
    ch: &ClickHouseStoredConnection,
    sql: &str,
    id: &str,
    user: bool,
) -> Result<Request, Error> {
    let mut timezone = None;
    let sql = if user {
        insert::prepare(sql)?
    } else {
        std::borrow::Cow::Borrowed(sql)
    };
    if id.len() > MAX_FIELD {
        return Err(Error::refused("ClickHouse query ID is too long"));
    }
    let mut output = vec![1];
    put_text(&mut output, id);
    output.push(1); // InitialQuery
    put_text(&mut output, "");
    put_text(&mut output, id);
    put_text(&mut output, "0.0.0.0:0");
    output.extend([1, 0, 0]); // TCP, no OS user or local hostname
    put_text(&mut output, "dbunk");
    output.extend([1, 0]);
    put_var(&mut output, REVISION);
    output.extend([0, 0]); // quota key, version patch
    if user {
        let mut setting = |key: &str, value: &str| {
            put_text(&mut output, key);
            output.push(1); // Important: unsupported settings must fail.
            put_text(&mut output, value);
        };
        for (key, value) in super::settings::limits(ch) {
            setting(key, &value.to_string());
        }
        for (key, value) in super::settings::parse(ch.options.clickhouse_settings.as_deref())
            .map_err(Error::refused)?
        {
            if key == "session_timezone" {
                timezone = value.parse().ok();
            }
            setting(key, value);
        }
    }
    let algorithm = super::settings::compression(ch);
    let compressed = algorithm != "none";
    if compressed {
        put_text(&mut output, "network_compression_method");
        output.push(1);
        put_text(&mut output, algorithm);
    }
    output.extend([0, 2, u8::from(compressed)]); // settings terminator, Complete, compression
    put_text(&mut output, &sql);
    output.extend([2, 0]); // Data, empty table name
    let end = [0, 0, 0]; // BlockInfo, zero columns and rows
    if compressed {
        compression::append(&mut output, algorithm, &end)?;
    } else {
        output.extend(end);
    }
    Ok(Request {
        compressed,
        bytes: output,
        timezone,
    })
}

pub(super) async fn query(
    socket: &mut Socket,
    ch: &ClickHouseStoredConnection,
    sql: &str,
    id: Option<&str>,
    limits: Limits,
    user: bool,
    output: &mut super::driver::Output,
) -> Result<ClickHouseRows, Error> {
    let request = request(ch, sql, id.unwrap_or_default(), user)?;
    let zone = request.timezone.or(socket.zone);
    socket.stream.write_all(&request.bytes).await?;
    socket.stream.flush().await?;
    let mut input = reader(&mut socket.stream, limits.max_bytes as u64);
    let mut result = ClickHouseRows::default();
    let mut remaining = limits.max_bytes;
    loop {
        if output.streaming() {
            input.set_limit(limits.max_bytes as u64);
            remaining = limits.max_bytes;
        }
        match var(&mut input).await? {
            packet @ (1 | 7 | 8 | 10) => {
                let _table = text(&mut input).await?;
                let mut discard = ClickHouseRows::default();
                let data = if packet == 1 {
                    &mut result
                } else {
                    &mut discard
                };
                // Log blocks are uncompressed even on compressed connections.
                if request.compressed && packet != 10 {
                    compression::read(&mut input, data, limits, &mut remaining, zone).await?;
                } else {
                    columns::read(&mut input, data, limits, &mut remaining, zone).await?;
                }
                if packet == 1 {
                    output.flush(&mut result).await?;
                    if result.truncated.is_some() {
                        return Ok(result);
                    }
                }
            }
            2 => return Err(exception(&mut input).await?),
            3 => {
                for _ in 0..3 {
                    var(&mut input).await?;
                }
                let written = var(&mut input).await?;
                if written > 0 {
                    result.written_rows =
                        Some(result.written_rows.unwrap_or(0).saturating_add(written));
                }
                var(&mut input).await?;
            }
            5 => return Ok(result), // EndOfStream, never infer success from EOF
            6 => {
                for _ in 0..3 {
                    var(&mut input).await?;
                }
                input.read_u8().await?;
                var(&mut input).await?;
                input.read_u8().await?;
            }
            11 => {
                text(&mut input).await?;
                text(&mut input).await?;
            }
            _ => return Err(protocol("Unexpected ClickHouse TCP packet")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    mod aggregate;
    mod dynamic;
    mod overflow;

    fn config() -> ClickHouseStoredConnection {
        serde_json::from_value(serde_json::json!({
            "id":"tcp", "name":"local", "role":"", "database":"sales", "host":"127.0.0.1",
            "port":9000, "user":"default", "password":"secret",
            "options": { "clickhouseNative": true, "clickhouseSettings": "join_use_nulls=1" }
        }))
        .unwrap()
    }

    fn fields(buf: &mut Vec<u8>) {
        for name in ["key", "price", "labels"] {
            put_text(buf, name);
            let ty = match name {
                "key" => "Nullable(UInt64)",
                "price" => "Decimal(9, 2)",
                _ => "Array(String)",
            };
            put_text(buf, ty);
        }
    }

    async fn response(reply: Vec<u8>) -> Result<ClickHouseRows, Error> {
        response_with(&config(), reply).await
    }

    async fn response_with(
        ch: &ClickHouseStoredConnection,
        mut reply: Vec<u8>,
    ) -> Result<ClickHouseRows, Error> {
        let (client, mut server) = tokio::io::duplex(4096);
        let mut socket = Socket {
            stream: BufReader::new(Box::new(client)),
            zone: None,
        };
        let mut greeting = vec![0];
        put_text(&mut greeting, "ClickHouse");
        greeting.extend([24, 3]);
        put_var(&mut greeting, 54475);
        put_text(&mut greeting, "UTC");
        put_text(&mut greeting, "local");
        greeting.push(1);
        greeting.append(&mut reply);
        server.write_all(&greeting).await.unwrap();
        server.shutdown().await.unwrap();
        hello(&mut socket, ch).await.unwrap();
        let limits = Limits {
            max_rows: 10,
            max_bytes: 4096,
            timeout: std::time::Duration::from_secs(1),
        };
        query(
            &mut socket,
            ch,
            "SELECT 1",
            Some("query-id"),
            limits,
            true,
            &mut super::super::driver::Output::Grid,
        )
        .await
    }

    #[tokio::test]
    async fn compressed_data_crosses_frames_without_eating_the_next_packet() {
        let mut ch = config();
        for algorithm in ["lz4", "zstd"] {
            ch.options.clickhouse_compression = Some(algorithm.into());
            let mut block = vec![0, 1, 1];
            put_text(&mut block, "note");
            put_text(&mut block, "String");
            put_text(&mut block, "snow 雪");
            let mut packet = vec![1, 0];
            for bytes in block.chunks(4) {
                compression::append(&mut packet, algorithm, bytes).unwrap();
            }
            packet.extend([3, 0, 0, 0, 7, 0, 5]); // Progress, EndOfStream
            let rows = response_with(&ch, packet.clone()).await.unwrap();
            assert_eq!(rows.rows[0][0].as_deref(), Some("snow 雪"));
            assert_eq!(rows.written_rows, Some(7));
            packet[2] ^= 1;
            assert_eq!(
                response_with(&ch, packet).await.unwrap_err().kind,
                Kind::Protocol
            );
        }
    }

    #[tokio::test]
    async fn compressed_blocks_reject_oversized_expansion_and_trailing_data() {
        let mut ch = config();
        ch.options.clickhouse_compression = Some("lz4".into());
        for body in [vec![0; 4097], vec![0; 4]] {
            let mut packet = vec![1, 0];
            compression::append(&mut packet, "lz4", &body).unwrap();
            packet.push(5);
            assert_eq!(
                response_with(&ch, packet).await.unwrap_err().kind,
                Kind::Protocol
            );
        }
    }

    #[tokio::test]
    async fn native_zero_row_metadata_is_not_eof_and_values_keep_their_types() {
        let mut reply = vec![1, 0, 0, 3, 0];
        fields(&mut reply);
        reply.extend([1, 0, 0, 3, 2]);
        put_text(&mut reply, "key");
        put_text(&mut reply, "Nullable(UInt64)");
        reply.extend([0, 1]);
        reply.extend(u64::MAX.to_le_bytes());
        reply.extend(0u64.to_le_bytes());
        put_text(&mut reply, "price");
        put_text(&mut reply, "Decimal(9, 2)");
        reply.extend((-1i32).to_le_bytes());
        reply.extend(320i32.to_le_bytes());
        put_text(&mut reply, "labels");
        put_text(&mut reply, "Array(String)");
        reply.extend(1_u64.to_le_bytes());
        reply.extend(1_u64.to_le_bytes());
        put_text(&mut reply, "first");
        reply.extend([3, 2, 5, 2, 0, 0, 5]); // progress and EndOfStream
        let rows = response(reply).await.unwrap();
        assert_eq!(
            rows.rows[0],
            [
                Some(u64::MAX.to_string()),
                Some("-0.01".into()),
                Some(r#"["first"]"#.into())
            ]
        );
        assert_eq!(rows.rows[1], [None, Some("3.20".into()), Some("[]".into())]);
        assert_eq!(rows.columns[0].type_name, "Nullable(UInt64)");
    }

    #[tokio::test]
    async fn native_lost_stream_and_bad_offsets_cannot_report_success() {
        assert_eq!(
            response(vec![1, 0, 0, 0, 0]).await.unwrap_err().kind,
            Kind::Lost
        );
        let mut reply = vec![1, 0, 0, 1, 1];
        put_text(&mut reply, "huge");
        put_text(&mut reply, "Array(String)");
        reply.extend(u64::MAX.to_le_bytes());
        assert_eq!(response(reply).await.unwrap_err().kind, Kind::Protocol);
    }

    fn field(reply: &mut Vec<u8>, name: &str, ty: &str) {
        put_text(reply, name);
        put_text(reply, ty);
    }

    #[tokio::test]
    async fn nested_aliases_and_named_tuple_columns_use_column_major_streams() {
        let mut reply = vec![1, 0, 0, 5, 2];
        field(
            &mut reply,
            "record",
            "Tuple(id UInt8, \x60a,b\x60 Nullable(String), active Bool)",
        );
        reply.extend([1, 2, 0, 1]);
        put_text(&mut reply, "雪");
        put_text(&mut reply, "");
        reply.extend([1, 0]);
        field(&mut reply, "point", "Point");
        for coordinate in [1.0f64, 3.0, 2.0, 4.0] {
            reply.extend(coordinate.to_le_bytes());
        }
        field(
            &mut reply,
            "history",
            "Nested(day Date32, n SimpleAggregateFunction(sum, UInt64))",
        );
        reply.extend(2u64.to_le_bytes());
        reply.extend(2u64.to_le_bytes());
        reply.extend((-1i32).to_le_bytes());
        reply.extend(0i32.to_le_bytes());
        reply.extend(1u64.to_le_bytes());
        reply.extend(2u64.to_le_bytes());
        field(&mut reply, "duration", "Time64(3)");
        reply.extend((-1i64).to_le_bytes());
        reply.extend(90_061_003i64.to_le_bytes());
        field(&mut reply, "absent", "Nullable(Nothing)");
        reply.extend([1, 1, b'0', b'0', 5]);
        let result = response(reply).await.unwrap();
        assert_eq!(
            result.rows[0],
            [
                Some(r#"{"id":1,"a,b":"雪","active":true}"#.into()),
                Some("(1,2)".into()),
                Some(r#"[{"day":"1969-12-31","n":1},{"day":"1970-01-01","n":2}]"#.into()),
                Some("-00:00:00.001".into()),
                None,
            ]
        );
        assert_eq!(
            result.rows[1],
            [
                Some(r#"{"id":2,"a,b":null,"active":false}"#.into()),
                Some("(3,4)".into()),
                Some("[]".into()),
                Some("25:01:01.003".into()),
                None,
            ]
        );
        assert_eq!(result.columns[1].type_name, "Point");
    }

    #[tokio::test]
    async fn variant_streams_reassemble_by_tag_and_keep_nested_text_quoted() {
        let mut reply = vec![1, 0, 0, 2, 3];
        field(&mut reply, "value", "Variant(String, UInt64)");
        reply.extend(0u64.to_le_bytes());
        reply.extend([1, 0, 255]);
        put_text(&mut reply, "hi");
        reply.extend(u64::MAX.to_le_bytes());
        field(&mut reply, "mixed", "Array(Variant(String, UInt8))");
        reply.extend(0u64.to_le_bytes());
        for end in [1u64, 1, 4] {
            reply.extend(end.to_le_bytes());
        }
        reply.extend([0, 1, 255, 0]);
        put_text(&mut reply, "red");
        put_text(&mut reply, "blue");
        reply.extend([7, 5]);
        let rows = response(reply).await.unwrap().rows;
        assert_eq!(
            rows[0],
            [Some(u64::MAX.to_string()), Some(r#"["red"]"#.into())]
        );
        assert_eq!(rows[1], [Some("hi".into()), Some("[]".into())]);
        assert_eq!(rows[2], [None, Some(r#"[7,null,"blue"]"#.into())]);
    }

    #[tokio::test]
    async fn invalid_variant_framing_and_ambiguous_type_names_fail_closed() {
        for (ty, data) in [
            ("Variant(String, UInt64)", [0, 0, 0, 0, 0, 0, 0, 0, 2]),
            ("Variant(String, UInt64)", [1, 0, 0, 0, 0, 0, 0, 0, 1]),
            ("Tuple(a String, a String)", [0; 9]),
            ("Tuple(a UInt8, String)", [0; 9]),
            ("Time64(10)", [0; 9]),
            ("DateTime64(10, 'UTC')", [0; 9]),
            ("Decimal(3,4)", [0; 9]),
            ("Decimal32(10)", [0; 9]),
            ("Enum8('a'=1, 'b'=1)", [0; 9]),
            ("Enum16('a'=1, 'a'=2)", [0; 9]),
            ("Bool", [2; 9]),
        ] {
            let mut reply = vec![1, 0, 0, 1, 1];
            field(&mut reply, "bad", ty);
            reply.extend(data);
            reply.push(5);
            assert_eq!(response(reply).await.unwrap_err().kind, Kind::Protocol);
        }
    }

    #[tokio::test]
    async fn expanding_names_and_escaped_cells_cannot_exceed_the_decode_budget() {
        let mut reply = vec![1, 0, 0, 1, 10];
        let ty = format!("Tuple({} UInt8)", "x".repeat(500));
        field(&mut reply, "wide", &ty);
        reply.extend([0; 10]);
        reply.push(5);
        assert_eq!(response(reply).await.unwrap_err().kind, Kind::Protocol);
        let mut reply = vec![1, 0, 0, 1, 1];
        field(&mut reply, "escaped", "Array(String)");
        reply.extend(1u64.to_le_bytes());
        put_text(&mut reply, &"\0".repeat(1000));
        reply.push(5);
        assert_eq!(response(reply).await.unwrap_err().kind, Kind::Protocol);
    }

    #[tokio::test]
    async fn native_timestamp_precision_enum_labels_and_wide_durations_survive_decoding() {
        let mut reply = vec![1, 0, 0, 5, 2];
        field(&mut reply, "at", "DateTime64(4, 'UTC')");
        reply.extend((-1i64).to_le_bytes());
        reply.extend(1200i64.to_le_bytes());
        field(&mut reply, "local", "DateTime64(6, 'Asia/Kolkata')");
        reply.extend(0i64.to_le_bytes());
        reply.extend(1i64.to_le_bytes());
        field(&mut reply, "duration", "Time64(2)");
        reply.extend(360000001i64.to_le_bytes());
        reply.extend((-1i64).to_le_bytes());
        field(
            &mut reply,
            "label",
            r"Enum8(' spaced,= ' = -1, 'it\'s\n' = 1)",
        );
        reply.extend([255, 1]);
        field(
            &mut reply,
            "labels",
            r"Array(Enum16('雪' = 255, '\x41' = 1))",
        );
        reply.extend(2u64.to_le_bytes());
        reply.extend(2u64.to_le_bytes());
        reply.extend(255i16.to_le_bytes());
        reply.extend(1i16.to_le_bytes());
        reply.push(5);
        let rows = response(reply).await.unwrap().rows;
        assert_eq!(
            rows[0],
            [
                Some("1969-12-31T23:59:59.9999+00:00".into()),
                Some("1970-01-01T05:30:00.000000+05:30".into()),
                Some("1000:00:00.01".into()),
                Some(" spaced,= ".into()),
                Some(r#"["雪","A"]"#.into()),
            ]
        );
        assert_eq!(
            rows[1],
            [
                Some("1970-01-01T00:00:00.1200+00:00".into()),
                Some("1970-01-01T05:30:00.000001+05:30".into()),
                Some("-00:00:00.01".into()),
                Some("it's\n".into()),
                Some("[]".into()),
            ]
        );
    }

    #[tokio::test]
    async fn native_json_string_encoding_keeps_exact_numbers() {
        let mut reply = vec![1, 0, 0, 2, 1];
        field(&mut reply, "document", "JSON");
        reply.extend(1u64.to_le_bytes());
        let document = r#"{"id":123456789012345678901234567890,"b":false,"nested":[1.200]}"#;
        put_text(&mut reply, document);
        field(&mut reply, "objects", "Array(JSON(a UInt64))");
        reply.extend(1u64.to_le_bytes());
        reply.extend(2u64.to_le_bytes());
        put_text(&mut reply, r#"{"a":2}"#);
        put_text(&mut reply, r#"{"a":4}"#);
        reply.push(5);
        let rows = response(reply).await.unwrap();
        assert_eq!(
            rows.rows[0],
            [Some(document.into()), Some(r#"[{"a":2},{"a":4}]"#.into())]
        );
        for unsupported in [4u64, u64::MAX] {
            let mut reply = vec![1, 0, 0, 1, 1];
            field(&mut reply, "document", "JSON");
            reply.extend(unsupported.to_le_bytes());
            reply.push(5);
            let error = response(reply).await.unwrap_err();
            assert_eq!(error.kind, Kind::Protocol);
            assert!(error
                .message
                .contains("output_format_native_write_json_as_string"));
        }
    }

    #[test]
    fn typed_settings_bind_native_timezone_and_important_flags_to_user_packet() {
        let mut ch = config();
        ch.options.clickhouse_settings=Some("session_timezone=Etc/GMT+5,prefer_column_name_to_alias=TRUE,join_algorithm='direct,hash'".into());
        let editor = request(&ch, "SELECT 1", "user", true).unwrap();
        let catalog = request(&ch, "SELECT 1", "catalog", false).unwrap();
        assert_eq!(editor.timezone, Some("Etc/GMT+5".parse().unwrap()));
        assert!(catalog.timezone.is_none());
        for (name, value) in [
            ("prefer_column_name_to_alias", "1"),
            ("join_algorithm", "direct,hash"),
        ] {
            let mut expected = Vec::new();
            put_text(&mut expected, name);
            expected.push(1);
            put_text(&mut expected, value);
            assert!(editor.bytes.windows(expected.len()).any(|w| w == expected));
            assert!(!catalog.bytes.windows(expected.len()).any(|w| w == expected));
        }
    }

    #[test]
    fn only_user_packets_receive_configured_settings() {
        let includes_setting = |bytes: &[u8]| {
            bytes
                .windows(b"join_use_nulls".len())
                .any(|s| s == b"join_use_nulls")
        };
        assert!(includes_setting(
            &request(&config(), "SELECT 1", "u", true).unwrap().bytes
        ));
        assert!(!includes_setting(
            &request(&config(), "SELECT 1", "m", false).unwrap().bytes
        ));
    }
}
