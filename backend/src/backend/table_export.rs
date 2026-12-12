//! Committed relation reads on the owning document. The caller either retains
//! a bounded capture or drains a stream. Neither path reads the grid or
//! executes user SQL, and the backend does not receive the destination path.
use super::{
    data::{DataDocument, DataError},
    Backend,
};
use crate::postgres::native_table_export;
pub use native_table_export::*;
impl Backend {
    pub async fn stream_table_export(
        &self,
        document: &DataDocument,
        request: TableExportRequest,
        sink: super::table_stream::Sink,
    ) -> Result<(), DataError> {
        request.validate().map_err(DataError::Catalog)?;
        let connection = document.connection_id().to_owned();
        self.object_read(document, move |spec, drivers, cancellation| async move {
            native_table_export::stream(&spec, &drivers, cancellation, connection, request, sink)
                .await
        })
        .await
    }

    pub async fn capture_table_export(
        &self,
        document: &DataDocument,
        request: TableExportRequest,
    ) -> Result<TableExportCapture, DataError> {
        request.validate().map_err(DataError::Catalog)?;
        let connection = document.connection_id().to_owned();
        self.object_read(document, move |spec, drivers, cancellation| async move {
            native_table_export::read(&spec, &drivers, cancellation, connection, request).await
        })
        .await
    }
}
#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod tests;
