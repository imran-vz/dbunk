//! SQL Server over TDS. A connection is reusable only after a complete response.
//! Cancellation or a partial stream must never leave unread tokens on a
//! socket that might later run another statement.
mod ae;
mod auth;
mod azure;
pub(super) mod batches;
mod browser;
mod managed;
mod values;
mod vault;

use std::panic::AssertUnwindSafe;

use futures_util::{FutureExt, TryStreamExt};
use rustls_pki_types::{pem::PemObject, CertificateDer};
use tiberius::{error::Error, AuthMethod, ColumnData, Config, EncryptionLevel, QueryItem};
use tokio::net::TcpStream;
use tokio_util::compat::Compat;

use super::{Endpoint, Limits, Rows};
use crate::backend::table_stream::Sink;

const MAX_RESULT_SETS: usize = 64;

type Socket = tiberius::Client<Compat<TcpStream>>;

pub(super) enum Client {
    Native(Option<Box<Socket>>),
    Encrypted(Option<Box<ae::Client>>),
}

pub(super) fn validate_key_path(path: &str) -> Result<(), String> {
    let file = std::path::Path::new(path);
    if !file.is_absolute()
        || path.len() > 4096
        || path.chars().any(char::is_control)
        || !file
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "jks" | "p12" | "pfx"))
    {
        return Err("Choose a local .jks, .p12 or .pfx keystore".into());
    }
    Ok(())
}
fn validate_keystore(endpoint: &Endpoint, instance: Option<&str>) -> Result<(), String> {
    let vault = vault::validate(endpoint)?;
    if endpoint.sql_keystore.is_none() && vault.is_none() {
        if endpoint.sql_keystore_sha256.is_some()
            || endpoint.sql_key_alias.is_some()
            || endpoint.sql_enclave_hgs.is_some()
            || !endpoint.sql_keystore_password.is_empty()
        {
            return Err("Choose an Always Encrypted key provider first".into());
        }
        return Ok(());
    }
    if !endpoint.tls || !endpoint.verify || endpoint.sql_azure_redirect || instance.is_some() {
        return Err(
            "Always Encrypted requires a direct connection with a fixed port and verified TLS, without redirection".into(),
        );
    }
    if endpoint.aad_token && !endpoint.user.is_empty() {
        return Err("Clear the SQL username when using an Entra access token".into());
    }
    let Some(path) = &endpoint.sql_keystore else {
        return Ok(());
    };
    validate_key_path(path)?;
    if !endpoint.sql_key_alias.as_deref().is_some_and(|s| {
        !s.is_empty()
            && s.len() <= 128
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    }) {
        return Err(
            "Enter one trusted keystore alias using letters, digits, dots, underscores or hyphens"
                .into(),
        );
    }
    if !endpoint
        .sql_keystore_sha256
        .as_deref()
        .is_some_and(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err("Save the connection to pin the keystore".into());
    }
    Ok(())
}

/// Retain custom-only trust when the user supplies a bundle. Read it once
/// with the same no-follow and 1 MiB bounds as the other native adapters.
fn ca_snapshot(path: &str) -> Result<rustls::RootCertStore, String> {
    let bytes = crate::dispatch::transport::read_pem(path)?;
    let invalid = "SQL Server needs a valid PEM certificate bundle or one DER certificate";
    let mut roots = rustls::RootCertStore::empty();
    if bytes.first() == Some(&0x30) {
        roots
            .add(CertificateDer::from(bytes))
            .map_err(|_| invalid)?;
    } else {
        for cert in CertificateDer::pem_slice_iter(&bytes) {
            roots.add(cert.map_err(|_| invalid)?).map_err(|_| invalid)?;
        }
    }
    if roots.is_empty() {
        return Err(invalid.into());
    }
    Ok(roots)
}

pub(super) fn validate(endpoint: &Endpoint) -> Result<(), String> {
    validated_target(endpoint).map(|_| ())
}

fn validated_target(endpoint: &Endpoint) -> Result<(&str, Option<&str>), String> {
    if endpoint.tls_min_version.is_some() || endpoint.tls_max_version.is_some() {
        if !endpoint.tls || !endpoint.verify {
            return Err("SQL Server protocol bounds require verified TLS".into());
        }
        crate::dispatch::transport::tls_versions(
            endpoint.tls_min_version,
            endpoint.tls_max_version,
        )?;
    }
    if endpoint.sql_strict && !(endpoint.tls && endpoint.verify) {
        return Err(
            "SQL Server strict encryption requires TLS with certificate verification".into(),
        );
    }
    if endpoint.ca_path.is_some() && !(endpoint.tls && endpoint.verify) {
        return Err("SQL Server requires verified TLS to use a CA certificate".into());
    }
    let target = browser::target(&endpoint.host, endpoint.port)?;
    validate_keystore(endpoint, target.1)?;
    azure::validate(endpoint, target.0, target.1)?;
    auth::validate(endpoint, target.0, target.1)?;
    let server = endpoint.server_name.as_deref().unwrap_or(target.0);
    if server.trim().is_empty() || server == "." {
        return Err("A SQL Server hostname is required".into());
    }
    if endpoint.sql_strict && rustls_pki_types::ServerName::try_from(server).is_err() {
        return Err("Use a valid DNS name or IP address for SQL Server strict encryption".into());
    }
    // LOGIN7 lengths count UTF-16 code units. Entra tokens travel in a
    // separate extension, so the SQL password field limit does not apply.
    if server.encode_utf16().count() > 128 || endpoint.database.encode_utf16().count() > 128 {
        return Err("SQL Server host and database names must each fit in 128 UTF-16 units".into());
    }
    if endpoint.sql_kerberos || endpoint.sql_azure_cli || endpoint.sql_managed_identity {
        return Ok(target);
    }
    if endpoint.aad_token {
        if !endpoint.tls || !endpoint.verify {
            return Err("Microsoft Entra authentication requires verified TLS".into());
        }
    } else if endpoint.user.trim().is_empty() || endpoint.user.encode_utf16().count() > 128 {
        return Err("SQL Server login must contain 1 to 128 UTF-16 units".into());
    } else if endpoint.password.encode_utf16().count() > 128 {
        return Err("SQL Server password exceeds 128 UTF-16 units".into());
    }
    Ok(target)
}

/// Both TDS and JDBC obtain one token only after endpoint validation. Keep
/// managed identity client IDs out of the database login's username field.
async fn access_token(endpoint: &Endpoint) -> Result<Option<zeroize::Zeroizing<String>>, String> {
    let token = if endpoint.sql_managed_identity {
        managed::token(endpoint).await?
    } else if endpoint.sql_azure_cli {
        azure::token().await?
    } else if endpoint.aad_token {
        if endpoint.password.trim().is_empty() {
            return Err("Microsoft Entra access token is required".into());
        }
        endpoint.password.clone()
    } else {
        return Ok(None);
    };
    Ok(Some(zeroize::Zeroizing::new(token)))
}

async fn config(endpoint: &Endpoint, host: &str) -> Result<Config, String> {
    let mut config = Config::new();
    config.tls_protocol_versions(crate::dispatch::transport::tls_versions(
        endpoint.tls_min_version,
        endpoint.tls_max_version,
    )?);
    // The socket can be a local SSH forward. TDS login and TLS verification
    // must still use the logical server name.
    config.host(endpoint.server_name.as_deref().unwrap_or(host));
    config.port(endpoint.port);
    config.application_name(endpoint.sql_application_name.as_deref().unwrap_or("dbunk"));
    if let Some(name) = &endpoint.sql_workstation_id {
        config.workstation_id(name.as_str());
    }
    if let Some(bytes) = endpoint.sql_packet_size {
        config.packet_size(bytes);
    }
    // ApplicationIntent is a routing hint. The session policy enforces read-only.
    config.readonly(endpoint.read_only);
    if !endpoint.database.is_empty() {
        config.database(&endpoint.database);
    }
    if endpoint.sql_strict {
        config.strict_encryption();
    } else if endpoint.tls {
        config.encryption(EncryptionLevel::Required);
        if !endpoint.verify {
            config.trust_cert();
        }
    } else {
        // EncryptionLevel::Off still negotiates TLS for the login packet.
        config.encryption(EncryptionLevel::NotSupported);
    }
    if let Some(path) = endpoint.ca_path.clone() {
        let roots = tokio::task::spawn_blocking(move || ca_snapshot(&path))
            .await
            .map_err(|_| "Could not load SQL Server certificates")??;
        config.trust_cert_roots(roots);
    }
    if endpoint.sql_kerberos {
        #[cfg(target_os = "macos")]
        config.authentication(AuthMethod::Integrated);
        #[cfg(not(target_os = "macos"))]
        return Err("SQL Server Kerberos requires macOS".into());
    } else if let Some(token) = access_token(endpoint).await? {
        config.authentication(AuthMethod::aad_token(token.as_str()));
    } else {
        config.authentication(AuthMethod::sql_server(&endpoint.user, &endpoint.password));
    }
    Ok(config)
}

impl Client {
    pub(super) async fn connect(endpoint: &Endpoint) -> Result<Self, String> {
        let mut session = if endpoint.sql_keystore.is_some() || endpoint.sql_vault_key.is_some() {
            Self::Encrypted(Some(Box::new(ae::Client::connect(endpoint).await?)))
        } else {
            let (host, instance) = validated_target(endpoint)?;
            let mut config = config(endpoint, host).await?;
            let tcp = match instance {
                Some(instance) => {
                    let address = browser::resolve(host, instance).await?;
                    config.port(address.port());
                    TcpStream::connect(address).await
                }
                None => TcpStream::connect((host, endpoint.port)).await,
            }
            .map_err(|error| format!("SQL Server TCP connection failed: {error}"))?;
            tcp.set_nodelay(true).map_err(|error| error.to_string())?;

            let client = auth::connect(endpoint, host, config, tcp).await?;
            Self::Native(Some(Box::new(client)))
        };
        if !endpoint.sql_startup.is_empty() {
            session
                .query(&endpoint.sql_startup, super::QUERY_LIMITS)
                .await?;
        }
        Ok(session)
    }

    pub(super) fn is_closed(&self) -> bool {
        matches!(self, Self::Encrypted(None) | Self::Native(None))
    }

    pub(super) async fn execute_encrypted(
        &mut self,
        sql: &str,
        params: &[super::EncryptedParameter],
        limits: Limits,
        sink: Option<Sink>,
    ) -> Result<Rows, String> {
        let Self::Encrypted(slot) = self else {
            return Err("This session does not support encrypted parameters".into());
        };
        let mut client = slot.take().ok_or("Always Encrypted session closed")?;
        let result = client.execute(sql, params, limits, sink).await?;
        if !result.truncated {
            *slot = Some(client);
        }
        Ok(result)
    }

    /// Stream one generated table SELECT. Taking the socket before the
    /// first await retires it on cancellation, writer failure or decoder
    /// error. Only the final server DONE and a successful flush restore it.
    pub(super) async fn export_table(&mut self, sql: &str, sink: Sink) -> Result<(), String> {
        if sink.cancelled() {
            return Err("Table export cancelled".into());
        }
        let Self::Native(slot) = self else {
            return self
                .execute_encrypted(sql, &[], super::QUERY_LIMITS, Some(sink))
                .await
                .map(drop);
        };
        let mut client = slot
            .take()
            .ok_or("SQL Server session closed. Reconnect to continue")?;
        let result = AssertUnwindSafe(async {
            let stream = client.simple_query(sql).await.map_err(query_error)?;
            export_stream(stream, sink).await
        })
        .catch_unwind()
        .await
        .map_err(|_| "SQL Server export could not decode the response. Reconnect to continue")?;
        if result.is_ok() {
            *slot = Some(client);
        }
        result
    }

    pub(super) async fn query(&mut self, sql: &str, limits: Limits) -> Result<Rows, String> {
        let Self::Native(slot) = self else {
            return self.execute_encrypted(sql, &[], limits, None).await;
        };
        let mut client = slot
            .take()
            .ok_or("SQL Server session closed. Reconnect to continue")?;
        // Unsupported TDS tokens and a few value types can panic during decode.
        // Keep the failure local and discard the interrupted connection.
        let result = AssertUnwindSafe(async {
            let stream = client.simple_query(sql).await?;
            collect(stream, limits).await
        })
        .catch_unwind()
        .await
        .map_err(|_| "SQL Server response could not be decoded. Reconnect and try casting unsupported columns")?;
        // Tiberius surfaces a server error only once the token stream reaches
        // EOF. Ordinary statement errors leave the session synchronized.
        let reusable = match &result {
            Ok((_, complete)) => *complete,
            Err(Error::Server(e)) => e.class() < 20,
            _ => false,
        };
        if reusable {
            *slot = Some(client);
        }
        result.map(|(rows, _)| rows).map_err(query_error)
    }
}

fn connection_error(error: Error) -> String {
    match error {
        #[cfg(target_os = "macos")]
        Error::Gssapi(_) => {
            "Kerberos authentication failed. Check your ticket and the server's service principal"
                .into()
        }
        Error::Server(e) if e.code() == 18456 => {
            "SQL Server authentication failed (error 18456)".into()
        }
        Error::Server(e) => format!("SQL Server login failed (error {})", e.code()),
        Error::Routing { .. } => {
            "SQL Server requested redirection. Connect to the target server directly".into()
        }
        Error::Tls(_) => {
            "SQL Server TLS negotiation failed. Check the certificate and server name".into()
        }
        Error::Io { kind, .. } => format!("SQL Server login or TLS handshake failed ({kind})"),
        _ => "SQL Server login failed. Check the server protocol and credentials".into(),
    }
}

fn query_error(error: Error) -> String {
    match error {
        Error::Server(e) => format!(
            "SQL Server error {} at line {}: {}",
            e.code(),
            e.line(),
            e.message().chars().take(4096).collect::<String>()
        ),
        Error::Io { .. } => "SQL Server connection lost. The outcome may be unknown".into(),
        Error::Conversion(_) => {
            "Cast unsupported SQL Server columns to a supported type to view them".into()
        }
        _ => "Could not decode the SQL Server response".into(),
    }
}

fn supported_type(ty: tiberius::ColumnType) -> tiberius::Result<&'static str> {
    if matches!(
        ty,
        tiberius::ColumnType::SSVariant | tiberius::ColumnType::Udt
    ) {
        return Err(Error::Conversion(values::type_name(ty).into()));
    }
    Ok(values::type_name(ty))
}

/// Account for the cell storage before building a row. Tiberius has already
/// decoded each LOB, so reject oversized binary, XML and string payloads before
/// hex expansion or a second copy. None is never interpreted as a partial row.
fn bounded_cells(
    row: tiberius::Row,
    limit: usize,
) -> tiberius::Result<Option<Vec<Option<String>>>> {
    let count = row.columns().len();
    let Some(mut available) =
        limit.checked_sub(count.saturating_mul(std::mem::size_of::<Option<String>>()))
    else {
        return Ok(None);
    };
    let mut cells = Vec::with_capacity(count);
    for value in row {
        let size = match &value {
            ColumnData::Binary(Some(bytes)) => bytes.len().saturating_mul(2).saturating_add(2),
            ColumnData::String(Some(text)) => text.len(),
            ColumnData::Xml(Some(xml)) => AsRef::<str>::as_ref(xml.as_ref()).len(),
            _ => 0,
        };
        if size > available {
            return Ok(None);
        }
        let cell = values::render(value).map_err(|message| Error::Conversion(message.into()))?;
        let Some(left) = available.checked_sub(cell.as_ref().map_or(0, String::len)) else {
            return Ok(None);
        };
        available = left;
        cells.push(cell);
    }
    if cells.len() != count {
        return Err(Error::Protocol("Incomplete SQL Server row".into()));
    }
    Ok(Some(cells))
}

async fn export_stream(mut stream: tiberius::QueryStream<'_>, sink: Sink) -> Result<(), String> {
    let Some(QueryItem::Metadata(meta)) = stream.try_next().await.map_err(query_error)? else {
        return Err("SQL Server did not return the table columns".into());
    };
    if meta.columns().len() > 4096 {
        return Err("SQL Server table export exceeds 4,096 columns".into());
    }
    let mut columns = Vec::with_capacity(meta.columns().len());
    for column in meta.columns() {
        supported_type(column.column_type()).map_err(query_error)?;
        columns.push(column.name().to_owned());
    }
    let mut writer = sink.start(columns)?;
    loop {
        if writer.cancelled() {
            return Err("Table export cancelled".into());
        }
        match stream.try_next().await.map_err(query_error)? {
            Some(QueryItem::Row(row)) => {
                let cells = bounded_cells(row, 16 * 1024 * 1024)
                    .map_err(query_error)?
                    .ok_or("A SQL Server export row exceeds 16 MiB")?;
                writer.push(cells).await?;
            }
            Some(QueryItem::Metadata(_)) => {
                return Err("Unexpected additional SQL Server result during table export".into())
            }
            None => return writer.finish().await,
        }
    }
}

/// Share limits across all result sets, including empty results from procedures.
/// Tiberius emits decoded rows, so the driver can still allocate one large LOB
/// before we see it. Never copy such a value into a second, larger buffer.
async fn collect(
    mut stream: tiberius::QueryStream<'_>,
    mut limits: Limits,
) -> tiberius::Result<(Rows, bool)> {
    let mut sets: Vec<Rows> = Vec::new();
    let mut truncated = false;
    while let Some(item) = stream.try_next().await? {
        match item {
            QueryItem::Metadata(meta) => {
                if sets.len() == MAX_RESULT_SETS {
                    truncated = true;
                    break;
                }
                if let Some(previous) = sets.last() {
                    limits.max_rows = limits.max_rows.saturating_sub(previous.rows.len());
                    limits.max_bytes = limits.max_bytes.saturating_sub(previous.bytes);
                }
                let mut columns = Vec::with_capacity(meta.columns().len());
                for column in meta.columns() {
                    let ty = supported_type(column.column_type())?;
                    columns.push((column.name().to_owned(), ty.to_owned()));
                }
                let result = Rows::new(columns);
                if result.bytes > limits.max_bytes {
                    truncated = true;
                    break;
                }
                sets.push(result);
            }
            QueryItem::Row(row) => {
                let set = sets
                    .last_mut()
                    .ok_or_else(|| Error::Protocol("Missing SQL Server columns".into()))?;
                if set.rows.len() >= limits.max_rows {
                    set.truncated = true;
                    truncated = true;
                    break;
                }
                let available = limits.max_bytes.saturating_sub(set.bytes);
                if !bounded_cells(row, available)?.is_some_and(|cells| set.push(cells, limits)) {
                    set.truncated = true;
                    truncated = true;
                    break;
                }
            }
        }
    }

    // QueryStream skips DONE counts. Keep affected unknown instead of issuing
    // a second query or changing the user's batch to inject @@ROWCOUNT.
    let mut sets = sets.into_iter();
    let mut result = sets.next().unwrap_or_else(|| Rows::new(Vec::new()));
    result.additional = sets.collect();
    result.truncated |= truncated;
    // A small overrun is common (e.g. a one-row lookahead). Drain a bounded
    // tail, still processing transaction tokens and any late server error.
    // Discard the socket if a larger result would block subsequent requests.
    let complete = if truncated {
        tokio::time::timeout(std::time::Duration::from_millis(250), async {
            for _ in 0..128 {
                if stream.try_next().await?.is_none() {
                    return Ok::<_, Error>(true);
                }
            }
            Ok(false)
        })
        .await
        .unwrap_or(Ok(false))?
    } else {
        true
    };
    Ok((result, complete))
}

#[cfg(test)]
mod tests;
