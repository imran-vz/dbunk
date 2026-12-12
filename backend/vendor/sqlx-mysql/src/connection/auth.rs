use bytes::buf::Chain;
use bytes::Bytes;
use digest::{Digest, OutputSizeUser};
use generic_array::GenericArray;
use rand::thread_rng;
use rsa::{Oaep, RsaPublicKey};
use sha1::Sha1;
use sha2::{Sha256, Sha512};

use crate::error::Error;
use crate::options::parse_server_key;
use crate::protocol::auth::AuthPlugin;
use crate::MySqlConnectOptions;

/// A challenge belongs to the active plugin. Replace both together on a
/// switch so full authentication cannot accidentally use the greeting nonce.
pub(super) struct Authentication<'a> {
    options: &'a MySqlConnectOptions,
    is_tls: bool,
    nonce: Chain<Bytes, Bytes>,
    expecting: Next,
}

enum Next {
    Result,
    CachingStatus,
    PublicKey,
}

impl<'a> Authentication<'a> {
    pub(super) fn new(
        options: &'a MySqlConnectOptions,
        is_tls: bool,
        nonce: Chain<Bytes, Bytes>,
    ) -> Self {
        Self {
            options,
            is_tls,
            nonce,
            expecting: Next::Result,
        }
    }

    pub(super) fn switch(&mut self, plugin: AuthPlugin, nonce: Bytes) -> Result<Vec<u8>, Error> {
        use bytes::Buf;
        self.nonce = nonce.chain(Bytes::new());
        self.scramble(plugin)
    }

    pub(super) fn scramble(&mut self, plugin: AuthPlugin) -> Result<Vec<u8>, Error> {
        self.expecting = Next::Result;
        let password = self.options.password.as_deref().unwrap_or_default();
        if matches!(
            plugin,
            AuthPlugin::Sha256Password | AuthPlugin::CachingSha2Password
        ) && self.nonce.first_ref().len() + self.nonce.last_ref().len() != 20
        {
            return Err(err_protocol!("invalid MySQL SHA-2 challenge"));
        }
        match plugin {
            AuthPlugin::CachingSha2Password | AuthPlugin::MySqlNativePassword
                if password.is_empty() =>
            {
                Ok(Vec::new())
            }
            AuthPlugin::CachingSha2Password => {
                self.expecting = Next::CachingStatus;
                Ok(scramble_sha256(password, &self.nonce).to_vec())
            }
            AuthPlugin::MySqlNativePassword => Ok(scramble_sha1(password, &self.nonce).to_vec()),
            AuthPlugin::MariaDbEd25519 => sign_ed25519(password, &self.nonce),
            // For sha256_password the public key request is itself the
            // authentication response in the greeting or switch packet.
            AuthPlugin::Sha256Password => self.full_auth(0x01),
            AuthPlugin::MySqlClearPassword => Ok(to_asciz(password)),
        }
    }

    pub(super) fn more_data(&mut self, packet: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        match (std::mem::replace(&mut self.expecting, Next::Result), packet) {
            // The server still owes the final OK or ERR packet.
            (Next::CachingStatus, [0x01, 0x03]) => Ok(None),
            (Next::CachingStatus, [0x01, 0x04]) => self.full_auth(0x02).map(Some),
            (Next::PublicKey, [0x01, pem @ ..]) => {
                let key = parse_server_key(pem)?;
                self.encrypt_password(&key).map(Some)
            }
            _ => Err(err_protocol!("unexpected MySQL authentication data")),
        }
    }

    fn full_auth(&mut self, request: u8) -> Result<Vec<u8>, Error> {
        let password = self.options.password.as_deref().unwrap_or_default();
        if self.is_tls || password.is_empty() {
            return Ok(to_asciz(password));
        }
        if let Some(key) = &self.options.server_public_key {
            return self.encrypt_password(key);
        }
        if !self.options.allow_public_key_retrieval {
            return Err(err_protocol!("MySQL RSA public key retrieval is disabled. Provide a trusted server key or use TLS"));
        }
        self.expecting = Next::PublicKey;
        Ok(vec![request])
    }

    fn encrypt_password(&self, key: &RsaPublicKey) -> Result<Vec<u8>, Error> {
        let (a, b) = (self.nonce.first_ref(), self.nonce.last_ref());
        let mut nonce = [0u8; 20];
        if a.len() + b.len() != nonce.len() {
            return Err(err_protocol!("invalid MySQL SHA-2 challenge"));
        }
        nonce[..a.len()].copy_from_slice(a);
        nonce[a.len()..].copy_from_slice(b);
        let mut pass = zeroize::Zeroizing::new(to_asciz(
            self.options.password.as_deref().unwrap_or_default(),
        ));
        xor_eq(&mut pass, &nonce);
        key.encrypt(&mut thread_rng(), Oaep::new::<Sha1>(), &pass)
            .map_err(|_| err_protocol!("could not encrypt the MySQL password with the server key"))
    }
}

fn sign_ed25519(password: &str, nonce: &Chain<Bytes, Bytes>) -> Result<Vec<u8>, Error> {
    use ed25519_dalek::{hazmat, VerifyingKey};
    use zeroize::Zeroizing;

    let (first, rest) = (nonce.first_ref(), nonce.last_ref());
    let mut challenge = [0; AuthPlugin::ED25519_NONCE_BYTES];
    if first.len() + rest.len() != challenge.len() {
        return Err(err_protocol!("invalid MariaDB Ed25519 challenge"));
    }
    challenge[..first.len()].copy_from_slice(first);
    challenge[first.len()..].copy_from_slice(rest);

    // MariaDB expands the variable-length password directly with SHA-512.
    // SigningKey expects a fixed 32-byte seed and would hash it again.
    // Both the scalar and nonce prefix come from the same digest, and the
    // public key must be derived locally from this exact expanded key.
    let digest: Zeroizing<[u8; 64]> = Zeroizing::new(Sha512::digest(password.as_bytes()).into());
    let secret = hazmat::ExpandedSecretKey::from_bytes(&digest);
    let public = VerifyingKey::from(&secret);
    let signature = hazmat::raw_sign::<Sha512>(&secret, &challenge, &public);
    Ok(signature.to_bytes().to_vec())
}

#[test]
fn ed25519_matches_mariadb_reference_in_greeting_and_switch() {
    use bytes::Buf;

    // MariaDB server, plugin/auth_ed25519/ed25519-t.c.
    let expected = concat!(
        "e83dc93f433f33355649ee23aa7592d61a1123090884f58d3063423a24e43054",
        "73febba858a2f93923554feea76a44753887ab2f140e854f0fe57ca0b0648a0e"
    );
    for split in [8, 32] {
        let mut challenge = Bytes::from(vec![b'A'; 32]);
        let nonce = challenge.split_to(split).chain(challenge);
        assert_eq!(
            hex::encode(sign_ed25519("foobar", &nonce).unwrap()),
            expected
        );
    }
}

fn scramble_sha1(
    password: &str,
    nonce: &Chain<Bytes, Bytes>,
) -> GenericArray<u8, <Sha1 as OutputSizeUser>::OutputSize> {
    // SHA1( password ) ^ SHA1( seed + SHA1( SHA1( password ) ) )
    // https://mariadb.com/kb/en/connection/#mysql_native_password-plugin

    let mut ctx = Sha1::new();

    ctx.update(password);

    let mut pw_hash = ctx.finalize_reset();

    ctx.update(pw_hash);

    let pw_hash_hash = ctx.finalize_reset();

    ctx.update(nonce.first_ref());
    ctx.update(nonce.last_ref());
    ctx.update(pw_hash_hash);

    let pw_seed_hash_hash = ctx.finalize();

    xor_eq(&mut pw_hash, &pw_seed_hash_hash);

    pw_hash
}

fn scramble_sha256(
    password: &str,
    nonce: &Chain<Bytes, Bytes>,
) -> GenericArray<u8, <Sha256 as OutputSizeUser>::OutputSize> {
    // XOR(SHA256(password), SHA256(seed, SHA256(SHA256(password))))
    // https://mariadb.com/kb/en/caching_sha2_password-authentication-plugin/#sha-2-encrypted-password
    let mut ctx = Sha256::new();

    ctx.update(password);

    let mut pw_hash = ctx.finalize_reset();

    ctx.update(pw_hash);

    let pw_hash_hash = ctx.finalize_reset();

    ctx.update(nonce.first_ref());
    ctx.update(nonce.last_ref());
    ctx.update(pw_hash_hash);

    let pw_seed_hash_hash = ctx.finalize();

    xor_eq(&mut pw_hash, &pw_seed_hash_hash);

    pw_hash
}

// XOR(x, y)
// If len(y) < len(x), wrap around inside y
fn xor_eq(x: &mut [u8], y: &[u8]) {
    for (byte, mask) in x.iter_mut().zip(y.iter().cycle()) {
        *byte ^= mask;
    }
}

fn to_asciz(s: &str) -> Vec<u8> {
    let mut z = String::with_capacity(s.len() + 1);
    z.push_str(s);
    z.push('\0');

    z.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Buf;
    use rand::{rngs::StdRng, SeedableRng};
    use rsa::{
        pkcs1::EncodeRsaPublicKey,
        pkcs8::{EncodePublicKey, LineEnding},
        RsaPrivateKey,
    };

    fn login(options: &MySqlConnectOptions, tls: bool) -> Authentication<'_> {
        Authentication::new(
            options,
            tls,
            Bytes::from_static(&[1; 8]).chain(Bytes::from_static(&[1; 12])),
        )
    }

    #[test]
    fn rsa_policy_only_applies_when_full_auth_needs_a_key() {
        let opts = MySqlConnectOptions::new()
            .password("test")
            .allow_public_key_retrieval(false);
        let mut auth = login(&opts, false);
        assert!(auth.scramble(AuthPlugin::Sha256Password).is_err());
        auth.scramble(AuthPlugin::CachingSha2Password).unwrap();
        assert!(auth.more_data(&[1, 3]).unwrap().is_none());
        assert!(auth.more_data(&[1, 4]).is_err());
        auth.scramble(AuthPlugin::CachingSha2Password).unwrap();
        assert!(auth.more_data(&[1, 4]).is_err());

        let mut auth = login(&opts, true);
        assert_eq!(
            auth.scramble(AuthPlugin::Sha256Password).unwrap(),
            b"test\0"
        );
        auth.scramble(AuthPlugin::CachingSha2Password).unwrap();
        assert_eq!(auth.more_data(&[1, 4]).unwrap().unwrap(), b"test\0");
    }

    #[test]
    fn explicit_key_precedes_retrieval_and_uses_the_active_plugin_challenge() {
        let private = RsaPrivateKey::new(&mut StdRng::seed_from_u64(42), 2048).unwrap();
        let public = private.to_public_key();
        let pem = public.to_public_key_pem(LineEnding::LF).unwrap();
        let rsa_pem = public.to_pkcs1_pem(LineEnding::CRLF).unwrap();
        let plain = MySqlConnectOptions::new().password("fixture");
        let terminated = format!("{pem}\0");
        assert!(parse_server_key(format!("{terminated}\0").as_bytes()).is_err());
        assert!(parse_server_key(format!("{terminated}{pem}").as_bytes()).is_err());
        for configured in [&pem, &rsa_pem, &terminated] {
            let opts = plain
                .clone()
                .server_public_key_pem(configured.as_bytes())
                .unwrap();
            let mut auth = login(&opts, false);
            let response = auth.scramble(AuthPlugin::Sha256Password).unwrap();
            let unmask = |bytes: &[u8], byte| {
                let mut clear = private.decrypt(Oaep::new::<Sha1>(), bytes).unwrap();
                xor_eq(&mut clear, &[byte]);
                assert_eq!(clear, b"fixture\0");
            };
            unmask(&response, 1);
            auth.switch(
                AuthPlugin::CachingSha2Password,
                Bytes::from_static(&[5; 20]),
            )
            .unwrap();
            unmask(&auth.more_data(&[1, 4]).unwrap().unwrap(), 5);
            assert!(auth.more_data(&[1, 4]).is_err());
        }
        let mut reply = vec![1];
        reply.extend_from_slice(pem.as_bytes());
        reply.push(0);
        let mut auth = login(&plain, false);
        assert_eq!(auth.scramble(AuthPlugin::Sha256Password).unwrap(), [1]);
        assert_eq!(auth.more_data(&reply).unwrap().unwrap().len(), 256);
        auth.scramble(AuthPlugin::CachingSha2Password).unwrap();
        assert_eq!(auth.more_data(&[1, 4]).unwrap().unwrap(), [2]);
        assert_eq!(auth.more_data(&reply).unwrap().unwrap().len(), 256);
        assert!(plain
            .server_public_key_pem(pem.repeat(2).as_bytes())
            .is_err());
    }

    #[test]
    fn malformed_challenges_status_and_key_packets_fail_without_echoing_material() {
        let opts = MySqlConnectOptions::new().password("test");
        let mut auth = login(&opts, false);
        let key_material = b"PRIVATE DATA";
        let error = opts
            .clone()
            .server_public_key_pem(key_material)
            .unwrap_err();
        assert!(!error.to_string().contains("PRIVATE DATA"));
        assert!(opts
            .clone()
            .server_public_key_pem(&vec![0; 16 * 1024 + 1])
            .is_err());
        for plugin in [AuthPlugin::Sha256Password, AuthPlugin::CachingSha2Password] {
            assert!(auth.switch(plugin, Bytes::new()).is_err());
        }
        for data in [&[][..], &[1], &[1, 4, 5], &[2, 3]] {
            let mut auth = login(&opts, false);
            auth.scramble(AuthPlugin::CachingSha2Password).unwrap();
            assert!(auth.more_data(data).is_err());
            auth.scramble(AuthPlugin::Sha256Password).unwrap();
            assert!(auth.more_data(data).is_err());
        }
    }
}
