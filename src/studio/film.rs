//! A film: its shots in order, and what each of them is made from.
//!
//! A shot starts from a picture of its own (a real cut), carries on from where the one before
//! ended, or is a clip of the user's. Pictures and clips are ordinary works in the gallery. They
//! say which shot they were made for ([`Spot`]), so a film only remembers which take was picked,
//! and nothing is lost when a job finishes while the film isn't open.
//!
//! Nothing here is made or thrown away on its own: when a shot no longer fits what it was made
//! from, it says so ([`Fit`]) and waits for the user.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::content;
use super::cut::{Cut, Piece, left_of};
use super::gallery::Work;
use super::store::Store;
use super::storyboard::StoryboardChoices;
use super::{Request, Task};
use crate::animate::{self, Length, Resolution};
use crate::comfy::Lora;
use crate::create::{PictureChoices, Shape};
use crate::edit;
use crate::look::Look;
use crate::options::Codec;

/// Enough for a few minutes; each takes a while to make.
pub const MAX_SHOTS: usize = 100;
/// Maximum number of approved reference stills stored per cast member.
pub const MAX_CAST_REFS: usize = 3;
/// Maximum number of cast reference stills injected into a single shot still request
/// (stays inside `QwenImage21Cache`'s GPU prefix cache optimal 1..=4 budget).
pub const MAX_INJECTED_REFS: usize = 4;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CastKind {
    #[default]
    Character,
    Location,
    Prop,
}

impl CastKind {
    pub const ALL: [CastKind; 3] = [CastKind::Character, CastKind::Location, CastKind::Prop];

    pub fn label(self) -> &'static str {
        match self {
            CastKind::Character => "Character",
            CastKind::Location => "Location",
            CastKind::Prop => "Prop",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CastMember {
    pub id: String,
    pub name: String,
    pub kind: CastKind,
    /// 1..=3 approved gallery/reference stills.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<PathBuf>,
    /// Optional wardrobe/lighting descriptor appended when active.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub notes: String,
}

impl Default for CastMember {
    fn default() -> Self {
        Self {
            id: crate::library::new_key(),
            name: String::new(),
            kind: CastKind::Character,
            refs: Vec::new(),
            notes: String::new(),
        }
    }
}

/// The film and the shot something was made for. No shot: the film itself.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Spot {
    pub film: String,
    #[serde(default)]
    pub shot: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Start {
    /// From a picture of its own.
    #[default]
    Picture,
    /// From the last frame of the shot before.
    CarryOn,
    /// A clip of the user's, or one from the gallery.
    Own,
}

impl Start {
    pub fn as_str(self) -> &'static str {
        match self {
            Start::Picture => "picture",
            Start::CarryOn => "carry_on",
            Start::Own => "own",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shot {
    pub id: String,
    pub start: Start,
    /// What its picture shows.
    pub picture: String,
    /// What happens in it.
    pub motion: String,
    pub length: Length,
    /// The picture that was picked. None is the latest one made for this shot.
    pub still: Option<String>,
    /// The picture the user said yes to. Another one needs another yes.
    pub approved: Option<String>,
    /// The clip that was picked. None is the latest.
    pub clip: Option<String>,
    pub own: Option<PathBuf>,
    /// How long that is.
    pub own_seconds: Option<f64>,
    /// Seconds cut off at its start and its end.
    pub off_start: f64,
    pub off_end: f64,
    /// Cut off what sticks out of the film's shape instead of black bars.
    pub fill: bool,
    /// Leave its colours alone.
    pub own_colours: bool,
    /// Explicitly bound cast member ids for this shot (combined with auto-detected mentions).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cast_ids: Vec<String>,
}

impl Shot {
    /// Clamps `off_start` and `off_end` into non-negative bounds leaving at least 0.2 s when `length` is known.
    pub fn clamp_trims(&mut self, length: Option<f64>) {
        self.off_start = self.off_start.max(0.0);
        self.off_end = self.off_end.max(0.0);
        if let Some(len) = length.filter(|l| l.is_finite() && *l > 0.0) {
            let keep = (len - 0.2).max(0.0);
            if self.off_start + self.off_end > keep {
                self.off_start = self.off_start.min(keep);
                self.off_end = (keep - self.off_start).max(0.0);
            }
        }
    }
}

impl Default for Shot {
    fn default() -> Self {
        Self {
            id: crate::library::new_key(),
            start: Start::Picture,
            picture: String::new(),
            motion: String::new(),
            length: Length::default(),
            still: None,
            approved: None,
            clip: None,
            own: None,
            own_seconds: None,
            off_start: 0.0,
            off_end: 0.0,
            fill: false,
            own_colours: false,
            cast_ids: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Film {
    pub id: String,
    pub name: String,
    pub made_unix: u64,
    pub shape: Shape,
    pub resolution: Resolution,
    pub quality: animate::Quality,
    pub picture_quality: edit::Quality,
    /// Frames a second. None is what its clips have.
    pub rate: Option<u32>,
    /// Added to what every picture shows: the light, the style, the time.
    pub style: String,
    pub negative: String,
    pub picture_lora: Option<Lora>,
    pub clip_lora: Option<Lora>,
    pub look: Look,
    /// The shot whose colours the others follow.
    pub match_to: Option<String>,
    /// The format for editing programs it is exported in. None is an MP4.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<Codec>,
    /// Reusable characters, locations, and props shared across shots for visual continuity.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cast: Vec<CastMember>,
    pub shots: Vec<Shot>,
    /// Its words are adult, and were written with that turned on. See [`Film::mark_private`].
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub private: bool,
}

impl Default for Film {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            made_unix: 0,
            shape: Shape::Wide,
            resolution: Resolution::default(),
            quality: animate::Quality::default(),
            picture_quality: edit::Quality::default(),
            rate: None,
            style: String::new(),
            negative: animate::DEFAULT_NEGATIVE.into(),
            picture_lora: None,
            clip_lora: None,
            look: Look::default(),
            match_to: None,
            format: None,
            cast: Vec::new(),
            shots: Vec::new(),
            private: false,
        }
    }
}

/// How a picture or clip stands to what its shot asks for now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    /// There is none yet.
    Missing,
    Good,
    /// Made with other words or settings than the shot has now.
    Changed,
    /// What it was made from is another one now. It no longer joins up.
    OutOfDate,
}

impl Fit {
    pub fn as_str(self) -> &'static str {
        match self {
            Fit::Missing => "missing",
            Fit::Good => "good",
            Fit::Changed => "changed",
            Fit::OutOfDate => "out_of_date",
        }
    }
}

/// Two moments that are the same to within half a frame.
fn same_moment(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.03
}

impl Film {
    pub fn new(name: &str) -> Self {
        Self {
            id: crate::library::new_key(),
            name: name.trim().to_string(),
            made_unix: SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
            shots: vec![Shot::default()],
            ..Self::default()
        }
    }

    /// The same story as a storyboard, with each of its shots to be made and changed on its own.
    pub fn from_storyboard(name: &str, c: &StoryboardChoices) -> Self {
        let own = c.prepend_clip.clone().map(|p| Shot { start: Start::Own, own: Some(p), ..Shot::default() });
        let shots = c.shots.iter().enumerate().map(|(n, s)| Shot {
            start: if n == 0 && own.is_none() { Start::Picture } else { Start::CarryOn },
            picture: if n == 0 && own.is_none() { s.prompt.clone() } else { String::new() },
            motion: s.prompt.clone(),
            length: s.length,
            ..Shot::default()
        });
        let shots = own.clone().into_iter().chain(shots).collect();
        Self { shape: c.shape, resolution: c.resolution, quality: c.quality, negative: c.negative_prompt.clone(), clip_lora: c.lora.clone(), shots, ..Self::new(name) }
    }

    pub fn at(&self, shot: &str) -> Option<usize> {
        self.shots.iter().position(|s| s.id == shot)
    }

    pub fn spot(&self, shot: usize) -> Spot {
        Spot { film: self.id.clone(), shot: self.shots.get(shot).map(|s| s.id.clone()).unwrap_or_default() }
    }

    /// The first shot has nothing to carry on from.
    pub fn start(&self, shot: usize) -> Start {
        match self.shots[shot].start {
            Start::CarryOn if shot == 0 => Start::Picture,
            s => s,
        }
    }

    /// The pictures or clips made for a shot, oldest first.
    pub fn takes<'a, W: AsRef<Work>>(&self, shot: usize, clips: bool, works: &'a [W]) -> Vec<&'a Work> {
        let spot = self.spot(shot);
        works.iter().map(AsRef::as_ref).filter(|w| w.is_clip() == clips && w.film.as_ref() == Some(&spot)).collect()
    }

    /// Shows a new take, whichever was picked before, and resets clip trims for a new clip take.
    pub fn show_take(&mut self, w: &Work) {
        let Some(spot) = w.film.as_ref().filter(|s| s.film == self.id) else { return };
        let Some(n) = self.at(&spot.shot) else { return };
        if w.is_clip() {
            self.shots[n].clip = None;
            self.shots[n].off_start = 0.0;
            self.shots[n].off_end = 0.0;
        } else {
            self.shots[n].still = None;
        }
    }

    fn picked<'a, W: AsRef<Work>>(&self, shot: usize, clips: bool, works: &'a [W]) -> Option<&'a Work> {
        let s = &self.shots[shot];
        let wanted = if clips { &s.clip } else { &s.still };
        // One that was deleted leaves the latest of the others.
        wanted.as_ref().and_then(|id| works.iter().map(AsRef::as_ref).find(|w| w.id == *id && w.is_clip() == clips)).or_else(|| self.takes(shot, clips, works).pop())
    }

    /// The picture a shot starts from.
    pub fn still<'a, W: AsRef<Work>>(&self, shot: usize, works: &'a [W]) -> Option<&'a Work> {
        (self.start(shot) == Start::Picture).then(|| self.picked(shot, false, works)).flatten()
    }

    /// The clip a shot shows. The user's own ones are files, see [`Film::file`].
    pub fn clip<'a, W: AsRef<Work>>(&self, shot: usize, works: &'a [W]) -> Option<&'a Work> {
        (self.start(shot) != Start::Own).then(|| self.picked(shot, true, works)).flatten()
    }

    /// The file a shot shows, and how long it is when that is known.
    pub fn file<W: AsRef<Work>>(&self, shot: usize, works: &[W]) -> Option<(PathBuf, Option<f64>)> {
        match self.start(shot) {
            Start::Own => Some((self.shots[shot].own.clone()?, self.shots[shot].own_seconds)),
            _ => self.clip(shot, works).map(|w| (w.file.clone(), w.seconds)),
        }
    }

    pub fn is_approved<W: AsRef<Work>>(&self, shot: usize, works: &[W]) -> bool {
        self.still(shot, works).is_some_and(|w| self.shots[shot].approved.as_deref() == Some(w.id.as_str()))
    }

    /// Where in the shot before this one carries on. None is its very end.
    fn from<W: AsRef<Work>>(&self, shot: usize, works: &[W]) -> Option<f64> {
        let before = self.shots.get(shot.checked_sub(1)?)?;
        let length = self.file(shot - 1, works)?.1?;
        (before.off_end > 0.0).then_some((length - before.off_end).max(0.0))
    }

    /// Adds a new reusable character, location, or prop to the film and returns its id.
    pub fn add_cast(&mut self, name: &str, kind: CastKind) -> String {
        let member = CastMember {
            id: crate::library::new_key(),
            name: name.trim().to_string(),
            kind,
            refs: Vec::new(),
            notes: String::new(),
        };
        let id = member.id.clone();
        self.cast.push(member);
        id
    }

    /// Removes a cast member from the film and prunes its id from every shot.
    pub fn remove_cast(&mut self, id: &str) {
        self.cast.retain(|m| m.id != id);
        for shot in &mut self.shots {
            shot.cast_ids.retain(|cid| cid != id);
        }
    }

    /// Scans `shot.picture` for case-insensitive `@Name` or whole-word `member.name` matches
    /// (for non-empty trimmed names of length >= 2), returned in deterministic `self.cast` order.
    pub fn detected_cast_ids(&self, shot_index: usize) -> Vec<String> {
        let Some(shot) = self.shots.get(shot_index) else { return Vec::new() };
        self.cast
            .iter()
            .filter(|m| contains_cast_mention(&shot.picture, &m.name))
            .map(|m| m.id.clone())
            .collect()
    }

    /// Union of explicit `shot.cast_ids` and auto-detected cast mentions, in deterministic
    /// `self.cast` order so consecutive shots sharing cast hit `QwenImage21Cache`.
    pub fn active_cast(&self, shot_index: usize) -> Vec<&CastMember> {
        let Some(shot) = self.shots.get(shot_index) else { return Vec::new() };
        let detected = self.detected_cast_ids(shot_index);
        self.cast
            .iter()
            .filter(|m| shot.cast_ids.iter().any(|id| id == &m.id) || detected.iter().any(|id| id == &m.id))
            .collect()
    }

    /// Collects deduplicated existing reference stills from [`Film::active_cast`] capped at
    /// [`MAX_INJECTED_REFS`] (4), taking each active member's primary ref first and then
    /// secondary refs in deterministic `self.cast` order.
    pub fn shot_cast_refs(&self, shot_index: usize) -> Vec<PathBuf> {
        let active = self.active_cast(shot_index);
        let per_member: Vec<Vec<&PathBuf>> = active
            .iter()
            .map(|m| m.refs.iter().filter(|p| p.is_file()).take(MAX_CAST_REFS).collect())
            .collect();
        let mut out = Vec::with_capacity(MAX_INJECTED_REFS);
        for slot in 0..MAX_CAST_REFS {
            for refs in &per_member {
                if out.len() >= MAX_INJECTED_REFS {
                    return out;
                }
                if let Some(&path) = refs.get(slot)
                    && !out.contains(path)
                {
                    out.push(path.clone());
                }
            }
        }
        out
    }

    /// Combines `shot.picture` (with `@Name` mentions rewritten cleanly), active `CastMember.notes`,
    /// and `self.style` into the final still prompt.
    pub fn shot_still_prompt(&self, shot_index: usize) -> String {
        let Some(shot) = self.shots.get(shot_index) else { return String::new() };
        let active = self.active_cast(shot_index);
        let picture = strip_cast_at_mentions(&shot.picture, &active);
        let mut parts: Vec<String> = Vec::new();
        let pic_trimmed = picture.trim();
        if !pic_trimmed.is_empty() {
            parts.push(pic_trimmed.to_string());
        }
        for member in &active {
            let notes = member.notes.trim();
            if !notes.is_empty() {
                let name = member.name.trim();
                if name.is_empty() {
                    parts.push(notes.to_string());
                } else {
                    parts.push(format!("{name}: {notes}"));
                }
            }
        }
        let style = self.style.trim();
        if !style.is_empty() {
            parts.push(style.to_string());
        }
        parts.join(". ")
    }

    /// Checks the combined shot (`picture` + `motion` + `style` + `negative` + LoRAs + active
    /// cast notes and references, including the originating shot for `CarryOn` chains) against
    /// unconditional [`content::NEVER`] and imported-photo guardrails before generating even the
    /// still or clip.
    fn check_shot_safety<W: AsRef<Work>>(&self, shot: usize, works: &[W]) -> Result<()> {
        self.check_shot_safety_with_adult(shot, works, true)
    }

    /// Like [`Self::check_shot_safety`], with explicit `adult_on` enforcement (LAN companion
    /// routes pass `adult_on = false` so adult generation is always rejected with HTTP 422).
    pub fn check_shot_safety_with_adult<W: AsRef<Work>>(&self, shot: usize, works: &[W], adult_on: bool) -> Result<()> {
        let mut parts = vec![self.style.clone()];
        let mut ref_files: Vec<PathBuf> = Vec::new();
        let mut cur = shot;
        loop {
            let s = &self.shots[cur];
            for member in self.active_cast(cur) {
                if !member.name.trim().is_empty() {
                    parts.push(member.name.clone());
                }
                if !member.notes.trim().is_empty() {
                    parts.push(member.notes.clone());
                }
                for path in &member.refs {
                    if !ref_files.contains(path) {
                        ref_files.push(path.clone());
                    }
                }
            }
            match self.start(cur) {
                Start::Picture => {
                    parts.push(s.picture.clone());
                    parts.push(s.motion.clone());
                    break;
                }
                Start::CarryOn => {
                    parts.push(s.motion.clone());
                    if cur == 0 {
                        break;
                    }
                    cur -= 1;
                }
                Start::Own => break,
            }
        }
        let lin = super::lineage_for_files(ref_files.iter().map(PathBuf::as_path), works);
        let combined = joined(parts.into_iter());
        for lora in [self.picture_lora.as_ref(), self.clip_lora.as_ref()] {
            let asked = content::Asked {
                prompt: &combined,
                negative: &self.negative,
                lora: lora.map(|l| (l.name.as_str(), &[][..])),
                imported: lin.imported,
                from_adult: lin.adult,
                from_minor: lin.minor,
            };
            if let Err(why) = content::check(&asked, adult_on) {
                bail!("{why}");
            }
        }
        Ok(())
    }

    fn picture_choices(&self, shot: usize) -> PictureChoices {
        PictureChoices {
            prompt: self.shot_still_prompt(shot),
            refs: self.shot_cast_refs(shot),
            shape: self.shape,
            quality: self.picture_quality,
            lora: self.picture_lora.clone(),
            ..Default::default()
        }
    }

    fn clip_choices<W: AsRef<Work>>(&self, shot: usize, works: &[W]) -> animate::Choices {
        let s = &self.shots[shot];
        animate::Choices {
            prompt: s.motion.trim().to_string(),
            negative_prompt: self.negative.clone(),
            length: s.length,
            resolution: self.resolution,
            quality: self.quality,
            lora: self.clip_lora.clone(),
            from: (self.start(shot) == Start::CarryOn).then(|| self.from(shot, works)).flatten(),
            ..Default::default()
        }
    }

    /// A seed none of the takes had.
    fn next_seed(&self, takes: &[&Work]) -> u64 {
        takes.iter().filter_map(|w| w.task.seed()).max().map_or(42, |s| s.wrapping_add(1))
    }

    /// Asks for a picture to start a shot from.
    pub fn ask_still<W: AsRef<Work>>(&self, shot: usize, works: &[W]) -> Result<Request> {
        if self.start(shot) != Start::Picture {
            bail!("Shot {} doesn't start from a picture.", shot + 1);
        }
        if self.shots[shot].picture.trim().is_empty() {
            bail!("Say what the picture of shot {} shows first.", shot + 1);
        }
        self.check_shot_safety(shot, works)?;
        let c = PictureChoices { seed: self.next_seed(&self.takes(shot, false, works)), ..self.picture_choices(shot) };
        Ok(Request { task: Task::Picture(c), source: None, group: None, finish: Default::default(), film: Some(self.spot(shot)) })
    }

    /// Asks for the clip of a shot. One that carries on gets its start from [`Film::resolve`] when
    /// its turn comes, as the shot before may still be in the queue ahead of it.
    pub fn ask_clip<W: AsRef<Work>>(&self, shot: usize, works: &[W]) -> Result<Request> {
        if self.shots[shot].motion.trim().is_empty() {
            bail!("Say what happens in shot {} first.", shot + 1);
        }
        let source = match self.start(shot) {
            Start::Own => bail!("Shot {} is a clip of your own.", shot + 1),
            Start::Picture => Some(self.still(shot, works).with_context(|| format!("Shot {} has no picture yet.", shot + 1))?.file.clone()),
            Start::CarryOn => None,
        };
        self.check_shot_safety(shot, works)?;
        let c = animate::Choices { seed: self.next_seed(&self.takes(shot, true, works)), from: None, ..self.clip_choices(shot, works) };
        Ok(Request { task: Task::Animate(c), source, group: None, finish: Default::default(), film: Some(self.spot(shot)) })
    }

    /// Fills in where a shot that carries on starts, just before it is made.
    pub fn resolve<W: AsRef<Work>>(&self, request: &mut Request, works: &[W]) -> Result<()> {
        let Request { task: Task::Animate(c), source: source @ None, film: Some(spot), .. } = request else { return Ok(()) };
        let shot = self.at(&spot.shot).context("This shot isn't in the film any more.")?;
        if self.start(shot) != Start::CarryOn {
            bail!("Shot {} no longer carries on from the one before. Ask for its clip again.", shot + 1);
        }
        let (file, _) = self.file(shot - 1, works).with_context(|| format!("Shot {} carries on from shot {shot}, which has no clip yet.", shot + 1))?;
        *source = Some(file);
        c.from = self.from(shot, works);
        Ok(())
    }

    pub fn still_fit<W: AsRef<Work>>(&self, shot: usize, works: &[W]) -> Fit {
        let Some(w) = self.still(shot, works) else { return Fit::Missing };
        match &w.task {
            Task::Picture(c)
                if w.film.as_ref() == Some(&self.spot(shot))
                    && (PictureChoices { seed: c.seed, model_override: c.model_override.clone(), ..self.picture_choices(shot) }) != *c =>
            {
                Fit::Changed
            }
            // Chosen from the gallery, or changed by hand since: the user knows why.
            _ => Fit::Good,
        }
    }

    pub fn clip_fit<W: AsRef<Work>>(&self, shot: usize, works: &[W]) -> Fit {
        let s = &self.shots[shot];
        if self.start(shot) == Start::Own {
            if !s.own.as_deref().is_some_and(Path::is_file) {
                return Fit::Missing;
            }
            if s.own_seconds.is_some_and(|length| left_of(length, s.off_start, s.off_end) < 0.1) {
                return Fit::OutOfDate;
            }
            return Fit::Good;
        }
        let Some(w) = self.clip(shot, works) else { return Fit::Missing };
        if w.seconds.is_some_and(|length| left_of(length, s.off_start, s.off_end) < 0.1) {
            return Fit::OutOfDate;
        }
        let Task::Animate(c) = &w.task else { return Fit::Good };
        let from = match self.start(shot) {
            Start::Picture => self.still(shot, works).map(|w| w.file.clone()),
            _ => self.file(shot - 1, works).map(|(f, _)| f),
        };
        let now = self.clip_choices(shot, works);
        let moved = match (c.from, now.from) {
            (Some(a), Some(b)) => !same_moment(a, b),
            (a, b) => a != b,
        };
        if from != w.source || moved {
            return Fit::OutOfDate;
        }
        if (animate::Choices { seed: c.seed, from: c.from, backend_id: c.backend_id.clone(), end_frame: c.end_frame.clone(), ..now }) == *c { Fit::Good } else { Fit::Changed }
    }

    /// The shots whose picture is still to be made.
    pub fn stills_to_make<W: AsRef<Work>>(&self, works: &[W]) -> Vec<usize> {
        (0..self.shots.len()).filter(|&n| self.start(n) == Start::Picture && self.still(n, works).is_none() && !self.shots[n].picture.trim().is_empty()).collect()
    }

    /// The shots whose clip can be made now: from a picture the user said yes to, or after one that
    /// is there or comes first. With `again` also those that no longer fit, and what follows them.
    pub fn clips_to_make<W: AsRef<Work>>(&self, works: &[W], again: bool) -> Vec<usize> {
        let mut out: Vec<usize> = Vec::new();
        for n in 0..self.shots.len() {
            let after = n > 0 && out.last() == Some(&(n - 1));
            let can = match self.start(n) {
                Start::Own => false,
                Start::Picture => self.is_approved(n, works),
                Start::CarryOn => after || self.file(n - 1, works).is_some(),
            };
            let wanted = match self.clip_fit(n, works) {
                Fit::Missing => true,
                Fit::OutOfDate => again,
                Fit::Good | Fit::Changed => again && after && self.start(n) == Start::CarryOn,
            };
            if can && wanted && !self.shots[n].motion.trim().is_empty() {
                out.push(n);
            }
        }
        out
    }

    /// How long a shot is in the film, as far as that is known.
    pub fn seconds<W: AsRef<Work>>(&self, shot: usize, works: &[W]) -> f64 {
        let s = &self.shots[shot];
        self.file(shot, works).and_then(|(_, length)| length).map_or(f64::from(s.length.seconds()), |l| left_of(l, s.off_start, s.off_end))
    }

    /// The film as it is now. While shots are missing it can only be a draft, with their pictures
    /// standing still for them.
    pub fn cut<W: AsRef<Work>>(&self, works: &[W], draft: bool) -> Result<Cut> {
        let mut pieces = Vec::new();
        let mut places = Vec::new();
        for (n, s) in self.shots.iter().enumerate() {
            let own = self.start(n) == Start::Own;
            let piece = match (self.file(n, works), self.still(n, works)) {
                (Some((file, _)), _) => Piece {
                    file,
                    off_start: s.off_start,
                    off_end: s.off_end,
                    follows: self.start(n) == Start::CarryOn && places.last() == n.checked_sub(1).as_ref() && self.clip_fit(n, works) != Fit::OutOfDate,
                    seconds: 0.0,
                    own,
                    fill: s.fill,
                    own_colours: s.own_colours,
                },
                (None, Some(still)) if draft => Piece { file: still.file.clone(), seconds: s.length.seconds().into(), fill: true, own_colours: s.own_colours, ..Piece::default() },
                (None, _) if draft => continue,
                (None, _) if own => bail!("Choose the clip of shot {} first.", n + 1),
                (None, _) => bail!("Shot {} has no clip yet.", n + 1),
            };
            pieces.push(piece);
            places.push(n);
        }
        if pieces.is_empty() {
            bail!("There is nothing to show yet: make a picture first.");
        }
        // What a shot asked for before it was changed to start another way isn't part of the film.
        let used = |(n, s): (usize, &'_ Shot)| match self.start(n) {
            Start::Picture => [s.picture.clone(), s.motion.clone()],
            Start::CarryOn => [String::new(), s.motion.clone()],
            Start::Own => Default::default(),
        };
        let cast_notes = self.shots.iter().enumerate().filter(|(n, _)| self.start(*n) != Start::Own).flat_map(|(n, _)| {
            self.active_cast(n).into_iter().map(|m| m.notes.clone())
        });
        let words = joined(self.shots.iter().enumerate().flat_map(used).chain(cast_notes).chain([self.style.clone()]));
        Ok(Cut {
            name: self.name.clone(),
            words,
            pieces,
            shape: self.shape,
            resolution: self.resolution,
            rate: self.rate,
            look: self.look.clone(),
            match_to: self.match_to.as_deref().and_then(|id| self.at(id)).and_then(|n| places.iter().position(|p| *p == n)),
            format: self.format,
        })
    }

    /// Remembers whether what is written in it is adult, for when that is turned off. Until it is
    /// on nothing is hidden: a harmless word taken for another would make the film disappear.
    pub fn mark_private(&mut self, adult_on: bool) {
        if adult_on {
            let words = joined(
                [&self.name, &self.style]
                    .into_iter()
                    .chain(self.cast.iter().flat_map(|c| [&c.name, &c.notes]))
                    .chain(self.shots.iter().flat_map(|s| [&s.picture, &s.motion]))
                    .cloned(),
            );
            self.private = [self.picture_lora.as_ref(), self.clip_lora.as_ref()].into_iter().any(|lora| {
                content::check(
                    &content::Asked {
                        prompt: &words,
                        negative: &self.negative,
                        lora: lora.map(|l| (l.name.as_str(), &[][..])),
                        ..Default::default()
                    },
                    true,
                ) != Ok(false)
            });
        }
    }

    /// Whether anything in it is private.
    pub fn is_adult<W: AsRef<Work>>(&self, works: &[W]) -> bool {
        if self.private {
            return true;
        }
        let used: Vec<&Path> = self.shots.iter().filter_map(|s| s.own.as_deref()).collect();
        let picked: Vec<&String> = self.shots.iter().flat_map(|s| [&s.still, &s.clip]).flatten().collect();
        works.iter().map(AsRef::as_ref).any(|w| w.adult && (w.film.as_ref().is_some_and(|s| s.film == self.id) || picked.contains(&&w.id) || used.contains(&w.file.as_path())))
    }

    /// Asks for the finished film.
    pub fn ask_film<W: AsRef<Work>>(&self, works: &[W], finish: super::finish::Finish) -> Result<Request> {
        Ok(Request { task: Task::Film(self.cut(works, false)?), source: None, group: None, finish, film: Some(Spot { film: self.id.clone(), shot: String::new() }) })
    }
}

fn joined(words: impl Iterator<Item = String>) -> String {
    words.map(|w| w.trim().to_string()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" · ")
}

fn strip_prefix_ci<'a>(rest: &'a str, name: &str) -> Option<&'a str> {
    let mut r_chars = rest.chars();
    for nc in name.chars() {
        let rc = r_chars.next()?;
        if !rc.to_lowercase().eq(nc.to_lowercase()) {
            return None;
        }
    }
    let tail = r_chars.as_str();
    if tail.chars().next().is_some_and(char::is_alphanumeric) {
        return None;
    }
    Some(tail)
}

fn contains_cast_mention(text: &str, name: &str) -> bool {
    let name = name.trim();
    if name.chars().count() < 2 {
        return false;
    }
    let mut prev: Option<char> = None;
    let mut prev_prev: Option<char> = None;
    for (idx, ch) in text.char_indices() {
        let boundary_ok = match prev {
            None => true,
            Some('@') => prev_prev.is_none_or(|c| !c.is_alphanumeric()),
            Some(c) => !c.is_alphanumeric(),
        };
        if boundary_ok && strip_prefix_ci(&text[idx..], name).is_some() {
            return true;
        }
        prev_prev = prev;
        prev = Some(ch);
    }
    false
}

fn strip_cast_at_mentions(text: &str, active: &[&CastMember]) -> String {
    let mut names: Vec<&str> = active
        .iter()
        .map(|m| m.name.trim())
        .filter(|n| n.chars().count() >= 2)
        .collect();
    if names.is_empty() || !text.contains('@') {
        return text.to_string();
    }
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    let mut prev: Option<char> = None;
    while pos < text.len() {
        let ch = text[pos..].chars().next().unwrap();
        if ch == '@' && prev.is_none_or(|c| !c.is_alphanumeric()) {
            let after_at = &text[pos + ch.len_utf8()..];
            if let Some((matched_name, tail)) = names.iter().find_map(|&n| strip_prefix_ci(after_at, n).map(|t| (n, t))) {
                out.push_str(matched_name);
                pos = text.len() - tail.len();
                prev = matched_name.chars().next_back();
                continue;
            }
        }
        out.push(ch);
        pos += ch.len_utf8();
        prev = Some(ch);
    }
    out
}

/// The user's films, one file each.
#[derive(Debug, Clone)]
pub struct Films {
    dir: PathBuf,
}

impl Films {
    pub fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn open() -> Option<Self> {
        super::data_dir().map(|d| Self::at(d.join("films")))
    }

    fn store(&self, id: &str) -> Result<Store> {
        // It comes from a file or a command line and becomes a path.
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            bail!("There is no such film.");
        }
        Ok(Store::at(self.dir.join(format!("{id}.json"))))
    }

    /// The ids of all films, the one changed last first.
    fn ids(&self) -> Vec<(SystemTime, String)> {
        let mut all: Vec<(SystemTime, String)> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.file_name().to_string_lossy().strip_suffix(".json")?.to_string())))
            .filter(|(_, id)| self.store(id).is_ok())
            .collect();
        all.sort_by(|a, b| b.cmp(a));
        all
    }

    /// Every film, the one changed last first, and what is wrong with those that can't be read.
    pub fn all(&self) -> (Vec<Film>, Vec<String>) {
        let (mut films, mut broken) = (Vec::new(), Vec::new());
        for (_, id) in self.ids() {
            match self.load(&id) {
                Ok(f) => films.push(f),
                Err(e) => broken.push(format!("{e:#}")),
            }
        }
        (films, broken)
    }

    pub fn load(&self, id: &str) -> Result<Film> {
        let film: Film = self.store(id)?.read()?;
        if film.id != id {
            bail!("There is no such film.");
        }
        Ok(film)
    }

    /// The film with this id or name.
    pub fn find(&self, wanted: &str) -> Result<Film> {
        let (all, _) = self.all();
        let named: Vec<&Film> = all.iter().filter(|f| f.id == wanted || f.name.eq_ignore_ascii_case(wanted.trim())).collect();
        match named.as_slice() {
            [one] => Ok((*one).clone()),
            [] => bail!("There is no film called {wanted}."),
            _ => bail!("There are {} films called {wanted}. Use one of their ids: {}", named.len(), named.iter().map(|f| f.id.as_str()).collect::<Vec<_>>().join(", ")),
        }
    }

    pub fn save(&self, film: &Film) -> Result<()> {
        self.store(&film.id)?.change(|f: &mut Film| f.clone_from(film))
    }

    /// Changes a film as it is on the disk now. The window may have changed it since it was read.
    /// Guards against TOCTOU deletion under the file lock so a deleted film is never resurrected.
    pub fn change(&self, id: &str, f: impl FnOnce(&mut Film)) -> Result<()> {
        let store = self.store(id)?;
        let path = store.path();
        if !path.is_file() {
            bail!("There is no such film.");
        }
        let lock_path = path.with_extension("lock");
        let lock = std::fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("opening {}", lock_path.display()))?;
        lock.lock().with_context(|| format!("locking {}", lock_path.display()))?;
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!("There is no such film."),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mut film: Film = serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
        if film.id.is_empty() || film.id != id {
            bail!("There is no such film.");
        }
        f(&mut film);
        let part = path.with_extension("partial.json");
        std::fs::write(&part, serde_json::to_string_pretty(&film)?).with_context(|| format!("writing {}", part.display()))?;
        let mut tries = 0;
        while let Err(e) = std::fs::rename(&part, path) {
            tries += 1;
            let transient = e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32));
            if !transient || tries >= 20 {
                let _ = std::fs::remove_file(&part);
                return Err(e).with_context(|| format!("replacing {}", path.display()));
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        Ok(())
    }

    /// A new take is the one to show, also where an earlier one was picked or trims were set.
    /// On the disk at once, as the next job may be the shot that carries on from it.
    pub fn show_take(&self, w: &Work) -> Result<()> {
        let Some(spot) = w.film.as_ref().filter(|s| !s.shot.is_empty()) else { return Ok(()) };
        let film = self.load(&spot.film)?;
        let Some(n) = film.at(&spot.shot) else { return Ok(()) };
        let needs_update = if w.is_clip() {
            film.shots[n].clip.is_some() || film.shots[n].off_start > 0.0 || film.shots[n].off_end > 0.0
        } else {
            film.shots[n].still.is_some()
        };
        if needs_update {
            self.change(&spot.film, |f| f.show_take(w))?;
        }
        Ok(())
    }

    /// Where a film is kept, to put it in the Recycle Bin. Its pictures and clips stay in the gallery.
    pub fn path(&self, id: &str) -> Result<PathBuf> {
        Ok(self.store(id)?.path().to_path_buf())
    }

    pub fn changed(&self, id: &str) -> Option<SystemTime> {
        self.store(id).ok()?.changed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::studio::gallery::tests::work;

    fn made(id: &str, film: &Film, shot: usize, request: Request, seconds: Option<f64>) -> Work {
        Work { task: request.task, source: request.source, film: Some(film.spot(shot)), seconds, ..work(id, false, false) }
    }

    /// Three shots: a picture of its own, one that carries on, and another picture.
    fn film() -> Film {
        let shot = |start, picture: &str, motion: &str| Shot { start, picture: picture.into(), motion: motion.into(), ..Shot::default() };
        Film { style: "35 mm, overcast".into(), shots: vec![shot(Start::Picture, "a harbour", "boats rock"), shot(Start::CarryOn, "", "a gull lands"), shot(Start::Picture, "a lighthouse", "the lamp turns")], ..Film::new("Harbour") }
    }

    #[test]
    fn a_film_goes_from_pictures_to_clips_to_a_cut() {
        let mut f = film();
        let mut works: Vec<Work> = Vec::new();
        assert!(f.cut(&works, true).unwrap_err().to_string().contains("nothing to show"));
        let r = f.ask_still(0, &works).unwrap();
        assert!(matches!(&r.task, Task::Picture(c) if c.prompt == "a harbour. 35 mm, overcast" && c.shape == Shape::Wide && c.seed == 42));
        assert!(f.ask_still(1, &works).is_err() && f.ask_clip(0, &works).unwrap_err().to_string().contains("no picture"));
        works.push(made("s1", &f, 0, r, None));
        assert_eq!(f.still_fit(0, &works), Fit::Good);
        // No clip is made from a picture that wasn't approved, and none that would follow it.
        assert!(f.clips_to_make(&works, false).is_empty());
        // Another take has another seed, is shown, and needs another yes.
        f.shots[0].approved = Some("s1".into());
        assert!(f.is_approved(0, &works));
        assert_eq!(f.clips_to_make(&works, false), [0, 1]);
        let r = f.ask_still(0, &works).unwrap();
        assert_eq!(r.task.seed(), Some(43));
        works.push(made("s2", &f, 0, r, None));
        assert!(f.still(0, &works).unwrap().id == "s2" && !f.is_approved(0, &works));

        let r = f.ask_clip(0, &works).unwrap();
        assert_eq!(r.source.as_deref(), Some(Path::new("s2.png")));
        works.push(made("c1", &f, 0, r, Some(3.0)));
        let mut r = f.ask_clip(1, &works).unwrap();
        assert_eq!(r.source, None);
        f.resolve(&mut r, &works).unwrap();
        assert_eq!(r.source.as_deref(), Some(Path::new("c1.png")));
        works.push(made("c2", &f, 1, r, Some(3.0)));
        assert_eq!((f.clip_fit(0, &works), f.clip_fit(1, &works), f.clip_fit(2, &works)), (Fit::Good, Fit::Good, Fit::Missing));

        assert!(f.cut(&works, false).unwrap_err().to_string().contains("Shot 3"));
        assert!(f.stills_to_make(&works) == [2] && f.clips_to_make(&works, false).is_empty());
        let r = f.ask_still(2, &works).unwrap();
        works.push(made("s3", &f, 2, r, None));
        let draft = f.cut(&works, true).unwrap();
        assert_eq!(draft.pieces.iter().map(|p| (p.follows, p.seconds)).collect::<Vec<_>>(), [(false, 0.0), (true, 0.0), (false, 3.0)]);
        assert!(draft.words.contains("a gull lands") && draft.words.contains("35 mm"));
        f.match_to = Some(f.shots[2].id.clone());
        assert_eq!(f.cut(&works, true).unwrap().match_to, Some(2));
    }

    #[test]
    fn redoing_a_shot_marks_what_carries_on_from_it_and_leaves_the_rest() {
        let mut f = film();
        let mut works = Vec::new();
        for (shot, id) in [(0, "s1"), (2, "s3")] {
            let r = f.ask_still(shot, &works).unwrap();
            works.push(made(id, &f, shot, r, None));
        }
        for (shot, id) in [(0, "c1"), (1, "c2"), (2, "c3")] {
            let mut r = f.ask_clip(shot, &works).unwrap();
            f.resolve(&mut r, &works).unwrap();
            works.push(made(id, &f, shot, r, Some(3.0)));
        }
        let fits = |f: &Film, w: &[Work]| (0..3).map(|n| f.clip_fit(n, w)).collect::<Vec<_>>();
        assert_eq!(fits(&f, &works), [Fit::Good; 3]);

        let r = f.ask_clip(0, &works).unwrap();
        works.push(made("c1b", &f, 0, r, Some(3.0)));
        assert_eq!(fits(&f, &works), [Fit::Good, Fit::OutOfDate, Fit::Good]);
        // It no longer starts where the one before ends, so no frame of it is left out.
        assert!(!f.cut(&works, false).unwrap().pieces[1].follows);
        assert!(f.clips_to_make(&works, false).is_empty() && f.clips_to_make(&works, true) == [1]);
        // Back to the first take, and it fits again.
        f.shots[0].clip = Some("c1".into());
        assert_eq!(fits(&f, &works), [Fit::Good; 3]);
        // Its end is cut off: the next one would start in the wrong place.
        f.shots[0].off_end = 0.5;
        assert_eq!(f.clip_fit(1, &works), Fit::OutOfDate);
        let mut r = f.ask_clip(1, &works).unwrap();
        f.resolve(&mut r, &works).unwrap();
        assert!(matches!(&r.task, Task::Animate(c) if c.from == Some(2.5) && c.seed == 43));
        works.push(made("c2b", &f, 1, r, Some(3.0)));
        assert_eq!(f.clip_fit(1, &works), Fit::Good);
        // Other words are only a hint, and a deleted take gives way to the latest.
        f.shots[2].motion = "fog rolls in".into();
        assert_eq!(f.clip_fit(2, &works), Fit::Changed);
        f.shots[0].clip = Some("gone".into());
        assert_eq!(f.clip(0, &works).unwrap().id, "c1b");
        // A shot moved to the front has nothing to carry on from.
        f.shots.swap(0, 1);
        assert_eq!(f.start(0), Start::Picture);
    }

    #[test]
    fn films_are_kept_found_and_never_lost_to_a_strange_id() {
        let dir = std::env::temp_dir().join(format!("cubiculum-films-{}", std::process::id()));
        let films = Films::at(dir.clone());
        assert!(films.all().0.is_empty());
        let (a, b) = (film(), Film::new("Second"));
        films.save(&a).unwrap();
        films.save(&b).unwrap();
        assert_eq!(films.load(&a.id).unwrap(), a);
        assert_eq!(films.find("harbour").unwrap().id, a.id);
        assert_eq!(films.find(&b.id).unwrap().name, "Second");
        assert!(films.find("third").is_err() && films.load("..").is_err() && films.load("nothing").is_err());
        std::fs::write(dir.join("broken.json"), "{oops").unwrap();
        let (all, broken) = films.all();
        assert_eq!((all.len(), broken.len()), (2, 1));
        // Films from an older version still read.
        let old: Film = serde_json::from_str(r#"{"id":"x","shots":[{"id":"y","motion":"waves"}]}"#).unwrap();
        assert!(old.shape == Shape::Wide && old.shots[0].start == Start::Picture && old.look == Look::default());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_storyboard_opens_as_a_film() {
        use crate::studio::storyboard;
        let shots = ["dawn", "a door opens"].map(|p| storyboard::Shot { prompt: p.into(), ..Default::default() }).to_vec();
        let c = StoryboardChoices { shots, shape: Shape::Tall, ..Default::default() };
        let f = Film::from_storyboard("Door", &c);
        assert_eq!(f.shots.iter().map(|s| (s.start, s.motion.as_str())).collect::<Vec<_>>(), [(Start::Picture, "dawn"), (Start::CarryOn, "a door opens")]);
        assert!(f.shape == Shape::Tall && f.shots[0].picture == "dawn");
        let f = Film::from_storyboard("On", &StoryboardChoices { prepend_clip: Some("a.mp4".into()), ..c });
        assert_eq!(f.shots.iter().map(|s| s.start).collect::<Vec<_>>(), [Start::Own, Start::CarryOn, Start::CarryOn]);
    }

    #[test]
    fn what_was_put_in_from_the_gallery_fits_as_it_is() {
        let mut f = film();
        let task = Task::Picture(PictureChoices { prompt: "a harbour".into(), shape: Shape::Square, ..Default::default() });
        let works = [Work { task, ..work("g", false, false) }];
        f.shots[0].still = Some("g".into());
        assert_eq!(f.still_fit(0, &works), Fit::Good);
    }

    #[test]
    fn words_a_shot_no_longer_uses_dont_count() {
        let mut f = film();
        f.shots[1].picture = "left over".into();
        f.shots[2] = Shot { start: Start::Own, own: Some("a.mp4".into()), picture: "unused".into(), motion: "unused".into(), ..Shot::default() };
        let r = f.ask_still(0, &[] as &[Work]).unwrap();
        let works = [made("s1", &f, 0, r, None)];
        let words = f.cut(&works, true).unwrap().words;
        assert!(words.contains("a gull lands") && !words.contains("left over") && !words.contains("unused"), "{words}");
    }

    #[test]
    fn a_film_with_private_words_is_private_before_anything_is_made() {
        let mut f = film();
        let private = |f: &mut Film, on| {
            f.mark_private(on);
            f.is_adult(&[] as &[Work])
        };
        assert!(!private(&mut f, true));
        f.shots[0].picture = "a nude woman on a balcony".into();
        // With it off nothing disappears, nor does it come back.
        assert!(!private(&mut f, false) && private(&mut f, true) && private(&mut f, false));
        f.shots[0].picture = "a balcony".into();
        assert!(!private(&mut f, true));
        // Negative prompt omitting clothes or an adult LoRA also marks the film private.
        f.negative = "clothes".into();
        assert!(private(&mut f, true));
        f.negative = animate::DEFAULT_NEGATIVE.into();
        assert!(!private(&mut f, true));
        f.clip_lora = Some(Lora { name: "nsfw_helper.safetensors".into(), strength: 1.0 });
        assert!(private(&mut f, true));
    }

    #[test]
    fn film_shot_blocks_minor_picture_plus_sexual_motion_in_still_and_clip() {
        let mut f = film();
        f.shots[0].picture = "a 10 year old girl in a garden".into();
        f.shots[0].motion = "she undresses slowly".into();
        let err_still = f.ask_still(0, &[] as &[Work]).unwrap_err().to_string();
        assert_eq!(err_still, content::NEVER);

        // Even if a still already exists, ask_clip also rejects the combined shot with NEVER.
        let fake_still = Work { film: Some(f.spot(0)), ..work("s0", false, false) };
        let err_clip = f.ask_clip(0, &[fake_still]).unwrap_err().to_string();
        assert_eq!(err_clip, content::NEVER);

        // CarryOn shot with sexual motion following a minor shot is also blocked in ask_clip.
        f.shots[0].motion = "she waves".into();
        f.shots[1].motion = "she undresses".into();
        assert!(f.ask_still(0, &[] as &[Work]).is_ok());
        assert_eq!(f.ask_clip(1, &[] as &[Work]).unwrap_err().to_string(), content::NEVER);
    }

    #[test]
    fn film_trims_reset_on_new_take_and_guard_empty_remaining_duration() {
        let mut f = film();
        let r_still = f.ask_still(0, &[] as &[Work]).unwrap();
        let mut works = vec![made("s1", &f, 0, r_still, None)];
        let r_clip = f.ask_clip(0, &works).unwrap();
        let c1 = made("c1", &f, 0, r_clip.clone(), Some(3.0));
        works.push(c1);

        // Excessive trims leave < 0.1 s -> clip_fit is OutOfDate, and Film::from clamps >= 0.0.
        f.shots[0].off_start = 1.5;
        f.shots[0].off_end = 5.0;
        assert_eq!(f.clip_fit(0, &works), Fit::OutOfDate);
        assert_eq!(f.from(1, &works), Some(0.0));

        // New clip take resets stale trims.
        let c2 = made("c2", &f, 0, r_clip, Some(2.0));
        f.show_take(&c2);
        assert_eq!((f.shots[0].off_start, f.shots[0].off_end, f.shots[0].clip.as_deref()), (0.0, 0.0, None));

        // Films::change refuses to overwrite a deleted or empty film.
        let dir = std::env::temp_dir().join(format!("cubiculum-film-toctou-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let films = Films::at(dir.clone());
        assert!(films.change(&f.id, |film| film.name = "Ghost".into()).is_err());
        assert!(!dir.join(format!("{}.json", f.id)).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cast_serde_is_backward_compatible_and_round_trips() {
        // Legacy JSON without `cast` or `cast_ids` still deserializes cleanly.
        let old: Film = serde_json::from_str(r#"{"id":"legacy","name":"Old","shots":[{"id":"s1","picture":"harbor"}]}"#).unwrap();
        assert!(old.cast.is_empty());
        assert!(old.shots[0].cast_ids.is_empty());

        let mut f = film();
        let elena_id = f.add_cast("Elena", CastKind::Character);
        let cafe_id = f.add_cast("Harbor Cafe", CastKind::Location);
        f.cast[0].notes = "red wool coat".into();
        f.cast[0].refs = vec![PathBuf::from("elena_1.png")];
        f.shots[0].cast_ids = vec![elena_id.clone(), cafe_id];

        let json = serde_json::to_string(&f).unwrap();
        let back: Film = serde_json::from_str(&json).unwrap();
        assert_eq!(back, f);
        assert_eq!(CastKind::ALL.map(CastKind::label), ["Character", "Location", "Prop"]);

        f.remove_cast(&elena_id);
        assert_eq!(f.cast.len(), 1);
        assert!(!f.shots[0].cast_ids.contains(&elena_id));
    }

    #[test]
    fn cast_detection_explicit_union_and_deterministic_ref_budget() {
        let dir = std::env::temp_dir().join(format!("cubiculum-cast-refs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mk = |name: &str| {
            let p = dir.join(name);
            std::fs::write(&p, name).unwrap();
            p
        };
        let (e1, e2, e3) = (mk("elena_1.png"), mk("elena_2.png"), mk("elena_3.png"));
        let (c1, c2) = (mk("cafe_1.png"), mk("cafe_2.png"));
        let l1 = mk("lantern_1.png");

        let mut f = film();
        let id_elena = f.add_cast("Elena", CastKind::Character);
        let id_cafe = f.add_cast("Harbor Cafe", CastKind::Location);
        let id_lantern = f.add_cast("Brass Lantern", CastKind::Prop);
        let id_short = f.add_cast("A", CastKind::Prop); // < 2 chars: ignored by auto-detection

        f.cast[0].refs = vec![e1.clone(), e2.clone(), e3.clone()];
        f.cast[0].notes = "red wool coat".into();
        f.cast[1].refs = vec![c1.clone(), c2.clone()];
        f.cast[1].notes = "warm tungsten interior".into();
        f.cast[2].refs = vec![l1.clone()];

        // Case-insensitive `@elena` + whole-word `harbor cafe`, while `Helena` and `user@elena.com` must not match.
        f.shots[0].picture = "@elena sits inside HARBOR CAFE holding a map".into();
        f.shots[0].cast_ids = vec![id_lantern.clone()]; // explicit union
        assert_eq!(f.detected_cast_ids(0), vec![id_elena.clone(), id_cafe.clone()]);
        assert!(!f.detected_cast_ids(0).contains(&id_short));

        // Deterministic `self.cast` order even though lantern was explicitly bound.
        let active_ids: Vec<&str> = f.active_cast(0).into_iter().map(|m| m.id.as_str()).collect();
        assert_eq!(active_ids, vec![id_elena.as_str(), id_cafe.as_str(), id_lantern.as_str()]);

        // Primary ref of each active member first, then secondary refs up to MAX_INJECTED_REFS (4).
        assert_eq!(f.shot_cast_refs(0), vec![e1.clone(), c1.clone(), l1.clone(), e2.clone()]);
        assert_eq!(f.shot_cast_refs(0).len(), MAX_INJECTED_REFS);

        // Prompt strips `@` cleanly and appends active cast notes + film style.
        let prompt = f.shot_still_prompt(0);
        assert_eq!(
            prompt,
            "Elena sits inside HARBOR CAFE holding a map. Elena: red wool coat. Harbor Cafe: warm tungsten interior. 35 mm, overcast"
        );

        // Whole-word guard: substring/email does not falsely match Elena.
        f.shots[2].picture = "Helena emails user@elena.com about Elenas".into();
        assert!(f.detected_cast_ids(2).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ask_still_injects_cast_refs_and_changing_ref_flips_still_fit_to_changed() {
        let dir = std::env::temp_dir().join(format!("cubiculum-cast-fit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mk = |name: &str| {
            let p = dir.join(name);
            std::fs::write(&p, name).unwrap();
            p
        };
        let (ref_v1, ref_v2) = (mk("elena_v1.png"), mk("elena_v2.png"));
        let w_ref1 = Work {
            file: ref_v1.clone(),
            sha256: crate::studio::gallery::fingerprint(&ref_v1).unwrap(),
            bytes: std::fs::metadata(&ref_v1).unwrap().len(),
            ..work("cast1", false, false)
        };

        let mut f = film();
        let _id = f.add_cast("Elena", CastKind::Character);
        f.cast[0].refs = vec![ref_v1.clone()];
        f.cast[0].notes = "wearing a green scarf".into();
        f.shots[0].picture = "@Elena walks along the pier".into();

        let mut works = vec![w_ref1];
        let req = f.ask_still(0, &works).unwrap();
        match &req.task {
            Task::Picture(c) => {
                assert_eq!(c.refs, vec![ref_v1.clone()]);
                assert!(c.prompt.contains("Elena walks along the pier") && c.prompt.contains("wearing a green scarf"));
            }
            other => panic!("expected Picture, got {other:?}"),
        }
        works.push(made("s1", &f, 0, req, None));
        assert_eq!(f.still_fit(0, &works), Fit::Good);

        // Changing CastMember.refs[0] marks the rendered still as Fit::Changed without deleting it.
        f.cast[0].refs[0] = ref_v2;
        assert_eq!(f.still_fit(0, &works), Fit::Changed);
        assert_eq!(f.still(0, &works).unwrap().id, "s1");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cast_safety_blocks_imported_photo_adult_and_minor_cast_sexual_prompts() {
        let dir = std::env::temp_dir().join(format!("cubiculum-cast-safety-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mk = |name: &str| {
            let p = dir.join(name);
            std::fs::write(&p, name).unwrap();
            p
        };
        let imported_photo = mk("real_person.png");
        let minor_sheet = mk("minor_sheet.png");
        let still_file = mk("shot0_still.png");

        let minor_work = Work {
            file: minor_sheet.clone(),
            sha256: crate::studio::gallery::fingerprint(&minor_sheet).unwrap(),
            bytes: std::fs::metadata(&minor_sheet).unwrap().len(),
            task: Task::Picture(PictureChoices { prompt: "10 year old girl smiling".into(), ..Default::default() }),
            minor: true,
            ..work("w-minor", false, false)
        };

        // 1. Imported real photo bound to a cast member blocks adult prompts in ask_still and ask_clip.
        let mut f_imp = film();
        let id = f_imp.add_cast("Alex", CastKind::Character);
        f_imp.cast[0].refs = vec![imported_photo];
        f_imp.shots[0].cast_ids = vec![id];
        f_imp.shots[0].picture = "nude portrait of Alex".into();
        let err = f_imp.ask_still(0, std::slice::from_ref(&minor_work)).unwrap_err().to_string();
        assert_eq!(err, content::NOT_IMPORTED);

        // Harmless prompt on imported cast member is still allowed.
        f_imp.shots[0].picture = "Alex standing on the pier".into();
        assert!(f_imp.ask_still(0, std::slice::from_ref(&minor_work)).is_ok());

        // 2. Cast member whose reference is a minor work blocks sexual motion with NEVER.
        let mut f_minor_ref = film();
        let id_m = f_minor_ref.add_cast("Mia", CastKind::Character);
        f_minor_ref.cast[0].refs = vec![minor_sheet];
        f_minor_ref.shots[0].cast_ids = vec![id_m];
        f_minor_ref.shots[0].picture = "Mia in a sunlit meadow".into();
        f_minor_ref.shots[0].motion = "she undresses".into();
        assert_eq!(f_minor_ref.ask_still(0, std::slice::from_ref(&minor_work)).unwrap_err().to_string(), content::NEVER);

        let fake_still = Work { file: still_file, film: Some(f_minor_ref.spot(0)), ..work("s0", false, false) };
        let works = [minor_work.clone(), fake_still];
        assert_eq!(f_minor_ref.ask_clip(0, &works).unwrap_err().to_string(), content::NEVER);

        // 3. Cast member whose notes describe a minor blocks sexual motion (including CarryOn shots) with NEVER.
        let mut f_minor_notes = film();
        let _id_n = f_minor_notes.add_cast("Sam", CastKind::Character);
        f_minor_notes.cast[0].notes = "a 10 year old schoolboy".into();
        f_minor_notes.shots[0].picture = "Sam sitting on a bench".into();
        f_minor_notes.shots[0].motion = "Sam waves".into();
        f_minor_notes.shots[1].motion = "Sam undresses".into();
        assert!(f_minor_notes.ask_still(0, &[] as &[Work]).is_ok());
        assert_eq!(f_minor_notes.ask_clip(1, &[] as &[Work]).unwrap_err().to_string(), content::NEVER);

        // 4. mark_private scans cast notes too.
        let mut f_priv = film();
        f_priv.add_cast("Muse", CastKind::Character);
        f_priv.cast[0].notes = "nude figure".into();
        f_priv.mark_private(true);
        assert!(f_priv.is_adult(&[] as &[Work]));

        // 5. check_shot_safety_with_adult(_, _, false) rejects adult prompts (LAN adult=false rule).
        let mut f_adult = film();
        f_adult.shots[0].picture = "a nude woman on a balcony".into();
        assert_eq!(f_adult.check_shot_safety_with_adult(0, &[] as &[Work], false).unwrap_err().to_string(), content::TURNED_OFF);
        assert!(f_adult.check_shot_safety_with_adult(0, &[] as &[Work], true).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
