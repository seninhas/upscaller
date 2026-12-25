//! Colours: matching one clip to another, ready-made looks and the user's own `.cube` files, all
//! baked into one table that FFmpeg's `lut3d` applies.
//!
//! Matching moves the average and the spread of lightness and colour towards the other clip's, in
//! Oklab, where equal steps look equal. The moves are limited, so a night shot next to a day shot
//! comes closer but stays a night shot.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::media::Media;
use crate::preview::matrix;
use crate::tools::Tools;

type Rgb = [f32; 3];

/// Points along each side of a table made here. FFmpeg goes in straight lines between them.
const SIZE: usize = 33;

/// The largest table read from a file, as FFmpeg has it.
const MAX_SIZE: usize = 129;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    #[default]
    None,
    Warm,
    Cool,
    Film,
    Muted,
    Vivid,
    Night,
    Mono,
}

impl Preset {
    pub const ALL: [Preset; 8] = [Preset::None, Preset::Warm, Preset::Cool, Preset::Film, Preset::Muted, Preset::Vivid, Preset::Night, Preset::Mono];

    pub fn label(self) -> &'static str {
        match self {
            Preset::None => "None",
            Preset::Warm => "Warm",
            Preset::Cool => "Cool",
            Preset::Film => "Film",
            Preset::Muted => "Muted",
            Preset::Vivid => "Vivid",
            Preset::Night => "Night",
            Preset::Mono => "Black and white",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Preset::None => "Colours as they are",
            Preset::Warm => "Late afternoon light",
            Preset::Cool => "Overcast, a little blue",
            Preset::Film => "Soft blacks, blue-green shadows and warm highlights",
            Preset::Muted => "Little colour, soft contrast",
            Preset::Vivid => "Strong colours and contrast",
            Preset::Night => "Darker and bluer, as if by moonlight",
            Preset::Mono => "No colour",
        }
    }

    fn apply(self, c: Rgb) -> Rgb {
        let [l, a, b] = to_oklab(c);
        // An S around the middle: positive `k` for more contrast, negative for less.
        let curve = |l: f32, k: f32| l + k * (l - 0.5) * (1.0 - l) * l * 4.0;
        // How much a colour cast shows: not in black or white, where it would tint them.
        let mid = (l * (1.0 - l) * 4.0).clamp(0.0, 1.0);
        let out = match self {
            Preset::None => return c,
            Preset::Warm => [l, a * 1.04 + 0.008 * mid, b * 1.04 + 0.028 * mid],
            Preset::Cool => [l, a * 0.96 - 0.008 * mid, b * 0.96 - 0.024 * mid],
            Preset::Film => {
                let warm = l - 0.5;
                [0.045 + curve(l, 0.18) * 0.94, a * 0.94 + 0.022 * warm * mid, b * 0.94 + 0.055 * warm * mid]
            }
            Preset::Muted => [0.03 + curve(l, -0.12) * 0.95, a * 0.62, b * 0.62],
            Preset::Vivid => [curve(l, 0.3), a * 1.28, b * 1.28],
            Preset::Night => [curve(l * 0.76, 0.12), a * 0.6 - 0.006 * mid, b * 0.6 - 0.036 * mid],
            Preset::Mono => [curve(l, 0.12), 0.0, 0.0],
        };
        from_oklab(out)
    }
}

/// A ready-made look and the user's own table, over all of a film.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Look {
    pub preset: Preset,
    /// The user's own table. It goes before the ready-made look.
    pub cube: Option<PathBuf>,
    /// How much of the look and the table shows, 0 to 1. Matching is not part of it.
    pub strength: f32,
}

impl Default for Look {
    fn default() -> Self {
        Self { preset: Preset::None, cube: None, strength: 1.0 }
    }
}

impl Look {
    pub fn is_neutral(&self) -> bool {
        self.strength <= 0.0 || (self.preset == Preset::None && self.cube.is_none())
    }
}

/// The table for one clip: first matched `from` its colours `to` another's, then the look. None
/// when nothing would change, which spares the clip the way through RGB.
pub fn table(matched: Option<(&Stats, &Stats)>, look: &Look, cube: Option<&Table>) -> Option<Table> {
    let matched = matched.map(|(from, to)| Match::new(from, to)).filter(|m| !m.is_neutral());
    if matched.is_none() && look.is_neutral() {
        return None;
    }
    let strength = look.strength.clamp(0.0, 1.0);
    Some(Table::of(|c| {
        let c = matched.as_ref().map_or(c, |m| m.apply(c));
        let mut styled = c;
        if let Some(t) = cube {
            styled = t.at(styled);
        }
        styled = look.preset.apply(styled);
        std::array::from_fn(|i| c[i] + (styled[i] - c[i]) * strength)
    }))
}

/// The average and the spread of a clip's lightness and two colour axes, in Oklab.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stats {
    pub mean: Rgb,
    pub spread: Rgb,
}

impl Stats {
    fn of(pixels: impl Iterator<Item = Rgb>) -> Option<Self> {
        let (mut n, mut sum, mut squares) = (0f64, [0f64; 3], [0f64; 3]);
        for p in pixels {
            let lab = to_oklab(p);
            n += 1.0;
            for i in 0..3 {
                sum[i] += f64::from(lab[i]);
                squares[i] += f64::from(lab[i]).powi(2);
            }
        }
        (n > 0.0).then(|| Self { mean: std::array::from_fn(|i| (sum[i] / n) as f32), spread: std::array::from_fn(|i| (squares[i] / n - (sum[i] / n).powi(2)).max(0.0).sqrt() as f32) })
    }

    /// Looks at small versions of two frames a second of `media`, or of a part of it.
    pub fn measure(tools: &Tools, media: &Media, from: f64, seconds: f64) -> Result<Self> {
        let scale = format!("scale=64:64:flags=area:in_color_matrix={}:out_range=full,format=rgb24", matrix(media));
        let mut cmd = tools.ffmpeg();
        cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]);
        if !media.is_image() {
            cmd.args(["-ss", &format!("{:.3}", from.max(0.0)), "-t", &format!("{:.3}", seconds.max(0.1))]);
        }
        let out = cmd
            .arg("-i")
            .arg(&media.path)
            .args(["-map", "0:v:0", "-vf", &if media.is_image() { scale } else { format!("fps=2:round=up,{scale}") }, "-frames:v", "240", "-f", "rawvideo", "-"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .context("starting FFmpeg")?;
        let pixels = out.stdout.as_chunks::<3>().0;
        Self::of(pixels.iter().map(|p| p.map(|v| f32::from(v) / 255.0)))
            .with_context(|| format!("Couldn't read the colours of {}: {}", media.path.display(), String::from_utf8_lossy(&out.stderr).trim()))
    }

    /// How far apart two clips look.
    #[cfg(test)]
    pub(crate) fn distance(&self, other: &Self) -> f32 {
        let d = |a: Rgb, b: Rgb| a.iter().zip(b).map(|(a, b)| (a - b).powi(2)).sum::<f32>();
        (d(self.mean, other.mean) + d(self.spread, other.spread)).sqrt()
    }
}

/// How one clip's colours move towards another's.
struct Match {
    around: Rgb,
    scale: Rgb,
    shift: Rgb,
}

impl Match {
    fn new(from: &Stats, to: &Stats) -> Self {
        // A flat grey wall must not blow up into a colourful one.
        let ratio = |i: usize| ((to.spread[i] + 0.01) / (from.spread[i] + 0.01)).clamp(0.7, 1.4);
        let limit = [0.15, 0.06, 0.06];
        Self { around: from.mean, scale: std::array::from_fn(ratio), shift: std::array::from_fn(|i| (to.mean[i] - from.mean[i]).clamp(-limit[i], limit[i])) }
    }

    fn is_neutral(&self) -> bool {
        self.scale.iter().all(|s| (s - 1.0).abs() < 0.01) && self.shift.iter().all(|s| s.abs() < 0.002)
    }

    fn apply(&self, c: Rgb) -> Rgb {
        let lab = to_oklab(c);
        let moved: Rgb = std::array::from_fn(|i| self.around[i] + (lab[i] - self.around[i]) * self.scale[i] + self.shift[i]);
        // Black stays black and white stays white; between them it goes over smoothly.
        let keep = (1.0 - (2.0 * lab[0].clamp(0.0, 1.0) - 1.0).powi(6)).clamp(0.0, 1.0);
        from_oklab(std::array::from_fn(|i| lab[i] + (moved[i] - lab[i]) * keep))
    }
}

/// A colour for every colour: `size` points along each of red, green and blue, red changing
/// fastest, as in a `.cube` file.
#[derive(Debug, Clone, PartialEq)]
pub struct Table {
    size: usize,
    points: Vec<Rgb>,
}

impl Table {
    fn of(f: impl Fn(Rgb) -> Rgb) -> Self {
        let v = |i: usize| i as f32 / (SIZE - 1) as f32;
        let points = (0..SIZE.pow(3)).map(|n| f([v(n % SIZE), v(n / SIZE % SIZE), v(n / SIZE / SIZE)]).map(|c| c.clamp(0.0, 1.0))).collect();
        Self { size: SIZE, points }
    }

    /// Reads a `.cube` file, of the kind with one table for all colours or one curve per channel.
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("Couldn't open {}", path.display()))?;
        Self::parse(&String::from_utf8_lossy(&bytes)).with_context(|| format!("{} can't be used", path.display()))
    }

    fn parse(text: &str) -> Result<Self> {
        let (mut cube, mut curve) = (None, None);
        let (mut low, mut high) = ([0f32; 3], [1f32; 3]);
        let mut points: Vec<Rgb> = Vec::new();
        let three = |words: &[&str]| -> Option<Rgb> {
            let v: Vec<f32> = words.iter().map_while(|w| w.parse().ok()).filter(|v: &f32| v.is_finite()).collect();
            (v.len() == 3 && words.len() == 3).then(|| [v[0], v[1], v[2]])
        };
        for line in text.trim_start_matches('\u{feff}').lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let words: Vec<&str> = line.split_whitespace().collect();
            match words[0] {
                "TITLE" => {}
                "LUT_3D_SIZE" => cube = words.get(1).and_then(|w| w.parse::<usize>().ok()),
                "LUT_1D_SIZE" => curve = words.get(1).and_then(|w| w.parse::<usize>().ok()),
                "DOMAIN_MIN" => low = three(&words[1..]).context("Its DOMAIN_MIN isn't three numbers.")?,
                // The same, as DaVinci Resolve writes it.
                "LUT_3D_INPUT_RANGE" | "LUT_1D_INPUT_RANGE" => match words[1..].iter().map(|w| w.parse()).collect::<Result<Vec<f32>, _>>().as_deref() {
                    Ok([a, b]) => (low, high) = ([*a; 3], [*b; 3]),
                    _ => bail!("Its input range isn't two numbers."),
                },
                "DOMAIN_MAX" => high = three(&words[1..]).context("Its DOMAIN_MAX isn't three numbers.")?,
                w if w.starts_with(|c: char| c.is_ascii_alphabetic()) => {}
                _ => points.push(three(&words).with_context(|| format!("A line in it isn't three numbers: {}", line.chars().take(60).collect::<String>()))?),
            }
            if points.len() > MAX_SIZE.pow(3) {
                bail!("It is too large.");
            }
        }
        if !(0..3).all(|i| high[i] - low[i] > 0.0) {
            bail!("Its range is empty.");
        }
        match (cube, curve) {
            (Some(n), _) if (2..=MAX_SIZE).contains(&n) && points.len() == n.pow(3) => {
                let t = Self { size: n, points };
                if low == [0.0; 3] && high == [1.0; 3] {
                    return Ok(t);
                }
                Ok(Self::of(|c| t.at(std::array::from_fn(|i| (c[i] - low[i]) / (high[i] - low[i])))))
            }
            (None, Some(n)) if n >= 2 && points.len() == n => Ok(Self::of(|c| {
                std::array::from_fn(|i| {
                    let x = ((c[i] - low[i]) / (high[i] - low[i])).clamp(0.0, 1.0) * (n - 1) as f32;
                    let (a, f) = ((x as usize).min(n - 2), x - (x as usize).min(n - 2) as f32);
                    points[a][i] + (points[a + 1][i] - points[a][i]) * f
                })
            })),
            (None, None) => bail!("It doesn't say how large its table is."),
            _ => bail!("Its table isn't complete."),
        }
    }

    /// The colour for `c`, in straight lines between the points around it.
    pub fn at(&self, c: Rgb) -> Rgb {
        let top = self.size - 1;
        let place: [(usize, f32); 3] = c.map(|v| {
            let x = v.clamp(0.0, 1.0) * top as f32;
            let i = (x as usize).min(top - 1);
            (i, x - i as f32)
        });
        let mut out = [0f32; 3];
        for corner in 0..8 {
            let (mut index, mut weight, mut step) = (0, 1.0, 1);
            for (axis, (i, f)) in place.iter().enumerate() {
                let up = corner >> axis & 1;
                index += (i + up) * step;
                weight *= if up == 1 { *f } else { 1.0 - f };
                step *= self.size;
            }
            for (o, p) in out.iter_mut().zip(self.points[index]) {
                *o += p * weight;
            }
        }
        out
    }

    /// Writes it as a `.cube` file.
    pub fn write(&self, path: &Path) -> Result<()> {
        let mut text = format!("LUT_3D_SIZE {}\n", self.size);
        for [r, g, b] in &self.points {
            let _ = writeln!(text, "{r:.6} {g:.6} {b:.6}");
        }
        std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
    }
}

fn to_oklab(c: Rgb) -> Rgb {
    let [r, g, b] = c.map(|v| if v <= 0.04045 { v.max(0.0) / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) });
    let l = (0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
    let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
    let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
    [0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s, 1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s, 0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s]
}

fn from_oklab([l, a, b]: Rgb) -> Rgb {
    let x = (l + 0.396_337_78 * a + 0.215_803_76 * b).powi(3);
    let y = (l - 0.105_561_346 * a - 0.063_854_17 * b).powi(3);
    let z = (l - 0.089_484_18 * a - 1.291_485_5 * b).powi(3);
    let rgb = [4.076_741_7 * x - 3.307_711_6 * y + 0.230_969_94 * z, -1.268_438 * x + 2.609_757_4 * y - 0.341_319_4 * z, -0.004_196_086_3 * x - 0.703_418_6 * y + 1.707_614_7 * z];
    rgb.map(|v| if v <= 0.003_130_8 { v.max(0.0) * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }.clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: Rgb, b: Rgb, by: f32) -> bool {
        a.iter().zip(b).all(|(a, b)| (a - b).abs() <= by)
    }

    const SOME: [Rgb; 6] = [[0.0; 3], [1.0; 3], [0.5; 3], [0.8, 0.3, 0.2], [0.1, 0.4, 0.7], [0.93, 0.9, 0.2]];

    #[test]
    fn colours_survive_the_way_there_and_back() {
        assert!(SOME.iter().all(|c| close(from_oklab(to_oklab(*c)), *c, 0.002)));
    }

    #[test]
    fn nothing_asked_for_is_no_table_and_a_neutral_one_changes_nothing() {
        let s = Stats { mean: [0.5, 0.01, 0.02], spread: [0.2, 0.05, 0.05] };
        assert_eq!(table(None, &Look::default(), None), None);
        assert_eq!(table(Some((&s, &s)), &Look { preset: Preset::Film, strength: 0.0, ..Default::default() }, None), None);
        let same = Table::of(|c| c);
        assert!(SOME.iter().all(|c| close(same.at(*c), *c, 1e-5)));
    }

    #[test]
    fn looks_do_what_they_say_and_strength_is_a_share_of_it() {
        let full = |preset| table(None, &Look { preset, ..Default::default() }, None).unwrap();
        let half = |preset| table(None, &Look { preset, strength: 0.5, ..Default::default() }, None).unwrap();
        let grey = [0.5; 3];
        let [r, _, b] = full(Preset::Warm).at(grey);
        assert!(r > b + 0.03, "{r} {b}");
        let [r, _, b] = full(Preset::Cool).at(grey);
        assert!(b > r + 0.03, "{r} {b}");
        let m = full(Preset::Mono).at([0.8, 0.3, 0.2]);
        assert!((m[0] - m[1]).abs() < 0.01 && (m[1] - m[2]).abs() < 0.01, "{m:?}");
        for p in Preset::ALL.into_iter().skip(1) {
            for c in [[0.5; 3], [0.25, 0.5, 0.75]] {
                let (f, h) = (full(p).at(c), half(p).at(c));
                assert!(close(h, std::array::from_fn(|i| (c[i] + f[i]) / 2.0), 0.003), "{p:?} {f:?} {h:?}");
            }
            // Greys stay in order: no band turns over.
            let t = full(p);
            let greys: Vec<f32> = (0..=64).map(|n| t.at([n as f32 / 64.0; 3]).iter().sum()).collect();
            assert!(greys.windows(2).all(|w| w[1] >= w[0] - 1e-4), "{p:?}");
        }
    }

    #[test]
    fn matching_brings_clips_closer_without_turning_night_into_day() {
        let picture = |f: &dyn Fn(Rgb) -> Rgb| {
            let all: Vec<Rgb> = (0..4096).map(|n| f([(n % 16) as f32 / 15.0, (n / 16 % 16) as f32 / 15.0, (n / 256) as f32 / 15.0].map(|v| 0.25 + 0.5 * v))).collect();
            all
        };
        let warm = picture(&|c| [c[0] * 1.1, c[1], c[2] * 0.8]);
        let cool = picture(&|c| [c[0] * 0.8, c[1] * 0.95, c[2] * 1.1]);
        let stats = |p: &[Rgb]| Stats::of(p.iter().copied()).unwrap();
        let (from, to) = (stats(&cool), stats(&warm));
        let t = table(Some((&from, &to)), &Look::default(), None).unwrap();
        let after = Stats::of(cool.iter().map(|c| t.at(*c))).unwrap();
        assert!(after.distance(&to) < from.distance(&to) * 0.35, "{} then {}", from.distance(&to), after.distance(&to));
        assert!(close(t.at([0.0; 3]), [0.0; 3], 0.01) && close(t.at([1.0; 3]), [1.0; 3], 0.01));

        let night = picture(&|c| c.map(|v| v * 0.12));
        let t = table(Some((&stats(&night), &to)), &Look::default(), None).unwrap();
        let moved = Stats::of(night.iter().map(|c| t.at(*c))).unwrap();
        assert!(moved.mean[0] < stats(&night).mean[0] + 0.16, "{moved:?}");
    }

    #[test]
    fn cube_files_are_read_and_broken_ones_say_why() {
        let dir = std::env::temp_dir().join(format!("upscaler-look-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let film = table(None, &Look { preset: Preset::Film, ..Default::default() }, None).unwrap();
        film.write(&dir.join("film.cube")).unwrap();
        let back = Table::read(&dir.join("film.cube")).unwrap();
        assert!(SOME.iter().all(|c| close(back.at(*c), film.at(*c), 1e-4)));

        // Swaps red and blue, with a title, comments and Windows line ends.
        let swap: String = (0..8).map(|n| format!("{} {} {}\r\n", n >> 2 & 1, n >> 1 & 1, n & 1)).collect();
        let t = Table::parse(&format!("\u{feff}TITLE \"swap\"\r\n# mine\r\nLUT_3D_SIZE 2\r\n{swap}")).unwrap();
        assert!(close(t.at([0.9, 0.5, 0.1]), [0.1, 0.5, 0.9], 1e-5));
        // One curve per channel.
        let t = Table::parse("LUT_1D_SIZE 3\n1 0 0\n0.5 0.5 0.25\n0 1 1\n").unwrap();
        assert!(close(t.at([0.0, 0.5, 0.5]), [1.0, 0.5, 0.25], 1e-4));
        // Twice the range: white is only half way.
        let points = (0..8).map(|n| format!("{} {} {}\n", n & 1, n >> 1 & 1, n >> 2 & 1)).collect::<String>();
        let t = Table::parse(&format!("LUT_3D_SIZE 2\nDOMAIN_MAX 2 2 2\n{points}")).unwrap();
        assert_eq!(t, Table::parse(&format!("LUT_3D_SIZE 2\nLUT_3D_INPUT_RANGE 0.0 2.0\n{points}")).unwrap());
        assert!(Table::parse(&format!("LUT_3D_SIZE 2\nLUT_3D_INPUT_RANGE 0.0\n{points}")).is_err());
        assert!(close(t.at([1.0; 3]), [0.5; 3], 1e-4));

        let why = |text: &str| format!("{:#}", Table::parse(text).unwrap_err());
        assert!(why("hello").contains("how large") && why("LUT_3D_SIZE 2\n0 0 0\n").contains("complete") && why("LUT_3D_SIZE 2\n0 0\n").contains("three numbers"));
        assert!(why("LUT_3D_SIZE 999999999\n").contains("complete") && why("").contains("how large"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
