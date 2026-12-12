# libgssapi 0.4.6

The library sources and normalized Cargo manifest come from the
[published libgssapi 0.4.6 crate](https://crates.io/crates/libgssapi/0.4.6).
Its SHA-256 is 724dbcd1f871da9c67983537a47ac510c278656f6392418ad67c7a52720e54b2.
The [MIT license](https://github.com/estokes/libgssapi/blob/f82ed955131efaa57a5d2fcb50c227160f9cb842/LICENSE)
comes from the exact upstream revision named in the crate's VCS metadata.
The copyright placeholders are present in the original license.

The manifest points to this note. Examples and the upstream lockfile are
omitted. Trailing whitespace has been removed from the Rust sources.

GSS may return a null pointer and a zero length for the last token during
mutual authentication. Rust requires a non-null pointer even for an empty
slice. The local buffer accessors in [util.rs](src/util.rs) return empty
slices directly in that case, including mutable and optional IOV access.
The tests in that file require no Kerberos tickets.

The local client context checks confidentiality on wrapped and unwrapped
GSS records and asks the provider how much data fits a PostgreSQL packet.
