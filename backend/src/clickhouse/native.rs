//! ClickHouse TCP at revision 54429, the first revision with string settings.
//! Own packet boundaries and EOF here. The high-level klickhouse client sends
//! a startup SET even for restricted accounts and does not expose the query id
//! or distinguish EndOfStream from a dropped response channel.
mod columns;
mod insert;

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
pub(super) struct Socket(BufReader<Box<dyn Stream>>);
type Reader<'a> = Take<&'a mut BufReader<Box<dyn Stream>>>;

fn protocol(message: &str) -> Error {
    Error::new(Kind::Protocol, message)
}

impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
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
    let mut socket = Socket(BufReader::new(stream));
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
    socket.0.write_all(&request).await?;
    socket.0.flush().await?;
    let mut input = (&mut socket.0).take(256 * 1024);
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
    let _timezone = text(&mut input).await?;
    let _display = text(&mut input).await?;
    let _patch = var(&mut input).await?;
    Ok(())
}

fn request(
    ch: &ClickHouseStoredConnection,
    sql: &str,
    id: &str,
    user: bool,
) -> Result<Vec<u8>, Error> {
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
        for (key, value) in [
            ("max_threads", ch.options.max_threads.map(u64::from)),
            (
                "max_execution_time",
                ch.options.max_execution_time.map(u64::from),
            ),
            ("max_memory_usage", ch.options.max_memory_usage),
        ] {
            if let Some(number) = value {
                setting(key, &number.to_string());
            }
        }
        for (key, value) in super::settings::parse(ch.options.clickhouse_settings.as_deref())
            .map_err(Error::refused)?
        {
            setting(key, value);
        }
    }
    output.extend([0, 2, 0]); // settings terminator, Complete, uncompressed
    put_text(&mut output, &sql);
    output.extend([2, 0, 0, 0, 0]); // Data, empty table, BlockInfo, zero columns and rows
    Ok(output)
}

pub(super) async fn query(
    socket: &mut Socket,
    ch: &ClickHouseStoredConnection,
    sql: &str,
    id: Option<&str>,
    limits: Limits,
    user: bool,
) -> Result<ClickHouseRows, Error> {
    let request = request(ch, sql, id.unwrap_or_default(), user)?;
    socket.0.write_all(&request).await?;
    socket.0.flush().await?;
    let mut input = (&mut socket.0).take(limits.max_bytes as u64);
    let mut result = ClickHouseRows::default();
    let mut remaining = limits.max_bytes;
    loop {
        match var(&mut input).await? {
            1 => {
                let _table = text(&mut input).await?;
                columns::read(&mut input, &mut result, limits, &mut remaining).await?;
                if result.truncated.is_some() {
                    return Ok(result);
                }
            }
            7 | 8 | 10 => {
                // Totals, extremes and log blocks are separate from result rows.
                let _table = text(&mut input).await?;
                columns::read(
                    &mut input,
                    &mut ClickHouseRows::default(),
                    limits,
                    &mut remaining,
                )
                .await?;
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

    async fn response(mut reply: Vec<u8>) -> Result<ClickHouseRows, Error> {
        let (client, mut server) = tokio::io::duplex(4096);
        let mut socket = Socket(BufReader::new(Box::new(client)));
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
        hello(&mut socket, &config()).await.unwrap();
        let limits = Limits {
            max_rows: 10,
            max_bytes: 4096,
            timeout: std::time::Duration::from_secs(1),
        };
        query(
            &mut socket,
            &config(),
            "SELECT 1",
            Some("query-id"),
            limits,
            true,
        )
        .await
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

    #[test]
    fn only_user_packets_receive_configured_settings() {
        let includes_setting = |bytes: &[u8]| {
            bytes
                .windows(b"join_use_nulls".len())
                .any(|s| s == b"join_use_nulls")
        };
        assert!(includes_setting(
            &request(&config(), "SELECT 1", "u", true).unwrap()
        ));
        assert!(!includes_setting(
            &request(&config(), "SELECT 1", "m", false).unwrap()
        ));
    }
}
