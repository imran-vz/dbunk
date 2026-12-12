//! One verified SQL Server session per JVM. The caller takes this client out
//! of its session before awaiting a command and only restores it on a complete
//! response. Never replay a command after an interrupted JDBC exchange.
mod process;
#[cfg(test)]
mod tests;
mod wire;

use super::super::EncryptedParameter;
use super::{Endpoint, Limits, Rows, Sink};
use tokio::{
    io::BufReader,
    process::{Child, ChildStdin, ChildStdout},
};

pub(in crate::backend::remote) struct Client {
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

impl Client {
    pub(super) async fn connect(endpoint: &Endpoint) -> Result<Self, String> {
        let (host, instance) = super::browser::target(&endpoint.host, endpoint.port)?;
        if instance.is_some() || !endpoint.tls || !endpoint.verify {
            return Err(
                "Always Encrypted requires verified TLS and an explicit TCP endpoint".into(),
            );
        }
        let alias = endpoint
            .sql_key_alias
            .as_deref()
            .filter(|name| !name.is_empty())
            .ok_or("Choose the trusted Always Encrypted key alias")?;
        if endpoint.sql_keystore_password.is_empty() {
            return Err("An Always Encrypted keystore password is required".into());
        }
        let mut command = process::launcher().await?;
        let workspace = process::Workspace::prepare(endpoint).await?;
        let mut child = command
            .current_dir(workspace.directory.path())
            .spawn()
            .map_err(|_| process::JDK)?;
        let mut input = child.stdin.take().ok_or(process::JDK)?;
        let mut output = BufReader::new(child.stdout.take().ok_or(process::JDK)?);
        let port = endpoint.port.to_string();
        let fields = [
            host,
            &port,
            &endpoint.database,
            &endpoint.user,
            &endpoint.password,
            endpoint.server_name.as_deref().unwrap_or(""),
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
        ];
        wire::login(&mut input, &mut output, fields).await?;
        Ok(Self {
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
        if let Some(sink) = sink {
            wire::export(&mut self.output, sink).await?;
            Ok(Rows::default())
        } else {
            wire::collect(&mut self.output, limits).await
        }
    }
}
