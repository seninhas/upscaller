//! What a phone needs to wake this PC from sleep, keeping it awake for the phone, and
//! non-localized Windows 11 Modern Standby (`S0ix`) / NIC Wake-on-LAN diagnostics.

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

/// Safe, non-localized Wake-on-LAN readiness summary exposed by `GET /api/v1/health`.
///
/// Keeps `mac` and `broadcast` at top level so older Nuntius clients that only read those two
/// fields continue to work unchanged alongside `status` and `hint`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeDiag {
    pub mac: Option<String>,
    pub broadcast: Option<String>,
    /// One of `"ready"`, `"s0ix_disconnected"`, `"magic_packet_disabled"`, or `"unknown"`.
    pub status: String,
    pub hint: String,
}

impl WakeDiag {
    pub fn unknown() -> Self {
        Self {
            mac: None,
            broadcast: None,
            status: "unknown".into(),
            hint: "Wake-on-LAN diagnostics are not yet available.".into(),
        }
    }
}

/// Parsed DWORDs from `HKLM\SYSTEM\CurrentControlSet\Control\Power`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PowerRegState {
    pub enforce_disconnected_standby: Option<u32>,
    pub platform_aoac_override: Option<u32>,
}

/// Culture-independent hex setting indices from
/// `powercfg /qh SCHEME_CURRENT SUB_NONE F15576E8-98B7-4186-B944-EAFA664402D9`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StandbyConnectivity {
    /// `0` = Disable (Disconnected Standby), `1` = Enable (Connected), `2` = Managed by Windows.
    pub ac_index: Option<u32>,
    pub dc_index: Option<u32>,
}

/// Parsed Wake-on-LAN registry values from the active NIC subkey under
/// `HKLM\SYSTEM\CurrentControlSet\Control\Class\{4d36e972-e325-11ce-bfc1-08002be10318}\`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NicWolState {
    pub wake_on_magic_packet: Option<bool>,
    pub modern_standby_wol_magic_packet: Option<bool>,
    pub pnp_capabilities: Option<u32>,
    pub wake_on_pattern: Option<bool>,
}

/// The broadcast address of `ip` in a network with `prefix` fixed bits.
fn broadcast(ip: std::net::Ipv4Addr, prefix: u8) -> std::net::Ipv4Addr {
    let host = u32::MAX.checked_shr(u32::from(prefix)).unwrap_or(0);
    std::net::Ipv4Addr::from(u32::from(ip) | host)
}

/// From one line `"AA-BB-CC-DD-EE-FF 24"` (or `"AA-BB-CC-DD-EE-FF 24 {GUID}"`).
#[cfg(test)]
fn parse(ip: &str, line: &str) -> Option<Target> {
    parse_adapter_line(ip, line).map(|(t, _)| t)
}

fn parse_adapter_line(ip: &str, line: &str) -> Option<(Target, Option<String>)> {
    let mut parts = line.split_whitespace();
    let mac = parts.next()?;
    let prefix = parts.next()?;
    let guid = parts.next().map(str::to_string);
    let mac_parts: Vec<&str> = mac.split('-').collect();
    if mac_parts.len() != 6 || !mac_parts.iter().all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit())) {
        return None;
    }
    let prefix: u8 = prefix.parse().ok().filter(|p| (8..=30).contains(p))?;
    let target = Target {
        mac: mac_parts.join(":").to_ascii_uppercase(),
        broadcast: broadcast(ip.parse().ok()?, prefix).to_string(),
    };
    Some((target, guid))
}

/// Parses `EnforceDisconnectedStandby` and `PlatformAoAcOverride` DWORDs from `reg.exe query` output.
pub fn parse_power_registry(reg_output: &str) -> PowerRegState {
    let mut state = PowerRegState::default();
    for line in reg_output.lines() {
        let mut tokens = line.split_whitespace();
        let (Some(name), Some(kind), Some(val)) = (tokens.next(), tokens.next(), tokens.next()) else {
            continue;
        };
        if !kind.eq_ignore_ascii_case("REG_DWORD") {
            continue;
        }
        let Some(num) = parse_reg_u32(val) else { continue };
        if name.eq_ignore_ascii_case("EnforceDisconnectedStandby") {
            state.enforce_disconnected_standby = Some(num);
        } else if name.eq_ignore_ascii_case("PlatformAoAcOverride") {
            state.platform_aoac_override = Some(num);
        }
    }
    state
}

/// Parses AC and DC hex setting indices from `powercfg /qh SCHEME_CURRENT SUB_NONE F15576E8-98B7-4186-B944-EAFA664402D9`.
///
/// Works on every Windows display language because it reads only the `0x...` hex values after `:`
/// (ignoring all localized labels).
pub fn parse_powercfg_standby_connectivity(output: &str) -> StandbyConnectivity {
    let mut indices = Vec::new();
    for line in output.lines() {
        let Some((_, rhs)) = line.rsplit_once(':') else { continue };
        let token = rhs.trim();
        if let Some(hex) = token.strip_prefix("0x").or_else(|| token.strip_prefix("0X"))
            && !hex.is_empty()
            && hex.bytes().all(|b| b.is_ascii_hexdigit())
            && let Ok(val) = u32::from_str_radix(hex, 16)
        {
            indices.push(val);
        }
    }
    StandbyConnectivity {
        ac_index: indices.first().copied(),
        dc_index: indices.get(1).copied(),
    }
}

/// Parses WoL values for the matching NIC subkey (by `NetCfgInstanceId` GUID when provided, or the
/// first subkey carrying `*WakeOnMagicPacket` otherwise) from `reg.exe query ... /s` output.
pub fn parse_nic_class_registry(reg_output: &str, interface_guid: Option<&str>) -> Option<NicWolState> {
    let wanted_guid = interface_guid.map(normalize_guid);
    let mut fallback: Option<NicWolState> = None;
    let mut current_guid: Option<String> = None;
    let mut current = NicWolState::default();
    let mut in_section = false;

    let flush = |in_sec: bool, cur_guid: &Option<String>, cur: &NicWolState, fb: &mut Option<NicWolState>| -> Option<NicWolState> {
        if !in_sec {
            return None;
        }
        if let Some(want) = &wanted_guid {
            if cur_guid.as_deref() == Some(want.as_str()) {
                return Some(cur.clone());
            }
        } else if fb.is_none() && (cur.wake_on_magic_packet.is_some() || cur.pnp_capabilities.is_some()) {
            *fb = Some(cur.clone());
        }
        None
    };

    for line in reg_output.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("HKEY_LOCAL_MACHINE\\") || trimmed.starts_with("HKLM\\") {
            if let Some(matched) = flush(in_section, &current_guid, &current, &mut fallback) {
                return Some(matched);
            }
            in_section = true;
            current_guid = None;
            current = NicWolState::default();
            continue;
        }
        if !in_section {
            continue;
        }
        let mut tokens = trimmed.split_whitespace();
        let (Some(name), Some(kind), Some(val)) = (tokens.next(), tokens.next(), tokens.next()) else {
            continue;
        };
        if name.eq_ignore_ascii_case("NetCfgInstanceId") {
            current_guid = Some(normalize_guid(val));
        } else if name.eq_ignore_ascii_case("*WakeOnMagicPacket") {
            current.wake_on_magic_packet = parse_reg_bool(val);
        } else if name.eq_ignore_ascii_case("*ModernStandbyWoLMagicPacket") {
            current.modern_standby_wol_magic_packet = parse_reg_bool(val);
        } else if name.eq_ignore_ascii_case("*WakeOnPattern") {
            current.wake_on_pattern = parse_reg_bool(val);
        } else if name.eq_ignore_ascii_case("PnPCapabilities") && kind.eq_ignore_ascii_case("REG_DWORD") {
            current.pnp_capabilities = parse_reg_u32(val);
        }
    }

    if let Some(matched) = flush(in_section, &current_guid, &current, &mut fallback) {
        return Some(matched);
    }
    if wanted_guid.is_none() { fallback } else { None }
}

fn normalize_guid(raw: &str) -> String {
    raw.trim().trim_matches(|c| c == '{' || c == '}').to_ascii_lowercase()
}

fn parse_reg_u32(val: &str) -> Option<u32> {
    let v = val.trim();
    if let Some(hex) = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        v.parse().ok()
    }
}

fn parse_reg_bool(val: &str) -> Option<bool> {
    match parse_reg_u32(val)? {
        0 => Some(false),
        _ => Some(true),
    }
}

/// Evaluates [`WakeDiag`] from parsed Registry, `powercfg`, and NIC adapter state.
pub fn evaluate_diag(
    target: Option<Target>,
    power: &PowerRegState,
    connectivity: &StandbyConnectivity,
    nic: Option<&NicWolState>,
) -> WakeDiag {
    let Some(t) = target else {
        return WakeDiag {
            mac: None,
            broadcast: None,
            status: "unknown".into(),
            hint: "Could not identify the active LAN network adapter.".into(),
        };
    };

    let s3_forced = power.platform_aoac_override == Some(0);
    if !s3_forced && (power.enforce_disconnected_standby == Some(1) || connectivity.ac_index == Some(0)) {
        return WakeDiag {
            mac: Some(t.mac),
            broadcast: Some(t.broadcast),
            status: "s0ix_disconnected".into(),
            hint: "Windows Modern Standby has network connectivity disabled on AC power (Disconnected Standby). Enable 'Networking connectivity in Standby' on AC power or clear EnforceDisconnectedStandby so Wake-on-LAN packets can reach this PC.".into(),
        };
    }

    let Some(nic) = nic else {
        return WakeDiag {
            mac: Some(t.mac),
            broadcast: Some(t.broadcast),
            status: "unknown".into(),
            hint: "Active network adapter found, but Wake-on-LAN registry settings could not be inspected.".into(),
        };
    };

    // Windows NDIS PnPCapabilities bit 0x100 disables "Allow this device to wake the computer".
    let pnp_wake_disabled = nic.pnp_capabilities.is_some_and(|bits| (bits & 0x100) != 0);
    if nic.wake_on_magic_packet == Some(false) || pnp_wake_disabled {
        return WakeDiag {
            mac: Some(t.mac),
            broadcast: Some(t.broadcast),
            status: "magic_packet_disabled".into(),
            hint: "Wake on Magic Packet is disabled on the active network adapter. Enable 'Wake on Magic Packet' and 'Allow this device to wake the computer' in Device Manager.".into(),
        };
    }
    if !s3_forced && nic.modern_standby_wol_magic_packet == Some(false) {
        return WakeDiag {
            mac: Some(t.mac),
            broadcast: Some(t.broadcast),
            status: "magic_packet_disabled".into(),
            hint: "Wake on Magic Packet during Modern Standby (*ModernStandbyWoLMagicPacket) is disabled on the active network adapter. Enable Modern Standby WoL in Device Manager.".into(),
        };
    }

    if nic.wake_on_magic_packet == Some(true) || nic.pnp_capabilities.is_some_and(|bits| (bits & 0x100) == 0) {
        let hint = if nic.wake_on_pattern == Some(true) {
            "Wake-on-LAN Magic Packet is enabled, but 'Wake on Pattern Match' (*WakeOnPattern) is also enabled and may cause spurious wakes on routine LAN traffic. Consider disabling Wake on Pattern Match in Device Manager."
        } else {
            "Wake-on-LAN Magic Packet is enabled on the active network adapter."
        };
        return WakeDiag {
            mac: Some(t.mac),
            broadcast: Some(t.broadcast),
            status: "ready".into(),
            hint: hint.into(),
        };
    }

    WakeDiag {
        mac: Some(t.mac),
        broadcast: Some(t.broadcast),
        status: "unknown".into(),
        hint: "Active network adapter found, but Wake-on-LAN driver settings could not be confirmed.".into(),
    }
}

/// Asks Windows about the network card that has `ip`. Takes about a second.
#[cfg(windows)]
pub fn target(ip: &str) -> Option<Target> {
    target_with_guid(ip).map(|(t, _)| t)
}

#[cfg(windows)]
fn target_with_guid(ip: &str) -> Option<(Target, Option<String>)> {
    ip.parse::<std::net::Ipv4Addr>().ok()?;
    let script = "$a = Get-NetIPAddress -IPAddress $env:UPSCALER_IP -ErrorAction Stop; $n = Get-NetAdapter -InterfaceIndex $a.InterfaceIndex -ErrorAction Stop; \"$($n.MacAddress) $($a.PrefixLength) $($n.InterfaceGuid)\"";
    let out = crate::tools::command("powershell".as_ref())
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("UPSCALER_IP", ip)
        .output()
        .ok()?;
    parse_adapter_line(ip, &String::from_utf8_lossy(&out.stdout))
}

/// Runs non-localized Windows Registry + `powercfg` Wake-on-LAN diagnostics for the NIC owning `ip`.
#[cfg(windows)]
pub fn diagnose(ip: &str) -> WakeDiag {
    let Some((target, guid)) = target_with_guid(ip) else {
        return evaluate_diag(None, &PowerRegState::default(), &StandbyConnectivity::default(), None);
    };
    let power = crate::tools::command("reg.exe".as_ref())
        .args(["query", r"HKLM\SYSTEM\CurrentControlSet\Control\Power"])
        .output()
        .ok()
        .map(|o| parse_power_registry(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default();
    let connectivity = crate::tools::command("powercfg.exe".as_ref())
        .args(["/qh", "SCHEME_CURRENT", "SUB_NONE", "F15576E8-98B7-4186-B944-EAFA664402D9"])
        .output()
        .ok()
        .map(|o| parse_powercfg_standby_connectivity(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default();
    let nic = crate::tools::command("reg.exe".as_ref())
        .args(["query", r"HKLM\SYSTEM\CurrentControlSet\Control\Class\{4d36e972-e325-11ce-bfc1-08002be10318}", "/s"])
        .output()
        .ok()
        .and_then(|o| parse_nic_class_registry(&String::from_utf8_lossy(&o.stdout), guid.as_deref()));
    evaluate_diag(Some(target), &power, &connectivity, nic.as_ref())
}

#[cfg(not(windows))]
pub fn target(_ip: &str) -> Option<Target> {
    None
}

#[cfg(not(windows))]
pub fn diagnose(_ip: &str) -> WakeDiag {
    WakeDiag::unknown()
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
            self.guard = keepawake::Builder::default()
                .idle(true)
                .reason("Working for your phone")
                .app_name(crate::APP_NAME)
                .create()
                .map_err(|e| tracing::warn!("could not keep the PC awake: {e}"))
                .ok();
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

    fn sample_target() -> Target {
        Target { mac: "D8:43:AE:01:02:0F".into(), broadcast: "192.168.1.255".into() }
    }

    #[test]
    fn the_wake_target_is_read() {
        let t = parse("192.168.1.42", "d8-43-ae-01-02-0f 24\r\n").unwrap();
        assert_eq!(t, sample_target());
        let (t2, guid) = parse_adapter_line("192.168.1.42", "d8-43-ae-01-02-0f 24 {436079FA-0A37-4C74-BD1E-8AA2A351E0D1}\r\n").unwrap();
        assert_eq!(t2, sample_target());
        assert_eq!(guid.as_deref(), Some("{436079FA-0A37-4C74-BD1E-8AA2A351E0D1}"));
        assert_eq!(parse("10.1.2.3", "D8-43-AE-01-02-0F 20").unwrap().broadcast, "10.1.15.255");
        for bad in ["", "D8-43-AE 24", "D8-43-AE-01-02-0F", " 24", "D8-43-AE-01-02-0F 0"] {
            assert_eq!(parse("192.168.1.42", bad), None, "{bad}");
        }
    }

    #[test]
    fn wake_diag_ready_case() {
        let power = parse_power_registry(
            "HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\Power\n    EnforceDisconnectedStandby    REG_DWORD    0x0\n",
        );
        let conn = parse_powercfg_standby_connectivity(
            "    Possible Setting Index: 000\n    Current AC Power Setting Index: 0x00000001\n    Current DC Power Setting Index: 0x00000002\n",
        );
        let nic_reg = "\
HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\Class\\{4d36e972-e325-11ce-bfc1-08002be10318}\\0001
    NetCfgInstanceId    REG_SZ    {AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE}
    *WakeOnMagicPacket    REG_SZ    0

HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\Class\\{4d36e972-e325-11ce-bfc1-08002be10318}\\0002
    NetCfgInstanceId    REG_SZ    {436079FA-0A37-4C74-BD1E-8AA2A351E0D1}
    *WakeOnMagicPacket    REG_SZ    1
    *ModernStandbyWoLMagicPacket    REG_SZ    1
    *WakeOnPattern    REG_SZ    0
    PnPCapabilities    REG_DWORD    0x0
";
        let nic = parse_nic_class_registry(nic_reg, Some("{436079fa-0a37-4c74-bd1e-8aa2a351e0d1}")).unwrap();
        let diag = evaluate_diag(Some(sample_target()), &power, &conn, Some(&nic));
        assert_eq!(diag.status, "ready");
        assert_eq!(diag.mac.as_deref(), Some("D8:43:AE:01:02:0F"));
        assert!(!diag.hint.contains("spurious"));
    }

    #[test]
    fn wake_diag_s0ix_disconnected_non_localized() {
        // Non-English (German / Japanese) powercfg /qh output still yields numeric 0x00000000.
        let german_powercfg = "\
Energieeinstellungs-GUID: f15576e8-98b7-4186-b944-eafa664402d9
    Aktueller Netzbetrieb-Einstellungsindex: 0x00000000
    Aktueller Gleichstrom-Einstellungsindex: 0x00000000
";
        let conn = parse_powercfg_standby_connectivity(german_powercfg);
        assert_eq!(conn.ac_index, Some(0));
        assert_eq!(conn.dc_index, Some(0));

        let nic = NicWolState {
            wake_on_magic_packet: Some(true),
            modern_standby_wol_magic_packet: Some(true),
            pnp_capabilities: Some(0),
            wake_on_pattern: Some(false),
        };
        let diag = evaluate_diag(Some(sample_target()), &PowerRegState::default(), &conn, Some(&nic));
        assert_eq!(diag.status, "s0ix_disconnected");

        // EnforceDisconnectedStandby = 1 also flags s0ix_disconnected even if AC index is 1.
        let enforced = parse_power_registry(
            "HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\Power\n    EnforceDisconnectedStandby    REG_DWORD    0x1\n",
        );
        let conn_on = StandbyConnectivity { ac_index: Some(1), dc_index: Some(1) };
        let diag2 = evaluate_diag(Some(sample_target()), &enforced, &conn_on, Some(&nic));
        assert_eq!(diag2.status, "s0ix_disconnected");

        // PlatformAoAcOverride = 0 means legacy S3 sleep, so s0ix_disconnected is NOT triggered.
        let legacy_s3 = parse_power_registry(
            "HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\Power\n    EnforceDisconnectedStandby    REG_DWORD    0x1\n    PlatformAoAcOverride    REG_DWORD    0x0\n",
        );
        let diag3 = evaluate_diag(Some(sample_target()), &legacy_s3, &conn, Some(&nic));
        assert_eq!(diag3.status, "ready");
    }

    #[test]
    fn wake_diag_magic_packet_disabled_cases() {
        let power = PowerRegState::default();
        let conn = StandbyConnectivity { ac_index: Some(1), dc_index: Some(2) };

        // Case 1: *WakeOnMagicPacket == 0
        let nic_off = NicWolState { wake_on_magic_packet: Some(false), ..Default::default() };
        assert_eq!(evaluate_diag(Some(sample_target()), &power, &conn, Some(&nic_off)).status, "magic_packet_disabled");

        // Case 2: PnPCapabilities bit 0x100 set ("Allow this device to wake the computer" unchecked)
        let nic_pnp = NicWolState { wake_on_magic_packet: Some(true), pnp_capabilities: Some(0x118), ..Default::default() };
        assert_eq!(evaluate_diag(Some(sample_target()), &power, &conn, Some(&nic_pnp)).status, "magic_packet_disabled");

        // Case 3: *ModernStandbyWoLMagicPacket == 0 while S0ix is active
        let nic_ms_off = NicWolState {
            wake_on_magic_packet: Some(true),
            modern_standby_wol_magic_packet: Some(false),
            pnp_capabilities: Some(0),
            wake_on_pattern: Some(false),
        };
        assert_eq!(evaluate_diag(Some(sample_target()), &power, &conn, Some(&nic_ms_off)).status, "magic_packet_disabled");
    }

    #[test]
    fn wake_diag_wake_on_pattern_warning() {
        let nic_reg = "\
HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\Class\\{4d36e972-e325-11ce-bfc1-08002be10318}\\0002
    NetCfgInstanceId    REG_SZ    {436079FA-0A37-4C74-BD1E-8AA2A351E0D1}
    *WakeOnMagicPacket    REG_SZ    1
    *ModernStandbyWoLMagicPacket    REG_SZ    1
    *WakeOnPattern    REG_SZ    1
";
        let nic = parse_nic_class_registry(nic_reg, Some("{436079FA-0A37-4C74-BD1E-8AA2A351E0D1}")).unwrap();
        let diag = evaluate_diag(
            Some(sample_target()),
            &PowerRegState::default(),
            &StandbyConnectivity { ac_index: Some(1), dc_index: Some(2) },
            Some(&nic),
        );
        assert_eq!(diag.status, "ready");
        assert!(diag.hint.contains("*WakeOnPattern") && diag.hint.contains("spurious"), "{}", diag.hint);
    }
}
