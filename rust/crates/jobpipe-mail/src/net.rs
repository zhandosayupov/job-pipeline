//! A blocking TLS connection for the mail protocols. Certificates are checked against the same roots as every other
//! request of jobpipe (`ureq`); Python's `imaplib` and `smtplib` do not check them unless they are told to.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

/// Of the connection, and of every single read and write.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(60);
/// The longest line taken from a server (`imaplib._MAXLINE`).
const MAX_LINE: u64 = 1_000_000;

pub type TlsStream = StreamOwned<ClientConnection, TcpStream>;

pub(crate) fn connect(host: &str, port: u16) -> io::Result<TlsStream> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = host.to_owned().try_into().map_err(io::Error::other)?;
    let tls = ClientConnection::new(Arc::new(config), name).map_err(io::Error::other)?;
    let mut last = io::Error::new(io::ErrorKind::NotFound, "the host has no address");
    for addr in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, TIMEOUT) {
            Ok(tcp) => {
                tcp.set_read_timeout(Some(TIMEOUT))?;
                tcp.set_write_timeout(Some(TIMEOUT))?;
                return Ok(StreamOwned::new(tls, tcp));
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// One line without its end. The end of the stream is an error: a server says goodbye first.
pub(crate) fn read_line(from: &mut BufReader<impl Read>) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    from.take(MAX_LINE).read_until(b'\n', &mut line)?;
    if line.pop() != Some(b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the server closed the connection or sent an endless line",
        ));
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(line)
}

pub(crate) fn send(to: &mut BufReader<impl Read + Write>, parts: &[&[u8]]) -> io::Result<()> {
    let to = to.get_mut();
    for p in parts {
        to.write_all(p)?;
    }
    to.flush()
}

/// The text without the password in any form it was sent in, for errors and logs.
pub(crate) fn without_secrets(text: &str, secrets: &[&str]) -> String {
    let known = secrets.iter().filter(|s| !s.is_empty());
    known.fold(text.to_owned(), |text, s| text.replace(s, "***"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_ends_with_a_line_feed_or_the_connection_broke() {
        let mut from = BufReader::new(&b"* OK a\r\nb\nc"[..]);
        assert_eq!(read_line(&mut from).unwrap(), b"* OK a");
        assert_eq!(read_line(&mut from).unwrap(), b"b");
        assert_eq!(
            read_line(&mut from).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn a_server_without_tls_is_not_talked_to() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let (mut c, _) = server.accept().unwrap();
            c.write_all(b"220 plain text here\r\n").unwrap();
            let mut said = [0; 64];
            let n = c.read(&mut said).unwrap();
            said[..n].to_vec()
        });
        let mut stream = BufReader::new(connect("localhost", port).unwrap());
        assert!(send(&mut stream, &[b"EHLO x\r\n"]).is_err() || read_line(&mut stream).is_err());
        drop(stream);
        let said = peer.join().unwrap();
        assert!(said.first() == Some(&0x16), "a TLS handshake and nothing else");
    }
}
