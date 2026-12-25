//! What the windows of Upscaler and Cubiculum share: the look, and the before/after viewer.

pub mod compare;
pub mod face;
pub mod ffmpeg;
pub mod news;
#[doc(hidden)]
pub mod test_harness;
pub mod theme;

use eframe::egui::{self, Color32, Stroke};

/// Says when other programs have filled the graphics card, for beside a start button.
pub fn crowded(ui: &mut egui::Ui, needs_mb: u64) {
    if ui.input(|i| i.focused) {
        ui.ctx().request_repaint_after(crate::vram::GLANCE);
    }
    if let Some(text) = crate::vram::glance().and_then(|c| c.warning(needs_mb)) {
        ui.add(egui::Label::new(egui::RichText::new(text).size(11.5).color(theme::WARN)).wrap());
    }
}

/// The window's and taskbar's icon, from a PNG in `assets/icons`.
pub fn icon(png: &[u8]) -> egui::IconData {
    eframe::icon_data::from_png_bytes(png).unwrap_or_default()
}

/// Full-window drag-and-drop overlay shared by Upscaler and Cubiculum.
pub fn drop_overlay(ui: &egui::Ui, label: &str) {
    let ctx = ui.ctx();
    if ctx.input(|i| i.raw.hovered_files.is_empty()) {
        return;
    }
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("drop-overlay")));
    let rect = ctx.content_rect();
    painter.rect_filled(rect, 0, Color32::from_rgba_unmultiplied(15, 16, 18, 210));
    painter.rect_stroke(rect.shrink(10.0), theme::RADIUS, Stroke::new(2.0, theme::ACCENT), egui::StrokeKind::Inside);
    painter.text(rect.center(), egui::Align2::CENTER_CENTER, label, egui::FontId::new(22.0, egui::FontFamily::Monospace), theme::TEXT);
}

/// Human-readable relative elapsed time for a Unix timestamp (seconds).
pub fn ago(unix: u64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let plural = |n: u64, what: &str| format!("{n} {what}{} ago", if n == 1 { "" } else { "s" });
    match now.saturating_sub(unix) {
        0..=59 => "just now".into(),
        s @ 60..=3599 => plural(s / 60, "minute"),
        s @ 3600..=86399 => plural(s / 3600, "hour"),
        s => plural(s / 86400, "day"),
    }
}

/// Encodes an 8-bit RGBA pixel buffer into a standard PNG image in memory (stored deflate blocks;
/// zero external dependencies and no subprocess spawn).
pub fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let row_bytes = (width as usize).checked_mul(4)?;
    let expected = row_bytes.checked_mul(height as usize)?;
    if width == 0 || height == 0 || rgba.len() < expected {
        return None;
    }
    let raw_len = (row_bytes + 1).checked_mul(height as usize)?;
    let mut raw = Vec::with_capacity(raw_len);
    for row in rgba[..expected].chunks_exact(row_bytes) {
        raw.push(0); // PNG filter type 0 (None)
        raw.extend_from_slice(row);
    }

    // Wrap raw scanlines in a valid zlib stream using uncompressed (stored) DEFLATE blocks.
    const MAX_BLOCK: usize = 65_535;
    let blocks = raw.len().div_ceil(MAX_BLOCK).max(1);
    let mut zlib = Vec::with_capacity(2 + raw.len() + blocks * 5 + 4);
    zlib.extend_from_slice(&[0x78, 0x01]);
    let mut offset = 0;
    while offset < raw.len() {
        let end = (offset + MAX_BLOCK).min(raw.len());
        let chunk = &raw[offset..end];
        let bfinal = u8::from(end == raw.len());
        let len = chunk.len() as u16;
        let nlen = !len;
        zlib.push(bfinal);
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&nlen.to_le_bytes());
        zlib.extend_from_slice(chunk);
        offset = end;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(8 + 25 + zlib.len() + 24);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // color type RGBA
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib);
    write_png_chunk(&mut png, b"IEND", &[]);
    Some(png)
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(kind, data);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32(kind: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in kind.iter().chain(data.iter()) {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let (mut s1, mut s2) = (1u32, 0u32);
    for &b in data {
        s1 = (s1 + u32::from(b)) % MOD;
        s2 = (s2 + s1) % MOD;
    }
    (s2 << 16) | s1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_png_rgba_round_trips_through_png_decoder() {
        let pixels = vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 128];
        let png = encode_png_rgba(2, 2, &pixels).expect("valid PNG");
        let decoded = eframe::icon_data::from_png_bytes(&png).expect("decodable PNG");
        assert_eq!((decoded.width, decoded.height, decoded.rgba), (2, 2, pixels));
    }
}
