//! One owned read-only capture; all cells share one SELECT snapshot. Row/cell guards bound protocol values;
//! server type-output execution and filesystem/DNS work are not RSS guarantees.
use super::{
    connect_spec::ResolvedPostgresConnectSpec,
    dedicated::DriverJoins,
    native_catalog::{begin_snapshot, owned_read, CatalogError},
};
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;
mod bounds;
mod reader;
mod sql;
#[cfg(test)]
mod tests;
mod types;
pub use types::*;
pub(crate) async fn read(
    spec: &ResolvedPostgresConnectSpec,
    drivers: &DriverJoins,
    cancellation: watch::Receiver<u64>,
    connection: String,
    request: TableExportRequest,
) -> Result<TableExportCapture, CatalogError> {
    request.validate()?;
    owned_read(
        spec,
        drivers,
        cancellation,
        Duration::from_secs(30),
        move |client, timeout| Box::pin(reader::read(client, timeout, connection, request)),
    )
    .await
}

pub(crate) async fn stream(
    spec: &ResolvedPostgresConnectSpec,
    drivers: &DriverJoins,
    cancellation: watch::Receiver<u64>,
    connection: String,
    request: TableExportRequest,
    sink: crate::backend::table_stream::Sink,
) -> Result<(), CatalogError> {
    request.validate()?;
    if sink.cancelled() {
        return Err(CatalogError::Cancelled);
    }
    let cancel = sink.cancellation();
    owned_read(
        spec,drivers,cancellation,Duration::from_secs(300),
        move |client, timeout| Box::pin(async move {
            // A file job can close while waiting for the first row, before
            // channel backpressure can signal the producer. Returning an error
            // lets owned_read cancel the query and drain the tracked socket.
            let cancelled=async {
                while !cancel.is_cancelled() {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            };
            tokio::select! {
                biased;
                _=cancelled => Err(CatalogError::Cancelled),
                result=reader::read_into(client,timeout,connection,request,Some(sink)) => result.map(|_|()),
            }
        })
    ).await
}
