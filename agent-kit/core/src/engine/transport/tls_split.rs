//! TLS 拆分 I/O driver（Unix）：把 `rustls::StreamOwned` 拆成独立读/写端，
//! 使 TLS 插件连接也能多路复用（`max_in_flight > 1`）。
//!
//! 由 spike（`tests/tls_multiplex_spike.rs`）生产化而来：
//! - 应用侧写 → channel → driver 写入 rustls writer → `write_tls`
//! - driver `poll` socket → `read_tls` → `process_new_packets` → 明文 channel → 应用侧读
//!
//! 非 Unix 平台返回 `Err`（调用方退回串行模式）。这不是隔离/加密层，只是
//! 让同一 TLS 连接上的读/写不再互相阻塞。

#![cfg(unix)]

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rustls::{ServerConnection, StreamOwned};

const READ_CHUNK: usize = 64 * 1024;

/// 应用侧写端：把明文帧交给 driver。
#[derive(Clone)]
pub struct SplitWriter {
    tx: Sender<Vec<u8>>,
    /// self-pipe 写端：唤醒 driver 的 poll，避免出站方向最坏等满一个轮询周期。
    wake: Arc<UnixStream>,
    /// 合并连续唤醒信号，避免高频写入对 self-pipe 重复触发系统调用。
    woken: Arc<AtomicBool>,
}

impl Write for SplitWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.tx
            .send(buf.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "tls driver gone"))?;
        if !self.woken.swap(true, Ordering::AcqRel) {
            let mut w = &*self.wake;
            let _ = w.write(&[1u8]);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 应用侧读端：driver 解密后的明文字节。
pub struct SplitReader {
    rx: Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for SplitReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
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

/// 拆分失败时原样返回的连接三元组（Box 避免大 Err 变体）。
pub type SplitError = Box<(ServerConnection, TcpStream, io::Error)>;

/// 启动 driver。失败时把 conn/sock 原样返回，调用方可重建 `StreamOwned` 退回串行。
pub fn split(
    conn: ServerConnection,
    sock: TcpStream,
) -> Result<(SplitWriter, SplitReader), SplitError> {
    if let Err(e) = sock.set_nonblocking(true).and_then(|_| sock.set_nodelay(true)) {
        return Err(Box::new((conn, sock, e)));
    }
    let (wake_rx, wake_tx) = match UnixStream::pair() {
        Ok(p) => p,
        Err(e) => return Err(Box::new((conn, sock, e))),
    };
    if let Err(e) = wake_rx.set_nonblocking(true).and_then(|_| wake_tx.set_nonblocking(true)) {
        return Err(Box::new((conn, sock, e)));
    }
    let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>();
    let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();
    let woken = Arc::new(AtomicBool::new(false));
    let woken_driver = Arc::clone(&woken);
    // 用共享槽托管 (conn, sock)：spawn 失败时可完整取回并恢复阻塞模式，避免 panic 拖垮基座。
    let handoff = Arc::new(std::sync::Mutex::new(Some((conn, sock))));
    let handoff_driver = Arc::clone(&handoff);
    if let Err(e) = thread::Builder::new()
        .name("tls-split-driver".into())
        .spawn(move || {
            let pair = handoff_driver.lock().ok().and_then(|mut g| g.take());
            if let Some((conn, sock)) = pair {
                driver(conn, sock, out_rx, in_tx, wake_rx, woken_driver);
            }
        })
    {
        let (conn, sock) = handoff
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .expect("handoff intact on spawn error");
        let _ = sock.set_nonblocking(false);
        return Err(Box::new((conn, sock, e)));
    }
    Ok((
        SplitWriter { tx: out_tx, wake: Arc::new(wake_tx), woken },
        SplitReader { rx: in_rx, buf: Vec::new(), pos: 0 },
    ))
}

fn driver(
    mut conn: ServerConnection,
    sock: TcpStream,
    out_rx: Receiver<Vec<u8>>,
    in_tx: Sender<Vec<u8>>,
    wake: UnixStream,
    woken: Arc<AtomicBool>,
) {
    let mut plain = [0u8; READ_CHUNK];
    let mut wake_buf = [0u8; 64];
    loop {
        // 1) 应用侧待写明文 → rustls writer。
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

        // 2) 把 TLS 记录写到 socket。
        let mut blocked_write = false;
        while conn.wants_write() {
            let mut s = &sock;
            match conn.write_tls(&mut s) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    blocked_write = true;
                    break;
                }
                Err(_) => return,
            }
        }

        // 3) 写端关闭：尽力刷出后退出。
        if !writers_open {
            let deadline = Instant::now() + Duration::from_millis(250);
            while conn.wants_write() {
                let mut s = &sock;
                match conn.write_tls(&mut s) {
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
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

        // 4) 等 socket 可读/可写或 self-pipe 唤醒。
        let mut sock_events = 0i16;
        if conn.wants_read() {
            sock_events |= libc::POLLIN;
        }
        if blocked_write {
            sock_events |= libc::POLLOUT;
        }
        let mut fds = [
            libc::pollfd {
                fd: if sock_events == 0 { -1 } else { sock.as_raw_fd() },
                events: sock_events,
                revents: 0,
            },
            libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return;
        }

        if fds[1].revents != 0 {
            loop {
                match (&wake).read(&mut wake_buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
            woken.store(false, Ordering::Release);
        }

        let sock_ready = fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0;
        // 对端关闭/协议错误：先把已解密的明文全部转发，再退出。同一轮 read_tls
        // 里刚 process_new_packets 出来的完整帧若直接 return 会被丢掉，应用侧
        // 只会读到截断帧（failed to fill whole buffer）。
        let mut peer_closed = false;
        if sock_ready && conn.wants_read() {
            loop {
                let mut s = &sock;
                match conn.read_tls(&mut s) {
                    Ok(0) => {
                        peer_closed = true;
                        break;
                    }
                    Ok(_) => match conn.process_new_packets() {
                        Ok(state) => {
                            if state.peer_has_closed() {
                                peer_closed = true;
                                break;
                            }
                        }
                        Err(_) => {
                            peer_closed = true;
                            break;
                        }
                    },
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        peer_closed = true;
                        break;
                    }
                }
            }
        } else if fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            peer_closed = true;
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
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    peer_closed = true;
                    break;
                }
            }
        }

        if peer_closed {
            return;
        }
    }
}

/// 供 `Conn::split_io` 使用：把 `StreamOwned` 拆开。
pub fn split_owned(
    owned: StreamOwned<ServerConnection, TcpStream>,
) -> Result<(SplitWriter, SplitReader), Box<StreamOwned<ServerConnection, TcpStream>>> {
    let StreamOwned { conn, sock } = owned;
    match split(conn, sock) {
        Ok(parts) => Ok(parts),
        Err(boxed) => {
            let (conn, sock, e) = *boxed;
            crate::elog!("[pipeline] TLS split driver unavailable ({e}); falling back to serial");
            Err(Box::new(StreamOwned::new(conn, sock)))
        }
    }
}
