//! One verified SQL Server session per JVM. The caller takes this client out
//! of its session before awaiting a command and only restores it on a complete
//! response. Never replay a command after an interrupted JDBC exchange.
mod process;
#[cfg(test)]
mod tests;
mod wire;

use super::super::EncryptedParameter;
use super::{vault, Endpoint, Limits, Rows, Sink};
use tokio::{
    io::BufReader,
    process::{Child, ChildStdin, ChildStdout},
};

pub(in crate::backend::remote) struct Client {
    vault: Option<vault::Target>,
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    // The JKS provider can reopen the file on a cache miss.
    _workspace: process::Workspace,
}

impl Drop for Client {
    fn drop(&mut self) {
        // The launcher executes the JVM directly. Signal it before closing
        // the pipes or removing its private files, even on cancellation.
        let _ = self.child.start_kill();
        let _ = self.child.try_wait();
    }
}

// Browser provides only the TCP endpoint. Keep the user's service name
// for JDBC certificate checks and the Kerberos SPN even when dialing by IP.
fn jdbc_target(
    host: &str,
    endpoint: &Endpoint,
    discovered: Option<std::net::SocketAddr>,
) -> (String, u16, String) {
    let name = endpoint.server_name.as_deref().unwrap_or(host).to_owned();
    let (address, port) = match discovered {
        Some(std::net::SocketAddr::V6(v6)) if v6.scope_id() != 0 => {
            (format!("{}%{}", v6.ip(), v6.scope_id()), v6.port())
        }
        Some(addr) => (addr.ip().to_string(), addr.port()),
        None => (host.to_owned(), endpoint.port),
    };
    (address, port, name)
}

impl Client {
    pub(super) async fn connect(endpoint: &Endpoint) -> Result<Self, String> {
        let (host, instance) = super::validated_target(endpoint)?;
        let discovered = match instance {
            Some(instance) => Some(super::browser::resolve(host, instance).await?),
            None => None,
        };
        let (address, port, service) = jdbc_target(host, endpoint, discovered);
        let vault = vault::validate(endpoint)?;
        let alias = if let Some(target) = &vault {
            target.key()
        } else {
            if endpoint.sql_keystore_password.is_empty() {
                return Err("An Always Encrypted keystore password is required".into());
            }
            endpoint
                .sql_key_alias
                .as_deref()
                .filter(|name| !name.is_empty())
                .ok_or("Choose the trusted Always Encrypted key alias")?
        };
        let mut command = process::launcher(endpoint).await?;
        let workspace = process::Workspace::prepare(endpoint).await?;
        // Resolve the grant only after validating the destination and
        // snapshotting the pinned key. Never add credentials to a launch argument.
        let token = super::access_token(endpoint).await?;
        let mut child = command
            .current_dir(workspace.directory.path())
            .spawn()
            .map_err(|_| process::JDK)?;
        let mut input = child.stdin.take().ok_or(process::JDK)?;
        let mut output = BufReader::new(child.stdout.take().ok_or(process::JDK)?);
        let port = port.to_string();
        let (method, user, credential) = match token.as_ref() {
            Some(value) => ("token", "", value.as_str()),
            None if endpoint.sql_kerberos => ("gss", "", ""),
            None => ("sql", endpoint.user.as_str(), endpoint.password.as_str()),
        };
        let packet = endpoint
            .sql_packet_size
            .map(|value| value.to_string())
            .unwrap_or_default();
        // JDBC accepts whole seconds. The enclosing Rust deadline still
        // enforces the exact millisecond budget, including helper startup.
        let login_seconds = endpoint
            .sql_connect_timeout_ms
            .map(|ms| ms.div_ceil(1000).to_string())
            .unwrap_or_default();
        let fields = [
            address.as_str(),
            &port,
            &endpoint.database,
            user,
            credential,
            &service,
            workspace.ca,
            workspace.keystore,
            &endpoint.sql_keystore_password,
            alias,
            if endpoint.sql_strict { "1" } else { "0" },
            endpoint.sql_application_name.as_deref().unwrap_or("dbunk"),
            if endpoint.read_only {
                "ReadOnly"
            } else {
                "ReadWrite"
            },
            endpoint.sql_enclave_hgs.as_deref().unwrap_or(""),
            method,
            endpoint.sql_workstation_id.as_deref().unwrap_or(""),
            &packet,
            &login_seconds,
        ];
        wire::login(&mut input, &mut output, fields).await?;
        Ok(Self {
            vault,
            child,
            input,
            output,
            _workspace: workspace,
        })
    }

    pub(super) async fn execute(
        &mut self,
        sql: &str,
        params: &[EncryptedParameter],
        limits: Limits,
        sink: Option<Sink>,
    ) -> Result<Rows, String> {
        if sink.as_ref().is_some_and(Sink::cancelled) {
            return Err("Table export cancelled".into());
        }
        wire::request(&mut self.input, sql, params).await?;
        let mut broker = self
            .vault
            .as_ref()
            .map(|target| target.broker(&mut self.input));
        if let Some(sink) = sink {
            wire::export(&mut self.output, sink, broker.as_mut()).await?;
            Ok(Rows::default())
        } else {
            wire::collect(&mut self.output, limits, broker.as_mut()).await
        }
    }
}
