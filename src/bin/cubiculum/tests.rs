use super::*;
use egui::Vec2;
use upscaler::studio::queue::State;
use upscaler::ui::test_harness::Screen as SharedScreen;

/// Thin wrapper around the shared headless `Screen` adding Cubiculum-specific diagnostics.
struct Screen(SharedScreen<App>);

impl std::ops::Deref for Screen {
    type Target = SharedScreen<App>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for Screen {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Screen {
    fn new() -> Self {
        Self(SharedScreen::new(Vec2::new(1360.0, 880.0), |ctx| App::new(ctx, None)))
    }

    fn frame(&mut self, events: Vec<egui::Event>) {
        self.0.frame(events, false);
    }

    fn until(&mut self, what: &str, seconds: u64, done: impl Fn(&SharedScreen<App>) -> bool) {
        self.0.until(what, seconds, done, |s| format!("problem: {:?}; queue: {:?}", s.app.problem, s.app.queue.jobs));
    }

    fn idle(&mut self) {
        self.until("rest", 200, |s| s.app.running.is_none() && s.app.queue.waiting() == 0);
    }
}

fn var(n: &str) -> String {
    std::env::var(n).unwrap_or_else(|_| panic!("{n} isn't set"))
}

/// Needs a throwaway APPDATA, UPSCALER_CONFIG with FFmpeg and ComfyUI, and a clip and a picture
/// in UPSCALER_TEST_CLIP and UPSCALER_TEST_PICTURE. Makes real pictures.
#[test]
#[ignore]
fn whole_window_makes_edits_and_remembers() {
    let data = var("APPDATA");
    assert!(data.contains("scratchpad"), "this would use your own gallery");
    let mut s = Screen::new();
    s.wait("● READY");
    let before = s.app.works.len();

    // Two takes of a picture from text, side by side.
    s.app.s.picture.prompt = "a small wooden cabin by a lake, morning fog".into();
    s.click("2");
    assert_eq!(s.app.takes, 2);
    s.frame(vec![]);
    s.click("SEED");
    let seed = s.app.s.picture.seed;
    s.app.run_panel();
    s.until("both takes", 120, |s| s.app.works.len() == before + 2 && s.app.queue.jobs.is_empty());
    assert_eq!(s.app.s.picture.seed, seed + 2);
    assert!(matches!(s.app.stage(), Stage::Side(ids) if ids.len() == 2));
    s.wait("2 VERSIONS");
    let made = s.app.works.last().unwrap().clone();
    assert!(!made.imported && made.file.is_file());

    // One of them is opened and only a painted part of it changed.
    s.app.set_stage(Stage::Work(made.id.clone()));
    s.click("EDIT THIS");
    assert_eq!(s.app.mode, Mode::Edit);
    s.until("the picture", 25, |s| s.app.source().is_some_and(|p| p.media.is_some()) && s.shows("ORIGINAL"));
    s.click("PAINT");
    assert!(s.app.brush.on);
    let middle = egui::pos2(236.0 + (1360.0 - 236.0 - 336.0) / 2.0, 340.0);
    s.press(middle - Vec2::new(60.0, 0.0), middle + Vec2::new(60.0, 0.0));
    s.wait("WHERE PAINTED");
    s.click("1");
    s.app.s.edit.prompt = "a red rowing boat".into();
    s.app.run_panel();
    // Another one waits meanwhile, and can be taken back.
    s.until("the job", 25, |s| s.app.running.is_some());
    s.app.s.edit.prompt = "never mind".into();
    s.app.run_panel();
    s.until("a second job", 25, |s| s.app.queue.waiting() == 1);
    let second = s.app.queue.jobs.iter().find(|j| j.state == State::Waiting).unwrap().id;
    s.app.cancel(second);
    s.idle();
    let edited = s.app.works.last().unwrap().clone();
    assert_eq!((edited.parents.as_slice(), edited.imported), ([made.id.clone()].as_slice(), false));
    assert!(edited.task.mask().is_some_and(Path::is_file));
    s.wait("AFTER");

    // Everything is found again by a new window, and a file from outside counts as one.
    drop(s);
    let mut s = Screen::new();
    s.click(&format!("GALLERY [{}]", before + 3));
    s.app.search = "rowing boat".into();
    s.app.picked = Some(edited.id.clone());
    s.wait("MADE FROM");
    s.wait("only a part");
    // To an Upscaler that is open already.
    let upscaler = upscaler::handover::Window::claim(&upscaler::prefs::data_dir().unwrap()).unwrap().expect("no Upscaler open");
    s.click("UPSCALE");
    assert_eq!((s.app.problem.as_deref(), upscaler.take()), (None, Some(vec![edited.file.clone()])));
    s.app.open(vec![var("UPSCALER_TEST_PICTURE").into()]);
    assert_eq!(s.app.mode, Mode::Edit);
    s.app.s.edit.prompt = "take off her clothes".into();
    s.until("the models", 25, |s| s.app.models.is_some() && s.app.tools.is_some());
    s.app.run_panel();
    s.wait("can't tell whether the person in them agreed");
    assert!(s.app.queue.jobs.is_empty() && s.app.running.is_none());
    upscaler::comfy::stop_server();
}

/// Needs the same, and the prompt rewriter's model in ComfyUI.
#[test]
#[ignore]
fn rewriter_writes_out_a_request_and_takes_it_back() {
    assert!(var("APPDATA").contains("scratchpad"), "this would use your own settings");
    let mut s = Screen::new();
    s.app.open(vec![var("UPSCALER_TEST_PICTURE").into()]);
    s.app.s.edit = upscaler::edit::Choices { prompt: "add a red canoe".into(), ..Default::default() };
    s.until("the picture", 25, |s| s.app.source().is_some_and(|p| p.media.is_some()) && s.app.models.is_some());
    s.click("WRITE IT OUT");
    // Stopped while it writes, not only while ComfyUI starts.
    s.until("it to write", 90, |s| s.app.writing.as_ref().is_some_and(|w| w.stage == "Writing it out"));
    s.click("STOP");
    s.until("it to stop", 20, |s| s.app.writing.is_none());
    assert_eq!((s.app.s.edit.prompt.as_str(), s.app.problem.as_deref()), ("add a red canoe", None));
    s.click("WRITE IT OUT");
    s.until("the longer request", 150, |s| s.app.writing.is_none());
    assert!(s.app.s.edit.prompt.len() > 80 && s.app.s.edit.prompt.contains("canoe"), "{:?} {:?}", s.app.s.edit.prompt, s.app.problem);
    s.click("UNDO");
    assert_eq!(s.app.s.edit.prompt, "add a red canoe");
    // A request that isn't allowed doesn't reach the model.
    s.app.s.edit.prompt = "take off her clothes".into();
    s.click("WRITE IT OUT");
    s.wait("can't tell whether the person in them agreed");
    assert!(s.app.writing.is_none());

    // A clip from text has its own request, and nothing to look at.
    s.app.mode = Mode::Create;
    s.app.create_kind = CreateKind::Clip;
    s.app.s.clip.prompt = "a red ball rolls off a table".into();
    s.click("WRITE IT OUT");
    s.until("the description", 200, |s| s.app.writing.is_none());
    assert!(s.app.s.clip.prompt.len() > 150 && s.app.s.clip.prompt.contains("camera"), "{:?} {:?}", s.app.s.clip.prompt, s.app.problem);
    assert_eq!(s.app.s.edit.prompt, "take off her clothes");
    s.click("UNDO");
    assert_eq!(s.app.s.clip.prompt, "a red ball rolls off a table");
    upscaler::comfy::stop_server();
}

#[test]
fn takes_get_their_own_seeds_and_missing_things_are_said() {
    let ctx = egui::Context::default();
    let mut app = App::new(&ctx, None);
    app.s = Settings::default();
    app.mode = Mode::Create;
    assert!(app.requests().unwrap_err().contains("Say what"));
    app.s.picture.prompt = "a lake".into();
    app.takes = 3;
    let r = app.requests().unwrap();
    assert_eq!(r.iter().filter_map(|r| r.task.seed()).collect::<Vec<_>>(), [42, 43, 44]);
    assert!(r[0].group.is_some() && r.iter().all(|x| x.group == r[0].group));
    app.mode = Mode::Edit;
    app.s.edit.prompt = "sky".into();
    assert!(app.requests().unwrap_err().contains("picture"));
    app.mode = Mode::EditVideo;
    app.s.edit_video.prompt = "sky".into();
    assert!(app.requests().unwrap_err().contains("video"));
    // Filling in a box needs no words.
    app.mode = Mode::Edit;
    app.picture = Some(Source::new("a.png".into()));
    app.s.edit.prompt.clear();
    assert!(app.requests().is_err());
    app.s.edit.area = Some(upscaler::options::Area { x: 1, y: 1, w: 8, h: 8 });
    assert_eq!(app.requests().unwrap().len(), 3);
}

#[test]
fn storyboard_extend_and_finish_requests_work() {
    use upscaler::studio::finish::{Finish, FinishScale};
    use upscaler::studio::storyboard::{Shot, StoryboardChoices};

    let ctx = egui::Context::default();
    let mut app = App::new(&ctx, None);
    app.s = Settings::default();
    app.mode = Mode::Create;
    app.create_kind = CreateKind::Picture;
    app.s.picture.prompt = "a lighthouse".into();
    app.finish = Finish { scale: FinishScale::Hd, smooth: true, faces: Some(0.65) };

    // Picture requests strip `smooth` while keeping scale and faces.
    let pic_reqs = app.requests().unwrap();
    assert_eq!(pic_reqs[0].finish, Finish { scale: FinishScale::Hd, smooth: false, faces: Some(0.65) });

    // Storyboard validates shot prompts and preserves `smooth` for clips.
    app.create_kind = CreateKind::Storyboard;
    app.s.storyboard.shots = vec![Shot { prompt: "clouds part".into(), ..Default::default() }, Shot { prompt: "".into(), ..Default::default() }];
    assert!(app.requests().unwrap_err().contains("Shot 2"));
    app.s.storyboard.shots[1].prompt = "sunlight hits the ocean".into();
    let sb_reqs = app.requests().unwrap();
    assert_eq!(sb_reqs.len(), 1);
    assert_eq!(sb_reqs[0].finish, Finish { scale: FinishScale::Hd, smooth: true, faces: Some(0.65) });
    assert!(matches!(sb_reqs[0].task, Task::Storyboard(_)));

    // One-click EXTEND sets prepend_clip, seeds 1 shot, bumps seed, and requests focus.
    let dir = std::env::temp_dir().join(format!("cubiculum-extend-ui-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let clip_path = dir.join("clip.mp4");
    std::fs::write(&clip_path, b"clip").unwrap();
    let work = Work {
        id: "w1".into(),
        file: clip_path.clone(),
        sha256: "abc".into(),
        made_unix: 0,
        task: Task::Clip(create::ClipChoices { seed: 99, ..Default::default() }),
        source: None,
        group: None,
        parents: vec![],
        imported: false,
        adult: false,
        favourite: false,
        width: 848,
        height: 480,
        seconds: Some(3.0),
        bytes: 4,
        model: "Wan 2.2 + RIFE 2× + SPAN 1080p".into(),
        warning: None,
        span: None,
        place: None, finish: None,
    };
    app.extend_work(&work);
    assert_eq!(app.mode, Mode::Create);
    assert_eq!(app.create_kind, CreateKind::Storyboard);
    assert_eq!(app.s.storyboard.prepend_clip.as_deref(), Some(clip_path.as_path()));
    assert_eq!(app.s.storyboard.shots.len(), 1);
    assert_eq!(app.s.storyboard.seed, 100);
    assert_eq!(app.focus_shot_prompt, Some(0));

    // use_settings restores Storyboard task and Finish from model label.
    let sb_work = Work {
        task: Task::Storyboard(StoryboardChoices {
            shots: vec![Shot { prompt: "camera pans left".into(), ..Default::default() }],
            seed: 55,
            ..Default::default()
        }),
        model: "Wan 2.2 + SPAN 4K + Faces".into(),
        ..work
    };
    app.use_settings(&sb_work);
    assert_eq!(app.mode, Mode::Create);
    assert_eq!(app.create_kind, CreateKind::Storyboard);
    assert_eq!(app.s.storyboard.seed, 55);
    assert_eq!(app.finish, Finish { scale: FinishScale::Uhd4k, smooth: false, faces: Some(upscaler::face::DEFAULT_STRENGTH) });
    let _ = std::fs::remove_dir_all(&dir);
}

/// Needs the same, SAM 3.1 in ComfyUI, and two clips of 848×480 in UPSCALER_TEST_BALL and
/// UPSCALER_TEST_BALL_OUT: a ball of 120 pixels at (100, 180) that moves right by 130 pixels a
/// second, and one that leaves the picture after about 2 s.
#[test]
#[ignore]
fn follows_what_is_painted_and_says_when_it_is_lost() {
    assert!(var("APPDATA").contains("scratchpad"), "this would use your own gallery");
    let mut s = Screen::new();
    let paint = |s: &mut Screen, clip: &str| {
        s.app.mode = Mode::EditVideo;
        s.app.open(vec![var(clip).into()]);
        s.until("the video", 25, |s| s.app.source().is_some_and(|p| p.media.is_some()) && s.app.models.is_some() && s.app.tools.is_some());
        let mut mask = Mask::new(848, 480);
        mask.begin((160.0 / 848.0, 0.5), 62.0 / 848.0, 0.0, false);
        s.app.video.as_mut().unwrap().mask = Some(Painting { mask, shown: None });
    };
    // Where the middle of what was found is, as a part of the picture's width.
    let middle = |f: &Followed, at: f64| {
        let frame = f.at(at).expect("a frame");
        let on: Vec<usize> = frame.iter().enumerate().filter(|(_, p)| **p > 127).map(|(n, _)| n % f.width as usize).collect();
        on.iter().sum::<usize>() as f32 / on.len().max(1) as f32 / f.width as f32
    };

    paint(&mut s, "UPSCALER_TEST_BALL");
    s.click("follow it");
    assert!(s.app.s.edit_video.follow);
    s.click("TRY IT");
    s.until("it to be followed", 200, |s| s.app.following.is_none());
    assert_eq!(s.app.problem, None);
    s.wait("Followed for all 3.0 s");
    let found = s.app.found_now().expect("what was found");
    for at in [0.0, 1.0, 2.5] {
        let there = (160.0 + 130.0 * at as f32) / 848.0;
        assert!((middle(&found.place, at) - there).abs() < 0.03, "at {at} s: {} instead of {there}", middle(&found.place, at));
    }
    // Another piece has to be looked at again.
    s.app.s.edit_video.start = 0.5;
    assert!(s.app.found_now().is_none());
    s.app.s.edit_video.start = 0.0;

    // The edit takes the same place along, and putting the piece back uses it too.
    let before = s.app.works.len();
    s.app.s.edit_video.prompt = "a blue ball".into();
    s.app.run_panel();
    s.until("the edit", 400, |s| s.app.works.len() > before || s.app.problem.is_some());
    let edited = s.app.works.last().unwrap().clone();
    assert!(edited.place.as_deref().is_some_and(|p| p.is_file() && upscaler::track::moves(p)), "{:?} {:?}", edited.place, s.app.problem);
    s.click("PUT BACK INTO THE VIDEO");
    s.until("the whole video", 60, |s| s.app.works.len() > before + 1 || s.app.problem.is_some());
    assert!((s.app.works.last().unwrap().seconds.unwrap() - 4.0).abs() < 0.1);

    // A ball that leaves the picture: said before, and no edit in the wrong place.
    paint(&mut s, "UPSCALER_TEST_BALL_OUT");
    assert!(s.app.s.edit_video.follow);
    s.click("TRY IT");
    s.until("it to be followed", 200, |s| s.app.following.is_none());
    s.wait("It loses sight of what you painted after");
    let works = s.app.works.len();
    s.app.run_panel();
    s.until("the refusal", 60, |s| s.app.queue.jobs.iter().any(|j| matches!(&j.state, State::Failed(why) if why.contains("loses sight"))));
    assert_eq!(s.app.works.len(), works);
    upscaler::comfy::stop_server();
}
