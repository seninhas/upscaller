//! Painting what an edit may change: white where it may, black where not, grey at a soft edge.

use std::io::Write;
use std::path::Path;
use std::process::Stdio;

use anyhow::{Context, Result, bail};

use crate::tools::Tools;

/// The longest side a mask is painted at; it is scaled to the picture when used.
const LONGEST: u32 = 1024;
/// Maximum number of undone strokes kept on the bounded redo stack.
const MAX_REDO: usize = 64;

#[derive(Debug, Clone)]
struct Stroke {
    /// In picture coordinates, 0 to 1 each way.
    points: Vec<(f32, f32)>,
    /// As a part of the picture's width.
    radius: f32,
    /// How much of the radius fades out, 0 to 1.
    soft: f32,
    erase: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Mask {
    pub width: u32,
    pub height: u32,
    /// How much each pixel may change, by row.
    pub amount: Vec<u8>,
    strokes: Vec<Stroke>,
    redo: Vec<Stroke>,
}

impl Mask {
    /// An empty one for a picture of this size.
    pub fn new(width: u32, height: u32) -> Self {
        let k = (f64::from(LONGEST) / f64::from(width.max(height).max(1))).min(1.0);
        let side = |v: u32| ((f64::from(v) * k).round() as u32).max(1);
        let (width, height) = (side(width), side(height));
        Self {
            width,
            height,
            amount: vec![0; (width * height) as usize],
            strokes: Vec::new(),
            redo: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.amount.iter().all(|&a| a == 0)
    }

    pub fn begin(&mut self, at: (f32, f32), radius: f32, soft: f32, erase: bool) {
        self.redo.clear();
        self.strokes.push(Stroke { points: Vec::new(), radius, soft: soft.clamp(0.0, 1.0), erase });
        self.extend(at);
    }

    /// Goes on with the last stroke, in a straight line.
    pub fn extend(&mut self, at: (f32, f32)) {
        let Some(s) = self.strokes.last_mut() else { return };
        let from = s.points.last().copied().unwrap_or(at);
        s.points.push(at);
        let (radius, soft, erase) = (s.radius, s.soft, s.erase);
        self.line(from, at, radius, soft, erase);
    }

    pub fn can_undo(&self) -> bool {
        !self.strokes.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo(&mut self) {
        let Some(undone) = self.strokes.pop() else { return };
        if self.redo.len() >= MAX_REDO {
            self.redo.remove(0);
        }
        self.redo.push(undone);
        self.amount.fill(0);
        for s in std::mem::take(&mut self.strokes) {
            self.paint_stroke(&s);
            self.strokes.push(s);
        }
    }

    pub fn redo(&mut self) -> bool {
        let Some(s) = self.redo.pop() else { return false };
        self.paint_stroke(&s);
        self.strokes.push(s);
        true
    }

    pub fn clear(&mut self) {
        self.strokes.clear();
        self.redo.clear();
        self.amount.fill(0);
    }

    fn paint_stroke(&mut self, s: &Stroke) {
        for (i, &p) in s.points.iter().enumerate() {
            self.line(s.points[i.saturating_sub(1)], p, s.radius, s.soft, s.erase);
        }
    }

    fn line(&mut self, a: (f32, f32), b: (f32, f32), radius: f32, soft: f32, erase: bool) {
        let (w, h) = (self.width as f32, self.height as f32);
        let (a, b) = ((a.0 * w, a.1 * h), (b.0 * w, b.1 * h));
        let r = (radius * w).max(0.7);
        let hard = r * (1.0 - soft);
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let length2 = (dx * dx + dy * dy).max(1e-6);
        let range = |lo: f32, hi: f32, n: u32| (lo - r).floor().clamp(0.0, n as f32) as u32..(hi + r).ceil().clamp(0.0, n as f32) as u32;
        for y in range(a.1.min(b.1), a.1.max(b.1), self.height) {
            for x in range(a.0.min(b.0), a.0.max(b.0), self.width) {
                let p = (x as f32 + 0.5, y as f32 + 0.5);
                let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / length2).clamp(0.0, 1.0);
                let d = (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy);
                // At least a pixel of fade, so the edge isn't jagged.
                let paint = (((r - d) / (r - hard).max(1.0)).clamp(0.0, 1.0) * 255.0) as u8;
                let px = &mut self.amount[(y * self.width + x) as usize];
                *px = if erase { (*px).min(255 - paint) } else { (*px).max(paint) };
            }
        }
    }

    pub fn save(&self, tools: &Tools, to: &Path) -> Result<()> {
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let mut child = tools
            .ffmpeg()
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "rawvideo", "-pix_fmt", "gray", "-s", &format!("{}x{}", self.width, self.height), "-i", "pipe:0", "-frames:v", "1", "-update", "1"])
            .arg(to)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting FFmpeg")?;
        let stdin = child.stdin.take();
        let (sent, out) = std::thread::scope(|scope| {
            let writer = scope.spawn(move || stdin.map(|mut i| i.write_all(&self.amount)));
            let out = child.wait_with_output();
            let sent = writer.join().unwrap_or(None);
            (sent, out)
        });
        let out = out?;
        if !out.status.success() || !matches!(sent, Some(Ok(()))) {
            bail!("FFmpeg could not save the painted area: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(m: &Mask, x: f32, y: f32) -> u8 {
        m.amount[((y * m.height as f32) as u32 * m.width + (x * m.width as f32) as u32) as usize]
    }

    #[test]
    fn paints_erases_and_undoes() {
        let mut m = Mask::new(4000, 2000);
        assert_eq!((m.width, m.height), (1024, 512));
        assert!(m.is_empty() && !m.can_undo());
        m.begin((0.2, 0.5), 0.05, 0.0, false);
        m.extend((0.8, 0.5));
        // The whole way between the two points, and nothing beyond the brush.
        for x in [0.2, 0.35, 0.5, 0.8] {
            assert_eq!(at(&m, x, 0.5), 255, "{x}");
        }
        assert_eq!((at(&m, 0.5, 0.2), at(&m, 0.9, 0.5)), (0, 0));
        // As wide down as across: the radius is a part of the width.
        assert!(at(&m, 0.5, 0.58) == 255 && at(&m, 0.5, 0.62) == 0);
        let before = m.amount.clone();
        m.begin((0.5, 0.5), 0.03, 0.0, true);
        assert_eq!(at(&m, 0.5, 0.5), 0);
        m.undo();
        assert_eq!(m.amount, before);
        m.undo();
        m.undo();
        assert!(m.is_empty());
    }

    #[test]
    fn a_soft_edge_fades() {
        let mut m = Mask::new(1000, 1000);
        m.begin((0.5, 0.5), 0.2, 1.0, false);
        let across: Vec<u8> = (0..5).map(|i| at(&m, 0.5 + i as f32 * 0.045, 0.5)).collect();
        assert!(across.windows(2).all(|w| w[0] > w[1]) && across[0] > 240 && across[4] < 40, "{across:?}");
        // Off the picture is fine.
        m.begin((-1.0, 3.0), 0.1, 0.5, false);
    }

    #[test]
    fn redo_replays_strokes_and_clears_on_new_stroke_or_clear() {
        let mut m = Mask::new(512, 512);
        assert!(!m.can_undo() && !m.can_redo() && !m.redo());

        // Paint stroke 1, then erase center in stroke 2.
        m.begin((0.2, 0.5), 0.06, 0.0, false);
        m.extend((0.8, 0.5));
        let after_first = m.amount.clone();
        assert!(m.can_undo() && !m.can_redo());

        m.begin((0.5, 0.5), 0.04, 0.0, true);
        let after_second = m.amount.clone();
        assert_eq!(at(&m, 0.5, 0.5), 0);

        // Undo stroke 2 -> redo becomes available and replays stroke 2 accurately.
        m.undo();
        assert!(m.can_redo());
        assert_eq!(m.amount, after_first);
        assert!(m.redo());
        assert!(!m.can_redo());
        assert_eq!(m.amount, after_second);

        // Undo both strokes -> redo one -> start a new stroke -> redo stack is cleared!
        m.undo();
        m.undo();
        assert!(m.is_empty() && !m.can_undo() && m.can_redo());
        assert!(m.redo());
        assert_eq!(m.amount, after_first);
        assert!(m.can_redo());

        m.begin((0.1, 0.1), 0.05, 0.0, false);
        assert!(!m.can_redo() && !m.redo());

        // Undo once so redo is non-empty, then verify clear() wipes both undo and redo.
        m.undo();
        assert!(m.can_redo());
        m.clear();
        assert!(m.is_empty() && !m.can_undo() && !m.can_redo() && !m.redo());

        // Bounded redo stack caps retained strokes at MAX_REDO.
        for i in 0..(MAX_REDO + 8) {
            let x = (i as f32 % 10.0) * 0.08 + 0.1;
            m.begin((x, 0.5), 0.02, 0.0, false);
        }
        while m.can_undo() {
            m.undo();
        }
        let mut redone = 0;
        while m.redo() {
            redone += 1;
        }
        assert_eq!(redone, MAX_REDO);
    }
}
