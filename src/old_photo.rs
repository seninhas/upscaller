//! Old photographs: less grain, and faded colours brought back. Both are measured first, so that
//! a good picture stays nearly as it is. It runs before the upscaling, on the processor.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};

use crate::job::{Cancel, run_capture};
use crate::options::Area;
use crate::tools::Tools;

/// The long side of the small copy on which the colours are measured.
const SMALL: u32 = 320;
/// How much of what the colours lost is given back: all of it looks harsh.
const GIVEN_BACK: f32 = 0.85;
/// Black and white never move further than this, or a photo of the night would turn grey.
const FURTHEST_BLACK: f32 = 0.35;
const FURTHEST_WHITE: f32 = 0.5;
/// Below this average colourfulness, a picture is a black-and-white one, perhaps on brown paper.
const COLOURLESS: f32 = 0.045;

/// What to do to each of red, green and blue, from 0 to 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Levels {
    black: [f32; 3],
    white: [f32; 3],
    gamma: [f32; 3],
}

impl Levels {
    /// Measures a small copy of the picture, as rgb24.
    pub fn measure(rgb: &[u8]) -> Self {
        let (pixels, _) = rgb.as_chunks::<3>();
        let mut counts = [[0u32; 256]; 3];
        let mut light = [0u32; 256];
        for p in pixels {
            for (c, &v) in counts.iter_mut().zip(p) {
                c[usize::from(v)] += 1;
            }
            light[(u32::from(p[0]) * 54 + u32::from(p[1]) * 183 + u32::from(p[2]) * 19) as usize / 256] += 1;
        }
        // Dust and glare are a few pixels at either end.
        let ends = |c: &[u32; 256]| {
            let skip = pixels.len() as u32 / 200;
            let first = |mut i: Box<dyn Iterator<Item = usize>>| {
                let mut seen = 0;
                i.find(|&v| {
                    seen += c[v];
                    seen > skip
                })
            };
            let (lo, hi) = (first(Box::new(0..256)).unwrap_or(0) as f32 / 255.0, first(Box::new((0..256).rev())).unwrap_or(255) as f32 / 255.0);
            (lo.min(FURTHEST_BLACK), hi.max(FURTHEST_WHITE))
        };
        let all = ends(&light);
        let each = counts.each_ref().map(ends);
        let stretched = |ends: [(f32, f32); 3], p: &[u8; 3]| std::array::from_fn::<f32, 3, _>(|i| ((f32::from(p[i]) / 255.0 - ends[i].0) / (ends[i].1 - ends[i].0)).clamp(0.0, 1.0));
        let n = pixels.len().max(1) as f32;
        let colour = pixels.iter().map(|p| stretched(each, p)).map(|c| c.iter().copied().fold(0.0, f32::max) - c.iter().copied().fold(1.0, f32::min)).sum::<f32>() / n;
        let toned = colour < COLOURLESS;
        // Brown tones of a black-and-white photo stay: all three move alike.
        let ends = if toned { [all; 3] } else { each };
        let mean = pixels.iter().map(|p| stretched(ends, p)).fold([0.0; 3], |a: [f32; 3], c| std::array::from_fn(|i| a[i] + c[i] / n));
        let grey = mean.iter().sum::<f32>() / 3.0;
        let back = |v: f32, from: f32| from + (v - from) * GIVEN_BACK;
        Self {
            black: ends.map(|e| back(e.0, 0.0)),
            white: ends.map(|e| back(e.1, 1.0)),
            // Half the way to a neutral middle: a picture may well be mostly green.
            gamma: mean.map(|m| if toned || !(0.02..0.98).contains(&m) || !(0.02..0.98).contains(&grey) { 1.0 } else { (grey.ln() / m.ln()).powf(0.5).clamp(0.75, 1.33) }),
        }
    }

    fn filter(&self) -> String {
        let one = |i: usize| format!("pow(clip((val/maxval-{:.4})/{:.4},0,1),{:.4})*maxval", self.black[i], self.white[i] - self.black[i], self.gamma[i]);
        format!("lutrgb=r='{}':g='{}':b='{}'", one(0), one(1), one(2))
    }
}

/// How strong the grain is, in steps of 256. In a photographed print it is several pixels wide,
/// so that the picture is looked at in three sizes. Only its calmest places count, as leaves and
/// hair aren't grain, and nothing near the edges, where many photos have a white border.
pub fn grain(grey: &[u8], width: usize) -> f32 {
    let height = grey.len() / width.max(1);
    let (left, top) = (width / 10, height / 10);
    let (mut w, mut h) = (width - 2 * left, height - 2 * top);
    let mut now: Vec<u8> = (top..top + h).flat_map(|y| &grey[y * width + left..][..w]).copied().collect();
    let mut most = 0.0f32;
    // Halving the picture halves grain that is one pixel wide, but not a coarser one.
    for times in [1.0, 2.0, 2.0] {
        most = most.max(times * calmest(&now, w, h));
        now = (0..h / 2)
            .flat_map(|y| {
                let (a, b) = (&now[2 * y * w..][..w], &now[(2 * y + 1) * w..][..w]);
                a.as_chunks::<2>().0.iter().zip(b.as_chunks::<2>().0).map(|(a, b)| ((u16::from(a[0]) + u16::from(a[1]) + u16::from(b[0]) + u16::from(b[1]) + 2) / 4) as u8)
            })
            .collect();
        (w, h) = (w / 2, h / 2);
    }
    most
}

/// What jumps from pixel to pixel in the calmest twentieth of a picture.
fn calmest(grey: &[u8], width: usize, height: usize) -> f32 {
    const BLOCK: usize = 16;
    let at = |x: usize, y: usize| i32::from(grey[y * width + x]);
    let mut all = Vec::new();
    for by in (1..height.saturating_sub(BLOCK)).step_by(BLOCK) {
        for bx in (1..width.saturating_sub(BLOCK)).step_by(BLOCK) {
            let (mut sum, mut light) = (0, 0);
            for y in by..by + BLOCK {
                for x in bx..bx + BLOCK {
                    // Zero on any even slope.
                    let edges = at(x, y - 1) + at(x, y + 1) + at(x - 1, y) + at(x + 1, y);
                    let corners = at(x - 1, y - 1) + at(x + 1, y - 1) + at(x - 1, y + 1) + at(x + 1, y + 1);
                    sum += (corners - 2 * edges + 4 * at(x, y)).abs();
                    light += at(x, y);
                }
            }
            let light = light / (BLOCK * BLOCK) as i32;
            all.push((sum, (16..240).contains(&light)));
        }
    }
    // Where it is all black or white, grain doesn't show.
    let mut blocks: Vec<i32> = all.iter().filter(|b| b.1).map(|b| b.0).collect();
    if blocks.len() < 20 {
        blocks = all.iter().map(|b| b.0).collect();
    }
    if blocks.is_empty() {
        return 0.0;
    }
    let few = blocks.len() / 20;
    let calm = *blocks.select_nth_unstable(few).1;
    // The average size of the above for grain of strength 1 is 6 / sqrt(pi / 2).
    calm as f32 / (BLOCK * BLOCK) as f32 * std::f32::consts::FRAC_PI_2.sqrt() / 6.0
}

/// Takes the grain out, as much as there is of it in the brightness and in the colours. The
/// strengths and sizes are what came closest to the clean pictures in trials with made-up scans.
/// Below 1 there is nothing to gain.
fn denoise(light: f32, colour: f32) -> String {
    let clean = |strength: f32| if strength >= 1.0 { format!("nlmeans=s={:.2}:p=7:r=15", strength.min(16.0)) } else { "null".into() };
    let (light, colour) = (clean(light * 0.8), clean(colour * 1.3));
    if light == colour {
        return format!("format=yuv444p,{light}");
    }
    format!("format=yuv444p,split[a][b];[a]{light}[y];[b]{colour}[c];[y][c]mergeplanes=0x001112:yuv444p")
}

/// Writes a repaired copy of `input` (upright, `size`), or of only a part of it, to `output`, a
/// PNG. It is always the whole picture that is measured.
fn repair(tools: &Tools, input: &Path, (width, height): (u32, u32), part: Option<Area>, output: &Path, cancel: &Cancel) -> Result<()> {
    let read = |args: &[&str]| {
        let mut cmd = tools.ffmpeg();
        cmd.args(["-hide_banner", "-nostdin", "-v", "error", "-i"]).arg(input).args(["-frames:v", "1"]).args(args).args(["-f", "rawvideo", "-"]);
        run_capture(&mut cmd, None, cancel, "measure the photo")
    };
    let planes = read(&["-pix_fmt", "yuv444p"])?;
    let size = width as usize * height as usize;
    if size == 0 || planes.len() != 3 * size {
        bail!("FFmpeg read the picture at an unexpected size");
    }
    let [light, blue, red] = std::array::from_fn(|i| grain(&planes[i * size..][..size], width as usize));
    drop(planes);
    let small = read(&["-vf", &format!("scale={SMALL}:{SMALL}:force_original_aspect_ratio=decrease:flags=area"), "-pix_fmt", "rgb24"])?;
    let (colour, levels) = (blue.max(red), Levels::measure(&small));
    tracing::info!(light, colour, ?levels, "repairing an old photo");
    let filter = if light < 1.0 && colour < 1.0 { String::new() } else { denoise(light, colour) + "," };
    let part = part.map_or_else(String::new, |a| format!("crop={}:{}:{}:{}:exact=1,", a.w, a.h, a.x, a.y));
    // Some of these filters lose the colour profile. The untouched picture still has it: it is
    // covered by the result.
    let filter = format!("{part}split[o][p];[p]{filter}format=gbrp,{}[m];[o]format=gbrp[o];[o][m]blend=all_mode=normal:all_opacity=0,format=rgb24", levels.filter());
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-v", "error", "-y", "-i"]).arg(input).args(["-frames:v", "1", "-vf", &filter, "-c:v", "png", "-compression_level", "1"]).arg(output);
    run_capture(&mut cmd, None, cancel, "repair the photo").context("repairing the photo")?;
    Ok(())
}

/// A repaired copy that is gone again when it isn't needed any more.
pub struct Copy(PathBuf);

impl Copy {
    /// Beside `output`, where there has to be room anyway.
    pub fn make(tools: &Tools, input: &Path, size: (u32, u32), output: &Path, cancel: &Cancel) -> Result<Self> {
        let copy = Self(crate::job::partial_path(&output.with_extension("repaired.png")));
        repair(tools, input, size, None, &copy.0, cancel)?;
        Ok(copy)
    }

    /// Only a part of the picture, for a preview.
    pub fn of_part(tools: &Tools, input: &Path, size: (u32, u32), part: Area, cancel: &Cancel) -> Result<Self> {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let copy = Self(std::env::temp_dir().join(format!("officina-old-photo-{}-{}.png", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed))));
        repair(tools, input, size, Some(part), &copy.0, cancel)?;
        Ok(copy)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ramp of colours, faded: less contrast, and yellow as old paper.
    fn faded(tone: impl Fn(f32) -> [f32; 3], low: [f32; 3], high: [f32; 3]) -> Vec<u8> {
        (0..40_000).flat_map(|i| {
            let c = tone(i as f32 / 40_000.0);
            std::array::from_fn::<u8, 3, _>(|k| ((low[k] + c[k] * (high[k] - low[k])) * 255.0).round() as u8)
        }).collect()
    }

    fn apply(l: &Levels, c: [f32; 3]) -> [f32; 3] {
        std::array::from_fn(|i| ((c[i] - l.black[i]) / (l.white[i] - l.black[i])).clamp(0.0, 1.0).powf(l.gamma[i]))
    }

    #[test]
    fn faded_colours_come_back_and_good_ones_stay() {
        let colours = |x: f32| [x, (x * 7.0).fract(), (x * 13.0).fract()];
        let l = Levels::measure(&faded(colours, [0.25, 0.2, 0.1], [0.95, 0.85, 0.6]));
        // What had been white and black is so again, nearly.
        let (white, black) = (apply(&l, [0.95, 0.85, 0.6]), apply(&l, [0.25, 0.2, 0.1]));
        assert!(white.iter().all(|&v| v > 0.88), "{white:?}");
        assert!(black.iter().all(|&v| v < 0.08), "{black:?}");
        let l = Levels::measure(&faded(colours, [0.0; 3], [1.0; 3]));
        for c in [[0.0; 3], [0.5; 3], [1.0; 3], [0.8, 0.3, 0.1]] {
            assert!(apply(&l, c).iter().zip(c).all(|(a, b)| (a - b).abs() < 0.03), "{l:?}");
        }
    }

    #[test]
    fn a_brown_photo_stays_brown_and_a_night_stays_dark() {
        let brown = Levels::measure(&faded(|x| [x; 3], [0.25, 0.2, 0.15], [0.9, 0.8, 0.65]));
        assert!(brown.gamma == [1.0; 3] && brown.black[0] == brown.black[2] && brown.white[0] == brown.white[2], "{brown:?}");
        let night = Levels::measure(&faded(|x| [x * 0.1, x * 0.08, x * 0.12], [0.0; 3], [1.0; 3]));
        assert!(apply(&night, [0.05; 3]).iter().all(|&v| v < 0.2), "{night:?}");
        // One colour, or nothing at all.
        for flat in [vec![128; 300], vec![0; 300], vec![255; 300], vec![]] {
            let l = Levels::measure(&flat);
            assert!(apply(&l, [0.5; 3]).iter().all(|v| v.is_finite()), "{l:?}");
        }
    }

    #[test]
    fn grain_is_measured_where_the_picture_is_calm() {
        let mut state = 7u32;
        let mut random = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) as f32 / 65536.0
        };
        // Close to normal: the sum of twelve.
        let mut picture = |sigma: f32| -> Vec<u8> {
            (0..256 * 256).map(|i| {
                let (x, y) = (i % 256, i / 256);
                let edges = if x > 128 && (x / 3 + y / 2) % 2 == 0 { 90.0 } else { 0.0 };
                (60.0 + x as f32 * 0.2 + edges + ((0..12).map(|_| random()).sum::<f32>() - 6.0) * sigma).round() as u8
            }).collect()
        };
        assert!(grain(&picture(0.0), 256) < 1.0);
        for sigma in [3.0, 8.0] {
            let fine = picture(sigma);
            let found = grain(&fine, 256);
            assert!((found / sigma - 1.0).abs() < 0.25, "{sigma}: {found}");
            // The same photo, photographed twice as large: the grain is as strong, but coarser.
            let coarse: Vec<u8> = (0..511 * 511).map(|i| {
                let (x, y) = (i % 511, i / 511);
                let at = |x: usize, y: usize| u16::from(fine[y * 256 + x]);
                ((at(x / 2, y / 2) + at(x.div_ceil(2), y / 2) + at(x / 2, y.div_ceil(2)) + at(x.div_ceil(2), y.div_ceil(2))) / 4) as u8
            }).collect();
            let found = grain(&coarse, 511);
            assert!((0.6..1.3).contains(&(found / sigma)), "{sigma}, coarse: {found}");
        }
        assert_eq!(grain(&[], 0), 0.0);
        assert_eq!(grain(&[1; 20], 5), 0.0);
        assert_eq!(denoise(5.0, 0.5), "format=yuv444p,split[a][b];[a]nlmeans=s=4.00:p=7:r=15[y];[b]null[c];[y][c]mergeplanes=0x001112:yuv444p");
    }
}
