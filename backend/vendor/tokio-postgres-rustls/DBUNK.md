# PostgreSQL direct TLS

Source is [tokio-postgres-rustls 0.14.0](https://crates.io/crates/tokio-postgres-rustls/0.14.0) under its included license. When the caller offers the [PostgreSQL ALPN protocol](https://www.postgresql.org/docs/current/protocol-flow.html#PROTOCOL-FLOW-SSL), the connector checks the negotiated protocol before exposing the stream for startup or cancellation. Standard SSLRequest connections do not offer ALPN. Remove this patch when the upstream connector can enforce this check.

The packaged Docker integration suite and its test credentials are excluded. The application suite exercises both handshakes against temporary PostgreSQL servers and checks that a peer without ALPN never receives the startup packet.
