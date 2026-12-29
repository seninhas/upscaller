//! Pairing URI encoding and QR code rendering (RGBA for egui, half-block Unicode for terminal).

use anyhow::{Context, Result};

/// Legacy v1 pairing URI encoded in the QR code scanned by older Android companion apps.
pub fn pairing_uri(name: &str, host: &str, port: u16, token: &str) -> String {
    format!("upscaler://pair?v=1&name={}&host={}&port={port}&token={}", pct_encode(name), pct_encode(host), pct_encode(token))
}

/// Pairing URI v2 carrying optional Tailscale IP (`ts=`) and 43-char base64url SPKI pin (`spki=`).
///
/// Omits `&ts=` when no Tailscale IP is present so the URI stays compact (<= 213 bytes for
/// standard hostnames, fitting cleanly inside a QR Version 10 Level M matrix).
pub fn pairing_uri_v2(name: &str, host: &str, tailscale: Option<&str>, port: u16, token: &str, spki_b64url: &str) -> String {
    let mut uri = format!("upscaler://pair?v=2&name={}&host={}", pct_encode(name), pct_encode(host));
    if let Some(ts) = tailscale.map(str::trim).filter(|s| !s.is_empty()) {
        uri.push_str("&ts=");
        uri.push_str(&pct_encode(ts));
    }
    uri.push_str(&format!("&port={port}&token={}&spki={}", pct_encode(token), pct_encode(spki_b64url)));
    uri
}

/// Renders a QR code for `text` as a square RGBA pixel buffer (`size` × `size`) for egui.
pub fn qr_rgba(text: &str, scale: usize) -> Result<(u32, Vec<u8>)> {
    let code = qrcode::QrCode::new(text.as_bytes()).context("building QR code")?;
    let w = code.width();
    let quiet = 2usize;
    let total = (w + quiet * 2) * scale;
    let mut rgba = vec![255u8; total * total * 4];
    for y in 0..w {
        for x in 0..w {
            if code[(x, y)] == qrcode::Color::Dark {
                for dy in 0..scale {
                    for dx in 0..scale {
                        let px = (x + quiet) * scale + dx;
                        let py = (y + quiet) * scale + dy;
                        let i = (py * total + px) * 4;
                        rgba[i] = 14;
                        rgba[i + 1] = 16;
                        rgba[i + 2] = 21;
                        rgba[i + 3] = 255;
                    }
                }
            }
        }
    }
    Ok((total as u32, rgba))
}

/// Renders a compact Unicode half-block QR code for terminal output (`upscaler serve --pair`).
pub fn qr_terminal(text: &str) -> Result<String> {
    let code = qrcode::QrCode::new(text.as_bytes()).context("building QR code")?;
    let w = code.width();
    let dark = |x: isize, y: isize| {
        if x < 0 || y < 0 || x as usize >= w || y as usize >= w {
            false
        } else {
            code[(x as usize, y as usize)] == qrcode::Color::Dark
        }
    };
    let mut out = String::new();
    let mut y = -2isize;
    while y < w as isize + 2 {
        for x in -2isize..(w as isize + 2) {
            let ch = match (dark(x, y), dark(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            out.push(ch);
        }
        out.push('\n');
        y += 2;
    }
    Ok(out)
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
