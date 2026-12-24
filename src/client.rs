//! Talks to the background server from the window on the same PC, the way a phone does: the
//! same address, token and routes. It lets the window show and control that server's items.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::queue::ItemSnapshot;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub port: u16,
    pub token: String,
}

/// What can be done to one of the server's items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Do {
    Start,
    Cancel,
    Retry,
    Remove,
}

/// What the server has at the moment.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Seen {
    pub items: Vec<ItemSnapshot>,
    /// Files a phone is sending it right now.
    pub receiving: usize,
}

impl Client {
    /// One request, and the body of its answer. HTTP/1.0, so that the body is never in chunks.
    fn call(&self, method: &str, path: &str) -> Result<Vec<u8>> {
        let mut stream = TcpStream::connect_timeout(&([127, 0, 0, 1], self.port).into(), Duration::from_millis(500))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        write!(stream, "{method} /api/v1/{path} HTTP/1.0\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", self.port, self.token)?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw)?;
        let (status, body) = split(&raw)?;
        if !(200..300).contains(&status) {
            let why = serde_json::from_slice::<serde_json::Value>(body).ok().and_then(|v| v["error"].as_str().map(String::from));
            bail!("{}", why.unwrap_or_else(|| format!("the background server answered {status}")));
        }
        Ok(body.to_vec())
    }

    pub fn items(&self) -> Result<Seen> {
        serde_json::from_slice(&self.call("GET", "items")?).context("reading the background server's items")
    }

    pub fn act(&self, id: u64, what: Do) -> Result<()> {
        let (method, end) = match what {
            Do::Start => ("POST", "/start"),
            Do::Cancel => ("POST", "/cancel"),
            Do::Retry => ("POST", "/retry"),
            Do::Remove => ("DELETE", ""),
        };
        self.call(method, &format!("items/{id}{end}")).map(drop)
    }

    pub fn start_all(&self) -> Result<()> {
        self.call("POST", "items/start-all").map(drop)
    }

    /// A small PNG.
    pub fn thumbnail(&self, id: u64) -> Result<Vec<u8>> {
        self.call("GET", &format!("items/{id}/thumbnail"))
    }

    /// Where the item's finished file is. The server tells only programs on this PC.
    pub fn output(&self, id: u64) -> Result<PathBuf> {
        let v: serde_json::Value = serde_json::from_slice(&self.call("GET", &format!("items/{id}/path"))?)?;
        Ok(v["path"].as_str().context("the background server didn't say where the file is")?.into())
    }
}

/// An answer's status and body.
fn split(raw: &[u8]) -> Result<(u16, &[u8])> {
    let at = raw.windows(4).position(|w| w == b"\r\n\r\n").context("the background server gave no full answer")?;
    let head = String::from_utf8_lossy(&raw[..at]);
    let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).context("the background server gave an odd answer")?;
    Ok((status, &raw[at + 4..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_split_into_status_and_body() {
        assert_eq!(split(b"HTTP/1.0 200 OK\r\nA: b\r\n\r\n\x01\r\n\r\n").unwrap(), (200, &b"\x01\r\n\r\n"[..]));
        assert_eq!(split(b"HTTP/1.1 404 Not Found\r\n\r\n").unwrap().0, 404);
        assert!(split(b"HTTP/1.1 200 OK\r\n").is_err());
    }
}
