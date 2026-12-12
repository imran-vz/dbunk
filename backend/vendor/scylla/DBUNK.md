# Scylla Rust driver 1.10.0

The library sources, README and normalized Cargo manifest come from the
[crates.io release](https://crates.io/crates/scylla/1.10.0).
The release archive SHA-256 is 3f26fa42ed36f44d8d252f309d7d225dae850dcf10dfe6f8aabb92b62353ee53.
The MIT and Apache 2.0 license files come from the matching upstream revision
[c241e54c](https://github.com/scylladb/scylla-rust-driver/tree/c241e54c3b0a0316e5a9828fecafd4e293e7ea5a).
Integration tests, benchmarks and dev dependencies are omitted.

Dbunk adds a rustls route callback in src/client/session.rs, src/network/tls.rs
and src/network/connection.rs. For each connection, after address translation
and before TCP connect, the callback selects a socket and TLS server name.
The optional peer UUID distinguishes discovered nodes behind the same
SNI proxy. A routing error terminates that connection attempt. The existing
TLS contexts retain their behavior. Review this hook when upgrading the driver.
