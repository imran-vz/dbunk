use super::*;
use tokio::io::duplex;

struct FakeTicket;
impl Mechanism for FakeTicket {
    async fn step(&mut self, token: Option<Vec<u8>>) -> io::Result<Step> {
        match token.as_deref() {
            None => Ok(Step {
                response: vec![0, 1, 0, 2],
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

const START: &[u8] = b"R\0\0\0\x08\0\0\0\x07";
const OK: &[u8] = b"R\0\0\0\x08\0\0\0\0";

#[tokio::test]
async fn mutual_exchange_passes_one_real_authentication_ok_and_leaves_the_session_intact() {
    let (stream, mut server) = duplex(128);
    let stream = Stream::new(stream, Some(FakeTicket));
    let peer = async {
        let len = server.read_u32().await.unwrap() as usize;
        assert!((9..128).contains(&len));
        let mut startup = vec![0u8; len - 4];
        server.read_exact(&mut startup).await.unwrap();
        assert_eq!(&startup[..4], &[0, 3, 0, 0]);
        server.write_all(START).await.unwrap();
        let mut response = [0; 9];
        server.read_exact(&mut response).await.unwrap();
        assert_eq!(&response, b"p\0\0\0\x08\0\x01\0\x02");
        server
            .write_all(b"R\0\0\0\x0d\0\0\0\x08reply")
            .await
            .unwrap();
        server.write_all(OK).await.unwrap();
        server
            .write_all(b"S\0\0\0\x16server_version\0")
            .await
            .unwrap();
        server.write_all(b"17\0Z\0\0\0\x05I").await.unwrap();
    };
    let client = async {
        let mut config = tokio_postgres::Config::new();
        config
            .ssl_mode(tokio_postgres::config::SslMode::Disable)
            .user("test");
        let (_, connection) = config
            .connect_raw(stream, tokio_postgres::NoTls)
            .await
            .unwrap();
        assert_eq!(connection.parameter("server_version"), Some("17"));
    };
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(peer, client);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn kerberos_never_downgrades_or_trusts_an_unconfirmed_authentication_ok() {
    for packet in [
        OK.to_vec(),
        [START, OK].concat(),
        b"R\0\0\0\x08\0\0\0\x03".to_vec(),
        b"R\0\0\0\x08\0\0\0\x0a".to_vec(),
        b"R\xff\xff\xff\xff".to_vec(),
        b"E\0\0\0\x0dprivate!\0".to_vec(),
        [START, b"R\0\0\0\x0d\0\0\0\x08other"].concat(),
    ] {
        let (stream, mut server) = duplex(128);
        server.write_all(&packet).await.unwrap();
        server.shutdown().await.unwrap();
        let mut config = tokio_postgres::Config::new();
        config
            .ssl_mode(tokio_postgres::config::SslMode::Disable)
            .user("test");
        let stream = Stream::new(stream, Some(FakeTicket));
        let Err(error) = config.connect_raw(stream, tokio_postgres::NoTls).await else {
            panic!("accepted an unconfirmed Kerberos login");
        };
        assert!(is_denied(&error), "{error:?}");
        assert!(!format!("{error:?}").contains("private"));
    }
}

#[tokio::test]
async fn cancelled_exchange_drops_the_only_socket_before_a_late_token() {
    let (stream, mut server) = duplex(128);
    server.write_all(START).await.unwrap();
    let mut stream = Stream::new(stream, Some(FakeTicket));
    let mut read = Box::pin(stream.read_u8());
    assert!(futures_util::poll!(read.as_mut()).is_pending());
    drop(read);
    drop(stream);
    let mut sent = Vec::new();
    server.read_to_end(&mut sent).await.unwrap();
    assert_eq!(&sent, b"p\0\0\0\x08\0\x01\0\x02");
}
