//! Cubiculum's engine: what can be asked for ([`Task`]), and the one way it gets done ([`run`]),
//! for the window, its queue and the command line alike. Every result goes into the gallery.

pub mod brush;
pub mod content;
pub mod cut;
pub mod film;
pub mod finish;
pub mod gallery;
pub mod queue;
pub mod settings;
pub mod store;
pub mod storyboard;

pub use settings::effective_comfy_paths;

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::comfy::{Comfy, Lora, safetensors_metadata};
use crate::job::{Cancel, Progress};
use crate::media::Media;
use crate::rewrite::Kind;
use crate::tools::Tools;
use crate::{animate, create, edit, track, video_edit};
use gallery::{Gallery, Work};

pub const APP_NAME: &str = "Cubiculum";

/// Settings, queue and gallery list.
pub fn data_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join(APP_NAME))
}

/// Where works go unless the user picked another folder.
pub fn default_folder() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    home.join("Pictures").join(APP_NAME)
}

/// Something to make, with everything needed to make it again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Task {
    Picture(create::PictureChoices),
    Clip(create::ClipChoices),
    Edit(edit::Choices),
    Animate(animate::Choices),
    EditVideo(video_edit::Choices),
    /// One frame of a video, as a picture.
    Frame { at: f64 },
    /// An edited piece put back into the video it came from.
    Splice {
        clip: PathBuf,
        start: f64,
        duration: f64,
        /// Only the part the clip was allowed to change comes from it.
        #[serde(default)]
        mask: Option<PathBuf>,
    },
    /// Seamless clip extension or multi-shot storyboard chained on Wan 2.2.
    Storyboard(storyboard::StoryboardChoices),
    /// The shots of a film cut together.
    Film(cut::Cut),
}

impl Task {
    /// Whether a clip comes out of it, and not a picture.
    pub fn makes_clip(&self) -> bool {
        !matches!(self, Task::Picture(_) | Task::Edit(_) | Task::Frame { .. })
    }

    /// The format for an editing program that was asked for.
    pub fn format(&self) -> Option<crate::options::Codec> {
        if let Task::Film(c) = self { c.format } else { None }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Task::Picture(_) => "picture",
            Task::Clip(_) => "clip",
            Task::Edit(_) => "edit",
            Task::Animate(_) => "animation",
            Task::EditVideo(_) => "video edit",
            Task::Frame { .. } => "frame",
            Task::Splice { .. } => "joined video",
            Task::Storyboard(c) => if c.prepend_clip.is_some() { "extended clip" } else { "storyboard" },
            Task::Film(_) => "film",
        }
    }

    pub fn prompt(&self) -> &str {
        match self {
            Task::Picture(c) => &c.prompt,
            Task::Clip(c) => &c.prompt,
            Task::Edit(c) => &c.prompt,
            Task::Animate(c) => &c.prompt,
            Task::EditVideo(c) => &c.prompt,
            Task::Storyboard(c) => c.shots.first().map_or("", |s| s.prompt.as_str()),
            Task::Film(c) => &c.name,
            Task::Frame { .. } | Task::Splice { .. } => "",
        }
    }

    /// Every prompt belonging to this task, joined so content checks and search cover all shots.
    pub fn all_prompts(&self) -> String {
        match self {
            Task::Storyboard(c) => c.joined_prompts(),
            Task::Film(c) => match (c.name.is_empty(), c.words.is_empty()) {
                (false, false) => format!("{} · {}", c.name, c.words),
                (false, true) => c.name.clone(),
                (true, false) => c.words.clone(),
                (true, true) => String::new(),
            },
            _ => self.prompt().to_string(),
        }
    }

    pub fn set_prompt(&mut self, prompt: String) {
        match self {
            Task::Picture(c) => c.prompt = prompt,
            Task::Clip(c) => c.prompt = prompt,
            Task::Edit(c) => c.prompt = prompt,
            Task::Animate(c) => c.prompt = prompt,
            Task::EditVideo(c) => c.prompt = prompt,
            Task::Storyboard(c) => {
                if let Some(first) = c.shots.first_mut() {
                    first.prompt = prompt;
                }
            }
            Task::Frame { .. } | Task::Splice { .. } | Task::Film(_) => {}
        }
    }

    fn negative(&self) -> &str {
        match self {
            Task::Clip(c) => &c.negative_prompt,
            Task::Animate(c) => &c.negative_prompt,
            Task::EditVideo(c) => &c.negative_prompt,
            Task::Storyboard(c) => &c.negative_prompt,
            _ => "",
        }
    }

    pub fn lora(&self) -> Option<&Lora> {
        match self {
            Task::Picture(c) => c.lora.as_ref(),
            Task::Clip(c) => c.lora.as_ref(),
            Task::Edit(c) => c.lora.as_ref(),
            Task::Animate(c) => c.lora.as_ref(),
            Task::EditVideo(c) => c.lora.as_ref(),
            Task::Storyboard(c) => c.lora.as_ref(),
            Task::Frame { .. } | Task::Splice { .. } | Task::Film(_) => None,
        }
    }

    pub fn seed(&self) -> Option<u64> {
        match self {
            Task::Picture(c) => Some(c.seed),
            Task::Clip(c) => Some(c.seed),
            Task::Edit(c) => Some(c.seed),
            Task::Animate(c) => Some(c.seed),
            Task::EditVideo(c) => Some(c.seed),
            Task::Storyboard(c) => Some(c.seed),
            Task::Frame { .. } | Task::Splice { .. } | Task::Film(_) => None,
        }
    }

    pub fn set_seed(&mut self, seed: u64) {
        match self {
            Task::Picture(c) => c.seed = seed,
            Task::Clip(c) => c.seed = seed,
            Task::Edit(c) => c.seed = seed,
            Task::Animate(c) => c.seed = seed,
            Task::EditVideo(c) => c.seed = seed,
            Task::Storyboard(c) => c.seed = seed,
            Task::Frame { .. } | Task::Splice { .. } | Task::Film(_) => {}
        }
    }

    /// Tasks that share a model run together. None needs none.
    pub fn model_family(&self) -> Option<&'static str> {
        match self {
            Task::Picture(_) | Task::Edit(_) => Some("picture"),
            Task::Animate(_) | Task::Storyboard(_) => Some("animate"),
            Task::Clip(_) | Task::EditVideo(_) => Some("video"),
            Task::Frame { .. } | Task::Splice { .. } | Task::Film(_) => None,
        }
    }

    pub fn mask(&self) -> Option<&Path> {
        match self {
            Task::Edit(c) => c.mask.as_deref(),
            Task::EditVideo(c) => c.mask.as_deref(),
            Task::Splice { mask, .. } => mask.as_deref(),
            _ => None,
        }
    }

    /// The pictures and videos that go into it, besides its source. A mask only says where.
    pub fn inputs(&self) -> Vec<&Path> {
        match self {
            Task::Picture(c) => c.refs.iter().map(PathBuf::as_path).collect(),
            Task::Edit(c) => c.refs.iter().map(PathBuf::as_path).collect(),
            Task::Animate(c) => c.end_frame.as_deref().into_iter().collect(),
            Task::EditVideo(c) => c.ref_image.as_deref().into_iter().collect(),
            Task::Splice { clip, .. } => vec![clip],
            Task::Storyboard(c) => c.prepend_clip.as_deref().into_iter().chain(c.shots.iter().filter_map(|s| s.end_frame.as_deref())).collect(),
            Task::Film(c) => c.pieces.iter().map(|p| p.file.as_path()).collect(),
            Task::Clip(_) | Task::Frame { .. } => vec![],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub task: Task,
    /// What is edited or animated.
    pub source: Option<PathBuf>,
    /// Takes of the same request share this.
    #[serde(default)]
    pub group: Option<String>,
    /// Optional post-generation AI finishing (upscale / motion smoothing / face restore).
    #[serde(default)]
    pub finish: finish::Finish,
    /// The film and the shot it is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub film: Option<film::Spot>,
}

/// What came before a request: which works it builds on, and what follows from them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lineage {
    pub parents: Vec<String>,
    pub imported: bool,
    pub adult: bool,
    pub minor: bool,
}

pub fn lineage(request: &Request, works: &[Work]) -> Lineage {
    lineage_with_ingest(request, works, &crate::ingest::ingest_dir())
}

pub(crate) fn lineage_with_ingest<W: AsRef<Work>>(request: &Request, works: &[W], ingest_dir: &Path) -> Lineage {
    lineage_for_files_in(request.source.as_deref().into_iter().chain(request.task.inputs()), works, ingest_dir)
}

pub(crate) fn lineage_for_files<'a, W: AsRef<Work>>(files: impl IntoIterator<Item = &'a Path>, works: &[W]) -> Lineage {
    lineage_for_files_in(files, works, &crate::ingest::ingest_dir())
}

pub(crate) fn lineage_for_files_in<'a, W: AsRef<Work>>(
    files: impl IntoIterator<Item = &'a Path>,
    works: &[W],
    ingest_dir: &Path,
) -> Lineage {
    let mut l = Lineage::default();
    let mut visited = std::collections::HashSet::<&str>::new();
    let mut stack: Vec<&Work> = Vec::new();
    for file in files {
        match gallery::made_here_in(works, file, ingest_dir) {
            Some(w) => {
                if !l.parents.contains(&w.id) {
                    l.parents.push(w.id.clone());
                }
                if visited.insert(w.id.as_str()) {
                    stack.push(w);
                }
            }
            None => l.imported = true,
        }
    }
    while let Some(w) = stack.pop() {
        l.imported |= w.imported;
        l.adult |= w.adult;
        l.minor |= w.minor;
        let lora = w.task.lora().map(|lr| (lr.name.as_str(), &[][..]));
        if content::mentions_minor(&w.task.all_prompts(), lora) {
            l.minor = true;
        }
        for pid in &w.parents {
            if visited.insert(pid.as_str())
                && let Some(parent) = works.iter().map(AsRef::as_ref).find(|o| o.id == *pid)
            {
                stack.push(parent);
            }
        }
    }
    l
}

/// Whether a request reads as adult content or builds on an adult work.
pub fn is_adult_request<W: AsRef<Work>>(request: &Request, works: &[W]) -> bool {
    let has_adult_input = request
        .source
        .as_deref()
        .into_iter()
        .chain(request.task.inputs())
        .any(|p| works.iter().map(AsRef::as_ref).any(|w| w.adult && w.file == p));
    if has_adult_input {
        return true;
    }
    let prompts = request.task.all_prompts();
    let asked = content::Asked {
        prompt: &prompts,
        negative: request.task.negative(),
        lora: request.task.lora().map(|l| (l.name.as_str(), &[][..])),
        imported: false,
        from_adult: false,
        from_minor: false,
    };
    content::check(&asked, true) != Ok(false)
}

/// Video stream duration in seconds when known, preferring the video frame count over a
/// potentially longer container/audio duration.
pub fn video_seconds(media: &Media) -> Option<f64> {
    let from_frames = media
        .video
        .frames
        .filter(|&n| n > 0 && media.video.fps.is_finite() && (1.0..=120.0).contains(&media.video.fps))
        .map(|n| n as f64 / media.video.fps);
    match (from_frames, media.duration.filter(|d| d.is_finite() && *d > 0.0)) {
        (Some(v), Some(d)) => Some(v.min(d)),
        (Some(v), None) => Some(v),
        (None, d) => d,
    }
}

/// The tags a LoRA was trained on most, from its file.
fn lora_tags(comfy: &Comfy, lora: &Lora) -> Vec<String> {
    let Ok(Some(meta)) = safetensors_metadata(&comfy.models.join("loras").join(&lora.name)) else { return Vec::new() };
    let Some(text) = meta.get("ss_tag_frequency").and_then(|t| t.as_str()) else { return Vec::new() };
    let Ok(sets) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(text) else { return Vec::new() };
    let mut tags: Vec<(u64, String)> = sets.values().filter_map(|s| s.as_object()).flatten().map(|(tag, n)| (n.as_u64().unwrap_or(0), tag.clone())).collect();
    tags.sort_by(|a, b| b.cmp(a));
    tags.into_iter().take(60).map(|(_, t)| t).collect()
}

/// Whether a request may be done. The result says whether it is adult.
pub fn allowed(request: &Request, lineage: &Lineage, comfy: Option<&Comfy>, adult_on: bool) -> Result<bool> {
    let tags = request.task.lora().zip(comfy).map(|(l, c)| lora_tags(c, l)).unwrap_or_default();
    let prompts = request.task.all_prompts();
    let asked = content::Asked {
        prompt: &prompts,
        negative: request.task.negative(),
        lora: request.task.lora().map(|l| (l.name.as_str(), tags.as_slice())),
        imported: lineage.imported,
        from_adult: lineage.adult,
        from_minor: lineage.minor,
    };
    content::check(&asked, adult_on).map_err(anyhow::Error::msg)
}

pub struct Studio<'a> {
    pub tools: &'a Tools,
    pub comfy: Result<&'a Comfy, &'a str>,
    pub scratch: &'a Path,
    pub gallery: &'a Gallery,
    /// Where works are saved.
    pub folder: &'a Path,
    /// The adult setting.
    pub adult: bool,
}

impl Studio<'_> {
    /// The films are kept next to the gallery's list.
    pub fn films(&self) -> film::Films {
        film::Films::at(self.gallery.folder().join("films"))
    }
}

pub(crate) struct Raw {
    pub(crate) path: PathBuf,
    pub(crate) model: String,
    pub(crate) warning: Option<String>,
    pub(crate) span: Option<(f64, f64)>,
    pub(crate) place: Option<PathBuf>,
}

/// Writes out a short request in detail using the requested rewriter [`crate::rewrite::Tier`].
/// Supports pictures, edits, animations, clips, and storyboards; what comes back follows the
/// content rules too.
pub fn write_out_tier(
    s: &Studio,
    request: &Request,
    tier: crate::rewrite::Tier,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<String> {
    let source = || request.source.clone().context("Choose a picture first.");
    let (kind, pictures) = match &request.task {
        Task::Picture(c) => (Kind::Edit, c.refs.iter().take(edit::MAX_REFS).cloned().collect()),
        Task::Edit(c) => (Kind::Edit, std::iter::once(source()?).chain(c.refs.iter().take(edit::MAX_REFS).cloned()).collect()),
        Task::Animate(c) => (Kind::Clip, std::iter::once(source()?).chain(c.end_frame.clone()).collect()),
        Task::Clip(_) => (Kind::Clip, vec![]),
        Task::Storyboard(c) => (
            Kind::Clip,
            request
                .source
                .clone()
                .into_iter()
                .chain(c.shots.first().and_then(|sh| sh.end_frame.clone()))
                .collect(),
        ),
        _ => bail!("Only a request for a picture, edit, clip, or storyboard can be written out."),
    };
    let comfy = s.comfy.map_err(|e| anyhow::anyhow!("{e}"))?;
    let lineage = lineage(request, &s.gallery.all()?);
    allowed(request, &lineage, Some(comfy), s.adult)?;
    let text = crate::rewrite::run_tier(s.tools, comfy, s.scratch, tier, kind, &pictures, request.task.prompt(), cancel, report)?;
    let mut longer = request.clone();
    longer.task.set_prompt(text.clone());
    allowed(&longer, &lineage, Some(comfy), s.adult).context("What the rewriter wrote isn't allowed")?;
    Ok(text)
}

/// Writes out a short request in detail, preferring [`crate::rewrite::Tier::Deep`] and
/// automatically falling back to [`crate::rewrite::Tier::Fast`] when Deep is not installed.
pub fn write_out(s: &Studio, request: &Request, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<String> {
    let tier = match s.comfy {
        Ok(comfy) if !crate::rewrite::available_tier(comfy, crate::rewrite::Tier::Deep) && crate::rewrite::available_tier(comfy, crate::rewrite::Tier::Fast) => {
            crate::rewrite::Tier::Fast
        }
        _ => crate::rewrite::Tier::Deep,
    };
    write_out_tier(s, request, tier, cancel, report)
}

/// Makes a small, quick version of a film to look at. It stays in the scratch folder.
pub fn draft(s: &Studio, cut: &cut::Cut, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<cut::Made> {
    let request = Request { task: Task::Film(cut.clone()), source: None, group: None, finish: Default::default(), film: None };
    allowed(&request, &lineage(&request, &s.gallery.all()?), s.comfy.ok(), s.adult)?;
    cut::run(s.tools, s.scratch, cut, true, cancel, report)
}

/// Follows what is painted on the first frame of a video edit's piece. What was followed before
/// is only read again. The first is the mask that moves.
pub fn follow(s: &Studio, request: &Request, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<(PathBuf, track::Followed)> {
    let (Task::EditVideo(c), Some(source)) = (&request.task, &request.source) else { bail!("Only what is painted in a video can be followed.") };
    let painted = c.mask.as_deref().context("Paint over what to follow first.")?;
    let dir = masks_dir().context("APPDATA isn't set")?;
    let to = track::kept_at(&dir, &gallery::fingerprint(source)?, &gallery::fingerprint(painted)?, c);
    let followed = match track::Followed::read(s.tools, &to) {
        Ok(f) if to.is_file() => f,
        _ => track::run(s.tools, s.comfy.map_err(|e| anyhow::anyhow!("{e}"))?, s.scratch, source, painted, c, &to, cancel, report)?,
    };
    Ok((to, followed))
}

/// Does one request and puts the result into the gallery.
pub fn run(s: &Studio, request: &Request, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Work> {
    let mut request = request.clone();
    let works = s.gallery.all()?;
    if let (Task::Animate(_), None, Some(spot)) = (&request.task, &request.source, &request.film) {
        s.films().load(&spot.film)?.resolve(&mut request, &works)?;
    }
    for p in request.source.iter().map(PathBuf::as_path).chain(request.task.inputs()) {
        if !p.is_file() {
            bail!("{} isn't there any more.", p.display());
        }
    }
    let lineage = lineage(&request, &works);
    let adult = allowed(&request, &lineage, s.comfy.ok(), s.adult)?;
    let lora_tags_now = request.task.lora().zip(s.comfy.ok()).map(|(l, c)| lora_tags(c, l)).unwrap_or_default();
    let minor = lineage.minor || content::mentions_minor(&request.task.all_prompts(), request.task.lora().map(|l| (l.name.as_str(), lora_tags_now.as_slice())));

    let mut made = make(s, &request, cancel, report)?;
    let is_clip = request.task.makes_clip();
    if request.finish.is_active()
        && let Err(e) = finish::apply(s, &mut made, is_clip.then(|| request.task.format()), request.finish, cancel, report)
    {
        if e.is::<crate::job::Cancelled>() || cancel.is_cancelled() {
            let _ = std::fs::remove_file(&made.path);
            return Err(e);
        }
        // What was made took minutes and is still there: better without the finish than not at all.
        tracing::warn!("finishing failed, kept as it was made: {e:#}");
        finish::append_warning(&mut made.warning, format!("Finishing didn't work, so this is as it was made: {e:#}"));
    }
    let saved = save(s, &made, &request, adult);
    let _ = std::fs::remove_file(&made.path);
    let (file, media) = saved?;
    let work = Work {
        id: crate::library::new_key(),
        sha256: gallery::fingerprint(&file)?,
        made_unix: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        source: request.source,
        group: request.group,
        parents: lineage.parents,
        imported: lineage.imported,
        adult,
        minor,
        favourite: false,
        width: media.video.width,
        height: media.video.height,
        seconds: (!media.is_image()).then_some(video_seconds(&media).unwrap_or(0.0)),
        bytes: std::fs::metadata(&file).map_or(0, |m| m.len()),
        model: made.model,
        warning: made.warning,
        span: made.span,
        place: made.place,
        finish: Some(request.finish),
        film: request.film,
        task: request.task,
        file,
    };
    s.gallery.add(work.clone())?;
    if let Err(e) = s.films().show_take(&work) {
        tracing::warn!("{e:#}");
    }
    Ok(work)
}

/// Where painted masks are kept, for running the same edit again.
pub fn masks_dir() -> Option<PathBuf> {
    data_dir().map(|d| d.join("masks"))
}

/// Removes the painted masks that no work and no job uses any more.
pub fn sweep_masks(works: &[Work], jobs: &[queue::Job]) {
    let Some(entries) = masks_dir().and_then(|d| std::fs::read_dir(d).ok()) else { return };
    let used: Vec<&Path> = works.iter().map(|w| &w.task).chain(jobs.iter().map(|j| &j.request.task)).filter_map(Task::mask).chain(works.iter().filter_map(|w| w.place.as_deref())).collect();
    for e in entries.flatten() {
        if !used.contains(&e.path().as_path()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// The seed for the noise an edit starts from. A picture edited with the noise it was made of comes
/// out harsh and ignores the request, so the file counts too. The same edit still repeats.
fn noise_seed(seed: u64, source_print: &str) -> u64 {
    let of_file = source_print.get(..12).and_then(|p| u64::from_str_radix(p, 16).ok()).unwrap_or(0);
    // ComfyUI's own window can't show more than 53 bits.
    seed.wrapping_add(of_file) & ((1 << 53) - 1)
}

fn make(s: &Studio, request: &Request, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Raw> {
    let comfy = || s.comfy.map_err(|e| anyhow::anyhow!("{e}"));
    let source = || request.source.as_deref().context("Choose a picture or video first.");
    let noise = |seed| anyhow::Ok(noise_seed(seed, &gallery::fingerprint(source()?)?));
    let raw = |path, model: String, warning| Raw { path, model, warning, span: None, place: None };
    Ok(match &request.task {
        Task::Picture(c) => {
            let m = create::picture(s.tools, comfy()?, s.scratch, c, cancel, report)?;
            raw(m.path, m.model, m.warning)
        }
        Task::Clip(c) => {
            let m = create::clip(comfy()?, s.scratch, c, cancel, report)?;
            raw(m.path, m.model, m.warning)
        }
        Task::Edit(c) => {
            let c = &edit::Choices { seed: noise(c.seed)?, ..c.clone() };
            let comfy = comfy()?;
            let m = edit::run(s.tools, comfy, s.scratch, source()?, c, cancel, report)?;
            let model = c
                .model_override
                .as_deref()
                .filter(|id| edit::is_flux2_override(id))
                .and_then(|id| comfy.find_flux2(id).map(|f| f.label))
                .unwrap_or_else(|| "Qwen-Image-2.1".into());
            raw(m.path, model, m.warning)
        }
        Task::Animate(c) => {
            let c = &animate::Choices { seed: noise(c.seed)?, ..c.clone() };
            let (comfy, source) = (comfy()?, source()?);
            let mut taken = crate::comfy::TempFiles::new();
            let start = match Media::probe(s.tools, source)? {
                m if m.is_image() => source.to_path_buf(),
                m => {
                    let frame = scratch_file(s.scratch, "png")?;
                    taken.push(frame.clone());
                    match c.from {
                        // The last frame that is shown before that moment, taken a little before
                        // its time, as FFmpeg gives the first one from there on.
                        Some(at) => video_edit::extract_frame(s.tools, source, ((at * m.video.fps).round() - 1.25).max(0.0) / m.video.fps.max(1.0), &frame)?,
                        None => video_edit::extract_last_frame(s.tools, source, &frame)?,
                    }
                    frame
                }
            };
            let m = animate::run(s.tools, comfy, s.scratch, &start, c, cancel, report)?;
            raw(m.path, m.backend_label, m.warning)
        }
        Task::EditVideo(c) => {
            let mut c = video_edit::Choices { seed: noise(c.seed)?, ..c.clone() };
            let mut place = None;
            if c.follow && c.mask.is_some() {
                let (mask, followed) = follow(s, request, cancel, report)?;
                if let Some(at) = followed.lost() {
                    bail!("{}", track::lost_text(at));
                }
                c.mask = Some(mask.clone());
                place = Some(mask);
            }
            let m = video_edit::run(s.tools, comfy()?, s.scratch, source()?, &c, cancel, report)?;
            Raw { path: m.path, model: m.backend_label, warning: m.warning, span: Some((m.start, m.duration)), place }
        }
        Task::Frame { at } => {
            let to = scratch_file(s.scratch, "png")?;
            video_edit::extract_frame(s.tools, source()?, *at, &to)?;
            raw(to, String::new(), None)
        }
        Task::Splice { clip, start, duration, mask } => {
            report(Progress { stage: "Putting the clip back".into(), ..Progress::default() });
            let to = scratch_file(s.scratch, "mp4")?;
            video_edit::splice_with_progress(s.tools, source()?, clip, (*start, *duration), mask.as_deref().filter(|m| m.is_file()), &to, cancel, report)?;
            raw(to, String::new(), None)
        }
        Task::Storyboard(c) => {
            let mut c = c.clone();
            if let Some(first_input) = c.prepend_clip.as_deref().or(request.source.as_deref()) {
                c.seed = noise_seed(c.seed, &gallery::fingerprint(first_input)?);
            }
            let m = storyboard::run(s.tools, comfy()?, s.scratch, request.source.as_deref(), &c, cancel, report)?;
            raw(m.path, m.model, m.warning)
        }
        Task::Film(c) => {
            let m = cut::run(s.tools, s.scratch, c, false, cancel, report)?;
            raw(m.path, String::new(), m.warning)
        }
    })
}

pub(crate) fn scratch_file(scratch: &Path, extension: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(scratch).with_context(|| format!("creating {}", scratch.display()))?;
    Ok(scratch.join(format!("cubiculum-{}.{extension}", crate::library::new_key())))
}

const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

/// Removes `tEXt`, `iTXt`, and `zTXt` chunks from a PNG byte stream while preserving all other
/// chunks (including `IHDR`, `IDAT`, `IEND`, and color profile chunks) and their CRCs verbatim.
pub(crate) fn strip_png_metadata(bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.len() < PNG_SIG.len() || bytes[..PNG_SIG.len()] != PNG_SIG {
        bail!("not a valid PNG file");
    }
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&PNG_SIG);
    let mut pos = PNG_SIG.len();
    let mut saw_iend = false;
    while pos < bytes.len() {
        if bytes.len() - pos < 12 {
            bail!("truncated PNG chunk header");
        }
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]) as usize;
        let chunk_type = &bytes[pos + 4..pos + 8];
        let total = len.checked_add(12).context("PNG chunk length overflow")?;
        if bytes.len() - pos < total {
            bail!("truncated PNG chunk payload");
        }
        if !matches!(chunk_type, b"tEXt" | b"iTXt" | b"zTXt") {
            out.extend_from_slice(&bytes[pos..pos + total]);
        }
        pos += total;
        if chunk_type == b"IEND" {
            saw_iend = true;
            break;
        }
    }
    if !saw_iend {
        bail!("PNG is missing IEND chunk");
    }
    Ok(out)
}

fn save_video_args(input: &Path, extension: &str, out: &Path) -> Vec<String> {
    let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"].map(String::from).into();
    args.push(input.display().to_string());
    args.extend(["-map", "0", "-map_metadata", "-1", "-c", "copy"].map(String::from));
    if extension.eq_ignore_ascii_case("mp4") || extension.eq_ignore_ascii_case("mov") {
        args.extend(["-movflags".into(), "+faststart".into()]);
    }
    args.push(out.display().to_string());
    args
}

/// Copies what was made into the user's folder, stripping any ComfyUI workflow/prompt metadata.
/// PNGs are stripped in-process (defense-in-depth alongside `--disable-metadata`); video
/// containers strip metadata via FFmpeg stream copy.
fn save(s: &Studio, made: &Raw, request: &Request, adult: bool) -> Result<(PathBuf, Media)> {
    let extension = made.path.extension().and_then(|e| e.to_str()).unwrap_or("png");
    let dir = if adult { s.folder.join("Private") } else { s.folder.to_path_buf() };
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let output = gallery::file_name(&dir, request.task.prompt(), request.task.label(), adult, extension, |p| p.exists());
    let partial = crate::job::partial_path(&output);
    if extension.eq_ignore_ascii_case("png") {
        let raw = std::fs::read(&made.path).with_context(|| format!("reading {}", made.path.display()))?;
        let clean = strip_png_metadata(&raw).with_context(|| format!("stripping metadata from {}", made.path.display()))?;
        std::fs::write(&partial, clean).with_context(|| format!("writing {}", partial.display()))?;
    } else {
        let out = s
            .tools
            .ffmpeg()
            .args(save_video_args(&made.path, extension, &partial))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .context("starting FFmpeg")?;
        if !out.status.success() {
            let _ = std::fs::remove_file(&partial);
            bail!("FFmpeg could not save the result: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
    }
    let media = match Media::probe(s.tools, &partial) {
        Ok(m) => m,
        Err(e) => {
            let _ = std::fs::remove_file(&partial);
            return Err(e);
        }
    };
    if let Err(e) = std::fs::rename(&partial, &output) {
        let _ = std::fs::remove_file(&partial);
        return Err(e).with_context(|| format!("renaming {} into place", partial.display()));
    }
    Ok((output, media))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gallery::tests::work;

    #[test]
    fn an_edit_never_starts_from_the_noise_its_picture_was_made_of() {
        let (a, b) = ("0e15f040e4c8c8d0", "285a37f3285a4297");
        assert_ne!(noise_seed(42, a), 42);
        assert_ne!(noise_seed(42, a), noise_seed(42, b));
        assert_ne!(noise_seed(42, a), noise_seed(43, a));
        assert_eq!(noise_seed(42, a), noise_seed(42, a));
    }

    #[test]
    fn an_imported_file_counts_however_far_back() {
        let dir = std::env::temp_dir().join(format!("cubiculum-lineage-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str| {
            let p = dir.join(name);
            std::fs::write(&p, name).unwrap();
            p
        };
        let (photo, from_photo, created, private) = (file("photo"), file("from photo"), file("created"), file("private"));
        let kept = |id: &str, p: &Path, imported, adult| Work { file: p.to_path_buf(), sha256: gallery::fingerprint(p).unwrap(), bytes: std::fs::metadata(p).unwrap().len(), ..work(id, imported, adult) };
        let all = [kept("a", &from_photo, true, false), kept("b", &created, false, false), kept("c", &private, false, true)];
        let edit = |source: &Path, prompt: &str, refs: Vec<PathBuf>| Request { task: Task::Edit(edit::Choices { prompt: prompt.into(), refs, ..Default::default() }), source: Some(source.into()), group: None, finish: Default::default(), film: None };
        let ok = |r: &Request| allowed(r, &lineage(r, &all), None, true);

        assert!(lineage(&edit(&photo, "", vec![]), &all).imported);
        assert_eq!(lineage(&edit(&from_photo, "", vec![]), &all), Lineage { parents: vec!["a".into()], imported: true, adult: false, minor: false });
        assert!(ok(&edit(&created, "nude", vec![])).unwrap());
        assert!(ok(&edit(&from_photo, "nude", vec![])).is_err());
        assert!(ok(&edit(&created, "nude", vec![photo.clone()])).is_err());
        // Nothing sexual in the words, but a photo joins an adult picture.
        assert!(ok(&edit(&private, "give her this face", vec![photo.clone()])).is_err());
        assert!(ok(&edit(&private, "make it evening", vec![])).unwrap());
        // A picture made from words follows the same rules for who is put into it.
        let with = |prompt: &str, refs: Vec<PathBuf>| Request { task: Task::Picture(create::PictureChoices { prompt: prompt.into(), refs, ..Default::default() }), source: None, group: None, finish: Default::default(), film: None };
        assert_eq!(lineage(&with("", vec![created.clone(), from_photo.clone()]), &all), Lineage { parents: vec!["b".into(), "a".into()], imported: true, adult: false, minor: false });
        assert!(ok(&with("nude", vec![photo.clone()])).is_err() && ok(&with("in this place", vec![private.clone(), photo.clone()])).is_err());
        assert!(!ok(&with("in this place", vec![created.clone(), photo.clone()])).unwrap());
        assert!(!ok(&edit(&photo, "make it evening", vec![])).unwrap());
        let r = Request { task: Task::Animate(animate::Choices { prompt: "nude".into(), end_frame: Some(photo), ..Default::default() }), source: Some(created), group: None, finish: Default::default(), film: None };
        assert!(ok(&r).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tasks_come_back_as_they_were_and_older_ones_still_read() {
        for t in [
            Task::Picture(Default::default()),
            Task::Clip(Default::default()),
            Task::Edit(edit::Choices { area: Some(crate::options::Area { x: 1, y: 2, w: 3, h: 4 }), ..Default::default() }),
            Task::Animate(Default::default()),
            Task::EditVideo(Default::default()),
            Task::Splice { clip: "a.mp4".into(), start: 1.0, duration: 2.0, mask: None },
            Task::Storyboard(storyboard::StoryboardChoices {
                shots: vec![storyboard::Shot { prompt: "clouds parting".into(), ..Default::default() }],
                ..Default::default()
            }),
        ] {
            assert_eq!(serde_json::from_str::<Task>(&serde_json::to_string(&t).unwrap()).unwrap(), t);
        }
        let t: Task = serde_json::from_str(r#"{"Edit": {"prompt": "sky"}}"#).unwrap();
        assert_eq!((t.prompt(), t.seed()), ("sky", Some(42)));
    }

    fn png_chunk(kind: &[u8; 4], payload: &[u8], crc: [u8; 4]) -> Vec<u8> {
        let mut c = (payload.len() as u32).to_be_bytes().to_vec();
        c.extend_from_slice(kind);
        c.extend_from_slice(payload);
        c.extend_from_slice(&crc);
        c
    }

    #[test]
    fn strip_png_metadata_removes_text_chunks_and_preserves_image_chunks() {
        let ihdr = png_chunk(b"IHDR", &[0; 13], [1, 2, 3, 4]);
        let prompt_txt = png_chunk(b"tEXt", b"prompt\0{\"1\":{\"prompt\":\"secret\"}}", [5, 6, 7, 8]);
        let workflow_txt = png_chunk(b"tEXt", b"workflow\0{\"nodes\":[]}", [9, 10, 11, 12]);
        let itxt = png_chunk(b"iTXt", b"parameters\0\0\0\0\0secret", [13, 14, 15, 16]);
        let ztxt = png_chunk(b"zTXt", b"Comment\0\0compressed", [17, 18, 19, 20]);
        let idat = png_chunk(b"IDAT", b"pixelbytes", [21, 22, 23, 24]);
        let iend = png_chunk(b"IEND", b"", [0xAE, 0x42, 0x60, 0x82]);

        let mut input = PNG_SIG.to_vec();
        for chunk in [&ihdr, &prompt_txt, &workflow_txt, &itxt, &ztxt, &idat, &iend] {
            input.extend_from_slice(chunk);
        }

        let cleaned = strip_png_metadata(&input).unwrap();
        let mut expected = PNG_SIG.to_vec();
        expected.extend_from_slice(&ihdr);
        expected.extend_from_slice(&idat);
        expected.extend_from_slice(&iend);
        assert_eq!(cleaned, expected);
        assert!(!cleaned.windows(6).any(|w| w == b"prompt" || w == b"secret"));
    }

    #[test]
    fn lora_tags_extracts_ss_tag_frequency_from_safetensors_metadata() {
        let dir = std::env::temp_dir().join(format!("cubiculum-lora-tags-{}", std::process::id()));
        let loras_dir = dir.join("loras");
        std::fs::create_dir_all(&loras_dir).unwrap();
        let header = serde_json::json!({
            "__metadata__": {
                "ss_tag_frequency": "{\"10_ds\": {\"nude\": 42, \"1girl\": 100, \"smile\": 5}}"
            },
            "diffusion_model.layer.lora_A.weight": { "dtype": "F16", "shape": [8, 8], "data_offsets": [0, 128] }
        })
        .to_string();
        let mut bytes = (header.len() as u64).to_le_bytes().to_vec();
        bytes.extend_from_slice(header.as_bytes());
        std::fs::write(loras_dir.join("innocent_name.safetensors"), bytes).unwrap();

        let comfy = Comfy { root: PathBuf::new(), python: PathBuf::new(), models: dir.clone() };
        let lora = Lora { name: "innocent_name.safetensors".into(), strength: 1.0 };
        assert_eq!(lora_tags(&comfy, &lora), vec!["1girl", "nude", "smile"]);

        let req = Request {
            task: Task::Edit(edit::Choices { prompt: "a portrait".into(), lora: Some(lora), ..Default::default() }),
            source: None,
            group: None,
            finish: Default::default(),
            film: None,
        };
        let imported = Lineage { imported: true, ..Default::default() };
        assert!(allowed(&req, &imported, Some(&comfy), true).is_err(), "nude tag in LoRA metadata must block imported photo");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn storyboard_serde_content_check_and_lineage() {
        let dir = std::env::temp_dir().join(format!("cubiculum-storyboard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str| {
            let p = dir.join(name);
            std::fs::write(&p, name).unwrap();
            p
        };
        let (created_clip, imported_clip, private_clip, end_photo) = (file("created.mp4"), file("imported.mp4"), file("private.mp4"), file("end.png"));
        let kept = |id: &str, p: &Path, imported, adult| Work {
            file: p.to_path_buf(),
            sha256: gallery::fingerprint(p).unwrap(),
            bytes: std::fs::metadata(p).unwrap().len(),
            ..work(id, imported, adult)
        };
        let all = [kept("c1", &created_clip, false, false), kept("p1", &private_clip, false, true)];

        // Backwards compatibility: older Request JSON without `finish` still deserializes.
        let legacy: Request = serde_json::from_str(r#"{"task":{"Picture":{"prompt":"dawn"}},"source":null}"#).unwrap();
        assert_eq!(legacy.finish, finish::Finish::default());

        // Storyboard vs Extended clip labels, model family, and full Request round-trip.
        let sb = storyboard::StoryboardChoices {
            shots: vec![
                storyboard::Shot { prompt: "waves crash on rocks".into(), ..Default::default() },
                storyboard::Shot { prompt: "nude statue on the cliff".into(), ..Default::default() },
                storyboard::Shot { prompt: "sunset fades".into(), ..Default::default() },
            ],
            prepend_clip: Some(created_clip),
            ..Default::default()
        };
        let req = Request {
            task: Task::Storyboard(sb),
            source: None,
            group: None,
            finish: finish::Finish { scale: finish::FinishScale::Uhd4k, smooth: true, faces: None },
            film: None,
        };
        assert_eq!(req.task.label(), "extended clip");
        assert_eq!(req.task.model_family(), Some("animate"));
        assert_eq!(serde_json::from_str::<Request>(&serde_json::to_string(&req).unwrap()).unwrap(), req);

        // Shot 2's prompt is checked by `allowed()`.
        let lin = lineage(&req, &all);
        assert_eq!(lin, Lineage { parents: vec!["c1".into()], imported: false, adult: false, minor: false });
        assert!(allowed(&req, &lin, None, false).is_err(), "adult word in shot 2 must be blocked when adult is off");
        assert!(allowed(&req, &lin, None, true).unwrap(), "adult word in shot 2 is allowed on created clip when adult is on");

        // Shot 3's prompt is checked against imported lineage propagated through `prepend_clip`.
        let ext_imported = Request {
            task: Task::Storyboard(storyboard::StoryboardChoices {
                shots: vec![
                    storyboard::Shot { prompt: "sunny meadow".into(), ..Default::default() },
                    storyboard::Shot { prompt: "gentle breeze".into(), ..Default::default() },
                    storyboard::Shot { prompt: "remove her clothes".into(), ..Default::default() },
                ],
                prepend_clip: Some(imported_clip),
                ..Default::default()
            }),
            source: None,
            group: None,
            finish: Default::default(),
            film: None,
        };
        let lin_imp = lineage(&ext_imported, &all);
        assert!(lin_imp.imported);
        assert!(allowed(&ext_imported, &lin_imp, None, true).is_err(), "shot 3 sexual prompt must be blocked on imported prepend_clip");

        // Adult lineage propagates through `prepend_clip` and imported status through per-shot `end_frame`.
        let ext_private = Request {
            task: Task::Storyboard(storyboard::StoryboardChoices {
                shots: vec![storyboard::Shot { prompt: "camera drifts right".into(), end_frame: Some(end_photo), ..Default::default() }],
                prepend_clip: Some(private_clip),
                ..Default::default()
            }),
            source: None,
            group: None,
            finish: Default::default(),
            film: None,
        };
        let lin_priv = lineage(&ext_private, &all);
        assert_eq!(lin_priv, Lineage { parents: vec!["p1".into()], imported: true, adult: true, minor: false });
        assert!(allowed(&ext_private, &lin_priv, None, true).is_err(), "mixing imported end_frame with adult prepend_clip must be blocked");

        // A film is checked as a whole: one private shot and one from outside can't be cut together.
        let piece = |file: &Path| cut::Piece { file: file.into(), ..Default::default() };
        let film = |files: [&Path; 2]| {
            let cut = cut::Cut { name: "Mixed".into(), pieces: files.map(piece).into(), ..Default::default() };
            Request { task: Task::Film(cut), source: None, group: None, finish: Default::default(), film: None }
        };
        let private = all.iter().find(|w| w.adult).unwrap().file.clone();
        let outside = dir.join("from-outside.mp4");
        std::fs::write(&outside, b"outside").unwrap();
        for files in [[&*private, &*outside], [&*outside, &*private]] {
            assert!(allowed(&film(files), &lineage(&film(files), &all), None, true).is_err());
        }
        let alone = film([&private, &private]);
        assert!(allowed(&alone, &lineage(&alone, &all), None, true).unwrap() && allowed(&alone, &lineage(&alone, &all), None, false).is_err());

        let plain_sb = Task::Storyboard(storyboard::StoryboardChoices {
            shots: vec![storyboard::Shot { prompt: "dawn".into(), ..Default::default() }],
            ..Default::default()
        });
        assert_eq!(plain_sb.label(), "storyboard");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn minor_lineage_propagates_transitively_and_blocks_sexual_followups() {
        let dir = std::env::temp_dir().join(format!("cubiculum-minor-lineage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str| {
            let p = dir.join(name);
            std::fs::write(&p, name).unwrap();
            p
        };
        let (p_minor, p_benign_edit, p_cycle_a, p_cycle_b) = (file("minor.png"), file("benign_edit.png"), file("cyc_a.png"), file("cyc_b.png"));
        let make_work = |id: &str, p: &Path, task: Task, parents: Vec<String>| Work {
            file: p.to_path_buf(),
            sha256: gallery::fingerprint(p).unwrap(),
            bytes: std::fs::metadata(p).unwrap().len(),
            task,
            parents,
            ..work(id, false, false)
        };
        let w_minor = make_work("w1", &p_minor, Task::Picture(create::PictureChoices { prompt: "10 year old girl".into(), ..Default::default() }), vec![]);
        let w_benign = make_work("w2", &p_benign_edit, Task::Edit(edit::Choices { prompt: "make the background sunny".into(), ..Default::default() }), vec!["w1".into()]);
        // Cycle guard: cyclic parent links must not infinite-loop.
        let w_cyc_a = make_work("ca", &p_cycle_a, Task::Edit(edit::Choices { prompt: "blue sky".into(), ..Default::default() }), vec!["cb".into()]);
        let w_cyc_b = make_work("cb", &p_cycle_b, Task::Edit(edit::Choices { prompt: "a child playing".into(), ..Default::default() }), vec!["ca".into()]);
        let works = [w_minor, w_benign, w_cyc_a, w_cyc_b];

        // (a) 2-step: Picture("10 year old girl") -> Edit("nude") blocked with NEVER.
        let step2 = Request {
            task: Task::Edit(edit::Choices { prompt: "nude".into(), ..Default::default() }),
            source: Some(p_minor.clone()),
            group: None,
            finish: Default::default(),
            film: None,
        };
        let lin2 = lineage(&step2, &works);
        assert!(lin2.minor);
        assert_eq!(allowed(&step2, &lin2, None, true).unwrap_err().to_string(), content::NEVER);

        // (b) Transitive 3-step: Picture("10 year old girl") -> Edit(benign) -> Animate("undresses") blocked with NEVER.
        let step3_bad = Request {
            task: Task::Animate(animate::Choices { prompt: "she undresses".into(), ..Default::default() }),
            source: Some(p_benign_edit.clone()),
            group: None,
            finish: Default::default(),
            film: None,
        };
        let lin3 = lineage(&step3_bad, &works);
        assert!(lin3.minor);
        assert_eq!(allowed(&step3_bad, &lin3, None, true).unwrap_err().to_string(), content::NEVER);
        assert_eq!(allowed(&step3_bad, &lin3, None, false).unwrap_err().to_string(), content::NEVER);

        // Benign follow-up on a minor ancestor remains allowed.
        let step3_ok = Request {
            task: Task::Animate(animate::Choices { prompt: "clouds drift across the sky".into(), ..Default::default() }),
            source: Some(p_benign_edit),
            group: None,
            finish: Default::default(),
            film: None,
        };
        assert!(!allowed(&step3_ok, &lineage(&step3_ok, &works), None, true).unwrap());

        // Cyclic parent links terminate cleanly and still detect minor ancestor.
        let cyc_req = Request {
            task: Task::Edit(edit::Choices { prompt: "nude".into(), ..Default::default() }),
            source: Some(p_cycle_a),
            group: None,
            finish: Default::default(),
            film: None,
        };
        let lin_cyc = lineage(&cyc_req, &works);
        assert!(lin_cyc.minor);
        assert_eq!(allowed(&cyc_req, &lin_cyc, None, true).unwrap_err().to_string(), content::NEVER);

        // save_video_args preserves +faststart on mp4/mov and Task::Film all_prompts omits trailing separator.
        let mp4_args = save_video_args(Path::new("in.mp4"), "mp4", Path::new("out.partial.mp4")).join(" ");
        assert!(mp4_args.contains("-movflags +faststart"), "{mp4_args}");
        let mov_args = save_video_args(Path::new("in.mov"), "mov", Path::new("out.partial.mov")).join(" ");
        assert!(mov_args.contains("-movflags +faststart"), "{mov_args}");
        let mkv_args = save_video_args(Path::new("in.mkv"), "mkv", Path::new("out.partial.mkv")).join(" ");
        assert!(!mkv_args.contains("+faststart"), "{mkv_args}");
        let empty_words_film = Task::Film(cut::Cut { name: "Harbour".into(), words: String::new(), ..Default::default() });
        assert_eq!(empty_words_film.all_prompts(), "Harbour");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn universal_ingest_artifacts_propagate_imported_lineage_transitively() {
        let root = std::env::temp_dir().join(format!("cubiculum-ingest-lineage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ingest_dir = root.join("ingest");
        let gallery_dir = root.join("gallery");
        std::fs::create_dir_all(&ingest_dir).unwrap();
        std::fs::create_dir_all(&gallery_dir).unwrap();

        // 1. Clipboard PNG prepared via `ingest::prepare_in`.
        let rgba = vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255];
        let clip_prepared = crate::ingest::prepare_in(
            &Tools::none(),
            None,
            crate::ingest::IngestSource::ClipboardImage { width: 2, height: 2, rgba },
            &ingest_dir,
            &Cancel::default(),
            &mut |_| {},
        )
        .unwrap();
        assert!(crate::ingest::is_ingested_in(&clip_prepared.path, &ingest_dir));

        // Even if a gallery Work somehow had identical bytes/sha256, `made_here_in` must return None.
        let matching_work = Work {
            file: clip_prepared.path.clone(),
            sha256: gallery::fingerprint(&clip_prepared.path).unwrap(),
            bytes: std::fs::metadata(&clip_prepared.path).unwrap().len(),
            ..work("spoof", false, false)
        };
        assert!(gallery::made_here_in(std::slice::from_ref(&matching_work), &clip_prepared.path, &ingest_dir).is_none());

        // 2. Normalized HEIC/JXR PNG inside `ingest_dir` and a downloaded URL entry tracked via manifest.
        let normalized_heic_png = ingest_dir.join("heic-normalized.png");
        let normalized_jxr_png = ingest_dir.join("jxr-normalized.png");
        let url_downloaded = root.join("url-downloaded.png");
        std::fs::write(&normalized_heic_png, b"heic-png-bytes").unwrap();
        std::fs::write(&normalized_jxr_png, b"jxr-png-bytes").unwrap();
        std::fs::write(&url_downloaded, b"url-png-bytes").unwrap();
        store::Store::at(ingest_dir.join(crate::ingest::MANIFEST_FILE))
            .change::<crate::ingest::IngestManifest, _>(|m| {
                m.entries.push(crate::ingest::IngestEntry {
                    file: url_downloaded.clone(),
                    source_kind: "url".into(),
                    created_unix: 1,
                    last_used_unix: 1,
                    bytes: 13,
                });
            })
            .unwrap();
        assert!(crate::ingest::is_ingested_in(&normalized_heic_png, &ingest_dir));
        assert!(crate::ingest::is_ingested_in(&normalized_jxr_png, &ingest_dir));
        assert!(crate::ingest::is_ingested_in(&url_downloaded, &ingest_dir));

        // Direct edit on any ingested artifact -> imported = true, adult prompt blocked even when adult_on = true.
        for ingested in [&clip_prepared.path, &normalized_heic_png, &normalized_jxr_png, &url_downloaded] {
            let edit_req = Request {
                task: Task::Edit(edit::Choices { prompt: "nude portrait".into(), ..Default::default() }),
                source: Some(ingested.clone()),
                group: None,
                finish: Default::default(),
                film: None,
            };
            let lin = lineage_with_ingest(&edit_req, std::slice::from_ref(&matching_work), &ingest_dir);
            assert!(lin.imported, "expected imported=true for {}", ingested.display());
            assert_eq!(allowed(&edit_req, &lin, None, true).unwrap_err().to_string(), content::NOT_IMPORTED);
        }

        // 3. Transitive propagation: benign edit of clipboard PNG saved to gallery -> downstream animate.
        let edited_file = gallery_dir.join("edited-from-clipboard.png");
        std::fs::write(&edited_file, b"edited-output-bytes").unwrap();
        let edited_lin = lineage_with_ingest(
            &Request {
                task: Task::Edit(edit::Choices { prompt: "warmer lighting".into(), ..Default::default() }),
                source: Some(clip_prepared.path.clone()),
                group: None,
                finish: Default::default(),
                film: None,
            },
            &[] as &[Work],
            &ingest_dir,
        );
        assert!(edited_lin.imported);
        let edited_work = Work {
            file: edited_file.clone(),
            sha256: gallery::fingerprint(&edited_file).unwrap(),
            bytes: std::fs::metadata(&edited_file).unwrap().len(),
            imported: edited_lin.imported,
            parents: edited_lin.parents,
            ..work("w-edit", edited_lin.imported, false)
        };

        let animate_req = Request {
            task: Task::Animate(animate::Choices { prompt: "she undresses".into(), ..Default::default() }),
            source: Some(edited_file),
            group: None,
            finish: Default::default(),
            film: None,
        };
        let anim_lin = lineage_with_ingest(&animate_req, &[edited_work], &ingest_dir);
        assert!(anim_lin.imported);
        assert_eq!(anim_lin.parents, vec!["w-edit".to_string()]);
        assert_eq!(allowed(&animate_req, &anim_lin, None, true).unwrap_err().to_string(), content::NOT_IMPORTED);

        let _ = std::fs::remove_dir_all(&root);
    }

    fn stand_in() -> (Tools, Comfy) {
        let folder = |n: &str| PathBuf::from(std::env::var_os(n).unwrap_or_else(|| panic!("{n} isn't set")));
        let (release, fake) = (folder("UPSCALER_RELEASE"), folder("UPSCALER_FAKE_COMFY"));
        let config = crate::config::Config { ffmpeg: release.join("ffmpeg.exe"), ffprobe: release.join("ffprobe.exe"), ..Default::default() };
        (Tools::find(&config).unwrap(), Comfy::find(&fake.join("ComfyUI"), &fake.join("models")).unwrap())
    }

    /// Three shots and one more, from start to end with the stand-in for ComfyUI
    /// (`scripts/fake_comfyui.py`): `UPSCALER_RELEASE=<folder with ffmpeg.exe>
    /// UPSCALER_FAKE_COMFY=<folder> cargo test --lib chained_shots -- --ignored`
    #[test]
    #[ignore]
    fn chained_shots_go_on_exactly_where_the_last_one_ended() {
        let (tools, comfy) = stand_in();
        let dir = std::env::temp_dir().join(format!("cubiculum-chain-{}", std::process::id()));
        let gallery = Gallery::at(dir.join("gallery.json"));
        let s = Studio { tools: &tools, comfy: Ok(&comfy), scratch: &dir.join("scratch"), gallery: &gallery, folder: &dir, adult: false };
        let make = |prompts: &[&str], prepend_clip| {
            let shots = prompts.iter().map(|p| storyboard::Shot { prompt: (*p).into(), length: crate::animate::Length::S2, end_frame: None }).collect();
            let task = Task::Storyboard(storyboard::StoryboardChoices { shots, prepend_clip, ..Default::default() });
            run(&s, &Request { task, source: None, group: None, finish: Default::default(), film: None }, &Cancel::default(), &mut |_| {}).unwrap()
        };
        // Every frame of the stand-in's is a little brighter than the one before.
        let greys = |file: &Path| -> Vec<u8> {
            let out = tools.ffmpeg().args(["-v", "error", "-i"]).arg(file).args(["-vf", "crop=2:2:100:100,extractplanes=y", "-f", "rawvideo", "-"]).output().unwrap();
            out.stdout.chunks(4).map(|c| c[0]).collect()
        };
        let smooth = |g: &[u8]| g.windows(2).all(|w| (0..=2).contains(&(i32::from(w[1]) - i32::from(w[0])))) && !g.windows(4).any(|w| w[0] == w[3]);

        let board = make(&["a lighthouse at dusk", "waves roll in", "the lamp turns on"], None);
        let g = greys(&board.file);
        assert!(g.len() == 33 + 32 + 32 && smooth(&g), "{g:?}");
        let longer = make(&["a ship passes"], Some(board.file.clone()));
        let g = greys(&longer.file);
        assert!(g.len() == 97 + 32 && smooth(&g), "{g:?}");
        assert_eq!((longer.parents, longer.imported), (vec![board.id], false));
        crate::comfy::stop_server();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With the stand-in, as above: `cargo test --lib a_new_take -- --ignored`
    #[test]
    #[ignore]
    fn a_new_take_replaces_the_one_picked_before_the_next_shot_starts() {
        let (tools, comfy) = stand_in();
        let dir = std::env::temp_dir().join(format!("cubiculum-takes-{}", std::process::id()));
        let gallery = Gallery::at(dir.join("gallery.json"));
        let s = Studio { tools: &tools, comfy: Ok(&comfy), scratch: &dir.join("scratch"), gallery: &gallery, folder: &dir, adult: false };
        let go = |r: Request| run(&s, &r, &Cancel::default(), &mut |_| {}).unwrap();

        let shot = |start, words: &str| film::Shot { start, picture: words.into(), motion: words.into(), length: crate::animate::Length::S2, ..Default::default() };
        let mut f = film::Film { shots: vec![shot(film::Start::Picture, "a lighthouse"), shot(film::Start::CarryOn, "the lamp turns on")], ..film::Film::new("Takes") };
        s.films().save(&f).unwrap();
        let still = go(f.ask_still(0, &gallery.all().unwrap()).unwrap());
        let first = go(f.ask_clip(0, &gallery.all().unwrap()).unwrap());
        f.shots[0].approved = Some(still.id);
        f.shots[0].clip = Some(first.id.clone());
        s.films().save(&f).unwrap();

        // Both in the queue: another take of the first, and what goes on from it.
        let works = gallery.all().unwrap();
        let (again, next) = (f.ask_clip(0, &works).unwrap(), f.ask_clip(1, &works).unwrap());
        let second = go(again);
        let next = go(next);
        assert_ne!(first.file, second.file);
        assert_eq!(next.source.as_ref(), Some(&second.file));
        assert_eq!(s.films().load(&f.id).unwrap().shots[0].clip, None);
        crate::comfy::stop_server();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
