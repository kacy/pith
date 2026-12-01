// tls_bench: rust counterpart of bench/tls_bench.pith.
//
// full TLS 1.3 loopback handshakes (session resumption disabled, ECDSA P-256
// fixture verified against its CA) and encrypted bulk stream transfer using
// rustls + ring over synchronous std::net::TcpStream.
//
// build: cargo build --release --manifest-path bench/tls_bench_rust/Cargo.toml
// run:   ./bench/tls_bench_rust/target/release/tls_bench_rust <handshake|bulk> <count_or_mb>

use std::env;
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;

use rustls::client::Resumption;
use rustls::crypto::ring::default_provider;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned};

const CERT_PATH: &str = "tests/live/fixtures/localhost-ecdsa.crt";
const KEY_PATH: &str = "tests/live/fixtures/localhost-ecdsa.key";
const CA_PATH: &str = "tests/live/fixtures/localhost-ecdsa-ca.crt";

fn arg_text(i: usize, fallback: &str) -> String {
    env::args().nth(i).unwrap_or_else(|| fallback.to_string())
}

fn arg_int(i: usize, fallback: usize) -> usize {
    arg_text(i, "")
        .parse::<usize>()
        .ok()
        .filter(|&v| v > 0)
        .unwrap_or(fallback)
}

fn load_configs() -> (Arc<ServerConfig>, Arc<ClientConfig>) {
    let provider = Arc::new(default_provider());

    let mut cert_reader = BufReader::new(File::open(CERT_PATH).unwrap());
    let certs: Vec<_> = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    let mut key_reader = BufReader::new(File::open(KEY_PATH).unwrap());
    let key = rustls_pemfile::private_key(&mut key_reader)
        .unwrap()
        .expect("missing private key");

    let mut server_cfg = ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    server_cfg.send_tls13_tickets = 0;

    let mut ca_reader = BufReader::new(File::open(CA_PATH).unwrap());
    let mut roots = RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut ca_reader) {
        roots.add(cert.unwrap()).unwrap();
    }

    let mut client_cfg = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client_cfg.resumption = Resumption::disabled();

    (Arc::new(server_cfg), Arc::new(client_cfg))
}

fn read_exact_sum<R: Read>(r: &mut R, expected: usize) -> i64 {
    let mut buf = [0u8; 16384];
    let mut remaining = expected;
    let mut first_byte: i64 = -1;
    let mut last_byte: i64 = 0;
    while remaining > 0 {
        let want = remaining.min(buf.len());
        let n = r.read(&mut buf[..want]).unwrap();
        assert!(n > 0, "unexpected eof");
        if first_byte < 0 {
            first_byte = buf[0] as i64;
        }
        last_byte = buf[n - 1] as i64;
        remaining -= n;
    }
    expected as i64 + first_byte * 7 + last_byte * 13
}

fn run_handshake(count: usize) -> i64 {
    let (server_cfg, client_cfg) = load_configs();
    let ln = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = ln.local_addr().unwrap();

    let srv = thread::spawn(move || {
        let pong = b"pith-tls-pong-01";
        for _ in 0..count {
            let (sock, _) = ln.accept().unwrap();
            let _ = sock.set_nodelay(true);
            let conn = ServerConnection::new(Arc::clone(&server_cfg)).unwrap();
            let mut tls = StreamOwned::new(conn, sock);
            read_exact_sum(&mut tls, 16);
            tls.write_all(pong).unwrap();
            tls.flush().unwrap();
        }
    });

    let ping = b"pith-tls-ping-01";
    let mut checksum: i64 = 0;
    for _ in 0..count {
        let sock = TcpStream::connect(addr).unwrap();
        let _ = sock.set_nodelay(true);
        let server_name = ServerName::try_from("localhost").unwrap().to_owned();
        let conn = ClientConnection::new(Arc::clone(&client_cfg), server_name).unwrap();
        let mut tls = StreamOwned::new(conn, sock);
        tls.write_all(ping).unwrap();
        tls.flush().unwrap();
        checksum += read_exact_sum(&mut tls, 16);
    }
    srv.join().unwrap();
    checksum
}

fn make_chunks() -> Vec<Vec<u8>> {
    (0..16)
        .map(|c| {
            (0..16384)
                .map(|j| ((c * 31 + j * 13 + 7) % 251) as u8)
                .collect()
        })
        .collect()
}

fn run_bulk(mb: usize) -> i64 {
    let total_chunks = mb * 64;
    let total_bytes = total_chunks * 16384;
    let chunks = make_chunks();
    let (server_cfg, client_cfg) = load_configs();
    let ln = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = ln.local_addr().unwrap();

    let srv = thread::spawn(move || {
        let (sock, _) = ln.accept().unwrap();
        let _ = sock.set_nodelay(true);
        let conn = ServerConnection::new(server_cfg).unwrap();
        let mut tls = StreamOwned::new(conn, sock);
        let sum = read_exact_sum(&mut tls, total_bytes);
        let ack = format!("ok:{sum}");
        tls.write_all(ack.as_bytes()).unwrap();
        tls.flush().unwrap();
        sum
    });

    let sock = TcpStream::connect(addr).unwrap();
    let _ = sock.set_nodelay(true);
    let server_name = ServerName::try_from("localhost").unwrap().to_owned();
    let conn = ClientConnection::new(client_cfg, server_name).unwrap();
    let mut tls = StreamOwned::new(conn, sock);
    for i in 0..total_chunks {
        tls.write_all(&chunks[i % 16]).unwrap();
    }
    tls.flush().unwrap();
    let mut ack = [0u8; 64];
    let n = tls.read(&mut ack).unwrap();
    assert!(n >= 3, "missing server ack");
    srv.join().unwrap()
}

fn main() {
    let mode = arg_text(1, "handshake");
    let n = arg_int(2, 16);
    let checksum = if mode == "bulk" {
        run_bulk(n)
    } else {
        run_handshake(n)
    };
    println!("tls_bench mode={mode} n={n}");
    println!("checksum={checksum}");
}
