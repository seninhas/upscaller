//! Turns a short edit request into a detailed one, with Qwen-Image-2.1's own prompt rewriter.
//!
//! It looks at the pictures, thinks, and answers with one paragraph: what changes, how much, and
//! what stays. Measured on 12 everyday requests (docs/ai-editing.md): much better for text in a
//! picture, for "only one of these" and for new colours, no different for most others, and it
//! takes 13 to 53 s. So it is a button whose result the user reads, not a step of every edit.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::comfy::{Comfy, with_server};
use crate::job::{Cancel, Progress};
use crate::tools::Tools;

pub const MODEL: &str = "qwen3.5_9b_qwen_image_2.1_pe_i2i.int8_convrot.safetensors";
const INSTRUCTIONS: &str = include_str!("../assets/rewriter/edit.txt");
/// Thinking and answer together, in tokens. The longest of the measured ones took about 3500.
const MAX_LENGTH: u32 = 8192;
/// The rewriter doesn't need more to see what is there.
const MAX_SIDE: u32 = 1280;

/// Whether ComfyUI has the rewriter's model.
pub fn available(comfy: &Comfy) -> bool {
    comfy.models.join("text_encoders").join(MODEL).is_file()
}

/// The ComfyUI workflow (API form), with the sampling values of the official template.
fn workflow(pictures: &[String], prompt: &str) -> Value {
    let mut w = json!({
        "1": {"class_type": "CLIPLoader", "inputs": {"clip_name": MODEL, "type": "qwen_image"}},
        "2": {"class_type": "BatchImagesNode", "inputs": {}},
        "3": {"class_type": "TextGenerate", "inputs": {
            "clip": ["1", 0], "prompt": prompt, "image": ["2", 0], "system_prompt": INSTRUCTIONS, "max_length": MAX_LENGTH,
            "sampling_mode": "on", "sampling_mode.temperature": 1.0, "sampling_mode.top_k": 20, "sampling_mode.top_p": 0.95,
            "sampling_mode.min_p": 0.0, "sampling_mode.repetition_penalty": 1.0, "sampling_mode.presence_penalty": 0.0, "sampling_mode.seed": 42,
            "thinking": true, "use_default_template": true, "mtp": "auto"}},
        "4": {"class_type": "PreviewAny", "inputs": {"source": ["3", 0]}},
    });
    for (n, name) in pictures.iter().enumerate() {
        let node = format!("p{n}");
        w["2"]["inputs"][format!("images.image{n}")] = json!([node, 0]);
        w[node] = json!({"class_type": "LoadImage", "inputs": {"image": name}});
    }
    w
}

/// The answer as one paragraph. `None`: it ran out of room while thinking.
fn paragraph(answer: &str) -> Option<String> {
    let answer = answer.rsplit("</think>").next().unwrap_or_default();
    let text = answer.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty() && !text.starts_with("<think>")).then_some(text)
}

/// Writes out `prompt`, an edit of the first of `pictures` that may take something from the others.
pub fn run(tools: &Tools, comfy: &Comfy, scratch: &Path, pictures: &[PathBuf], prompt: &str, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<String> {
    if !available(comfy) {
        bail!("ComfyUI is missing the prompt rewriter in {}: text_encoders/{MODEL}.", comfy.models.display());
    }
    let _gpu = crate::vram::claim_edit();
    let answer = with_server(comfy, scratch, cancel, report, |server, report| {
        let key = crate::library::new_key();
        let names: Vec<String> = (0..pictures.len()).map(|n| format!("rewrite-{key}-{n}.png")).collect();
        let result = (|| {
            for (p, name) in pictures.iter().zip(&names) {
                shrink(tools, p, &server.input_dir().join(name))?;
            }
            // It counts words, up to a limit it doesn't reach: no share of the work to show.
            let mut told = |p: Progress| report(Progress { stage: if p.fraction.is_some() { "Writing it out".into() } else { p.stage }, ..Progress::default() });
            server.submit_for_text("qwen-rewrite", workflow(&names, prompt), "4", "Reading the picture", cancel, &mut told)
        })();
        for n in &names {
            let _ = std::fs::remove_file(server.input_dir().join(n));
        }
        result
    })?;
    paragraph(&answer).context("The rewriter thought for too long and gave no answer. Try again, or say it differently.")
}

fn shrink(tools: &Tools, picture: &Path, to: &Path) -> Result<()> {
    let out = tools
        .ffmpeg()
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"])
        .arg(picture)
        .args(["-vf", &format!("scale='min({MAX_SIDE},iw)':'min({MAX_SIDE},ih)':force_original_aspect_ratio=decrease:flags=lanczos"), "-frames:v", "1", "-update", "1", "-pix_fmt", "rgb24"])
        .arg(to)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("starting FFmpeg")?;
    if !out.status.success() {
        bail!("FFmpeg could not read {}: {}", picture.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_the_rewriter_every_picture_in_order() {
        let w = workflow(&["a.png".into(), "b.png".into()], "put on the hat from picture 2");
        assert_eq!(w["2"]["inputs"], json!({"images.image0": ["p0", 0], "images.image1": ["p1", 0]}));
        assert_eq!((&w["p0"]["inputs"]["image"], &w["p1"]["inputs"]["image"]), (&json!("a.png"), &json!("b.png")));
        assert_eq!(w["3"]["inputs"]["prompt"], "put on the hat from picture 2");
        assert!(INSTRUCTIONS.starts_with("# Edit Prompt Enhancer"));
    }

    #[test]
    fn keeps_only_the_answer() {
        assert_eq!(paragraph(" Add a hat.\n\nKeep the rest. ").unwrap(), "Add a hat. Keep the rest.");
        assert_eq!(paragraph("<think>A hat?</think>\nAdd a hat.").unwrap(), "Add a hat.");
        assert_eq!(paragraph("<think>A hat, or"), None);
        assert_eq!(paragraph("\n"), None);
    }
}
