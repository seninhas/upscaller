//! What is said in a video, written down by the speech recognition in FFmpeg (whisper.cpp), on
//! the processor.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::face::ModelFile;
use crate::job::{Cancel, Cancelled};
use crate::tools::Tools;

pub const LISTENER: ModelFile = ModelFile {
    file: "whisper-large-v3-turbo-q5.bin",
    url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin",
    bytes: 574_041_195,
    sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
};
/// Tells speech from other sounds.
pub const PAUSES: ModelFile = ModelFile {
    file: "silero-vad-v5.bin",
    url: "https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v5.1.2.bin",
    bytes: 885_098,
    sha256: "29940d98d42b91fbd05ce489f3ecf7c72f0a42f027e4875919a28fb4c04ea2cf",
};

pub const FILES: [ModelFile; 2] = [LISTENER, PAUSES];

/// Seconds that are listened to at a time. What is done is kept, so a long film carries on where
/// it was.
pub const PIECE: f64 = 600.0;

/// Where the two files are, once both are there.
pub fn installed(dir: &Path) -> Option<[PathBuf; 2]> {
    let find = |m: &ModelFile| crate::tools::find_model(dir, m.file);
    Some([find(&LISTENER)?, find(&PAUSES)?])
}

/// Whether the FFmpeg that is there can do it.
pub fn possible(tools: &Tools) -> bool {
    let out = tools.ffmpeg().args(["-hide_banner", "-loglevel", "quiet", "-h", "filter=whisper"]).output();
    out.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("vad_model"))
}

/// A path inside a filter: a colon or a quote would end it.
fn quoted(path: &Path) -> String {
    let p = path.to_string_lossy().replace('\\', "/").replace('\'', r"'\\\''").replace(':', r"\:");
    format!("'{p}'")
}

fn filter(models: &[PathBuf; 2]) -> String {
    // It looks for speech each time sound arrives, so that arrives ten seconds at a time.
    format!(
        "aresample=16000,aformat=sample_fmts=flt:channel_layouts=mono,asetnsamples=n=160000:p=0,whisper=model={}:vad_model={}:queue=30:use_gpu=false:format=json:destination=-",
        quoted(&models[0]),
        quoted(&models[1])
    )
}

#[derive(serde::Deserialize)]
struct Line {
    /// In thousandths of a second.
    start: f64,
    text: String,
}

fn parse(line: &str, from: f64) -> Option<(f64, String)> {
    let l: Line = serde_json::from_str(line.trim()).ok()?;
    let words = l.text.trim();
    // A sound without words is described in brackets, such as [Music].
    let described = [('[', ']'), ('(', ')')].iter().any(|&(a, b)| words.starts_with(a) && words.ends_with(b));
    (!described && words.chars().any(char::is_alphanumeric)).then(|| (from + l.start / 1000.0, words.to_string()))
}

/// What is said in the [`PIECE`] of `video` that starts at `from`, with the seconds.
pub fn listen(tools: &Tools, models: &[PathBuf; 2], video: &Path, from: f64, cancel: &Cancel) -> Result<Vec<(f64, String)>> {
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-nostats", "-loglevel", "error"]);
    if from > 0.0 {
        cmd.args(["-ss", &format!("{from:.3}")]);
    }
    cmd.args(["-t", &format!("{PIECE}"), "-i"]).arg(video);
    cmd.args(["-map", "0:a:0", "-vn", "-sn", "-dn", "-af", &filter(models), "-f", "null", "-"]);
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("starting FFmpeg")?;
    let out = child.stdout.take().context("FFmpeg's output")?;
    let err = child.stderr.take().context("FFmpeg's messages")?;
    let said = std::thread::spawn(move || BufReader::new(out).lines().map_while(Result::ok).filter_map(|l| parse(&l, from)).collect::<Vec<_>>());
    let errors = std::thread::spawn(move || std::io::read_to_string(err).unwrap_or_default());
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Cancelled.into());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let said = said.join().unwrap_or_default();
    if !status.success() {
        bail!("{}", errors.join().unwrap_or_default().lines().last().unwrap_or("FFmpeg could not listen to it"));
    }
    Ok(said)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_words_and_their_place_and_leaves_out_sounds() {
        assert_eq!(parse(r#"{"start":4420,"end":16380,"text":" Built in 1872. ","language":"en"}"#, 600.0), Some((604.42, "Built in 1872.".into())));
        for l in ["", "nonsense", r#"{"start":0,"end":1,"text":"[Music]"}"#, r#"{"start":0,"end":1,"text":"(applause)"}"#, r#"{"start":0,"end":1,"text":" ... "}"#] {
            assert_eq!(parse(l, 0.0), None, "{l}");
        }
        assert_eq!(quoted(Path::new(r"C:\My models\a.bin")), r"'C\:/My models/a.bin'");
    }

    /// Processor only. The models in UPSCALER_TEST_MODELS, and a recording with the words
    /// "lighthouse" and "passport" in UPSCALER_TEST_SPEECH (and UPSCALER_RELEASE).
    #[test]
    #[ignore = "needs FFmpeg, the speech model and a recording; run with --ignored"]
    fn writes_down_what_is_said() {
        let var = |n: &str| PathBuf::from(std::env::var_os(n).unwrap_or_else(|| panic!("{n} isn't set")));
        let release = var("UPSCALER_RELEASE");
        let tools = Tools::find(&crate::config::Config { ffmpeg: release.join("ffmpeg.exe"), ffprobe: release.join("ffprobe.exe"), ..Default::default() }).unwrap();
        assert!(possible(&tools));
        // A folder whose name has everything that can go wrong in a filter.
        let dir = super::super::index::tests::temp("it's, a [test]; 100%");
        let models = [dir.join("listener.bin"), dir.join("pauses.bin")];
        std::fs::hard_link(var("UPSCALER_TEST_MODELS").join("whisper.bin"), &models[0]).unwrap();
        std::fs::hard_link(var("UPSCALER_TEST_MODELS").join("vad.bin"), &models[1]).unwrap();
        let said = listen(&tools, &models, &var("UPSCALER_TEST_SPEECH"), 0.0, &Cancel::default()).unwrap();
        println!("{said:#?}");
        let at = |w: &str| said.iter().find(|(_, t)| t.contains(w)).unwrap_or_else(|| panic!("no {w}")).0;
        assert!(at("lighthouse") < at("passport"));
        let later = listen(&tools, &models, &var("UPSCALER_TEST_SPEECH"), 17.0, &Cancel::default()).unwrap();
        assert!(later.iter().any(|(t, w)| *t >= 17.0 && w.contains("passport")) && !later.iter().any(|(_, w)| w.contains("tomatoes")), "{later:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
