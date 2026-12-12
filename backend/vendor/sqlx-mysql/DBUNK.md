# SQLx MySQL and core 0.8.6

Both directories contain the published crate sources, normalized manifests
and MIT and Apache 2.0 licenses from SQLx commit
`bab1b022bd56a64f9a08b46b36b97c5cff19d77e`.

| Crate | SHA-256 of the original .crate archive |
| --- | --- |
| sqlx-mysql | `aa003f0038df784eb8fecbbac13affe3da23b45194bd57dba231c8f48199c526` |
| sqlx-core | `ee6798b1838b6a0f69c007c133b8df5866302197e404e8b6ee8ed3e3a5e68dc6` |

Both Cargo roots patch these crates together. In sqlx-mysql,
`MySqlConnectOptions::ssl_versions` stores the selected versions on the
connection options. The SSL upgrade requires VerifyCa or VerifyIdentity
when a list is present. Cloning the options preserves the policy for
reconnected, cancellation and schema sockets. SQLx URLs omit the list.

In sqlx-core, `net::tls::handshake_with_versions` applies the selected
versions to the rustls builder before authentication. Other SQLx drivers
keep the upstream handshake entry point and default versions. The MySQL
session test uses a loopback TLS peer to check the negotiated ceiling,
an incompatible floor and the original hostname through the socket bridge.

When upgrading, reapply the changes in sqlx-mysql's `options/mod.rs`
and `connection/tls.rs` and sqlx-core's `net/tls/mod.rs` and
`net/tls/tls_rustls.rs` until upstream provides per-connection TLS versions.
