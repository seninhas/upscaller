//! What a phone needs to wake this PC from sleep, and keeping it awake for the phone.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Where to send the wake signal ("magic packet").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    /// The network card's address, as `AA:BB:CC:DD:EE:FF`.
    pub mac: String,
    /// The address that reaches every device on the network.
    pub broadcast: String,
}

/// The broadcast address of `ip` in a network with `prefix` fixed bits.
fn broadcast(ip: std::net::Ipv4Addr, prefix: u8) -> std::net::Ipv4Addr {
    let host = u32::MAX.checked_shr(u32::from(prefix)).unwrap_or(0);
    std::net::Ipv4Addr::from(u32::from(ip) | host)
}

/// From one line "AA-BB-CC-DD-EE-FF 24".
fn parse(ip: &str, line: &str) -> Option<Target> {
    let (mac, prefix) = line.trim().split_once(' ')?;
    let parts: Vec<&str> = mac.split('-').collect();
    if parts.len() != 6 || !parts.iter().all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit())) {
        return None;
    }
    let prefix: u8 = prefix.trim().parse().ok().filter(|p| (8..=30).contains(p))?;
    Some(Target { mac: parts.join(":").to_ascii_uppercase(), broadcast: broadcast(ip.parse().ok()?, prefix).to_string() })
}

/// Asks Windows about the network card that has `ip`. Takes about a second.
#[cfg(windows)]
pub fn target(ip: &str) -> Option<Target> {
    ip.parse::<std::net::Ipv4Addr>().ok()?;
    let script = "$a = Get-NetIPAddress -IPAddress $env:UPSCALER_IP -ErrorAction Stop; $n = Get-NetAdapter -InterfaceIndex $a.InterfaceIndex -ErrorAction Stop; \"$($n.MacAddress) $($a.PrefixLength)\"";
    let out = crate::tools::command("powershell".as_ref()).args(["-NoProfile", "-NonInteractive", "-Command", script]).env("UPSCALER_IP", ip).output().ok()?;
    parse(ip, &String::from_utf8_lossy(&out.stdout))
}

#[cfg(not(windows))]
pub fn target(_ip: &str) -> Option<Target> {
    None
}

/// Windows goes back to sleep about two minutes after a phone woke it, unless told otherwise.
/// This keeps it awake while a phone's items are being worked on and a while after the phone
/// last asked for something.
pub struct KeepAwake {
    guard: Option<keepawake::KeepAwake>,
    checked: Option<Instant>,
}

const AFTER_LAST_REQUEST: Duration = Duration::from_secs(5 * 60);

impl KeepAwake {
    pub fn new() -> Self {
        Self { guard: None, checked: None }
    }

    /// To be called often, always from the same thread: the request belongs to it.
    pub fn update(&mut self, last_request: Option<Instant>, busy: impl FnOnce() -> bool) {
        if self.checked.is_some_and(|c| c.elapsed() < Duration::from_secs(5)) {
            return;
        }
        self.checked = Some(Instant::now());
        let want = last_request.is_some_and(|t| t.elapsed() < AFTER_LAST_REQUEST) || busy();
        if want && self.guard.is_none() {
            self.guard = keepawake::Builder::default().idle(true).reason("Working for your phone").app_name(crate::APP_NAME).create().map_err(|e| tracing::warn!("could not keep the PC awake: {e}")).ok();
        } else if !want {
            self.guard = None;
        }
    }
}

impl Default for KeepAwake {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wake_target_is_read() {
        let t = parse("192.168.1.42", "d8-43-ae-01-02-0f 24\r\n").unwrap();
        assert_eq!(t, Target { mac: "D8:43:AE:01:02:0F".into(), broadcast: "192.168.1.255".into() });
        assert_eq!(parse("10.1.2.3", "D8-43-AE-01-02-0F 20").unwrap().broadcast, "10.1.15.255");
        for bad in ["", "D8-43-AE 24", "D8-43-AE-01-02-0F", " 24", "D8-43-AE-01-02-0F 0"] {
            assert_eq!(parse("192.168.1.42", bad), None, "{bad}");
        }
    }
}
