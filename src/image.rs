//! Pictures in memory, and running an AI model over a picture of any size in fixed-size tiles.
//!
//! The models run on tiles of one size ([`crate::onnx::tile_size`]), so TensorRT-RTX builds one
//! engine and caches it, and a 12-megapixel photo never needs a 4x frame's worth of graphics
//! memory at once. Tiles overlap, and each is blended into the result across the overlap
//! with a straight ramp, so no seams show. Past the right and bottom edges a tile is filled
//! by mirroring the picture, which gives the model natural context there.
//!
//! The maths (where the tiles go, how they blend) is pure, and tested with a stand-in model.

use anyhow::{Result, bail};

use crate::job::{Cancel, Cancelled};

/// An 8-bit RGB picture, rows top to bottom, three bytes a pixel (FFmpeg's rgb24).
#[derive(Clone, PartialEq, Eq)]
pub struct Rgb {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for Rgb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Rgb({} × {})", self.width, self.height)
    }
}

impl Rgb {
    pub fn new(width: u32, height: u32, data: Vec<u8>) -> Result<Self> {
        if data.len() != width as usize * height as usize * 3 {
            bail!("a {width} × {height} picture needs {} bytes, not {}", width as usize * height as usize * 3, data.len());
        }
        Ok(Self { width, height, data })
    }
}

/// A model that turns a `tile` × `tile` rgb24 picture into one `scale` times as big.
pub trait TileModel {
    fn tile(&self) -> u32;
    fn scale(&self) -> u32;
    fn run(&mut self, rgb: Vec<u8>) -> Result<Vec<u8>>;
    /// Runs the model on a borrowed `tile` × `tile` rgb24 slice and writes the upscaled rgb24
    /// bytes into `out`, reusing its allocation.
    fn run_into(&mut self, rgb: &[u8], out: &mut Vec<u8>) -> Result<()> {
        let made = self.run(rgb.to_vec())?;
        out.clear();
        out.extend_from_slice(&made);
        Ok(())
    }
}

/// `natural` and `sharp`, two versions of one picture, mixed: `strength` percent of `sharp`.
pub fn mix(natural: &Rgb, sharp: Rgb, strength: u8) -> Rgb {
    let s = u16::from(strength.min(100));
    let mut out = sharp;
    for (o, &n) in out.data.iter_mut().zip(&natural.data) {
        *o = ((u16::from(n) * (100 - s) + u16::from(*o) * s + 50) / 100) as u8;
    }
    out
}

/// How far tiles overlap, in source pixels: enough to hide the seams of both models.
pub const OVERLAP: u32 = 32;

/// Where tiles of `tile` pixels start along a side of `len` pixels: as few as overlap by at
/// least `overlap`, spread evenly from one edge to the other. A side shorter than a tile gets
/// one tile.
pub fn starts(len: u32, tile: u32, overlap: u32) -> Vec<u32> {
    if len <= tile {
        return vec![0];
    }
    let stride = u64::from(tile - overlap.min(tile - 1));
    let (span, n) = (u64::from(len - tile), u64::from(len - overlap.min(tile - 1)).div_ceil(stride));
    (0..n).map(|i| (i * span).div_ceil(n - 1) as u32).collect()
}

/// Number of tiles for a picture, for progress and estimates.
pub fn tile_count(width: u32, height: u32, tile: u32, overlap: u32) -> usize {
    starts(width, tile, overlap).len() * starts(height, tile, overlap).len()
}

/// A position past the edge of a side of `len` pixels, mirrored back inside it
/// (… 2 1 0 1 2 … n-2 n-1 n-2 …).
pub fn mirror(i: u32, len: u32) -> u32 {
    if len <= 1 {
        return 0;
    }
    let period = 2 * (len - 1);
    let i = i % period;
    if i < len { i } else { period - i }
}

/// Writes the `tile` × `tile` piece of `img` at (`x0`, `y0`), mirrored past the right and bottom,
/// into `out` (reusing its allocation).
fn cut_into(img: &Rgb, x0: u32, y0: u32, tile: u32, out: &mut Vec<u8>) {
    out.clear();
    let w = img.width as usize;
    for y in 0..tile {
        let sy = mirror(y0 + y, img.height) as usize;
        let row = &img.data[sy * w * 3..(sy + 1) * w * 3];
        if x0 + tile <= img.width {
            out.extend_from_slice(&row[x0 as usize * 3..(x0 + tile) as usize * 3]);
        } else {
            for x in 0..tile {
                let sx = mirror(x0 + x, img.width) as usize;
                out.extend_from_slice(&row[sx * 3..sx * 3 + 3]);
            }
        }
    }
}

/// How much of a new tile's pixel to take, at `pos` pixels into a band of `band` pixels where
/// it overlaps what is already there: from almost nothing at the tile's edge to almost all at
/// the far side of the band. Outside a band (`band` 0) the new tile is taken whole.
pub fn ramp(pos: u32, band: u32) -> f32 {
    if band == 0 || pos >= band { 1.0 } else { (pos as f32 + 0.5) / band as f32 }
}

/// Returns a centered crop of `img` at most `max_side` × `max_side`, along with its `(x0, y0)`
/// origin in `img`. Sides already at most `max_side` are kept whole.
pub fn crop_center(img: &Rgb, max_side: u32) -> (Rgb, u32, u32) {
    let cw = img.width.min(max_side);
    let ch = img.height.min(max_side);
    let x0 = (img.width - cw) / 2;
    let y0 = (img.height - ch) / 2;
    if cw == img.width && ch == img.height {
        return (img.clone(), 0, 0);
    }
    let mut data = Vec::with_capacity(cw as usize * ch as usize * 3);
    let row_bytes = img.width as usize * 3;
    let x_off = x0 as usize * 3;
    let copy_bytes = cw as usize * 3;
    for y in y0..y0 + ch {
        let start = y as usize * row_bytes + x_off;
        data.extend_from_slice(&img.data[start..start + copy_bytes]);
    }
    (Rgb { width: cw, height: ch, data }, x0, y0)
}

/// Runs `model` over `img` in tiles and returns the picture `model.scale()` times as big.
/// `progress` gets the fraction done after each tile.
pub fn upscale(model: &mut dyn TileModel, img: &Rgb, cancel: &Cancel, progress: &mut dyn FnMut(f64)) -> Result<Rgb> {
    let (tile, scale) = (model.tile(), model.scale());
    let (ow, oh) = (img.width * scale, img.height * scale);
    let mut out = vec![0u8; ow as usize * oh as usize * 3];
    let (xs, ys) = (starts(img.width, tile, OVERLAP), starts(img.height, tile, OVERLAP));
    let total = xs.len() * ys.len();
    let ot = (tile * scale) as usize;
    let mut tile_in = Vec::with_capacity(tile as usize * tile as usize * 3);
    let mut up = Vec::with_capacity(ot * ot * 3);
    let mut done = 0;
    for (row, &y0) in ys.iter().enumerate() {
        // Rows of this tile already written by the tile above, in output pixels.
        let band_y = if row == 0 { 0 } else { (ys[row - 1] + tile).saturating_sub(y0) * scale };
        for (col, &x0) in xs.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(Cancelled.into());
            }
            let band_x = if col == 0 { 0 } else { (xs[col - 1] + tile).saturating_sub(x0) * scale };
            cut_into(img, x0, y0, tile, &mut tile_in);
            model.run_into(&tile_in, &mut up)?;
            if up.len() != ot * ot * 3 {
                bail!("the AI model gave {} bytes for a tile, expected {}", up.len(), ot * ot * 3);
            }
            let (ox, oy) = ((x0 * scale) as usize, (y0 * scale) as usize);
            let w = (ow as usize - ox).min(ot);
            let h = (oh as usize - oy).min(ot);
            for ty in 0..h {
                let wy = ramp(ty as u32, band_y);
                let dst = &mut out[((oy + ty) * ow as usize + ox) * 3..][..w * 3];
                let src = &up[ty * ot * 3..][..w * 3];
                if wy >= 1.0 && band_x == 0 {
                    dst.copy_from_slice(src);
                    continue;
                }
                for tx in 0..w {
                    // In the corner both bands apply; the product meets each band's own ramp
                    // at the band's inner edge, so the blend has no step.
                    let k = wy * ramp(tx as u32, band_x);
                    for c in 0..3 {
                        let i = tx * 3 + c;
                        dst[i] = if k >= 1.0 { src[i] } else { (f32::from(dst[i]) * (1.0 - k) + f32::from(src[i]) * k).round() as u8 };
                    }
                }
            }
            done += 1;
            progress(done as f64 / total as f64);
        }
    }
    Rgb::new(ow, oh, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mix_goes_from_one_picture_to_the_other() {
        let of = |data: &[u8]| Rgb::new(1, 1, data.to_vec()).unwrap();
        let (n, s) = (of(&[0, 100, 255]), of(&[255, 200, 0]));
        assert_eq!(mix(&n, s.clone(), 0), n);
        assert_eq!(mix(&n, s.clone(), 100), s);
        assert_eq!(mix(&n, s, 60).data, [153, 160, 102]);
    }

    /// Nearest-neighbour 2x: a stand-in model whose right answer is known.
    struct Nearest {
        tile: u32,
        runs: usize,
    }

    impl TileModel for Nearest {
        fn tile(&self) -> u32 {
            self.tile
        }
        fn scale(&self) -> u32 {
            2
        }
        fn run(&mut self, rgb: Vec<u8>) -> Result<Vec<u8>> {
            let mut out = Vec::with_capacity(self.tile as usize * self.tile as usize * 12);
            self.run_into(&rgb, &mut out)?;
            Ok(out)
        }
        fn run_into(&mut self, rgb: &[u8], out: &mut Vec<u8>) -> Result<()> {
            self.runs += 1;
            let t = self.tile as usize;
            assert_eq!(rgb.len(), t * t * 3);
            out.clear();
            for y in 0..t * 2 {
                for x in 0..t * 2 {
                    out.extend_from_slice(&rgb[((y / 2) * t + x / 2) * 3..][..3]);
                }
            }
            Ok(())
        }
    }

    fn picture(w: u32, h: u32) -> Rgb {
        let data = (0..h).flat_map(|y| (0..w).flat_map(move |x| [(x * 7 + y) as u8, (y * 5) as u8, (x ^ y) as u8])).collect();
        Rgb::new(w, h, data).unwrap()
    }

    fn nearest2x(img: &Rgb) -> Vec<u8> {
        let w = img.width as usize;
        (0..img.height as usize * 2).flat_map(|y| (0..w * 2).flat_map(move |x| [y, x])).collect::<Vec<_>>().chunks(2).flat_map(|p| img.data[((p[0] / 2) * w + p[1] / 2) * 3..][..3].to_vec()).collect()
    }

    #[test]
    fn tiles_cover_the_side_and_overlap() {
        assert_eq!(starts(300, 512, 32), vec![0]);
        assert_eq!(starts(512, 512, 32), vec![0]);
        assert_eq!(starts(513, 512, 32), vec![0, 1]);
        assert_eq!(starts(1000, 512, 32), vec![0, 244, 488]);
        assert_eq!(starts(2000, 512, 32), vec![0, 372, 744, 1116, 1488]);
        for len in [513, 777, 1000, 4096, 4097] {
            let s = starts(len, 512, 32);
            assert_eq!(*s.last().unwrap() + 512, len);
            assert!(s.windows(2).all(|w| w[1] > w[0] && w[0] + 512 >= w[1] + 32), "{len}: {s:?}");
        }
        assert_eq!(tile_count(4000, 3000, 512, 32), 9 * 7);
        assert_eq!(tile_count(1024, 1024, 512, 32), 9);
    }

    #[test]
    fn edges_mirror() {
        assert_eq!((0..8).map(|i| mirror(i, 4)).collect::<Vec<_>>(), vec![0, 1, 2, 3, 2, 1, 0, 1]);
        assert_eq!(mirror(5, 1), 0);
    }

    #[test]
    fn ramps_rise_across_the_band() {
        assert_eq!(ramp(0, 0), 1.0);
        assert!(ramp(0, 64) < 0.02 && ramp(63, 64) > 0.98 && ramp(64, 64) == 1.0);
    }

    #[test]
    fn a_consistent_model_gives_the_same_picture_tiled_or_whole() {
        // Nearest-neighbour gives the same pixels in every tile, so blending must not change
        // anything: any seam or misplaced tile shows up as a difference.
        for (w, h) in [(5, 3), (100, 37), (130, 200), (64, 64)] {
            let img = picture(w, h);
            let mut m = Nearest { tile: 32, runs: 0 };
            let out = upscale(&mut m, &img, &Cancel::default(), &mut |_| {}).unwrap();
            assert_eq!((out.width, out.height), (w * 2, h * 2));
            assert_eq!(out.data, nearest2x(&img), "{w} × {h}");
            assert_eq!(m.runs, tile_count(w, h, 32, OVERLAP));
        }
    }

    #[test]
    fn overlaps_blend_two_different_tiles_smoothly() {
        // A model that paints each tile one flat colour, different per tile: across the
        // overlap the result must step through the band, never jump.
        struct Flat(u8);
        impl TileModel for Flat {
            fn tile(&self) -> u32 {
                64
            }
            fn scale(&self) -> u32 {
                1
            }
            fn run(&mut self, _: Vec<u8>) -> Result<Vec<u8>> {
                self.0 += 60;
                Ok(vec![self.0; 64 * 64 * 3])
            }
        }
        // Three tiles across (at 0, 18 and 36), one row.
        let out = upscale(&mut Flat(0), &picture(100, 10), &Cancel::default(), &mut |_| {}).unwrap();
        let row: Vec<i32> = (0..100).map(|x| i32::from(out.data[x * 3])).collect();
        assert_eq!((row[0], row[99]), (60, 180));
        assert!(row.windows(2).all(|p| (p[1] - p[0]).abs() <= 4), "{row:?}");
    }

    #[test]
    fn cancel_stops_between_tiles() {
        let cancel = Cancel::default();
        cancel.cancel();
        let err = upscale(&mut Nearest { tile: 32, runs: 0 }, &picture(10, 10), &cancel, &mut |_| {}).unwrap_err();
        assert!(err.is::<Cancelled>());
    }

    #[test]
    fn center_crop_extracts_exact_middle_and_clamps_small_images() {
        let small = picture(100, 60);
        let (c, x0, y0) = crop_center(&small, 768);
        assert_eq!((c.width, c.height, x0, y0), (100, 60, 0, 0));
        assert_eq!(c, small);

        let wide = picture(200, 40);
        let (c, x0, y0) = crop_center(&wide, 64);
        assert_eq!((c.width, c.height, x0, y0), (64, 40, 68, 0));
        for y in 0..c.height as usize {
            for x in 0..c.width as usize {
                let dst = &c.data[(y * c.width as usize + x) * 3..][..3];
                let src = &wide.data[((y + y0 as usize) * wide.width as usize + (x + x0 as usize)) * 3..][..3];
                assert_eq!(dst, src);
            }
        }

        let big = picture(101, 81);
        let (c, x0, y0) = crop_center(&big, 31);
        assert_eq!((c.width, c.height, x0, y0), (31, 31, 35, 25));
        for y in 0..c.height as usize {
            for x in 0..c.width as usize {
                let dst = &c.data[(y * c.width as usize + x) * 3..][..3];
                let src = &big.data[((y + y0 as usize) * big.width as usize + (x + x0 as usize)) * 3..][..3];
                assert_eq!(dst, src);
            }
        }
    }
}
