//! Turns a short request into a detailed one, with Qwen-Image-2.1's own prompt rewriter.
//!
//! It looks at the pictures, thinks, and answers with one paragraph: what changes, how much, and
//! what stays. Measured on 12 everyday requests (docs/ai-editing.md): much better for text in a
//! picture, for "only one of these" and for new colours, no different for most others, and it
//! takes 13 to 53 s. So it is a button whose result the user reads, not a step of every edit.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::comfy::{self, Comfy, TempFiles, with_server};
use crate::job::{Cancel, Progress};
use crate::tools::Tools;

/// Tier-1 fast text-only prompt rewriter (`< 2.5 s`, Apache-2.0).
pub const FAST_MODEL: &str = "qwen_3_4b.safetensors";
/// Tier-2 deep vision+thinking prompt rewriter.
pub const MODEL: &str = "qwen3.5_9b_qwen_image_2.1_pe_i2i.int8_convrot.safetensors";

/// Rewriter tier: fast text-only expansion vs. deep vision-and-thinking rewrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// Tier-1 Fast (`< 2.5 s`): `qwen_3_4b.safetensors` with `thinking = false`, `max_length = 512`.
    Fast,
    /// Tier-2 Deep VL: `qwen3.5_9b_qwen_image_2.1_pe_i2i.int8_convrot.safetensors` with vision + thinking.
    #[default]
    Deep,
}

impl Tier {
    pub const ALL: [Tier; 2] = [Tier::Fast, Tier::Deep];

    pub fn model(self) -> &'static str {
        match self {
            Tier::Fast => FAST_MODEL,
            Tier::Deep => MODEL,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Tier::Fast => "Fast (Qwen3 4B)",
            Tier::Deep => "Deep VL (Qwen3.5 9B)",
        }
    }

    pub fn supports_vision(self) -> bool {
        matches!(self, Tier::Deep)
    }
}

/// What the longer request is for. Each has its own instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Edit,
    /// A clip, from nothing or from the pictures it starts and ends with.
    Clip,
}

impl Kind {
    fn instructions(self) -> &'static str {
        match self {
            Kind::Edit => include_str!("../assets/rewriter/edit.txt"),
            Kind::Clip => include_str!("../assets/rewriter/clip.txt"),
        }
    }

    /// The request as the model gets it. It was made for edits, and takes a bare request for one.
    fn ask(self, prompt: &str, pictures: bool) -> String {
        match self {
            Kind::Edit => prompt.into(),
            // Left to itself, it writes of an "original scene" to preserve, and only of the camera.
            Kind::Clip if !pictures => format!(
                "There is no picture and no original scene: the clip is made from your words alone. Describe this video clip as it plays, first what everything in it does, then the camera: {prompt}"
            ),
            Kind::Clip => format!("Describe this video clip as it plays: {prompt}"),
        }
    }
}

/// Thinking and answer together, in tokens. The longest of the measured ones took about 3500.
const MAX_LENGTH: u32 = 8192;
/// Fast text-only expansion cap (`< 2.5 s`, no chain-of-thought).
const FAST_MAX_LENGTH: u32 = 512;
/// The rewriter doesn't need more to see what is there.
const MAX_SIDE: u32 = 1280;

/// Whether a specific rewriter [`Tier`] is installed in `models/text_encoders/`.
pub fn available_tier(comfy: &Comfy, tier: Tier) -> bool {
    comfy.models.join("text_encoders").join(tier.model()).is_file()
}

/// Lists all installed prompt rewriter tiers in ComfyUI.
pub fn available_tiers(comfy: &Comfy) -> Vec<Tier> {
    Tier::ALL.into_iter().filter(|&t| available_tier(comfy, t)).collect()
}

/// Whether ComfyUI has at least one prompt rewriter model installed (Deep or Fast).
pub fn available(comfy: &Comfy) -> bool {
    !available_tiers(comfy).is_empty()
}

/// The ComfyUI workflow (API form) for a specific rewriter [`Tier`].
pub fn workflow_for_tier(tier: Tier, kind: Kind, pictures: &[String], prompt: &str) -> Value {
    match tier {
        Tier::Deep => workflow(kind, pictures, prompt),
        Tier::Fast => json!({
            "1": {"class_type": "CLIPLoader", "inputs": {"clip_name": FAST_MODEL, "type": "flux2"}},
            "3": {"class_type": "TextGenerate", "inputs": {
                "clip": ["1", 0], "prompt": kind.ask(prompt, false), "system_prompt": kind.instructions(), "max_length": FAST_MAX_LENGTH,
                "sampling_mode": "on", "sampling_mode.temperature": 0.7, "sampling_mode.top_k": 20, "sampling_mode.top_p": 0.9,
                "sampling_mode.min_p": 0.0, "sampling_mode.repetition_penalty": 1.0, "sampling_mode.presence_penalty": 0.0, "sampling_mode.seed": 42,
                "thinking": false, "use_default_template": true, "mtp": "auto"}},
            "4": {"class_type": "PreviewAny", "inputs": {"source": ["3", 0]}},
        }),
    }
}

/// The ComfyUI workflow (API form), with the sampling values of the official template.
fn workflow(kind: Kind, pictures: &[String], prompt: &str) -> Value {
    let mut w = json!({
        "1": {"class_type": "CLIPLoader", "inputs": {"clip_name": MODEL, "type": "qwen_image"}},
        "3": {"class_type": "TextGenerate", "inputs": {
            "clip": ["1", 0], "prompt": kind.ask(prompt, !pictures.is_empty()), "system_prompt": kind.instructions(), "max_length": MAX_LENGTH,
            "sampling_mode": "on", "sampling_mode.temperature": 1.0, "sampling_mode.top_k": 20, "sampling_mode.top_p": 0.95,
            "sampling_mode.min_p": 0.0, "sampling_mode.repetition_penalty": 1.0, "sampling_mode.presence_penalty": 0.0, "sampling_mode.seed": 42,
            "thinking": true, "use_default_template": true, "mtp": "auto"}},
        "4": {"class_type": "PreviewAny", "inputs": {"source": ["3", 0]}},
    });
    if !pictures.is_empty() {
        w["2"] = json!({"class_type": "BatchImagesNode", "inputs": {}});
        w["3"]["inputs"]["image"] = json!(["2", 0]);
    }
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
    // Now and then it puts the paragraph into JSON, under a name of its own.
    let inside = serde_json::from_str::<Value>(answer.trim()).ok().and_then(|v| v.as_object()?.values().filter_map(Value::as_str).max_by_key(|s| s.len()).map(String::from));
    let answer = inside.as_deref().unwrap_or(answer);
    let text = answer.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty() && !text.starts_with("<think>")).then_some(text)
}

/// Writes out `prompt` using the requested [`Tier`].
#[allow(clippy::too_many_arguments)]
pub fn run_tier(
    tools: &Tools,
    comfy: &Comfy,
    scratch: &Path,
    tier: Tier,
    kind: Kind,
    pictures: &[PathBuf],
    prompt: &str,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<String> {
    if !available_tier(comfy, tier) {
        bail!("ComfyUI is missing the {} prompt rewriter in {}: text_encoders/{}.", tier.label(), comfy.models.display(), tier.model());
    }
    let answer = with_server(comfy, scratch, cancel, report, |server, report| {
        let mut temp = TempFiles::new();
        let names = if tier.supports_vision() && !pictures.is_empty() {
            let key = crate::library::new_key();
            let names: Vec<String> = (0..pictures.len()).map(|n| format!("rewrite-{key}-{n}.png")).collect();
            for (p, name) in pictures.iter().zip(&names) {
                let dst = server.input_dir().join(name);
                temp.push(dst.clone());
                comfy::prepare_png(tools, p, &dst, None, Some(MAX_SIDE), false)?;
            }
            names
        } else {
            Vec::new()
        };
        // It counts words, up to a limit it doesn't reach: no share of the work to show.
        let mut told = |p: Progress| report(Progress { stage: if p.fraction.is_some() { "Writing it out".into() } else { p.stage }, ..Progress::default() });
        let prep = if names.is_empty() { "Reading the request" } else { "Reading the picture" };
        server.submit_for_text(tier.model(), workflow_for_tier(tier, kind, &names, prompt), "4", prep, cancel, &mut told)
    })?;
    paragraph(&answer).context("The rewriter thought for too long and gave no answer. Try again, or say it differently.")
}

/// Writes out `prompt`: an edit of the first of `pictures` that may take something from the others,
/// or a clip that starts (and ends) with them. Prefers [`Tier::Deep`] and falls back to [`Tier::Fast`].
#[allow(clippy::too_many_arguments)]
pub fn run(tools: &Tools, comfy: &Comfy, scratch: &Path, kind: Kind, pictures: &[PathBuf], prompt: &str, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<String> {
    let tier = if available_tier(comfy, Tier::Deep) {
        Tier::Deep
    } else if available_tier(comfy, Tier::Fast) {
        Tier::Fast
    } else {
        bail!(
            "ComfyUI is missing a prompt rewriter in {}: text_encoders/{MODEL} (Deep) or text_encoders/{FAST_MODEL} (Fast).",
            comfy.models.display()
        );
    };
    run_tier(tools, comfy, scratch, tier, kind, pictures, prompt, cancel, report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_the_rewriter_every_picture_in_order() {
        let w = workflow(Kind::Edit, &["a.png".into(), "b.png".into()], "put on the hat from picture 2");
        assert_eq!(w["2"]["inputs"], json!({"images.image0": ["p0", 0], "images.image1": ["p1", 0]}));
        assert_eq!((&w["p0"]["inputs"]["image"], &w["p1"]["inputs"]["image"]), (&json!("a.png"), &json!("b.png")));
        assert_eq!(w["3"]["inputs"]["prompt"], "put on the hat from picture 2");
        assert!(w["3"]["inputs"]["system_prompt"].as_str().unwrap().starts_with("# Edit Prompt Enhancer"));

        // A clip from text alone has nothing to look at.
        let w = workflow(Kind::Clip, &[], "waves");
        assert!(w.get("2").is_none() && w["3"]["inputs"].get("image").is_none(), "{w}");
        assert!(w["3"]["inputs"]["system_prompt"].as_str().unwrap().starts_with("# Clip Description Writer"));
        assert!(w["3"]["inputs"]["prompt"].as_str().unwrap().starts_with("There is no picture"));
        let w = workflow(Kind::Clip, &["a.png".into()], "waves");
        assert_eq!(w["3"]["inputs"]["prompt"], "Describe this video clip as it plays: waves");
    }

    #[test]
    fn fast_tier_disables_thinking_and_caps_tokens() {
        let w = workflow_for_tier(Tier::Fast, Kind::Edit, &["ignored.png".into()], "make it sunny");
        assert_eq!(w["1"]["inputs"]["clip_name"], FAST_MODEL);
        assert_eq!(w["1"]["inputs"]["type"], "flux2");
        assert_eq!(w["3"]["inputs"]["thinking"], false);
        assert_eq!(w["3"]["inputs"]["max_length"], 512);
        assert!(w.get("2").is_none() && w["3"]["inputs"].get("image").is_none());
    }

    #[test]
    fn keeps_only_the_answer() {
        assert_eq!(paragraph(" Add a hat.\n\nKeep the rest. ").unwrap(), "Add a hat. Keep the rest.");
        assert_eq!(paragraph("<think>A hat?</think>\nAdd a hat.").unwrap(), "Add a hat.");
        assert_eq!(paragraph("<think>A hat, or"), None);
        assert_eq!(paragraph(r#"{"video": "A boat sails to the right.", "caption": ""}"#).unwrap(), "A boat sails to the right.");
        assert_eq!(paragraph("\n"), None);
    }
}
