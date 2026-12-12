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

## Authentication

MariaDB's [Ed25519 plugin](https://mariadb.com/docs/server/reference/plugins/authentication-plugins/authentication-plugin-ed25519)
selects `client_ed25519` on the wire. Keep the changes in `protocol/auth.rs`,
`protocol/connect/{handshake,auth_switch}.rs` and `connection/auth.rs`.
The connector signs the 32-byte challenge with ed25519-dalek. The
[MariaDB reference](https://github.com/MariaDB/server/blob/11.4/plugin/auth_ed25519/ref10/sign.c)
expands the entire password with SHA-512. The low-level signing API accepts
this expanded key and its locally derived public key. The
[reference vector](https://github.com/MariaDB/server/blob/11.4/plugin/auth_ed25519/ed25519-t.c)
covers both contiguous and split challenges.

Keep the `connection/establish.rs` guard and `options/mod.rs` documentation.
Both initial greetings and authentication switches require explicit opt-in
and verified server identity for `mysql_clear_password`.

The SHA-2 password plugins use a trusted RSA public key on a non-TLS
connection when supplied. Set `allow_public_key_retrieval(false)` to refuse
server-supplied keys. The default preserves SQLx's retrieval behavior.
The RSA key protects the password exchange only. Use verified TLS for
server identity and session confidentiality. The connector accepts a single
PEM public key (SPKI or PKCS#1, 2048 to 4096 bits, up to 16 KiB), retains
the parsed key when cloning options and never includes it in URLs.

Keep the authentication state machine in `connection/{auth,establish}.rs`.
The SHA-256 key request travels in the initial or switched response.
Caching SHA-2 uses the latest challenge if full authentication follows a
switch, and waits for the final OK even after a fast-auth success packet.
`connection/stream.rs` bounds login packets before allocation, and the
greeting, switch and error decoders reject truncated data.
