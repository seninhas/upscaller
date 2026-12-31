//! Pictures and videos that are there twice: exact copies, and ones that look the same, such as
//! a smaller or newly saved version.

use std::collections::HashMap;

use anyhow::Result;

use super::index::{Entry, Index, Shelf};
use super::sight::SIDE;

/// Two prints of the same picture differ in at most this many of their 64 bits.
/// Tried on 225 pictures: smaller, badly saved, lighter and slightly cropped versions were all
/// within both limits. Different pictures that looked alike were 27 or more bits apart.
const PRINT_APART: u32 = 12;

/// How alike the vectors have to be when the prints are this far apart. Saving a small version
/// badly changes the vector more than the print.
fn alike_enough(apart: u32) -> f32 {
    if apart <= 4 { 0.80 } else { 0.90 }
}
/// Two versions of a video are this close in length, in seconds.
const LENGTH_APART: f64 = 0.6;

#[derive(Debug, Clone, PartialEq)]
pub struct Twins {
    /// The same bytes, not only the same look.
    pub exact: bool,
    /// The largest picture first, then the largest file, then the oldest.
    pub files: Vec<Entry>,
}

/// Where the picture gets lighter from left to right, on a grid of 8 × 8. Stays about the same
/// when a picture is made smaller, saved again or made a little lighter.
pub fn print(rgb: &[u8]) -> u64 {
    let side = SIDE as usize;
    let light = |col: usize, row: usize| {
        let (x0, x1, y0, y1) = (col * side / 9, (col + 1) * side / 9, row * side / 8, (row + 1) * side / 8);
        let sum: u32 = (y0..y1).flat_map(|y| (x0..x1).map(move |x| (y * side + x) * 3)).map(|i| u32::from(rgb[i]) * 3 + u32::from(rgb[i + 1]) * 6 + u32::from(rgb[i + 2])).sum();
        sum / ((x1 - x0) * (y1 - y0)) as u32
    };
    let mut bits = 0;
    for row in 0..8 {
        let lights: Vec<u32> = (0..9).map(|col| light(col, row)).collect();
        for w in lights.windows(2) {
            bits = bits << 1 | u64::from(w[1] > w[0]);
        }
    }
    bits
}

/// Groups of numbers that belong together, from pairs of them.
struct Groups(Vec<usize>);

impl Groups {
    fn top(&mut self, mut i: usize) -> usize {
        while self.0[i] != i {
            self.0[i] = self.0[self.0[i]];
            i = self.0[i];
        }
        i
    }

    fn join(&mut self, a: usize, b: usize) {
        let (a, b) = (self.top(a), self.top(b));
        self.0[a.max(b)] = a.min(b);
    }
}

/// Pairs that look the same. Every picture is compared with every other one, on all cores.
fn pairs(prints: &[(i64, bool, f64, u64)], shelf: &Shelf) -> Vec<(usize, usize)> {
    let firsts = shelf.firsts();
    let places: Vec<Option<usize>> = prints.iter().map(|p| firsts.get(&p.0).copied()).collect();
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().div_ceil(2));
    let (places, firsts) = (&places, threads);
    std::thread::scope(|s| {
        let parts: Vec<_> = (0..firsts)
            .map(|n| {
                s.spawn(move || {
                    let mut hits = Vec::new();
                    // Every n-th one, as the first ones have the most left to compare with.
                    for a in (n..prints.len()).step_by(firsts) {
                        let (_, video, long, bits) = prints[a];
                        for (b, &(_, v, l, other)) in prints.iter().enumerate().skip(a + 1) {
                            let apart = (bits ^ other).count_ones();
                            if apart <= PRINT_APART
                                && v == video
                                && (l - long).abs() <= LENGTH_APART
                                && let (Some(x), Some(y)) = (places[a], places[b])
                                && shelf.alike(x, y) >= alike_enough(apart)
                            {
                                hits.push((a, b));
                            }
                        }
                    }
                    hits
                })
            })
            .collect();
        parts.into_iter().flat_map(|p| p.join().unwrap_or_default()).collect()
    })
}

/// Whether the videos `a` and `b` look the same at more than their beginning: many start with
/// the same picture.
fn same_video(shelf: &Shelf, a: i64, b: i64) -> bool {
    let (a, b) = (shelf.of(a), shelf.of(b));
    let (few, many) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    !few.is_empty() && few.iter().all(|x| many.iter().any(|y| x.like(y) >= 0.85))
}

/// All groups, exact copies first, then those with the most to gain.
pub fn find(index: &Index, shelf: &Shelf) -> Result<Vec<Twins>> {
    let mut found: Vec<Twins> = index.copies()?.into_iter().map(|files| Twins { exact: true, files }).collect();
    let copy_of: HashMap<i64, usize> = found.iter().enumerate().flat_map(|(n, t)| t.files.iter().map(move |e| (e.id, n))).collect();
    let prints = index.prints()?;
    let mut groups = Groups((0..prints.len()).collect());
    let mut met = std::collections::HashSet::new();
    for (a, b) in pairs(&prints, shelf) {
        let (x, y) = (prints[a], prints[b]);
        // Exact copies have their own group already.
        let copies = copy_of.get(&x.0).is_some_and(|n| copy_of.get(&y.0) == Some(n));
        if !copies && (!x.1 || same_video(shelf, x.0, y.0)) {
            groups.join(a, b);
            met.extend([a, b]);
        }
    }
    let mut by_top: HashMap<usize, Vec<i64>> = HashMap::new();
    for i in met {
        by_top.entry(groups.top(i)).or_default().push(prints[i].0);
    }
    for ids in by_top.into_values() {
        let files: Vec<Entry> = ids.into_iter().filter_map(|id| index.entry(id).transpose()).collect::<Result<_>>()?;
        if files.len() > 1 {
            found.push(Twins { exact: false, files });
        }
    }
    for t in &mut found {
        t.files.sort_by_key(|e| (std::cmp::Reverse((u64::from(e.width) * u64::from(e.height), e.size)), e.modified, e.path.clone()));
    }
    let gain = |t: &Twins| t.files.iter().skip(1).map(|e| e.size).sum::<u64>();
    found.sort_by_key(|t| (!t.exact, std::cmp::Reverse(gain(t)), t.files[0].id));
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::super::index::tests::{along, temp};
    use super::super::index::{Found, Seen};
    use super::*;

    fn picture(f: impl Fn(usize, usize) -> u8) -> Vec<u8> {
        let side = SIDE as usize;
        (0..side * side).flat_map(|i| [f(i % side, i / side); 3]).collect()
    }

    #[test]
    fn the_print_survives_a_lighter_picture_but_not_another_one() {
        let waves = |k: f32, up: f32| picture(move |x, y| (((x as f32 / k).sin() + (y as f32 / 31.0).cos()) * 40.0 + 110.0 + up) as u8);
        let a = print(&waves(23.0, 0.0));
        assert!((a ^ print(&waves(23.0, 25.0))).count_ones() <= 2);
        assert!((a ^ print(&waves(11.0, 0.0))).count_ones() > 15);
        assert_eq!(print(&picture(|x, _| x as u8)), u64::MAX);
    }

    #[test]
    fn finds_copies_and_look_alikes_and_keeps_them_apart() {
        let dir = temp("twins");
        let mut ix = Index::open(&dir.join("i.db")).unwrap();
        let file = |n: &str, size| Found { path: dir.join(n).to_str().unwrap().into(), size, modified: 1, video: n.ends_with("mp4") };
        let names = ["big.jpg", "copy.jpg", "small.jpg", "other.jpg", "one.mp4", "two.mp4", "intro.mp4", "alone.jpg"];
        ix.take(&dir, &names.iter().zip([90, 90, 20, 30, 500, 400, 450, 70]).map(|(n, s)| file(n, s)).collect::<Vec<_>>(), &[]).unwrap();
        let id = |ix: &Index, n: &str| ix.named(n, 1).unwrap().remove(0);
        let mut look = |n: &str, w: u32, seconds: f64, print: u64, looks: &[usize]| {
            let e = id(&ix, n);
            ix.looked(&e, &Seen { width: w, height: w, seconds, sound: false, print, looks: looks.iter().enumerate().map(|(i, &k)| (i as f64 * 4.0, along(k))).collect() }).unwrap();
        };
        look("big.jpg", 4000, 0.0, 0xFF00, &[1]);
        look("copy.jpg", 4000, 0.0, 0xFF00, &[1]);
        look("small.jpg", 800, 0.0, 0xFF03, &[1]);
        look("other.jpg", 800, 0.0, 0xFF01, &[2]);
        look("alone.jpg", 800, 0.0, 0x00FF, &[1]);
        look("one.mp4", 1080, 60.0, 0xAA, &[5, 6, 7]);
        look("two.mp4", 720, 60.3, 0xAB, &[5, 6, 7]);
        // Starts like them and is as long, but goes on differently.
        look("intro.mp4", 720, 60.0, 0xAA, &[5, 90, 91]);
        for n in ["big.jpg", "copy.jpg"] {
            ix.hashed(&id(&ix, n), b"same").unwrap();
        }
        let mut shelf = Shelf::default();
        shelf.refresh(&ix).unwrap();
        let got: Vec<(bool, Vec<String>)> = find(&ix, &shelf).unwrap().into_iter().map(|t| (t.exact, t.files.iter().map(|e| e.path.file_name().unwrap().to_str().unwrap().to_string()).collect())).collect();
        let want = |exact, names: &[&str]| (exact, names.iter().map(|n| n.to_string()).collect::<Vec<_>>());
        assert_eq!(got, [want(true, &["big.jpg", "copy.jpg"]), want(false, &["one.mp4", "two.mp4"]), want(false, &["big.jpg", "copy.jpg", "small.jpg"])]);
        drop(ix);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Processor only. Prints how far apart copies of a picture are, and different pictures.
    #[test]
    #[ignore = "needs FFmpeg, UPSCALER_TEST_PICTURES and UPSCALER_TEST_MODELS; run with --ignored"]
    fn copies_are_closer_than_different_pictures() {
        use super::super::sight::{Eyes, Look};
        let var = |n: &str| std::path::PathBuf::from(std::env::var_os(n).unwrap_or_else(|| panic!("{n} isn't set")));
        let mut eyes = Eyes::open(&var("UPSCALER_TEST_MODELS").join("vision_fp16.onnx"), 6).unwrap();
        let mut all: Vec<_> = std::fs::read_dir(var("UPSCALER_TEST_PICTURES")).unwrap().map(|e| e.unwrap().path()).collect();
        all.sort();
        // As it is, small, small and badly saved, lighter, and with a little cut off.
        let changes = ["null", "scale=300:-2", "scale=500:-2,noise=alls=12:allf=t", "eq=brightness=0.06:contrast=1.1", "crop=iw*0.96:ih*0.96"];
        let square = |p: &std::path::Path, c: &str| {
            let out = std::process::Command::new("ffmpeg").args(["-v", "error", "-threads", "1", "-i"]).arg(p).args(["-vf", &format!("{c},scale={SIDE}:{SIDE}:flags=area,format=rgb24"), "-frames:v", "1", "-f", "rawvideo", "-"]).output().unwrap();
            out.stdout
        };
        let mut seen: Vec<Vec<(u64, Look)>> = Vec::new();
        for (n, some) in all.chunks(6).enumerate() {
            // The changed versions of every third lot are enough.
            let changes = if n % 3 == 0 { &changes[..] } else { &changes[..1] };
            let squares: Vec<Vec<Vec<u8>>> = std::thread::scope(|s| {
                let parts: Vec<_> = some.iter().map(|p| s.spawn(move || changes.iter().map(|c| square(p, c)).collect())).collect();
                parts.into_iter().map(|p| p.join().unwrap()).collect()
            });
            seen.extend(squares.into_iter().map(|one| one.iter().map(|rgb| (print(rgb), eyes.look(rgb).unwrap().remove(0))).collect::<Vec<_>>()));
        }
        let changed: Vec<_> = seen.iter().filter(|s| s.len() > 1).collect();
        for (n, c) in changes.iter().enumerate().skip(1) {
            let mut bits: Vec<u32> = changed.iter().map(|s| (s[0].0 ^ s[n].0).count_ones()).collect();
            let mut like: Vec<f32> = changed.iter().map(|s| s[0].1.like(&s[n].1)).collect();
            bits.sort();
            like.sort_by(f32::total_cmp);
            let at = |k: usize| changed.len() * k / 100;
            println!("{c:36} bits: half {} 90% {} 98% {} most {}   like: half {:.3} 10% {:.3} 2% {:.3} least {:.3}", bits[at(50)], bits[at(90)], bits[at(98)], bits[changed.len() - 1], like[at(50)], like[at(10)], like[at(2)], like[0]);
            let hits = changed.iter().filter(|s| { let apart = (s[0].0 ^ s[n].0).count_ones(); apart <= PRINT_APART && s[0].1.like(&s[n].1) >= alike_enough(apart) }).count();
            println!("   found {hits} of {}", changed.len());
            assert!(hits * 100 >= changed.len() * 95);
        }
        let mut other: Vec<(f32, u32, usize, usize)> = Vec::new();
        for a in 0..seen.len() {
            for b in 0..a {
                other.push((seen[a][0].1.like(&seen[b][0].1), (seen[a][0].0 ^ seen[b][0].0).count_ones(), a, b));
            }
        }
        other.sort_by(|x, y| y.0.total_cmp(&x.0));
        for (l, b, x, y) in other.iter().take(12) {
            println!("different: like {l:.3}, bits {b}: {} {}", all[*x].file_stem().unwrap().to_string_lossy(), all[*y].file_stem().unwrap().to_string_lossy());
        }
        for (l, b, x, y) in other.iter().filter(|o| o.1 <= 15) {
            println!("few bits: like {l:.3}, bits {b}: {} {}", all[*x].display(), all[*y].display());
        }
        assert!(!other.iter().any(|o| o.1 <= PRINT_APART && o.0 >= alike_enough(o.1)), "different pictures taken for copies");
    }
}
