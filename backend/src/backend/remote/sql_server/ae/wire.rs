//! Length-prefixed, big-endian UTF-8. Only parameter and cell values can be
//! null. Never forward a JDBC exception, field, or arbitrary helper output as
//! a diagnostic. The caller retires the JVM on any incomplete response.
use super::{vault::Broker, EncryptedParameter, Limits, Rows, Sink};
use std::mem::size_of;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MIB: usize = 1024 * 1024;
const MAX_ROW: usize = 16 * MIB;
const MAX_COLUMNS: usize = 4096;
const INTERRUPTED: &str =
    "SQL Server JDBC connection interrupted. Check the outcome before retrying";
const INVALID: &str = "Invalid SQL Server JDBC response. Check the outcome before retrying";
const CANCELLED: &str = "Table export cancelled";

async fn send(out: &mut (impl AsyncWrite + Unpin), value: Option<&str>) -> std::io::Result<()> {
    match value {
        Some(text) => {
            out.write_i32(text.len() as i32).await?;
            out.write_all(text.as_bytes()).await
        }
        None => out.write_i32(-1).await,
    }
}

pub(super) async fn login(
    out: &mut (impl AsyncWrite + Unpin),
    input: &mut (impl AsyncRead + Unpin),
    fields: [&str; 18],
) -> Result<(), String> {
    // Mirror the source helper's individual byte bounds before forwarding
    // any credentials. A malformed early field must not block a pipe write.
    const CAPS: [usize; 18] = [
        1024, 5, 1024, 1024, 65536, 1024, 65536, 65536, 65536, 4096, 1, 1024, 16, 512, 5, 384, 5, 3,
    ];
    let valid_login = match fields[14] {
        "sql" => !fields[3].trim().is_empty(),
        "gss" => {
            let name = if fields[5].is_empty() {
                fields[0]
            } else {
                fields[5]
            };
            fields[3].is_empty()
                && fields[4].is_empty()
                && super::super::auth::fqdn(name)
                && fields[1].parse::<u16>().is_ok_and(|port| port != 0)
        }
        "token" => {
            fields[3].is_empty()
                && !fields[4].is_empty()
                && fields[4].bytes().all(|b| b.is_ascii_graphic())
        }
        _ => false,
    };
    let valid_id = fields[15].is_empty()
        || (!fields[15].trim().is_empty()
            && fields[15].encode_utf16().count() <= 128
            && !fields[15].chars().any(char::is_control));
    let valid_packet = fields[16].is_empty()
        || fields[16]
            .parse::<u32>()
            .is_ok_and(|n| (512..=16_383).contains(&n));
    let valid_timeout = fields[17].is_empty()
        || fields[17]
            .parse::<u32>()
            .is_ok_and(|n| (1..=120).contains(&n));
    if !valid_login
        || !valid_id
        || !valid_packet
        || !valid_timeout
        || fields
            .iter()
            .zip(CAPS)
            .any(|(s, limit)| s.len() > limit || s.contains('\0'))
    {
        return Err("Invalid Always Encrypted connection field".into());
    }
    for field in fields {
        send(out, Some(field))
            .await
            .map_err(|_| super::process::JDK)?;
    }
    out.flush().await.map_err(|_| super::process::JDK)?;
    match tag(input, None).await {
        Ok(b'K') => Ok(()),
        Err(Failure::Message(INTERRUPTED)) => Err(super::process::JDK.into()),
        Err(failure) => Err(failure.message()),
        _ => Err("The SQL Server JDBC helper did not confirm login".into()),
    }
}

pub(super) async fn request(
    out: &mut (impl AsyncWrite + Unpin),
    sql: &str,
    params: &[EncryptedParameter],
) -> Result<(), String> {
    // Validate the whole request before sending even the length prefix.
    if sql.is_empty() || sql.len() > MIB || params.len() > 256 {
        return Err("Use up to 1 MiB of SQL and 256 parameters".into());
    }
    let mut remaining = MIB;
    for param in params {
        if param.sql_type.is_empty() || param.sql_type.len() > 32 {
            return Err("Invalid Always Encrypted parameter type".into());
        }
        remaining = remaining
            .checked_sub(param.sql_type.len() + param.value.as_ref().map_or(0, String::len))
            .ok_or("Always Encrypted parameter values exceed 1 MiB")?;
    }
    send(out, Some(sql)).await.map_err(|_| INTERRUPTED)?;
    out.write_i32(params.len() as i32)
        .await
        .map_err(|_| INTERRUPTED)?;
    for param in params {
        send(out, Some(&param.sql_type))
            .await
            .map_err(|_| INTERRUPTED)?;
        send(out, param.value.as_deref())
            .await
            .map_err(|_| INTERRUPTED)?;
    }
    out.flush().await.map_err(|_| INTERRUPTED.to_owned())
}

#[derive(Debug)]
enum Failure {
    GridLimit,
    Message(&'static str),
}

impl Failure {
    fn message(self) -> String {
        match self {
            Self::GridLimit => "The SQL Server export exceeded a row or metadata limit",
            Self::Message(message) => message,
        }
        .to_owned()
    }
}

impl From<std::io::Error> for Failure {
    fn from(_: std::io::Error) -> Self {
        Self::Message(INTERRUPTED)
    }
}

type Input<T> = Result<T, Failure>;

async fn tag(
    input: &mut (impl AsyncRead + Unpin),
    mut broker: Option<&mut Broker<'_>>,
) -> Input<u8> {
    // Provider callbacks are allowed between frames only. A local keystore
    // session can never initiate a cloud request, even from malformed output.
    let tag = loop {
        let next = input.read_u8().await?;
        if next != b'V' {
            break next;
        }
        broker
            .as_deref_mut()
            .ok_or(Failure::Message(INVALID))?
            .respond(input)
            .await
            .map_err(Failure::Message)?;
    };
    if tag != b'E' {
        return Ok(tag);
    }
    let len = input.read_u32().await? as usize;
    let mut code = [0; 16];
    let code = code.get_mut(..len).ok_or(Failure::Message(INVALID))?;
    input.read_exact(code).await?;
    Err(Failure::Message(match &*code {
        b"CONFIG" => "Invalid Always Encrypted connection configuration",
        b"KEYSTORE" => "Check the Always Encrypted keystore, password and trusted alias",
        b"TLS" => "SQL Server TLS failed. Check the server name and certificate",
        b"LOGIN" => "SQL Server JDBC login failed. Check the server and credentials",
        b"KERBEROS" => "SQL Server Kerberos login failed. Check your ticket, service name and JDK native GSS support",
        b"PARAMETER" => "Check the Always Encrypted parameter types, values and column encryption",
        b"QUERY" => "SQL Server JDBC statement failed. Check the outcome before retrying",
        b"LIMIT" => {
            "SQL Server JDBC result exceeded a safety limit. Check the outcome before retrying"
        }
        b"VAULT" => "Always Encrypted requires the exact trusted Azure Key Vault key and algorithm",
        b"ENCLAVE" => "Check the HTTPS Host Guardian Service attestation settings",
        b"DRIVER" => "Could not initialize the bundled SQL Server JDBC driver",
        _ => INVALID,
    }))
}

async fn field(
    input: &mut (impl AsyncRead + Unpin),
    budget: &mut usize,
    wire: &mut usize,
    nullable: bool,
) -> Input<Option<String>> {
    let len = input.read_i32().await?;
    if len == -1 && nullable {
        return Ok(None);
    }
    let len = usize::try_from(len).map_err(|_| Failure::Message(INVALID))?;
    *wire = wire.checked_sub(len).ok_or(Failure::Message(INVALID))?;
    *budget = budget.checked_sub(len).ok_or(Failure::GridLimit)?;
    let mut bytes = vec![0; len];
    input.read_exact(&mut bytes).await?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| Failure::Message(INVALID))
}

async fn header(
    input: &mut (impl AsyncRead + Unpin),
    budget: usize,
) -> Input<Vec<(String, String)>> {
    let width = input.read_u32().await? as usize;
    if !(1..=MAX_COLUMNS).contains(&width) {
        return Err(Failure::Message(INVALID));
    }
    let mut budget = budget
        .checked_sub(width * size_of::<(String, String)>())
        .ok_or(Failure::GridLimit)?;
    let mut wire = MAX_ROW - width * 8;
    let mut columns = Vec::with_capacity(width);
    for _ in 0..width {
        let name = field(input, &mut budget, &mut wire, false)
            .await?
            .ok_or(Failure::Message(INVALID))?;
        let ty = field(input, &mut budget, &mut wire, false)
            .await?
            .ok_or(Failure::Message(INVALID))?;
        columns.push((name, ty));
    }
    Ok(columns)
}

async fn row(
    input: &mut (impl AsyncRead + Unpin),
    width: usize,
    budget: usize,
) -> Input<Vec<Option<String>>> {
    let mut budget = budget
        .checked_sub(width * size_of::<Option<String>>())
        .ok_or(Failure::GridLimit)?;
    let mut wire = MAX_ROW - width * 4;
    let mut cells = Vec::with_capacity(width);
    for _ in 0..width {
        cells.push(field(input, &mut budget, &mut wire, true).await?);
    }
    Ok(cells)
}

async fn read_sets(
    input: &mut (impl AsyncRead + Unpin),
    mut limits: Limits,
    sets: &mut Vec<Rows>,
    mut broker: Option<&mut Broker<'_>>,
) -> Input<()> {
    loop {
        match tag(input, broker.as_deref_mut()).await? {
            b'H' => {
                if sets.len() >= super::super::MAX_RESULT_SETS {
                    return Err(Failure::GridLimit);
                }
                if let Some(previous) = sets.last() {
                    limits.max_rows = limits.max_rows.saturating_sub(previous.rows.len());
                    limits.max_bytes = limits.max_bytes.saturating_sub(previous.bytes);
                }
                let columns = header(input, limits.max_bytes).await?;
                sets.push(Rows::new(columns));
            }
            b'R' => {
                let set = sets.last_mut().ok_or(Failure::Message(INVALID))?;
                if set.rows.len() >= limits.max_rows {
                    return Err(Failure::GridLimit);
                }
                let budget = limits
                    .max_bytes
                    .saturating_sub(set.bytes)
                    .checked_sub(size_of::<Vec<Option<String>>>())
                    .ok_or(Failure::GridLimit)?;
                let cells = row(input, set.columns.len(), budget).await?;
                if !set.push(cells, limits) {
                    return Err(Failure::GridLimit);
                }
            }
            b'D' => return Ok(()),
            _ => return Err(Failure::Message(INVALID)),
        }
    }
}

pub(super) async fn collect(
    input: &mut (impl AsyncRead + Unpin),
    limits: Limits,
    broker: Option<&mut Broker<'_>>,
) -> Result<Rows, String> {
    let mut sets = Vec::new();
    let truncated = match read_sets(input, limits, &mut sets, broker).await {
        Ok(()) => false,
        Err(Failure::GridLimit) => true,
        Err(error) => return Err(error.message()),
    };
    if let Some(last) = sets.last_mut() {
        last.truncated |= truncated;
    }
    let mut sets = sets.into_iter();
    let mut root = sets.next().unwrap_or_default();
    root.additional = sets.collect();
    root.truncated |= truncated;
    Ok(root)
}

/// Unlike the grid, export drains one complete result. Awaiting each push
/// propagates bounded file-writer backpressure through stdout to JDBC.
pub(super) async fn export(
    input: &mut (impl AsyncRead + Unpin),
    sink: Sink,
    mut broker: Option<&mut Broker<'_>>,
) -> Result<(), String> {
    if sink.cancelled() {
        return Err(CANCELLED.into());
    }
    if tag(input, broker.as_deref_mut())
        .await
        .map_err(Failure::message)?
        != b'H'
    {
        return Err("The SQL Server export did not return column names".into());
    }
    let columns = header(input, MAX_ROW).await.map_err(Failure::message)?;
    let width = columns.len();
    let mut writer = sink.start(columns.into_iter().map(|(name, _)| name).collect())?;
    loop {
        if writer.cancelled() {
            return Err(CANCELLED.into());
        }
        match tag(input, broker.as_deref_mut())
            .await
            .map_err(Failure::message)?
        {
            b'R' => {
                writer
                    .push(row(input, width, MAX_ROW).await.map_err(Failure::message)?)
                    .await?
            }
            b'D' => return writer.finish().await,
            _ => return Err("Unexpected result during the SQL Server export".into()),
        }
    }
}
