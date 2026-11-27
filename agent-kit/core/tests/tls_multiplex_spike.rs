//! P0-3 spike：TLS 拆分 I/O driver，验证“TLS 下也能多路复用”的可行性。
//!
//! 现状（R17）：`rustls::StreamOwned` 无法像 `TcpStream` 一样 clone 出专用读线程，
//! 所以 TLS 插件连接退化为串行（`PluginConn` 的 `serial` 分支）。本测试用一个
//! 独立的 I/O driver 线程持有 `ServerConnection` + 非阻塞 socket：
//!
//! - 应用侧写 → channel → driver 写入 rustls writer → `write_tls`
//! - driver `poll` socket → `read_tls` → `process_new_packets` → 明文 channel → 应用侧读
//!
//! 这样读/写由同一线程交替驱动，但多个在途请求的响应可以交错返回，不再要求
//! “写一个请求后原地读到它的响应”。生产化还需要：跨平台 poll（mio/WSAPoll）、
//! 有界 channel + pending 队列、错误/关闭通知、与 `PluginConn` 的集成。
//!
//! 本文件是 spike，不是生产实现；跑法：
//! `cargo test --all-features --features test-tls --test tls_multiplex_spike -- --nocapture`
#![cfg(all(feature = "test-tls", unix))]

use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use agent_kit::engine::transport::tls::TlsConfig;
use rcgen::CertifiedKey;
use rustls::{ClientConnection, ServerConnection, StreamOwned};

const READ_CHUNK: usize = 64 * 1024;

/// 应用侧写端：把明文帧交给 driver。
#[derive(Clone)]
struct SplitWriter {
    tx: Sender<Vec<u8>>,
    /// self-pipe 写端：唤醒 driver 的 poll，避免出站方向最坏等满一个轮询周期。
    wake: Arc<UnixStream>,
}

impl SplitWriter {
    fn send_frame(&self, payload: &[u8]) -> std::io::Result<()> {
        let mut frame = Vec::with_capacity(4 + payload.len());
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(payload);
        self.tx
            .send(frame)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "tls driver gone"))?;
        // 管道满/对端关闭都不影响正确性：driver 下一轮仍会 try_recv。
        let mut w = &*self.wake;
        let _ = w.write(&[1u8]);
        Ok(())
    }
}

/// 应用侧读端：driver 解密后的明文字节。
struct SplitReader {
    rx: Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for SplitReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos == self.buf.len() {
            match self.rx.recv() {
                Ok(b) => {
                    self.buf = b;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = (self.buf.len() - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// 启动 driver，返回应用侧读写端。
fn split_tls(
    conn: ServerConnection,
    sock: TcpStream,
) -> std::io::Result<(SplitWriter, SplitReader)> {
    sock.set_nonblocking(true)?;
    sock.set_nodelay(true)?;
    // self-pipe：写端随 SplitWriter 存活；全部 drop 后 driver 从读端看到 EOF。
    let (wake_rx, wake_tx) = UnixStream::pair()?;
    wake_rx.set_nonblocking(true)?;
    wake_tx.set_nonblocking(true)?;
    let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>();
    let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();
    thread::Builder::new()
        .name("tls-split-driver".into())
        .spawn(move || driver(conn, sock, out_rx, in_tx, wake_rx))
        .map_err(std::io::Error::other)?;
    Ok((
        SplitWriter {
            tx: out_tx,
            wake: Arc::new(wake_tx),
        },
        SplitReader {
            rx: in_rx,
            buf: Vec::new(),
            pos: 0,
        },
    ))
}

fn driver(
    mut conn: ServerConnection,
    sock: TcpStream,
    out_rx: Receiver<Vec<u8>>,
    in_tx: Sender<Vec<u8>>,
    wake: UnixStream,
) {
    let mut plain = [0u8; READ_CHUNK];
    let mut wake_buf = [0u8; 64];
    loop {
        // 1) 应用侧待写明文 → rustls writer（内存缓冲）。
        let mut writers_open = true;
        loop {
            match out_rx.try_recv() {
                Ok(bytes) => {
                    let mut w = conn.writer();
                    if w.write_all(&bytes).is_err() {
                        return;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    writers_open = false;
                    break;
                }
            }
        }

        // 2) 把 TLS 记录写到 socket；非阻塞下 WouldBlock 留给下面的 POLLOUT。
        let mut blocked_write = false;
        while conn.wants_write() {
            let mut s = &sock;
            match conn.write_tls(&mut s) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    blocked_write = true;
                    break;
                }
                Err(_) => return,
            }
        }

        // 3) 写端全部关闭：尽力刷出已进入 rustls 缓冲的记录后退出线程。
        //    不能只 break 内层循环——否则线程要等对端先关 socket 才能结束。
        if !writers_open {
            let deadline = Instant::now() + Duration::from_millis(250);
            while conn.wants_write() {
                let mut s = &sock;
                match conn.write_tls(&mut s) {
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return;
                        }
                        let mut pfd = libc::pollfd {
                            fd: sock.as_raw_fd(),
                            events: libc::POLLOUT,
                            revents: 0,
                        };
                        unsafe { libc::poll(&mut pfd, 1, 10) };
                    }
                    Err(_) => return,
                }
            }
            return;
        }

        // 4) 等 socket 可读/可写或 self-pipe 唤醒（不再有 1ms 轮询延迟）。
        let mut sock_events = 0i16;
        if conn.wants_read() {
            sock_events |= libc::POLLIN;
        }
        if blocked_write {
            sock_events |= libc::POLLOUT;
        }
        let mut fds = [
            libc::pollfd {
                // sock_events == 0 时用 -1 让 poll 忽略该 fd，只等唤醒。
                fd: if sock_events == 0 {
                    -1
                } else {
                    sock.as_raw_fd()
                },
                events: sock_events,
                revents: 0,
            },
            libc::pollfd {
                fd: wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return;
        }

        if fds[1].revents != 0 {
            // 清空唤醒字节；写端全关时这里也会读到 EOF，下一轮 try_recv 得到 Disconnected。
            loop {
                match (&wake).read(&mut wake_buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }

        let sock_ready = fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0;
        if sock_ready && conn.wants_read() {
            loop {
                let mut s = &sock;
                match conn.read_tls(&mut s) {
                    Ok(0) => return,
                    Ok(_) => {
                        if conn.process_new_packets().is_err() {
                            return;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => return,
                }
            }
        } else if fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            // 对端已关闭且本轮不打算再读：直接结束，避免只剩 HUP 时空转。
            return;
        }

        // 5) 解密后的明文 → 应用侧。
        loop {
            match conn.reader().read(&mut plain) {
                Ok(0) => break,
                Ok(n) => {
                    if in_tx.send(plain[..n].to_vec()).is_err() {
                        return;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => return,
            }
        }
    }
}

fn generate_cert() -> (rcgen::Certificate, rcgen::KeyPair, std::path::PathBuf) {
    let CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let dir = std::env::temp_dir().join(format!(
        "akit-tls-spike-{}-{:?}",
        std::process::id(),
        thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cert.pem"), cert.pem()).unwrap();
    std::fs::write(dir.join("key.pem"), key_pair.serialize_pem()).unwrap();
    (cert, key_pair, dir)
}

fn server_handshake(
    cfg: Arc<rustls::ServerConfig>,
    sock: TcpStream,
) -> (ServerConnection, TcpStream) {
    let mut conn = ServerConnection::new(cfg).unwrap();
    let mut sock = sock;
    while conn.is_handshaking() {
        conn.complete_io(&mut sock).expect("server handshake");
    }
    (conn, sock)
}

fn client_handshake(
    cert: &rcgen::Certificate,
    sock: TcpStream,
) -> StreamOwned<ClientConnection, TcpStream> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.der().clone()).unwrap();
    let cfg = rustls::ClientConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let mut conn = ClientConnection::new(Arc::new(cfg), "localhost".try_into().unwrap()).unwrap();
    let mut sock = sock;
    while conn.is_handshaking() {
        conn.complete_io(&mut sock).expect("client handshake");
    }
    StreamOwned::new(conn, sock)
}

#[test]
fn tls_split_driver_overlaps_concurrent_requests() {
    let (cert, _key, dir) = generate_cert();
    let acceptor = TlsConfig {
        cert_path: dir.join("cert.pem"),
        key_path: dir.join("key.pem"),
    }
    .server_acceptor()
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    // 服务端：TLS 握手后交给 split driver；每个请求在独立线程 sleep 后写回。
    let server = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        let (conn, sock) = server_handshake(acceptor, sock);
        let (writer, reader) = split_tls(conn, sock).unwrap();
        let mut reader = BufReader::new(reader);
        loop {
            let mut len = [0u8; 4];
            if reader.read_exact(&mut len).is_err() {
                break;
            }
            let n = u32::from_be_bytes(len) as usize;
            let mut body = vec![0u8; n];
            if reader.read_exact(&mut body).is_err() {
                break;
            }
            let w = writer.clone();
            thread::spawn(move || {
                let text = String::from_utf8_lossy(&body).to_string();
                let (id, ms) = text.split_once('|').unwrap_or(("?", "0"));
                let ms: u64 = ms.parse().unwrap_or(0);
                thread::sleep(Duration::from_millis(ms));
                let _ = w.send_frame(format!("ok:{id}").as_bytes());
            });
        }
    });

    let sock = TcpStream::connect(addr).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    sock.set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut client = client_handshake(&cert, sock);

    // 6 个在途请求，每个服务端处理 250ms。串行 = 1.5s；并发应 ≈250ms。
    const N: usize = 6;
    const DELAY_MS: u64 = 250;
    let started = Instant::now();
    for i in 0..N {
        let body = format!("{i}|{DELAY_MS}");
        let mut frame = Vec::with_capacity(4 + body.len());
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(body.as_bytes());
        client.write_all(&frame).unwrap();
    }
    // 并发响应的到达顺序不保证与请求一致——这恰好是“多路复用”而非串行的证据。
    let mut got = std::collections::BTreeSet::new();
    for _ in 0..N {
        let mut len = [0u8; 4];
        client.read_exact(&mut len).unwrap();
        let n = u32::from_be_bytes(len) as usize;
        let mut body = vec![0u8; n];
        client.read_exact(&mut body).unwrap();
        got.insert(String::from_utf8_lossy(&body).to_string());
    }
    let expected: std::collections::BTreeSet<String> = (0..N).map(|i| format!("ok:{i}")).collect();
    assert_eq!(got, expected);
    let elapsed = started.elapsed();
    let serial = Duration::from_millis(N as u64 * DELAY_MS);
    eprintln!(
        "[spike] TLS split driver: {N} concurrent {DELAY_MS}ms requests in {:?} (serial would be {:?})",
        elapsed, serial
    );
    assert!(
        elapsed < Duration::from_millis(900),
        "TLS split driver did not overlap requests: {:?} (serial {:?})",
        elapsed,
        serial
    );

    drop(client);
    server.join().ok();
    std::fs::remove_dir_all(&dir).ok();
}
