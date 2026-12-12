# Tiberius 0.12.3

The source and licenses here come from the published tiberius 0.12.3 crate.
Its SHA-256 is a1446cb4198848d1562301a3340424b4f425ef79f35ef9ee034769a9dd92c10d.
The upstream commit is c34fab2e14c52ab74519d073d7a7b65bd023fc1a.

The Cargo manifest omits upstream dev/test targets. dbunk uses this copy
through a Cargo patch because the published driver always performs PRELOGIN
before TLS and cannot decode a TDS 8.0 login acknowledgement.

The local rustls transport uses tokio-rustls 0.26 and accepts an in-memory
root store and an explicit list of TLS protocol versions. Both forms of TLS
negotiation use that list. Strict mode starts verified TLS before sending PRELOGIN, offers
only tds/8.0 and requires a matching LOGINACK. TDS 8.0 retains 64-bit row
counts and 32-bit error lines despite its smaller numeric version field.
The SQL Server adapter tests cover these changes with an in-memory TLS peer.

Protocol references are [MS-TDS version negotiation](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-tds/6809de85-1665-44ad-a459-6f6621e02257)
and [the ALPN identifier](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-tds/9d8480d7-7c33-4592-a66f-48d8bf927662).

In explicit TDS 7.x trust-server-certificate mode, the TLS 1.2 verifier
supports SQL Server's generated v1 certificates. It verifies the handshake
signature against the certificate's public key with rustls's configured
algorithms. Verified modes still require a trusted certificate and hostname.
