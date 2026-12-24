//! A stand-in for the Azure SQL gateway, which sends its clients elsewhere
//! (`spec/12-message-store.md` §5.10). SQL Server and SQL Edge never do.

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// One TDS packet, as a server sends it.
fn packet(body: &[u8]) -> Vec<u8> {
    let length = u16::try_from(body.len() + 8).unwrap().to_be_bytes();
    let mut packet = vec![0x04, 0x01, length[0], length[1], 0, 0, 1, 0];
    packet.extend_from_slice(body);
    packet
}

/// The pre-login answer: a version, and no encryption.
fn prelogin() -> Vec<u8> {
    let mut body = vec![0, 0, 11, 0, 6, 1, 0, 17, 0, 1, 0xFF];
    body.extend_from_slice(&[15, 0, 0, 0, 0, 0, 2]);
    packet(&body)
}

/// The login answer of a gateway: go to `host:port`.
fn redirect(host: &str, port: u16) -> Vec<u8> {
    let mut data = vec![0];
    data.extend_from_slice(&port.to_le_bytes());
    data.extend_from_slice(&u16::try_from(host.len()).unwrap().to_le_bytes());
    data.extend(host.encode_utf16().flat_map(u16::to_le_bytes));
    let mut change = vec![20];
    change.extend_from_slice(&u16::try_from(data.len()).unwrap().to_le_bytes());
    change.extend_from_slice(&data);
    change.extend_from_slice(&[0, 0]);
    let mut body = vec![0xE3];
    body.extend_from_slice(&u16::try_from(change.len()).unwrap().to_le_bytes());
    body.extend_from_slice(&change);
    body.extend_from_slice(&[0xFD, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    packet(&body)
}

/// A gateway that sends one client to `host:port`, and what it was sent.
#[allow(clippy::redundant_pub_crate)]
pub(crate) async fn gateway(host: &str, port: u16) -> (u16, JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let own = listener.local_addr().unwrap().port();
    let answer = redirect(host, port);
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0; 8192];
        let _ = socket.read(&mut buffer).await.unwrap();
        socket.write_all(&prelogin()).await.unwrap();
        let read = socket.read(&mut buffer).await.unwrap();
        socket.write_all(&answer).await.unwrap();
        buffer.truncate(read);
        buffer
    });
    (own, task)
}
