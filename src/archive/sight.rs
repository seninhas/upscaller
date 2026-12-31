//! Finding pictures by describing them: SigLIP 2 (Apache 2.0) turns a picture, and a sentence in
//! many languages, into the same kind of vector, and the closest ones belong together.
//!
//! Runs on the processor, so the graphics card stays free. It says what is in a picture; it
//! doesn't recognise or name people.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use ort::session::Session;
use ort::value::TensorRef;

use crate::face::ModelFile;

const fn file(file: &'static str, url: &'static str, bytes: u64, sha256: &'static str) -> ModelFile {
    ModelFile { file, url, bytes, sha256 }
}

/// Changes when the vectors do, so that everything is looked at again.
pub const VERSION: i64 = 1;

/// The half-size version of this one found 18 of 24 pictures at once, this one 23.
pub const EYES: ModelFile = file(
    "siglip2-base-vision.onnx",
    "https://huggingface.co/onnx-community/siglip2-base-patch16-224-ONNX/resolve/dedd1e35000301332db9d8d769b3c0f9d5af72ad/onnx/vision_model_fp16.onnx",
    186_039_516,
    "a1959f7bd3993a607e48839f6d01e25b876fe76afda301b028b78eef68aabd95",
);
pub const TEXT: ModelFile = file(
    "siglip2-base-text.onnx",
    "https://huggingface.co/onnx-community/siglip2-base-patch16-224-ONNX/resolve/dedd1e35000301332db9d8d769b3c0f9d5af72ad/onnx/text_model_int8.onnx",
    283_438_275,
    "3a0603d3a00c05a80a6ded4743c16aaac7b1e62cdcc7e362e7ce418659b96400",
);
pub const WORDS: ModelFile = file(
    "siglip2-base-tokenizer.json",
    "https://huggingface.co/onnx-community/siglip2-base-patch16-224-ONNX/resolve/dedd1e35000301332db9d8d769b3c0f9d5af72ad/tokenizer.json",
    34_363_039,
    "cb9140fae3ac5122c972d37adf83e1248471a38147ad76f8215c8872c6fd8322",
);

/// Everything needed to search by describing.
pub const FILES: [ModelFile; 3] = [EYES, TEXT, WORDS];

/// Side of the picture the model looks at.
pub const SIDE: u32 = 224;
/// Bytes of one such picture, as rgb24.
pub const PICTURE: usize = (SIDE * SIDE * 3) as usize;
/// Numbers in a vector.
pub const DIM: usize = 768;
/// Tokens in a sentence, filled up with [`PAD`].
const LENGTH: usize = 64;
const PAD: i64 = 0;
const END: i64 = 1;

/// A vector in bytes, a quarter of the size: as large as fits, since only its direction counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Look(pub Vec<i8>);

impl Look {
    fn of(v: &[f32]) -> Self {
        let top = v.iter().fold(f32::MIN_POSITIVE, |m, x| m.max(x.abs()));
        Self(v.iter().map(|x| (x / top * 127.0).round() as i8).collect())
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        (b.len() == DIM).then(|| Self(b.iter().map(|b| b.cast_signed()).collect()))
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        self.0.iter().map(|b| b.cast_unsigned()).collect()
    }

    /// 1 for the same direction, 0 for nothing in common.
    pub fn like(&self, other: &Self) -> f32 {
        let dot = |a: &[i8], b: &[i8]| a.iter().zip(b).map(|(a, b)| i32::from(*a) * i32::from(*b)).sum::<i32>() as f32;
        dot(&self.0, &other.0) / (dot(&self.0, &self.0) * dot(&other.0, &other.0)).sqrt().max(1.0)
    }
}

fn open(path: &Path, threads: usize) -> Result<Session> {
    let env = crate::onnx::environment()?;
    let err = |e: ort::Error<_>| anyhow::anyhow!("{e}");
    let builder = Session::builder(&env).map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut builder = builder.with_intra_threads(threads).map_err(err)?;
    builder.commit_from_file(path).map_err(|e| anyhow::anyhow!("loading {}: {e}", path.display()))
}

fn vectors(out: &ort::session::SessionOutputs, n: usize) -> Result<Vec<Look>> {
    let v = out.get("pooler_output").context("the model gave no vector")?;
    let (_, v) = v.try_extract_tensor::<f32>().map_err(|e| anyhow::anyhow!("{e}"))?;
    if v.len() != n * DIM {
        bail!("the model gave {} numbers instead of {}", v.len(), n * DIM);
    }
    Ok(v.as_chunks::<DIM>().0.iter().map(|v| Look::of(v)).collect())
}

/// The part that looks at pictures.
pub struct Eyes {
    session: Session,
    pixels: Vec<f32>,
}

impl Eyes {
    pub fn open(path: &Path, threads: usize) -> Result<Self> {
        Ok(Self { session: open(path, threads)?, pixels: Vec::new() })
    }

    /// One vector for each picture of [`SIDE`] × [`SIDE`] in `rgb`.
    pub fn look(&mut self, rgb: &[u8]) -> Result<Vec<Look>> {
        let n = rgb.len() / PICTURE;
        if n == 0 || rgb.len() != n * PICTURE {
            bail!("a picture has the wrong size");
        }
        self.pixels.clear();
        for picture in rgb.as_chunks::<PICTURE>().0 {
            for c in 0..3 {
                self.pixels.extend(picture.iter().skip(c).step_by(3).map(|&v| f32::from(v) / 127.5 - 1.0));
            }
        }
        let side = SIDE as usize;
        let input = TensorRef::from_array_view(([n, 3, side, side], self.pixels.as_slice())).map_err(|e| anyhow::anyhow!("{e}"))?;
        let out = self.session.run(ort::inputs!["pixel_values" => input]).map_err(|e| anyhow::anyhow!("looking at a picture: {e}"))?;
        vectors(&out, n)
    }
}

/// The part that reads what is searched for.
pub struct Reader {
    session: Session,
    words: Words,
}

impl Reader {
    pub fn open(model: &Path, words: &Path, threads: usize) -> Result<Self> {
        Ok(Self { words: Words::open(words)?, session: open(model, threads)? })
    }

    pub fn read(&mut self, text: &str) -> Result<Look> {
        let ids = self.words.ids(text);
        let input = TensorRef::from_array_view(([1, LENGTH], ids.as_slice())).map_err(|e| anyhow::anyhow!("{e}"))?;
        let out = self.session.run(ort::inputs!["input_ids" => input]).map_err(|e| anyhow::anyhow!("reading the search: {e}"))?;
        vectors(&out, 1)?.pop().context("the model gave no vector")
    }
}

/// Splits text into the pieces the model knows (byte-pair encoding, as in Gemma).
struct Words {
    pieces: HashMap<String, u32>,
    /// Which two pieces become one, and in what order that is done.
    joins: HashMap<(u32, u32), (u32, u32)>,
    unknown: u32,
}

#[derive(serde::Deserialize)]
struct WordsFile {
    model: WordsModel,
}

#[derive(serde::Deserialize)]
struct WordsModel {
    vocab: HashMap<String, u32>,
    merges: Vec<Join>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Join {
    Two(String, String),
    One(String),
}

impl Words {
    fn open(path: &Path) -> Result<Self> {
        let mut text = Vec::new();
        std::fs::File::open(path).and_then(|mut f| f.read_to_end(&mut text)).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("reading {}", path.display()))
    }

    fn parse(text: &[u8]) -> Result<Self> {
        let WordsModel { vocab: pieces, merges } = serde_json::from_slice::<WordsFile>(text)?.model;
        let mut joins = HashMap::with_capacity(merges.len());
        for (order, j) in merges.iter().enumerate() {
            let (a, b) = match j {
                Join::Two(a, b) => (a.as_str(), b.as_str()),
                Join::One(s) => s.split_once(' ').context("a pair is broken")?,
            };
            if let (Some(&x), Some(&y), Some(&both)) = (pieces.get(a), pieces.get(b), pieces.get(&format!("{a}{b}"))) {
                joins.entry((x, y)).or_insert((order as u32, both));
            }
        }
        let unknown = pieces.get("<unk>").copied().context("the word list has no entry for unknown text")?;
        Ok(Self { pieces, joins, unknown })
    }

    /// [`LENGTH`] numbers. The model was trained on small letters.
    fn ids(&self, text: &str) -> Vec<i64> {
        let mut ids: Vec<u32> = Vec::new();
        for c in text.trim().to_lowercase().chars() {
            let c = if c == ' ' { '\u{2581}' } else { c };
            let s = c.to_string();
            match self.pieces.get(&s) {
                Some(&id) => ids.push(id),
                None => ids.extend(s.bytes().map(|b| self.pieces.get(&format!("<0x{b:02X}>")).copied().unwrap_or(self.unknown))),
            }
        }
        while let Some((at, both)) = ids.windows(2).enumerate().filter_map(|(i, w)| self.joins.get(&(w[0], w[1])).map(|&(order, both)| (order, i, both))).min().map(|(_, i, both)| (i, both)) {
            ids[at] = both;
            ids.remove(at + 1);
        }
        let mut out: Vec<i64> = ids.into_iter().take(LENGTH - 1).map(i64::from).chain([END]).collect();
        out.resize(LENGTH, PAD);
        out
    }
}

/// Where the three files are, once all of them are there. `dir` is the models folder from
/// `officina.toml`, if one is set.
pub fn installed(dir: &Path) -> Option<[PathBuf; 3]> {
    let find = |m: &ModelFile| crate::tools::find_model(dir, m.file);
    Some([find(&EYES)?, find(&TEXT)?, find(&WORDS)?])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_becomes_the_pieces_that_belong_together() {
        let words = Words::parse(
            r#"{"model":{"vocab":{"<unk>":3,"a":10,"b":11,"c":12,"▁":13,"ab":14,"bc":15,"abc":16,"▁a":17,"<0xC3>":20,"<0xBC>":21},
                "merges":[["b","c"],["a","bc"],"a b",["▁","a"]]}}"#
                .as_bytes(),
        )
        .unwrap();
        let ids = |t: &str| words.ids(t).into_iter().take_while(|&i| i != PAD).collect::<Vec<_>>();
        // The first pair in the list goes first, wherever it stands.
        assert_eq!(ids("ABC ab"), [16, 13, 14, END]);
        assert_eq!(ids(" b a "), [11, 17, END]);
        // Byte by byte for what the list doesn't have, and unknown when that isn't there either.
        assert_eq!(ids("üz"), [20, 21, 3, END]);
        assert_eq!(ids(""), [END]);
        let long = words.ids(&"c".repeat(200));
        assert_eq!((long.len(), long[62], long[63]), (LENGTH, 12, END));
    }

    #[test]
    fn small_vectors_keep_their_direction() {
        let a: Vec<f32> = (0..DIM).map(|i| (i as f32 * 0.7).sin() * 0.03).collect();
        let b: Vec<f32> = a.iter().map(|x| x * 40.0).collect();
        let c: Vec<f32> = (0..DIM).map(|i| (i as f32 * 0.7).cos() * 0.03).collect();
        assert_eq!(Look::of(&a), Look::of(&b));
        assert!(Look::of(&a).like(&Look::of(&c)).abs() < 0.02);
        let l = Look::of(&a);
        assert_eq!(Look::from_bytes(&l.to_bytes()), Some(l));
        assert_eq!(Look::from_bytes(&[1, 2]), None);
        assert_eq!(Look::of(&vec![0.0; DIM]).like(&Look::of(&a)), 0.0);
    }

    /// Processor only. A folder with pictures in UPSCALER_TEST_PICTURES, the models in
    /// UPSCALER_TEST_MODELS, and `searches.json` ([[words, picture's name, …], …]) beside them.
    #[test]
    #[ignore = "needs the models and test pictures; run with --ignored"]
    fn finds_pictures_by_description() {
        let var = |n: &str| PathBuf::from(std::env::var_os(n).unwrap_or_else(|| panic!("{n} isn't set")));
        let (pictures, models) = (var("UPSCALER_TEST_PICTURES"), var("UPSCALER_TEST_MODELS"));
        let searches: Vec<Vec<String>> = serde_json::from_slice(&std::fs::read(models.join("../searches.json")).unwrap()).unwrap();
        let mut files: Vec<PathBuf> = std::fs::read_dir(&pictures).unwrap().flatten().map(|e| e.path()).collect();
        files.sort();
        let small: Vec<Vec<u8>> = files
            .iter()
            .map(|f| {
                let out = crate::tools::command(Path::new("ffmpeg")).args(["-v", "error", "-i"]).arg(f).args(["-vf", &format!("scale={SIDE}:{SIDE}:flags=bilinear+accurate_rnd:out_range=full"), "-frames:v", "1", "-pix_fmt", "rgb24", "-f", "rawvideo", "-"]).output().unwrap();
                assert_eq!(out.stdout.len(), PICTURE, "{}", f.display());
                out.stdout
            })
            .collect();
        for eyes in ["vision_int8.onnx", "vision_fp16.onnx"] {
            let mut e = Eyes::open(&models.join(eyes), 8).unwrap();
            let since = std::time::Instant::now();
            let looks: Vec<Look> = small.iter().map(|p| e.look(p).unwrap().remove(0)).collect();
            println!("{eyes}: {:.0} ms a picture", since.elapsed().as_secs_f64() * 1000.0 / looks.len() as f64);
            drop(e);
            let since = std::time::Instant::now();
            let mut r = Reader::open(&models.join("text_int8.onnx"), &models.join("tokenizer.json"), 8).unwrap();
            println!("  reader open after {:.2?}", since.elapsed());
            for form in ["{}", "a photo of {}", "this is a photo of {}."] {
                let (mut first, mut five, mut ten) = (0, 0, 0);
                let since = std::time::Instant::now();
                for s in &searches {
                    let q = r.read(&form.replace("{}", &s[0])).unwrap();
                    let mut order: Vec<(f32, String)> = looks.iter().zip(&files).map(|(l, f)| (q.like(l), f.file_name().unwrap().to_string_lossy().into_owned())).collect();
                    order.sort_by(|a, b| b.0.total_cmp(&a.0));
                    let at = order.iter().position(|(_, n)| s[1..].contains(n)).expect("the picture is in the folder");
                    first += u32::from(at == 0);
                    five += u32::from(at < 5);
                    ten += u32::from(at < 10);
                    if form == "{}" {
                        println!("  {:>3}  best {:.3}, wanted {:.3}, tenth {:.3}, middle {:.3}  {}", at + 1, order[0].0, order[at].0, order[9].0, order[order.len() / 2].0, s[0]);
                    }
                }
                println!("  {form:?}: first {first}, in five {five}, in ten {ten} of {}; {:.0} ms a search", searches.len(), since.elapsed().as_secs_f64() * 1000.0 / searches.len() as f64);
            }
        }
    }
}
