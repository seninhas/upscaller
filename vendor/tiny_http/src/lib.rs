//! # Simple usage
//!
//! ## Creating the server
//!
//! The easiest way to create a server is to call `Server::http()`.
//!
//! The `http()` function returns an `IoResult<Server>` which will return an error
//! in the case where the server creation fails (for example if the listening port is already
//! occupied).
//!
//! ```no_run
//! let server = tiny_http::Server::http("0.0.0.0:0").unwrap();
//! ```
//!
//! A newly-created `Server` will immediately start listening for incoming connections and HTTP
//! requests.
//!
//! ## Receiving requests
//!
//! Calling `server.recv()` will block until the next request is available.
//! This function returns an `IoResult<Request>`, so you need to handle the possible errors.
//!
//! ```no_run
//! # let server = tiny_http::Server::http("0.0.0.0:0").unwrap();
//!
//! loop {
//!     // blocks until the next request is received
//!     let request = match server.recv() {
//!         Ok(rq) => rq,
//!         Err(e) => { println!("error: {}", e); break }
//!     };
//!
//!     // do something with the request
//!     // ...
//! }
//! ```
//!
//! In a real-case scenario, you will probably want to spawn multiple worker tasks and call
//! `server.recv()` on all of them. Like this:
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use std::thread;
//! # let server = tiny_http::Server::http("0.0.0.0:0").unwrap();
//! let server = Arc::new(server);
//! let mut guards = Vec::with_capacity(4);
//!
//! for _ in (0 .. 4) {
//!     let server = server.clone();
//!
//!     let guard = thread::spawn(move || {
//!         loop {
//!             let rq = server.recv().unwrap();
//!
//!             // ...
//!         }
//!     });
//!
//!     guards.push(guard);
//! }
//! ```
//!
//! If you don't want to block, you can call `server.try_recv()` instead.
//!
//! ## Handling requests
//!
//! The `Request` object returned by `server.recv()` contains informations about the client's request.
//! The most useful methods are probably `request.method()` and `request.url()` which return
//! the requested method (`GET`, `POST`, etc.) and url.
//!
//! To handle a request, you need to create a `Response` object. See the docs of this object for
//! more infos. Here is an example of creating a `Response` from a file:
//!
//! ```no_run
//! # use std::fs::File;
//! # use std::path::Path;
//! let response = tiny_http::Response::from_file(File::open(&Path::new("image.png")).unwrap());
//! ```
//!
//! All that remains to do is call `request.respond()`:
//!
//! ```no_run
//! # use std::fs::File;
//! # use std::path::Path;
//! # let server = tiny_http::Server::http("0.0.0.0:0").unwrap();
//! # let request = server.recv().unwrap();
//! # let response = tiny_http::Response::from_file(File::open(&Path::new("image.png")).unwrap());
//! let _ = request.respond(response);
//! ```
#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]
#![allow(clippy::all, dead_code, unused_imports)]

use std::error::Error;
use std::io::Error as IoError;
use std::io::ErrorKind as IoErrorKind;
use std::io::Result as IoResult;
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use client::ClientConnection;
use connection::Connection;
use util::seats::Seats;
use util::MessagesQueue;

pub use common::{HTTPVersion, Header, HeaderField, Method, StatusCode};
pub use connection::{ConfigListenAddr, ListenAddr, Listener};
pub use request::{ReadWrite, Request};
pub use response::{Response, ResponseBox};
pub use util::seats::Limits;

mod client;
mod common;
mod connection;
mod request;
mod response;
mod util;

/// The main class of this library.
///
/// Destroying this object will immediately close the listening socket and the reading
///  part of all the client's connections. Requests that have already been returned by
///  the `recv()` function will not close and the responses will be transferred to the client.
pub struct Server {
    // should be false as long as the server exists
    // when set to true, all the subtasks will close within a few hundreds ms
    close: Arc<AtomicBool>,

    // queue for messages received by child threads
    messages: Arc<MessagesQueue<Message>>,

    // result of TcpListener::local_addr()
    listening_addr: ListenAddr,
}

enum Message {
    Error(IoError),
    NewRequest(Request),
}

impl From<IoError> for Message {
    fn from(e: IoError) -> Message {
        Message::Error(e)
    }
}

impl From<Request> for Message {
    fn from(rq: Request) -> Message {
        Message::NewRequest(rq)
    }
}

// this trait is to make sure that Server implements Share and Send
#[doc(hidden)]
trait MustBeShareDummy: Sync + Send {}
#[doc(hidden)]
impl MustBeShareDummy for Server {}

pub struct IncomingRequests<'a> {
    server: &'a Server,
}

/// Represents the parameters required to create a server.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// The addresses to try to listen to.
    pub addr: ConfigListenAddr,
}

impl Server {
    /// Shortcut for a simple server on a specific address.
    #[inline]
    pub fn http<A>(addr: A) -> Result<Server, Box<dyn Error + Send + Sync + 'static>>
    where
        A: ToSocketAddrs,
    {
        Server::new(ServerConfig {
            addr: ConfigListenAddr::from_socket_addrs(addr)?,
        })
    }

    /// Builds a new server that listens on the specified address.
    pub fn new(config: ServerConfig) -> Result<Server, Box<dyn Error + Send + Sync + 'static>> {
        let listener = config.addr.bind()?;
        Self::from_listener(listener)
    }

    /// Not in 0.12.0: a server on `addr` with limits of its own.
    pub fn http_within<A>(
        addr: A,
        limits: Limits,
    ) -> Result<Server, Box<dyn Error + Send + Sync + 'static>>
    where
        A: ToSocketAddrs,
    {
        let listener = ConfigListenAddr::from_socket_addrs(addr)?.bind()?;
        Self::listen(listener, limits)
    }

    /// Not in 0.12.0: a server on `addr` that accepts TLS (`0x16` ClientHello) on any interface
    /// while permitting cleartext HTTP on loopback (or everywhere when `!require_tls_non_loopback`
    /// or `tls.is_none()`). Cleartext HTTP on non-loopback interfaces when `tls.is_some()` and
    /// `require_tls_non_loopback` is rejected with `426 Upgrade Required` without draining body.
    #[cfg(feature = "ssl-rustls")]
    pub fn https_or_loopback_within<A>(
        addr: A,
        limits: Limits,
        tls: Option<Arc<rustls::ServerConfig>>,
        require_tls_non_loopback: bool,
    ) -> Result<Server, Box<dyn Error + Send + Sync + 'static>>
    where
        A: ToSocketAddrs,
    {
        let listener = ConfigListenAddr::from_socket_addrs(addr)?.bind()?;
        Self::listen_with_tls(listener, limits, tls, require_tls_non_loopback, true)
    }

    /// Not in 0.12.0: same as [`Server::https_or_loopback_within`] with cleartext loopback HTTP
    /// disabled so tests can exercise the `426 Upgrade Required` non-loopback rejection path over
    /// `127.0.0.1` on the same port as TLS.
    #[cfg(feature = "ssl-rustls")]
    pub fn https_strict_within<A>(
        addr: A,
        limits: Limits,
        tls: Arc<rustls::ServerConfig>,
    ) -> Result<Server, Box<dyn Error + Send + Sync + 'static>>
    where
        A: ToSocketAddrs,
    {
        let listener = ConfigListenAddr::from_socket_addrs(addr)?.bind()?;
        Self::listen_with_tls(listener, limits, Some(tls), true, false)
    }

    /// Builds a new server using the specified TCP listener.
    pub fn from_listener<L: Into<Listener>>(
        listener: L,
    ) -> Result<Server, Box<dyn Error + Send + Sync + 'static>> {
        Self::listen(listener.into(), Limits::default())
    }

    fn listen(
        listener: Listener,
        limits: Limits,
    ) -> Result<Server, Box<dyn Error + Send + Sync + 'static>> {
        #[cfg(feature = "ssl-rustls")]
        {
            Self::listen_with_tls(listener, limits, None, false, true)
        }
        #[cfg(not(feature = "ssl-rustls"))]
        {
            Self::listen_plain(listener, limits)
        }
    }

    #[cfg(not(feature = "ssl-rustls"))]
    fn listen_plain(
        listener: Listener,
        limits: Limits,
    ) -> Result<Server, Box<dyn Error + Send + Sync + 'static>> {
        // building the "close" variable
        let close_trigger = Arc::new(AtomicBool::new(false));

        // building the TcpListener
        let (server, local_addr) = {
            let local_addr = listener.local_addr()?;
            log::debug!("Server listening on {}", local_addr);
            (listener, local_addr)
        };

        // creating a task where server.accept() is continuously called
        // and ClientConnection objects are pushed in the messages queue
        let messages = MessagesQueue::with_capacity(8);

        let inside_close_trigger = close_trigger.clone();
        let inside_messages = messages.clone();
        thread::spawn(move || {
            // a tasks pool is used to dispatch the connections into threads
            let tasks_pool = util::TaskPool::new();
            let seats = Seats::default();

            log::debug!("Running accept thread");
            while !inside_close_trigger.load(Relaxed) {
                let new_client = match server.accept() {
                    Ok((sock, from)) => {
                        use util::RefinedTcpStream;
                        // Changed from 0.12.0: that took any number, and waited for any time.
                        let seat = match seats.take(from.map(|a| a.ip()), &limits) {
                            Some(seat) => seat,
                            None => continue,
                        };
                        if sock.set_read_timeout(limits.silence).is_err() {
                            continue;
                        }
                        match RefinedTcpStream::new(sock, seat) {
                            Ok((read, write)) => Ok(ClientConnection::new(write, read)),
                            Err(_) => continue,
                        }
                    }
                    Err(e) => Err(e),
                };

                match new_client {
                    Ok(client) => {
                        let messages = inside_messages.clone();
                        let mut client = Some(client);
                        tasks_pool.spawn(Box::new(move || {
                            if let Some(client) = client.take() {
                                for rq in client {
                                    messages.push(rq.into());
                                }
                            }
                        }));
                    }

                    Err(e) => {
                        // Changed from 0.12.0: that stopped listening for good. On Windows a
                        // client that hangs up before it was let in is an error here too.
                        log::error!("Error accepting new client: {}", e);
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            }
            log::debug!("Terminating accept thread");
        });

        // result
        Ok(Server {
            messages,
            close: close_trigger,
            listening_addr: local_addr,
        })
    }

    #[cfg(feature = "ssl-rustls")]
    fn listen_with_tls(
        listener: Listener,
        limits: Limits,
        tls: Option<Arc<rustls::ServerConfig>>,
        require_tls_non_loopback: bool,
        allow_loopback_http: bool,
    ) -> Result<Server, Box<dyn Error + Send + Sync + 'static>> {
        let close_trigger = Arc::new(AtomicBool::new(false));
        let (server, local_addr) = {
            let local_addr = listener.local_addr()?;
            log::debug!("Server listening on {}", local_addr);
            (listener, local_addr)
        };
        let messages = MessagesQueue::with_capacity(8);

        let inside_close_trigger = close_trigger.clone();
        let inside_messages = messages.clone();
        thread::spawn(move || {
            let tasks_pool = util::TaskPool::new();
            let seats = Seats::default();

            log::debug!("Running accept thread");
            while !inside_close_trigger.load(Relaxed) {
                match server.accept() {
                    Ok((sock, from)) => {
                        let seat = match seats.take(from.map(|a| a.ip()), &limits) {
                            Some(seat) => seat,
                            None => continue,
                        };
                        let messages = inside_messages.clone();
                        let tls = tls.clone();
                        let mut job = Some((sock, from, seat, tls, messages));
                        tasks_pool.spawn(Box::new(move || {
                            if let Some((sock, from, seat, tls, messages)) = job.take() {
                                handle_accepted_connection(
                                    sock,
                                    from,
                                    limits,
                                    tls,
                                    require_tls_non_loopback,
                                    allow_loopback_http,
                                    seat,
                                    messages,
                                );
                            }
                        }));
                    }
                    Err(e) => {
                        log::error!("Error accepting new client: {}", e);
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            }
            log::debug!("Terminating accept thread");
        });

        Ok(Server {
            messages,
            close: close_trigger,
            listening_addr: local_addr,
        })
    }

    /// Returns an iterator for all the incoming requests.
    ///
    /// The iterator will return `None` if the server socket is shutdown.
    #[inline]
    pub fn incoming_requests(&self) -> IncomingRequests<'_> {
        IncomingRequests { server: self }
    }

    /// Returns the address the server is listening to.
    #[inline]
    pub fn server_addr(&self) -> ListenAddr {
        self.listening_addr.clone()
    }

    /// Returns the number of clients currently connected to the server.
    pub fn num_connections(&self) -> usize {
        unimplemented!()
        //self.requests_receiver.lock().len()
    }

    /// Blocks until an HTTP request has been submitted and returns it.
    pub fn recv(&self) -> IoResult<Request> {
        match self.messages.pop() {
            Some(Message::Error(err)) => Err(err),
            Some(Message::NewRequest(rq)) => Ok(rq),
            None => Err(IoError::new(IoErrorKind::Other, "thread unblocked")),
        }
    }

    /// Same as `recv()` but doesn't block longer than timeout
    pub fn recv_timeout(&self, timeout: Duration) -> IoResult<Option<Request>> {
        match self.messages.pop_timeout(timeout) {
            Some(Message::Error(err)) => Err(err),
            Some(Message::NewRequest(rq)) => Ok(Some(rq)),
            None => Ok(None),
        }
    }

    /// Same as `recv()` but doesn't block.
    pub fn try_recv(&self) -> IoResult<Option<Request>> {
        match self.messages.try_pop() {
            Some(Message::Error(err)) => Err(err),
            Some(Message::NewRequest(rq)) => Ok(Some(rq)),
            None => Ok(None),
        }
    }

    /// Unblock thread stuck in recv() or incoming_requests().
    /// If there are several such threads, only one is unblocked.
    /// This method allows graceful shutdown of server.
    pub fn unblock(&self) {
        self.messages.unblock();
    }
}

impl Iterator for IncomingRequests<'_> {
    type Item = Request;
    fn next(&mut self) -> Option<Request> {
        self.server.recv().ok()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.close.store(true, Relaxed);
        // Connect briefly to ourselves to unblock the accept thread
        let maybe_stream = match &self.listening_addr {
            ListenAddr::IP(addr) => TcpStream::connect(addr).map(Connection::from),
        };
        if let Ok(stream) = maybe_stream {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

#[cfg(feature = "ssl-rustls")]
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Phone apps from before encryption show the text in `error` as it is.
#[cfg(feature = "ssl-rustls")]
const TLS_REQUIRED_426: &[u8] = b"HTTP/1.1 426 Upgrade Required\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 97\r\n\r\n{\"error\":\"This PC only takes encrypted connections. Update the phone app.\",\"code\":\"tls_required\"}";

#[cfg(feature = "ssl-rustls")]
fn is_loopback_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().map_or(false, |v4| v4.is_loopback())
        }
    }
}

#[cfg(feature = "ssl-rustls")]
fn peek_first_byte(sock: &Connection) -> IoResult<Option<u8>> {
    let mut byte = [0u8; 1];
    loop {
        match sock.peek(&mut byte) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(byte[0])),
            Err(e) if e.kind() == IoErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(feature = "ssl-rustls")]
fn complete_tls_handshake(
    conn: &mut rustls::ServerConnection,
    sock: &mut Connection,
) -> IoResult<()> {
    loop {
        match conn.complete_io(sock) {
            Ok((r, w)) => {
                if !conn.is_handshaking() && !conn.wants_write() {
                    return Ok(());
                }
                if r == 0 && w == 0 {
                    return Err(IoError::new(
                        IoErrorKind::UnexpectedEof,
                        "TLS handshake closed early",
                    ));
                }
            }
            Err(e) if e.kind() == IoErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(feature = "ssl-rustls")]
#[allow(clippy::too_many_arguments)]
fn handle_accepted_connection(
    mut sock: Connection,
    from: Option<std::net::SocketAddr>,
    limits: Limits,
    tls: Option<Arc<rustls::ServerConfig>>,
    require_tls_non_loopback: bool,
    allow_loopback_http: bool,
    seat: Arc<util::seats::Seat>,
    messages: Arc<MessagesQueue<Message>>,
) {
    use std::io::Write;
    use util::refined_tcp_stream::Stream;
    use util::RefinedTcpStream;

    let stream = match tls {
        None => {
            if sock.set_read_timeout(limits.silence).is_err() {
                return;
            }
            Stream::from(sock)
        }
        Some(tls_cfg) => {
            let handshake_timeout = TLS_HANDSHAKE_TIMEOUT.min(limits.silence);
            if sock.set_read_timeout(handshake_timeout).is_err()
                || sock.set_write_timeout(Some(handshake_timeout)).is_err()
            {
                return;
            }
            let first = match peek_first_byte(&sock) {
                Ok(Some(b)) => b,
                _ => return,
            };
            let is_loopback = allow_loopback_http && from.map_or(false, |a| is_loopback_ip(a.ip()));
            if first == 0x16 {
                // TLS ClientHello on any interface (loopback, LAN, or Tailscale).
                let mut tls_conn = match rustls::ServerConnection::new(tls_cfg) {
                    Ok(c) => c,
                    Err(_) => return,
                };
                if complete_tls_handshake(&mut tls_conn, &mut sock).is_err() {
                    let _ = sock.shutdown(Shutdown::Both);
                    return;
                }
                if sock.set_read_timeout(limits.silence).is_err()
                    || sock.set_write_timeout(None).is_err()
                {
                    return;
                }
                match Stream::https(tls_conn, sock) {
                    Ok(s) => s,
                    Err(_) => return,
                }
            } else if matches!(first, b'G' | b'P' | b'D' | b'H' | b'O') {
                if is_loopback || !require_tls_non_loopback {
                    if sock.set_read_timeout(limits.silence).is_err()
                        || sock.set_write_timeout(None).is_err()
                    {
                        return;
                    }
                    Stream::from(sock)
                } else {
                    use std::io::Read;
                    let _ = sock.write_all(TLS_REQUIRED_426);
                    let _ = sock.flush();
                    let _ = sock.shutdown(Shutdown::Write);
                    // Drain already-buffered request bytes (bounded to 16 KiB / 50 ms) so Windows
                    // Winsock delivers the 426 response cleanly with FIN instead of aborting with RST.
                    let _ = sock.set_read_timeout(Duration::from_millis(50));
                    let mut discard = [0u8; 4096];
                    let mut drained = 0usize;
                    while drained < 16 * 1024 {
                        match sock.read(&mut discard) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => drained += n,
                        }
                    }
                    return;
                }
            } else if is_loopback || !require_tls_non_loopback {
                if sock.set_read_timeout(limits.silence).is_err()
                    || sock.set_write_timeout(None).is_err()
                {
                    return;
                }
                Stream::from(sock)
            } else {
                let _ = sock.shutdown(Shutdown::Both);
                return;
            }
        }
    };

    let client = match RefinedTcpStream::new(stream, seat) {
        Ok((read, write)) => ClientConnection::new(write, read),
        Err(_) => return,
    };
    for rq in client {
        messages.push(rq.into());
    }
}

#[cfg(all(test, feature = "ssl-rustls"))]
mod tls_dispatch_tests {
    use super::*;

    #[test]
    fn loopback_ip_helper_handles_v4_v6_and_mapped() {
        assert!(is_loopback_ip("127.0.0.1".parse().unwrap()));
        assert!(is_loopback_ip("::1".parse().unwrap()));
        assert!(is_loopback_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_loopback_ip("192.168.1.10".parse().unwrap()));
        assert!(!is_loopback_ip("100.64.0.1".parse().unwrap()));
        let answer = std::str::from_utf8(TLS_REQUIRED_426).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(head.ends_with(&format!("Content-Length: {}", body.len())), "{head}");
    }
}
