//! No system ticket or socket. An unambiguous test marker stands in for
//! the GSS provider; the real driver sends PostgreSQL startup and cancel.
use super::super::Step;
use super::*;
use crate::postgres::dedicated::wire::{Observed, WireState, WireTransaction};
use tokio::io::{duplex, DuplexStream};
use tokio_postgres::{config::SslMode, Config, NoTls};

struct Fake;
impl Mechanism for Fake {
    async fn step(&mut self, token: Option<Vec<u8>>) -> io::Result<Step> {
        match token.as_deref() {
            None => Ok(Step {
                response: b"init".to_vec(),
                complete: false,
            }),
            Some(b"reply") => Ok(Step {
                response: Vec::new(),
                complete: true,
            }),
            _ => Err(denied()),
        }
    }
}
impl Protection for Fake {
    fn limit(&self, max: u32) -> io::Result<usize> {
        assert_eq!(max, 16380);
        Ok(7)
    }
    fn wrap(&self, input: &[u8]) -> io::Result<Vec<u8>> {
        assert!(input.len() <= 7);
        Ok([b"!".as_slice(), input].concat())
    }
    fn unwrap(&self, input: &[u8]) -> io::Result<Vec<u8>> {
        input
            .strip_prefix(b"!")
            .map(<[u8]>::to_vec)
            .ok_or_else(denied)
    }
}

async fn accept(peer: &mut DuplexStream) {
    let mut request = [0; 8];
    peer.read_exact(&mut request).await.unwrap();
    assert_eq!(
        u32::from_be_bytes(request[4..].try_into().unwrap()),
        80877104
    );
    peer.write_all(b"G").await.unwrap();
    let mut init = [0; 8];
    peer.read_exact(&mut init).await.unwrap();
    assert_eq!(&init, b"\0\0\0\x04init");
    peer.write_all(b"\0\0\0\x05reply").await.unwrap();
}

async fn receive_packet(peer: &mut DuplexStream) -> Vec<u8> {
    let mut packet = vec![];
    loop {
        let size = peer.read_u32().await.unwrap() as usize;
        assert!((2..=8).contains(&size));
        assert_eq!(peer.read_u8().await.unwrap(), b'!');
        let mut bytes = vec![0; size - 1];
        peer.read_exact(&mut bytes).await.unwrap();
        packet.extend(bytes);
        if packet.len() >= 4 {
            let len = u32::from_be_bytes(packet[..4].try_into().unwrap()) as usize;
            assert!(len <= 512 && packet.len() <= len);
            if packet.len() == len {
                return packet;
            }
        }
    }
}

#[tokio::test]
async fn fragmented_startup_observation_and_cancel_each_use_a_separate_gss_context() {
    let (first, mut initial) = duplex(3);
    let (second, mut cancellation) = duplex(2);
    let peer = async {
        accept(&mut initial).await;
        let packet = receive_packet(&mut initial).await;
        assert_eq!(&packet[4..8], &[0, 3, 0, 0]);
        let response = b"R\0\0\0\x08\0\0\0\0K\0\0\0\x0c\0\0\0\x2a\0\0\0\x23Z\0\0\0\x05I";
        for part in response.chunks(5) {
            initial.write_u32((1 + part.len()) as u32).await.unwrap();
            initial.write_all(b"!").await.unwrap();
            initial.write_all(part).await.unwrap();
        }
        accept(&mut cancellation).await;
        let cancel = receive_packet(&mut cancellation).await;
        assert_eq!(cancel, b"\0\0\0\x10\x04\xd2\x16\x2e\0\0\0\x2a\0\0\0\x23");
    };
    let client = async {
        let mut config = Config::new();
        config.user("test").ssl_mode(SslMode::Disable);
        let wire = WireState::new();
        let secured = negotiate(first, Fake).await.unwrap();
        let (client, _connection) = config
            .connect_raw(Observed::gss(secured, wire.clone()), NoTls)
            .await
            .unwrap();
        assert_eq!(wire.key_pid(), Some(42));
        assert_eq!(wire.transaction(), Some(WireTransaction::Idle));
        assert!(wire.encrypted());
        let secured = negotiate(second, Fake).await.unwrap();
        client
            .cancel_token()
            .cancel_query_raw(secured, NoTls)
            .await
            .unwrap();
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        tokio::join!(peer, client);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn refusal_or_failed_mutual_exchange_never_sends_startup() {
    for reply in [
        b"N".as_slice(),
        b"Eprivate",
        b"G\0\0\0\0",
        b"G\x00\x01\0\0",
        b"G\0\0\0\x03bad",
    ] {
        let (stream, mut peer) = duplex(64);
        peer.write_all(reply).await.unwrap();
        peer.shutdown().await.unwrap();
        assert!(negotiate(stream, Fake).await.is_err());
        let mut sent = vec![];
        peer.read_to_end(&mut sent).await.unwrap();
        assert_eq!(&sent[..8], REQUEST);
        if reply[0] == b'G' {
            assert_eq!(&sent[8..], b"\0\0\0\x04init");
        } else {
            assert_eq!(sent.len(), 8);
        }
    }
}

#[tokio::test]
async fn invalid_record_or_truncation_never_reaches_the_driver() {
    for record in [
        b"\0\0\0\0".as_slice(),
        b"\0\0\x40\0",
        b"\0\0\0\x03abc",
        b"\0\0\0\x05!x",
        b"\0\0",
        b"\0\0\0\x01!",
    ] {
        let (socket, mut peer) = duplex(128);
        let (protected, ()) = tokio::join!(negotiate(socket, Fake), accept(&mut peer));
        let mut stream = protected.unwrap();
        peer.write_all(record).await.unwrap();
        peer.shutdown().await.unwrap();
        let mut input = vec![];
        assert!(stream.read_to_end(&mut input).await.is_err());
        assert!(input.is_empty());
    }
}
