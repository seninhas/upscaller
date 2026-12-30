use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(feature = "ssl-rustls")]
use std::sync::Mutex;

use crate::connection::Connection;
use crate::util::seats::Seat;

/// Split-stream rustls wrapper that never holds the `ServerConnection` mutex across blocking
/// socket reads, preventing deadlocks between `tiny_http`'s keep-alive header reader and
/// concurrent response / SSE writers.
///
/// Lock ordering invariant: `tcp_write` is ALWAYS locked before `conn`; `read()` NEVER acquires
/// `tcp_write` while holding `conn`, and `tcp_read.read()` runs with NO locks held.
#[cfg(feature = "ssl-rustls")]
pub(crate) struct TlsStream {
    conn: Arc<Mutex<rustls::ServerConnection>>,
    tcp_read: Connection,
    tcp_write: Arc<Mutex<Connection>>,
    cipher_buf: Vec<u8>,
    cipher_pos: usize,
    cipher_len: usize,
}

#[cfg(feature = "ssl-rustls")]
impl TlsStream {
    pub(crate) fn new(conn: rustls::ServerConnection, tcp: Connection) -> IoResult<Self> {
        let tcp_write = tcp.try_clone()?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            tcp_read: tcp,
            tcp_write: Arc::new(Mutex::new(tcp_write)),
            cipher_buf: Vec::new(),
            cipher_pos: 0,
            cipher_len: 0,
        })
    }

    fn try_clone(&self) -> IoResult<Self> {
        Ok(Self {
            conn: Arc::clone(&self.conn),
            tcp_read: self.tcp_read.try_clone()?,
            tcp_write: Arc::clone(&self.tcp_write),
            cipher_buf: Vec::new(),
            cipher_pos: 0,
            cipher_len: 0,
        })
    }

    /// Drains any pending TLS records from `conn` into memory and writes them to `tcp_write`
    /// while holding `tcp_write` so encrypted TLS records always reach the wire in order.
    fn flush_tls_writes(&self) -> IoResult<()> {
        let mut tcp_w = self.tcp_write.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        {
            let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            while conn.wants_write() {
                conn.write_tls(&mut out)?;
            }
        }
        if !out.is_empty() {
            tcp_w.write_all(&out)?;
        }
        tcp_w.flush()
    }

    fn send_close_notify_and_shutdown(&self, how: Shutdown) -> IoResult<()> {
        let mut tcp_w = self.tcp_write.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        {
            let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            conn.send_close_notify();
            while conn.wants_write() {
                if conn.write_tls(&mut out).is_err() {
                    break;
                }
            }
        }
        if !out.is_empty() {
            let _ = tcp_w.write_all(&out);
            let _ = tcp_w.flush();
        }
        tcp_w.shutdown(how)
    }
}

#[cfg(feature = "ssl-rustls")]
impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.cipher_buf.is_empty() {
            self.cipher_buf.resize(16 * 1024, 0);
        }
        loop {
            // Step 1: Try reading already-decrypted plaintext without touching the network.
            {
                let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
                match conn.reader().read(buf) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
            }

            // Step 2: Only read more ciphertext from TCP once all previously buffered bytes
            // have been consumed by rustls, never dropping unconsumed tail bytes across calls.
            if self.cipher_pos >= self.cipher_len {
                self.cipher_pos = 0;
                self.cipher_len = 0;
                let n = loop {
                    match self.tcp_read.read(&mut self.cipher_buf) {
                        Ok(n) => break n,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                };
                if n == 0 {
                    return Ok(0);
                }
                self.cipher_len = n;
            }

            // Step 3: Feed buffered ciphertext into rustls (pure in-memory work under `conn` mutex).
            let (needs_write, tls_err, made_progress) = {
                let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
                let pending = self.cipher_len - self.cipher_pos;
                let mut cursor = io::Cursor::new(&self.cipher_buf[self.cipher_pos..self.cipher_len]);
                let mut err = None;
                let mut consumed = 0usize;
                while (cursor.position() as usize) < pending {
                    match conn.read_tls(&mut cursor) {
                        Ok(0) => break,
                        Ok(k) => {
                            consumed += k;
                            if let Err(e) = conn.process_new_packets() {
                                err = Some(io::Error::new(ErrorKind::InvalidData, e));
                                break;
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }
                self.cipher_pos += cursor.position() as usize;
                if self.cipher_pos >= self.cipher_len {
                    self.cipher_pos = 0;
                    self.cipher_len = 0;
                }
                (conn.wants_write(), err, consumed > 0)
            };

            // Step 4: Flush any post-handshake TLS control records/alerts outside `conn` lock.
            if needs_write {
                if tls_err.is_some() {
                    let _ = self.flush_tls_writes();
                } else {
                    self.flush_tls_writes()?;
                }
            }
            if let Some(e) = tls_err {
                return Err(e);
            }
            if !made_progress && !needs_write && self.cipher_pos < self.cipher_len {
                // Step 1 already returned WouldBlock and rustls accepted 0 bytes from our buffered
                // ciphertext; check plaintext once more before failing so we never spin forever.
                let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
                match conn.reader().read(buf) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "TLS stream could not consume buffered ciphertext",
                        ));
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

#[cfg(feature = "ssl-rustls")]
impl Write for TlsStream {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        let mut tcp_w = self.tcp_write.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        let written = {
            let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            let n = conn.writer().write(buf)?;
            while conn.wants_write() {
                conn.write_tls(&mut out)?;
            }
            n
        };
        if !out.is_empty() {
            tcp_w.write_all(&out)?;
        }
        Ok(written)
    }

    fn flush(&mut self) -> IoResult<()> {
        self.flush_tls_writes()
    }
}

pub(crate) enum Stream {
    Http(Connection),
    #[cfg(feature = "ssl-rustls")]
    Https(TlsStream),
}

impl Stream {
    #[cfg(feature = "ssl-rustls")]
    pub(crate) fn https(conn: rustls::ServerConnection, tcp: Connection) -> IoResult<Self> {
        TlsStream::new(conn, tcp).map(Stream::Https)
    }

    /// Changed from 0.12.0: that panicked if there was no second handle to be had.
    fn second(&self) -> IoResult<Self> {
        Ok(match self {
            Stream::Http(tcp_stream) => Stream::Http(tcp_stream.try_clone()?),
            #[cfg(feature = "ssl-rustls")]
            Stream::Https(tls_stream) => Stream::Https(tls_stream.try_clone()?),
        })
    }
}

impl From<Connection> for Stream {
    fn from(tcp_stream: Connection) -> Self {
        Stream::Http(tcp_stream)
    }
}

impl Stream {
    fn secure(&self) -> bool {
        match self {
            Stream::Http(_) => false,
            #[cfg(feature = "ssl-rustls")]
            Stream::Https(_) => true,
        }
    }

    fn peer_addr(&mut self) -> IoResult<Option<SocketAddr>> {
        match self {
            Stream::Http(tcp_stream) => tcp_stream.peer_addr(),
            #[cfg(feature = "ssl-rustls")]
            Stream::Https(tls_stream) => tls_stream.tcp_read.peer_addr(),
        }
    }

    fn shutdown(&mut self, how: Shutdown) -> IoResult<()> {
        match self {
            Stream::Http(tcp_stream) => tcp_stream.shutdown(how),
            #[cfg(feature = "ssl-rustls")]
            Stream::Https(tls_stream) => match how {
                Shutdown::Read => tls_stream.tcp_read.shutdown(Shutdown::Read),
                Shutdown::Write | Shutdown::Both => tls_stream.send_close_notify_and_shutdown(how),
            },
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        match self {
            Stream::Http(tcp_stream) => tcp_stream.read(buf),
            #[cfg(feature = "ssl-rustls")]
            Stream::Https(tls_stream) => tls_stream.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        match self {
            Stream::Http(tcp_stream) => tcp_stream.write(buf),
            #[cfg(feature = "ssl-rustls")]
            Stream::Https(tls_stream) => tls_stream.write(buf),
        }
    }

    fn flush(&mut self) -> IoResult<()> {
        match self {
            Stream::Http(tcp_stream) => tcp_stream.flush(),
            #[cfg(feature = "ssl-rustls")]
            Stream::Https(tls_stream) => tls_stream.flush(),
        }
    }
}

pub struct RefinedTcpStream {
    stream: Stream,
    close_read: bool,
    close_write: bool,
    /// Nothing came for too long: from here on it reads as closed.
    silent: bool,
    /// Set by an early response carrying `Connection: close` to drop the connection without draining.
    closed: Arc<AtomicBool>,
    _seat: Arc<Seat>,
}

impl RefinedTcpStream {
    pub(crate) fn new<S>(
        stream: S,
        seat: Arc<Seat>,
    ) -> IoResult<(RefinedTcpStream, RefinedTcpStream)>
    where
        S: Into<Stream>,
    {
        let stream: Stream = stream.into();

        let (read, write) = (stream.second()?, stream);
        let closed = Arc::new(AtomicBool::new(false));

        let read = RefinedTcpStream {
            stream: read,
            close_read: true,
            close_write: false,
            silent: false,
            closed: closed.clone(),
            _seat: seat.clone(),
        };

        let write = RefinedTcpStream {
            stream: write,
            close_read: false,
            close_write: true,
            silent: false,
            closed,
            _seat: seat,
        };

        Ok((read, write))
    }

    #[inline]
    pub(crate) fn close_flag(&self) -> Arc<AtomicBool> {
        self.closed.clone()
    }

    /// Returns true if this struct wraps around a secure connection.
    #[inline]
    pub(crate) fn secure(&self) -> bool {
        self.stream.secure()
    }

    pub(crate) fn peer_addr(&mut self) -> IoResult<Option<SocketAddr>> {
        self.stream.peer_addr()
    }
}

impl Drop for RefinedTcpStream {
    fn drop(&mut self) {
        if self.close_read {
            self.stream.shutdown(Shutdown::Read).ok();
        }

        if self.close_write {
            self.stream.shutdown(Shutdown::Write).ok();
        }
    }
}

impl Read for RefinedTcpStream {
    /// Changed from 0.12.0: a connection that says nothing for too long is taken for closed. A
    /// phone that left the network never closes it, and a request would wait for its end forever.
    fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        if self.silent || self.closed.load(Ordering::Acquire) {
            return Ok(0);
        }
        match self.stream.read(buf) {
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                self.silent = true;
                Ok(0)
            }
            other => other,
        }
    }
}

impl Write for RefinedTcpStream {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> IoResult<()> {
        self.stream.flush()
    }
}
