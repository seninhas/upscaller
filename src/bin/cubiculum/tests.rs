use super::*;
use egui::Vec2;
use upscaler::models::Slot;
use upscaler::studio::film::{CastKind, Film, Fit as FilmFit, Start};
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
        Self(SharedScreen::new(Vec2::new(1380.0, 900.0), |ctx| App::new(ctx, None)))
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
    s.wait("READY");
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
    assert_eq!(s.app.mode, Mode::Studio);
    assert_eq!(s.app.intent, StudioIntent::EditImage);
    s.until("the picture", 25, |s| s.app.source().is_some_and(|p| p.media.is_some()) && s.shows("ORIGINAL"));
    s.click("MASK BRUSH");
    assert!(s.app.brush.on);
    let middle = egui::pos2(236.0 + (1380.0 - 236.0 - 348.0) / 2.0, 340.0);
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
    assert_eq!(s.app.mode, Mode::Studio);
    assert_eq!(s.app.intent, StudioIntent::EditImage);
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
    s.app.clear_target();
    s.app.set_intent(StudioIntent::Video);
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
    app.mode = Mode::Studio;
    app.intent = StudioIntent::Image;
    assert!(app.requests().unwrap_err().contains("Say what"));
    app.s.picture.prompt = "a lake".into();
    app.takes = 3;
    let r = app.requests().unwrap();
    assert_eq!(r.iter().filter_map(|r| r.task.seed()).collect::<Vec<_>>(), [42, 43, 44]);
    assert!(r[0].group.is_some() && r.iter().all(|x| x.group == r[0].group));

    app.intent = StudioIntent::EditImage;
    app.s.edit.prompt = "sky".into();
    assert!(app.requests().unwrap_err().contains("picture"));

    app.intent = StudioIntent::EditVideo;
    app.s.edit_video.prompt = "sky".into();
    assert!(app.requests().unwrap_err().contains("video"));

    // Filling in a box needs no words.
    app.work_on_with("a.png".into(), TargetKind::Image, StudioIntent::EditImage);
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
    app.mode = Mode::Studio;
    app.intent = StudioIntent::Image;
    app.s.picture.prompt = "a lighthouse".into();
    app.finish = Finish { scale: FinishScale::Hd, smooth: true, faces: Some(0.65) };

    // Picture requests strip `smooth` while keeping scale and faces.
    let pic_reqs = app.requests().unwrap();
    assert_eq!(pic_reqs[0].finish, Finish { scale: FinishScale::Hd, smooth: false, faces: Some(0.65) });

    // Storyboard validates shot prompts and preserves `smooth` for clips.
    app.set_intent(StudioIntent::Storyboard);
    app.s.storyboard.shots = vec![Shot { prompt: "clouds part".into(), ..Default::default() }, Shot { prompt: "".into(), ..Default::default() }];
    assert!(app.requests().unwrap_err().contains("Shot 2"));
    app.s.storyboard.shots[1].prompt = "sunlight hits the ocean".into();
    let sb_reqs = app.requests().unwrap();
    assert_eq!(sb_reqs.len(), 1);
    assert_eq!(sb_reqs[0].finish, Finish { scale: FinishScale::Hd, smooth: true, faces: Some(0.65) });
    assert!(matches!(sb_reqs[0].task, Task::Storyboard(_)));

    // One-click EXTEND loads clip on Stage in Extend intent, sets prepend_clip, seeds 1 shot, bumps seed, and requests focus.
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
        minor: false,
        favourite: false,
        width: 848,
        height: 480,
        seconds: Some(3.0),
        bytes: 4,
        model: "Wan 2.2 + RIFE 2× + SPAN 1080p".into(),
        warning: None,
        span: None,
        place: None,
        finish: None,
        film: None,
    };
    app.extend_work(&work);
    assert_eq!(app.mode, Mode::Studio);
    assert_eq!(app.intent, StudioIntent::Extend);
    assert_eq!(app.target_kind(), Some(TargetKind::Video));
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
    assert_eq!(app.mode, Mode::Studio);
    assert_eq!(app.intent, StudioIntent::Storyboard);
    assert_eq!(app.s.storyboard.seed, 55);
    assert_eq!(app.finish, Finish { scale: FinishScale::Uhd4k, smooth: false, faces: Some(upscaler::face::DEFAULT_STRENGTH) });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn intent_auto_switches_with_stage_target_and_swaps_ref1() {
    let ctx = egui::Context::default();
    let mut app = App::new(&ctx, None);
    app.s = Settings::default();

    // Empty stage defaults to Image and accepts Image / Video / Storyboard.
    assert_eq!(app.target_kind(), None);
    assert_eq!(app.intent, StudioIntent::Image);
    app.set_intent(StudioIntent::Video);
    assert_eq!(app.intent, StudioIntent::Video);
    app.set_intent(StudioIntent::Storyboard);
    assert_eq!(app.intent, StudioIntent::Storyboard);
    // Attempting an image-only intent while empty snaps back to Image.
    app.set_intent(StudioIntent::EditImage);
    assert_eq!(app.intent, StudioIntent::Image);

    // Loading an image auto-switches to EditImage and allows Animate.
    let img_a = PathBuf::from("photo_a.png");
    let img_b = PathBuf::from("photo_b.png");
    let vid = PathBuf::from("clip.mp4");
    app.work_on(img_a.clone());
    assert_eq!(app.target_kind(), Some(TargetKind::Image));
    assert_eq!(app.intent, StudioIntent::EditImage);
    app.set_intent(StudioIntent::Animate);
    assert_eq!(app.intent, StudioIntent::Animate);

    // @1 Swap with Stage exchanges @1 and the current Stage image.
    app.add_ref(img_b.clone());
    assert_eq!(app.refs, vec![img_b.clone()]);
    app.swap_ref1_with_stage();
    assert_eq!(app.source().map(|s| &s.path), Some(&img_b));
    assert_eq!(app.refs, vec![img_a.clone()]);

    // Clear target resets to empty Stage (Image intent); then Swap promotes @1 onto Stage!
    app.clear_target();
    assert_eq!(app.target_kind(), None);
    assert_eq!(app.intent, StudioIntent::Image);
    app.swap_ref1_with_stage();
    assert_eq!(app.target_kind(), Some(TargetKind::Image));
    assert_eq!(app.intent, StudioIntent::EditImage);
    assert_eq!(app.source().map(|s| &s.path), Some(&img_a));
    assert!(app.refs.is_empty());

    // Loading a video auto-switches to EditVideo and allows Extend (syncing prepend_clip).
    app.work_on(vid.clone());
    assert_eq!(app.target_kind(), Some(TargetKind::Video));
    assert_eq!(app.intent, StudioIntent::EditVideo);
    app.set_intent(StudioIntent::Extend);
    assert_eq!(app.intent, StudioIntent::Extend);
    assert_eq!(app.s.storyboard.prepend_clip.as_deref(), Some(vid.as_path()));
}

#[test]
fn contextual_model_override_and_camera_motion_propagate_to_request() {
    let ctx = egui::Context::default();
    let mut app = App::new(&ctx, None);
    app.s = Settings::default();
    app.mode = Mode::Studio;

    // 1. Image create override (`flux2-klein-4b`) + @1 ref tray propagation.
    app.apply_slot_model_selection(Slot::ImageCreate, "flux2-klein-4b");
    app.s.picture.prompt = "editorial portrait of @1".into();
    app.add_ref("ref1.png".into());
    let req = app.requests().unwrap().remove(0);
    match req.task {
        Task::Picture(c) => {
            assert_eq!(c.model_override.as_deref(), Some("flux2-klein-4b"));
            assert_eq!(c.refs, vec![PathBuf::from("ref1.png")]);
        }
        other => panic!("expected Picture, got {other:?}"),
    }

    // 2. Edit image override (`flux2-klein-4b`).
    app.work_on_with("stage.png".into(), TargetKind::Image, StudioIntent::EditImage);
    app.apply_slot_model_selection(Slot::ImageEdit, "flux2-klein-4b");
    app.s.edit.prompt = "put jacket from @1 on subject".into();
    let req = app.requests().unwrap().remove(0);
    match req.task {
        Task::Edit(c) => {
            assert_eq!(c.model_override.as_deref(), Some("flux2-klein-4b"));
            assert_eq!(c.refs, vec![PathBuf::from("ref1.png")]);
        }
        other => panic!("expected Edit, got {other:?}"),
    }

    // 3. Animate override (`ltx-2.3`) + 2D Camera Motion injection without mutating stored prompt.
    app.set_intent(StudioIntent::Animate);
    app.apply_slot_model_selection(Slot::VideoAnimate, "ltx-2.3");
    app.s.animate.prompt = "wind blows through the trees".into();
    app.s.camera_motion = Some("Push In".into());
    let req = app.requests().unwrap().remove(0);
    match req.task {
        Task::Animate(c) => {
            assert_eq!(c.model_override.as_deref(), Some("ltx-2.3"));
            assert_eq!(c.prompt, "wind blows through the trees, smooth slow camera push in");
        }
        other => panic!("expected Animate, got {other:?}"),
    }
    // Raw user prompt remains clean and unmodified.
    assert_eq!(app.s.animate.prompt, "wind blows through the trees");

    // 4. Video create override + Orbit camera motion.
    app.clear_target();
    app.set_intent(StudioIntent::Video);
    app.apply_slot_model_selection(Slot::VideoCreate, "ltx-2.3");
    app.s.clip.prompt = "neon rain on wet asphalt".into();
    app.s.camera_motion = Some("Orbit".into());
    let req = app.requests().unwrap().remove(0);
    match req.task {
        Task::Clip(c) => {
            assert_eq!(c.model_override.as_deref(), Some("ltx-2.3"));
            assert!(c.prompt.contains("smooth orbital camera arc"));
        }
        other => panic!("expected Clip, got {other:?}"),
    }
}

#[test]
fn turn_off_adult_purges_private_stage_picked_refs_and_blocks_lookup() {
    let ctx = egui::Context::default();
    let mut app = App::new(&ctx, None);
    app.s = Settings::default();
    let base = std::env::temp_dir().join(format!("cubiculum-adult-off-{}", std::process::id()));
    let priv_dir = base.join("Private");
    app.s.folder = Some(base.clone());
    app.s.adult = true;

    let make_work = |id: &str, file: PathBuf, adult: bool, is_clip: bool| {
        Arc::new(Work {
            id: id.into(),
            file,
            sha256: "abc".into(),
            made_unix: 1,
            task: if is_clip {
                Task::Clip(create::ClipChoices { prompt: "waves".into(), ..Default::default() })
            } else {
                Task::Picture(create::PictureChoices { prompt: "portrait".into(), ..Default::default() })
            },
            source: None,
            group: None,
            parents: vec![],
            imported: false,
            adult,
            minor: false,
            favourite: false,
            width: 512,
            height: 512,
            seconds: is_clip.then_some(3.0),
            bytes: 10,
            model: String::new(),
            warning: None,
            span: None,
            place: None,
            finish: None,
            film: None,
        })
    };

    let pub_pic = base.join("public.png");
    let priv_pic = priv_dir.join("picture.png");
    let priv_clip = priv_dir.join("clip.mp4");
    let priv_extra = priv_dir.join("extra.png");

    app.works = vec![
        make_work("pub1", pub_pic.clone(), false, false),
        make_work("priv1", priv_pic.clone(), true, false),
        make_work("priv2", priv_clip.clone(), true, true),
    ];
    app.revealed.insert("priv1".into());
    app.picked = Some("priv1".into());
    app.filter = works::Filter::Private;
    app.mode = Mode::Studio;
    app.set_stage(Stage::Side(vec!["priv1".into(), "pub1".into()]));
    app.mode = Mode::Film;
    app.set_stage(Stage::Work("priv1".into()));
    app.mode = Mode::Studio;
    app.target = Some(StageTarget { kind: TargetKind::Image, source: Source::new(priv_pic.clone()) });
    app.refs = vec![pub_pic.clone(), priv_pic.clone(), priv_extra.clone()];
    app.storyboard_source = Some(priv_pic.clone());
    app.s.storyboard.prepend_clip = Some(priv_clip.clone());
    app.s.edit.refs = vec![pub_pic.clone(), priv_pic.clone(), priv_extra.clone()];
    app.s.picture.refs = vec![priv_extra, pub_pic.clone()];
    app.s.animate.end_frame = Some(priv_pic.clone());
    app.s.edit_video.ref_image = Some(priv_pic);

    assert!(app.work("priv1").is_some(), "adult work accessible while adult mode is on");

    app.turn_off_adult();

    assert!(!app.s.adult);
    assert!(app.revealed.is_empty());
    assert!(app.work("priv1").is_none(), "adult work must not be returned when adult mode is off");
    assert!(app.work("pub1").is_some(), "public work must remain accessible");
    assert_eq!(app.picked, None);
    assert_eq!(app.filter, works::Filter::All);
    assert_eq!(app.stages.get(&Mode::Film), Some(&Stage::Source));
    assert_eq!(app.stages.get(&Mode::Studio), Some(&Stage::Source));
    assert!(app.target.is_none());
    assert_eq!(app.refs, vec![pub_pic.clone()]);
    assert!(app.storyboard_source.is_none());
    assert!(app.s.storyboard.prepend_clip.is_none());
    assert_eq!(app.s.edit.refs, vec![pub_pic.clone()]);
    assert_eq!(app.s.picture.refs, vec![pub_pic]);
    assert!(app.s.animate.end_frame.is_none());
    assert!(app.s.edit_video.ref_image.is_none());
}

#[test]
fn film_room_cast_add_toggle_autodetect_and_changed_fit() {
    let dir = std::env::temp_dir().join(format!("cubiculum-cast-ui-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let elena_ref1 = dir.join("elena1.png");
    let elena_ref2 = dir.join("elena2.png");
    let diner_ref = dir.join("diner.png");
    for p in [&elena_ref1, &elena_ref2, &diner_ref] {
        std::fs::write(p, b"png").unwrap();
    }

    let mut f = Film::new("Midnight Diner");
    let elena_id = f.add_cast("Elena", CastKind::Character);
    let diner_id = f.add_cast("Noir Diner", CastKind::Location);
    let lantern_id = f.add_cast("Brass Lantern", CastKind::Prop);
    assert_eq!(f.cast.len(), 3);
    assert_eq!(f.cast[0].kind, CastKind::Character);
    assert_eq!(f.cast[1].kind, CastKind::Location);
    assert_eq!(f.cast[2].kind, CastKind::Prop);

    f.cast[0].refs.push(elena_ref1.clone());
    f.cast[0].notes = "red trench coat".into();
    f.cast[1].refs.push(diner_ref.clone());

    // Auto-detection from @Elena in shot.picture.
    f.shots[0].start = Start::Picture;
    f.shots[0].picture = "@Elena sits by the rain-streaked window".into();
    assert_eq!(f.detected_cast_ids(0), vec![elena_id.clone()]);
    assert_eq!(f.shot_cast_refs(0), vec![elena_ref1.clone()]);

    // Explicitly toggling Noir Diner binds it alongside Elena in deterministic cast order.
    film::toggle_shot_cast(&mut f, 0, &diner_id);
    assert_eq!(f.shots[0].cast_ids, vec![diner_id.clone()]);
    assert_eq!(f.shot_cast_refs(0), vec![elena_ref1.clone(), diner_ref.clone()]);

    // Simulate a generated still work for shot 0, then update Elena's reference -> Fit::Changed!
    let req = f.ask_still(0, &[] as &[Arc<Work>]).unwrap();
    let still_work = Arc::new(Work {
        id: "still0".into(),
        file: dir.join("still0.png"),
        sha256: "s0".into(),
        made_unix: 1,
        task: req.task,
        source: None,
        group: None,
        parents: vec![],
        imported: false,
        adult: false,
        minor: false,
        favourite: false,
        width: 1024,
        height: 576,
        seconds: None,
        bytes: 10,
        model: "Qwen-Image-2.1".into(),
        warning: None,
        span: None,
        place: None,
        finish: None,
        film: Some(f.spot(0)),
    });
    let works = vec![still_work];
    assert_eq!(f.still_fit(0, &works), FilmFit::Good);

    f.cast[0].refs.push(elena_ref2);
    assert_eq!(f.still_fit(0, &works), FilmFit::Changed);

    // Toggling Noir Diner off removes its explicit binding, and remove_cast prunes cleanly.
    film::toggle_shot_cast(&mut f, 0, &diner_id);
    assert!(f.shots[0].cast_ids.is_empty());
    f.remove_cast(&lantern_id);
    assert_eq!(f.cast.len(), 2);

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
        s.app.open(vec![var(clip).into()]);
        s.until("the video", 25, |s| s.app.source().is_some_and(|p| p.media.is_some()) && s.app.models.is_some() && s.app.tools.is_some());
        let mut mask = Mask::new(848, 480);
        mask.begin((160.0 / 848.0, 0.5), 62.0 / 848.0, 0.0, false);
        s.app.source_mut().unwrap().mask = Some(Painting { mask, shown: None });
    };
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
    s.app.s.edit_video.start = 0.5;
    assert!(s.app.found_now().is_none());
    s.app.s.edit_video.start = 0.0;

    let before = s.app.works.len();
    s.app.s.edit_video.prompt = "a blue ball".into();
    s.app.run_panel();
    s.until("the edit", 400, |s| s.app.works.len() > before || s.app.problem.is_some());
    let edited = s.app.works.last().unwrap().clone();
    assert!(edited.place.as_deref().is_some_and(|p| p.is_file() && upscaler::track::moves(p)), "{:?} {:?}", edited.place, s.app.problem);
    s.click("PUT BACK INTO THE VIDEO");
    s.until("the whole video", 60, |s| s.app.works.len() > before + 1 || s.app.problem.is_some());
    assert!((s.app.works.last().unwrap().seconds.unwrap() - 4.0).abs() < 0.1);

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

/// A film from the plan to the finished file. Needs a throwaway APPDATA, UPSCALER_CONFIG with
/// FFmpeg and the stand-in for ComfyUI (`scripts/fake_comfyui.py`), and a clip in UPSCALER_TEST_CLIP.
#[test]
#[ignore]
fn a_film_is_planned_made_redone_and_exported() {
    use upscaler::look::Preset;
    use upscaler::studio::film::{Fit, Start};
    assert!(var("APPDATA").contains("scratchpad"), "this would use your own films");
    let mut s = Screen::new();
    s.app.s.folder = Some(PathBuf::from(var("APPDATA")).join("made"));
    s.click("FILM ROOM");
    s.wait("Name of a new film");
    s.app.room.start(upscaler::studio::film::Film::new("The lighthouse"));
    s.until("the models", 25, |s| s.app.models.is_some() && s.app.tools.is_some());
    fn film(s: &mut Screen) -> &mut upscaler::studio::film::Film {
        s.app.room.open.as_mut().unwrap()
    }

    s.click("+ SHOT");
    s.click("SHOT BEFORE");
    s.click("+ SHOT");
    s.click("+ SHOT");
    s.frame(vec![]);
    let f = film(&mut s);
    assert_eq!((f.shots.len(), f.start(1), f.start(2)), (4, Start::CarryOn, Start::Picture));
    for (n, (picture, motion)) in [("a lighthouse at dusk", "waves roll in"), ("", "the lamp turns on"), ("a keeper on the stairs", "the keeper climbs")].into_iter().enumerate() {
        (f.shots[n].picture, f.shots[n].motion, f.shots[n].length) = (picture.into(), motion.into(), upscaler::animate::Length::S2);
    }
    s.click("EXPORT");
    assert!(s.app.queue.jobs.is_empty(), "nothing to export yet");
    assert_eq!(s.app.room.shot, 3);
    s.app.open(vec![var("UPSCALER_TEST_CLIP").into()]);
    s.until("a fifth shot", 25, |s| s.app.room.open.as_ref().unwrap().shots.get(4).is_some_and(|s| s.own_seconds.is_some()));
    film(&mut s).shots.remove(3);

    s.click("MAKE 2 PICTURES");
    s.until("the pictures", 60, |s| s.app.works.len() == 2 && s.app.queue.jobs.is_empty());
    s.wait("MAKE CLIPS");
    for n in [0, 2] {
        s.app.room.shot = n;
        s.click("APPROVE");
    }
    s.click("MAKE 3 CLIPS");
    s.until("the clips", 90, |s| (s.app.works.len() == 5 && s.app.queue.jobs.is_empty()) || s.app.problem.is_some());
    assert_eq!(s.app.problem, None);
    s.wait("READY");
    let works = s.app.works.clone();
    assert!((0..4).all(|n| s.app.room.open.as_ref().unwrap().clip_fit(n, &works) == Fit::Good));
    let clip = |s: &Screen, n: usize| s.app.room.open.as_ref().unwrap().clip(n, &s.app.works).unwrap().clone();
    let greys = |s: &Screen, file: &Path| -> Vec<u8> {
        let tools = s.app.tools.clone().unwrap().unwrap();
        let out = tools.ffmpeg().args(["-v", "error", "-i"]).arg(file).args(["-vf", "crop=2:2:100:100,format=yuv420p,extractplanes=y", "-f", "rawvideo", "-"]).output().unwrap();
        out.stdout.chunks(4).map(|c| c[0]).collect()
    };
    let (first, second) = (greys(&s, &clip(&s, 0).file), greys(&s, &clip(&s, 1).file));
    assert!(first.last().unwrap().abs_diff(second[0]) <= 1, "{first:?} {second:?}");

    s.frame(vec![]);
    let tile = |s: &Screen, n: usize| s.texts.iter().filter(|(t, _)| *t == format!("{n}") || *t == format!("↳{n}")).max_by(|a, b| a.1.top().total_cmp(&b.1.top())).unwrap().1;
    let next = tile(&s, 2);
    let edge = egui::pos2(next.left() - 9.0 - 5.0 - 3.0, next.top() + 40.0);
    s.press(edge, edge - Vec2::new(17.0, 0.0));
    let off = film(&mut s).shots[0].off_end;
    assert!((0.3..0.55).contains(&off), "trimmed by {off}");
    let failed = s.app.works.iter().rev().find(|w| w.film == Some(s.app.room.open.as_ref().unwrap().spot(1))).unwrap().clone();
    let id = s.app.queue.add(Request { task: failed.task.clone(), source: failed.source.clone(), group: None, finish: Default::default(), film: failed.film.clone() });
    s.app.queue.finished(id, Some("no memory".into()));
    s.wait("FAILED");
    s.click("REMAKE 1 OUT OF DATE");
    s.until("the second again", 60, |s| s.app.works.len() == 6 && s.app.queue.jobs.is_empty());
    let works = s.app.works.clone();
    assert!((0..4).all(|n| s.app.room.open.as_ref().unwrap().clip_fit(n, &works) == Fit::Good));

    let ids = |s: &Screen| s.app.room.open.as_ref().unwrap().shots.iter().map(|s| s.id.clone()).collect::<Vec<_>>();
    let before = ids(&s);
    s.frame(vec![]);
    let (from, to) = (tile(&s, 3).center() + Vec2::new(25.0, 30.0), tile(&s, 1).center() + Vec2::new(5.0, 30.0));
    s.press(from, to);
    assert_eq!(ids(&s), [&before[2], &before[0], &before[1], &before[3]].map(Clone::clone));
    let mut now = film(&mut s).shots.clone();
    now.sort_by_key(|x| before.iter().position(|b| *b == x.id));
    film(&mut s).shots = now;

    s.app.room.shot = 2;
    s.app.room.show_clip = false;
    s.click("CHANGE IT");
    s.wait("FOR SHOT 3 OF The lighthouse");
    s.app.s.edit.prompt = "a lantern in the hand".into();
    s.until("the picture", 25, |s| s.app.source().is_some_and(|p| p.media.is_some()));
    s.app.run_panel();
    s.until("the change", 60, |s| s.app.works.len() == 7 && s.app.queue.jobs.is_empty());
    s.click("◀ FILM");
    let works = s.app.works.clone();
    let f = film(&mut s);
    assert_eq!((f.takes(2, false, &works).len(), f.is_approved(2, &works), f.clip_fit(2, &works)), (2, false, Fit::OutOfDate));
    f.shots[2].still = Some(f.takes(2, false, &works)[0].id.clone());

    s.click("WHOLE FILM");
    film(&mut s).look.preset = Preset::Mono;
    s.click("PLAY");
    s.until("the quick version", 60, |s| s.app.room.draft.is_none());
    assert_eq!(s.app.problem, None);
    s.click("EXPORT");
    s.until("the film", 90, |s| s.app.works.len() == 8 && s.app.queue.jobs.is_empty() || s.app.problem.is_some());
    assert_eq!(s.app.problem, None);
    let made = s.app.works.last().unwrap().clone();
    let own = film(&mut s).shots[3].own_seconds.unwrap();
    let (trimmed, third) = (33 - (off * 16.0).round() as usize, 33);
    let frames = greys(&s, &made.file);
    let whole = trimmed + 32 + third + (own * 16.0).round() as usize;
    assert!(frames.len().abs_diff(whole) <= 1, "{} frames instead of {whole}", frames.len());
    let joined = &frames[..trimmed + 32];
    assert!(joined.windows(2).all(|w| (-1..=2).contains(&(i32::from(w[1]) - i32::from(w[0])))) && !joined.windows(4).any(|w| w[0] == w[3]), "{joined:?}");
    assert!(made.imported && made.parents.len() == 3, "{:?}", made.parents);
    s.wait("BACK TO THE SHOTS");

    s.click("◀ BACK TO THE SHOTS");
    s.click("WHOLE FILM");
    s.click("MP4");
    s.click("PRORES");
    assert_eq!(film(&mut s).format, Some(upscaler::options::Codec::ProRes));
    s.click("EXPORT");
    s.until("the film for editing", 90, |s| s.app.works.len() == 9 && s.app.queue.jobs.is_empty() || s.app.problem.is_some());
    assert_eq!(s.app.problem, None);
    let edit = s.app.works.last().unwrap().clone();
    assert_eq!((edit.file.extension().unwrap().to_str(), greys(&s, &edit.file).len()), (Some("mov"), frames.len()));
    s.wait("BACK TO THE SHOTS");

    let plan = film(&mut s).clone();
    s.click("◀ BACK TO THE SHOTS");
    let in_the_way = PathBuf::from(var("APPDATA")).join("Cubiculum").join("films").join(format!("{}.partial.json", plan.id));
    std::fs::create_dir(&in_the_way).unwrap();
    film(&mut s).name = "Another name".into();
    s.click("◀ FILMS");
    s.frame(vec![]);
    assert!(s.app.room.open.is_some() && s.app.problem.as_ref().is_some_and(|p| p.contains("couldn't be saved")), "{:?}", s.app.problem);
    std::fs::remove_dir(&in_the_way).unwrap();
    film(&mut s).name = plan.name.clone();
    s.click("◀ FILMS");
    drop(s);
    let mut s = Screen::new();
    s.click("FILM ROOM");
    s.wait("4 shots, 4 with a clip");
    s.click("OPEN");
    s.frame(vec![]);
    assert_eq!(film(&mut s), &plan);
    s.click("◀ FILMS");
    s.click("DELETE");
    s.wait("Move the plan and the cut of");
    s.click("CANCEL");
    upscaler::comfy::stop_server();
}

#[test]
fn close_guard_blocks_close_while_busy_and_allows_idle_or_confirmed_close() {
    let mut s = Screen::new();
    s.frame(vec![]);
    assert!(!s.app.is_busy_working());

    // Closing while idle does NOT emit CancelClose or open the guard modal.
    s.0.frame(vec![], true);
    assert!(!s.commands.contains(&egui::ViewportCommand::CancelClose));
    s.frame(vec![]);
    assert!(!s.shows("STILL WORKING"));

    // Simulate an active render job: close_requested() must cancel close and show STILL WORKING.
    s.app.running = Some((
        42,
        Cancel::default(),
        Progress { stage: "Sampling step 4 of 8".into(), fraction: Some(0.5), ..Default::default() },
    ));
    assert!(s.app.is_busy_working());
    s.0.frame(vec![], true);
    assert!(s.commands.contains(&egui::ViewportCommand::CancelClose));
    s.wait("STILL WORKING");
    assert!(s.shows("KEEP WORKING"));
    assert!(s.shows("STOP & CLOSE"));

    // Clicking KEEP WORKING dismisses the guard without setting confirm_exit.
    s.click("KEEP WORKING");
    assert!(s.app.ask.is_none());
    assert!(!s.app.confirm_exit);

    // Trying to close again still intercepts; clicking STOP & CLOSE sets confirm_exit and emits Close.
    s.0.frame(vec![], true);
    assert!(s.commands.contains(&egui::ViewportCommand::CancelClose));
    s.wait("STILL WORKING");

    let pos = s.texts.iter().rfind(|(t, _)| t == "STOP & CLOSE").expect("STOP & CLOSE button").1.center();
    let down = egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE };
    let up = egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE };
    s.0.frame(vec![egui::Event::PointerMoved(pos)], false);
    s.0.frame(vec![down], false);
    s.0.frame(vec![up], false);
    assert!(s.app.confirm_exit);
    assert!(s.commands.contains(&egui::ViewportCommand::Close));
}

#[test]
fn debounced_draft_autosave_flushes_prompts_shots_and_camera_motion() {
    use upscaler::studio::finish::FinishScale;
    use upscaler::studio::store::Store;

    let ctx = egui::Context::default();
    let mut app = App::new(&ctx, None);
    let dir = std::env::temp_dir().join(format!("cubiculum-autosave-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.json");
    app.settings_path = Some(path.clone());

    let t0 = Instant::now();
    app.s.picture.prompt = "sunset over steel bridge".into();
    app.s.camera_motion = Some("Orbit".into());
    app.s.storyboard.shots[0].prompt = "camera glides forward".into();
    app.finish.scale = FinishScale::Hd;

    // First poll marks dirty timestamp without writing before 1.5 s.
    app.poll_settings_autosave(t0);
    assert!(app.settings_dirty_since.is_some());
    assert!(!path.exists());

    // Continued typing at +800 ms still waits for the 1.5 s debounce window.
    app.s.picture.prompt.push_str(", 35mm film");
    app.poll_settings_autosave(t0 + Duration::from_millis(800));
    assert!(!path.exists());

    // At +1.6 s, draft settings flush atomically to disk and clear the dirty flag.
    app.poll_settings_autosave(t0 + Duration::from_millis(1600));
    assert!(app.settings_dirty_since.is_none());
    assert_eq!(app.last_saved_settings, app.s);

    let disk: Settings = Store::at(path).read().unwrap();
    assert_eq!(disk.picture.prompt, "sunset over steel bridge, 35mm film");
    assert_eq!(disk.camera_motion.as_deref(), Some("Orbit"));
    assert_eq!(disk.storyboard.shots[0].prompt, "camera glides forward");
    assert_eq!(disk.finish.scale, FinishScale::Hd);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn diagnostics_report_includes_telemetry_and_omits_private_strings() {
    let ctx = egui::Context::default();
    let mut app = App::new(&ctx, None);
    app.s.adult = false;
    app.s.folder = Some(PathBuf::from("C:\\Users\\SecretPersonName\\Pictures\\SecretVault"));
    app.s.picture.prompt = "SECRET_PICTURE_PROMPT_101".into();
    app.s.edit.prompt = "SECRET_EDIT_PROMPT_102".into();
    app.s.clip.prompt = "SECRET_CLIP_PROMPT_103".into();
    app.s.animate.prompt = "SECRET_ANIMATE_PROMPT_104".into();
    app.s.edit_video.prompt = "SECRET_VIDEO_PROMPT_105".into();
    app.s.storyboard.shots[0].prompt = "SECRET_STORYBOARD_PROMPT_106".into();
    app.url_input = "https://example.com/media.png?token=SECRET_TOKEN_XYZ".into();
    app.search = "SECRET_SEARCH_QUERY".into();

    let mk = |id: &str, adult: bool, fav: bool| {
        Arc::new(Work {
            id: id.into(),
            file: PathBuf::from(format!("C:\\SecretVault\\secret_file_{id}.png")),
            sha256: "abc".into(),
            made_unix: 1,
            task: Task::Picture(create::PictureChoices { prompt: format!("SECRET_WORK_PROMPT_{id}"), ..Default::default() }),
            source: Some(PathBuf::from("C:\\SecretVault\\secret_source.png")),
            group: None,
            parents: vec![],
            imported: false,
            adult,
            minor: false,
            favourite: fav,
            width: 1024,
            height: 1024,
            seconds: None,
            bytes: 128,
            model: "Qwen-Image-2.1".into(),
            warning: None,
            span: None,
            place: None,
            finish: None,
            film: None,
        })
    };
    app.works = vec![mk("pub1", false, true), mk("priv1", true, true)];
    app.queue.add(Request {
        task: Task::Picture(create::PictureChoices { prompt: "SECRET_QUEUE_PROMPT_107".into(), ..Default::default() }),
        source: Some(PathBuf::from("C:\\SecretVault\\secret_input.png")),
        group: None,
        finish: Default::default(),
        film: None,
    });

    let report = app.diagnostics_report();
    assert!(report.contains(&format!("Cubiculum v{}", env!("CARGO_PKG_VERSION"))), "{report}");
    assert!(report.contains("System RAM:"), "{report}");
    assert!(report.contains("GPU:"), "{report}");
    assert!(report.contains("ComfyUI:"), "{report}");
    assert!(report.contains("FFmpeg:"), "{report}");
    assert!(report.contains("ONNX & Finishing:"), "{report}");
    assert!(report.contains("Scratch free disk:"), "{report}");
    assert!(report.contains("Queue: running=0 | waiting=1 | failed=0"), "{report}");
    assert!(report.contains("Gallery: works=1 | favorites=1"), "{report}");

    for forbidden in ["SECRET_", "SecretPersonName", "SecretVault", "secret_file", "secret_source", "secret_input"] {
        assert!(!report.contains(forbidden), "leaked {forbidden:?} in diagnostics:\n{report}");
    }
}

#[test]
fn keyboard_shortcuts_switch_rooms_size_brush_undo_redo_and_navigate_works() {
    let mut s = Screen::new();
    s.frame(vec![]);

    let ctrl = egui::Modifiers { command: true, ctrl: true, ..Default::default() };
    let ctrl_shift = egui::Modifiers { command: true, ctrl: true, shift: true, ..Default::default() };
    let tap = |s: &mut Screen, k: egui::Key, modifiers: egui::Modifiers| {
        s.frame(vec![egui::Event::Key { key: k, physical_key: None, pressed: true, repeat: false, modifiers }]);
        s.frame(vec![egui::Event::Key { key: k, physical_key: None, pressed: false, repeat: false, modifiers }]);
    };

    // Ctrl+1 / Ctrl+2 / Ctrl+3 switch directly between STUDIO, FILM ROOM, and GALLERY.
    assert_eq!(s.app.mode, Mode::Studio);
    tap(&mut s, egui::Key::Num2, ctrl);
    assert_eq!(s.app.mode, Mode::Film);
    tap(&mut s, egui::Key::Num3, ctrl);
    assert_eq!(s.app.mode, Mode::Gallery);
    tap(&mut s, egui::Key::Num1, ctrl);
    assert_eq!(s.app.mode, Mode::Studio);

    // Load an editable image onto Stage: 'B' toggles brush mode on, '[' / ']' resize within bounds.
    s.app.work_on_with("stage_target.png".into(), TargetKind::Image, StudioIntent::Animate);
    tap(&mut s, egui::Key::B, egui::Modifiers::NONE);
    assert!(s.app.brush.on);
    assert_eq!(s.app.intent, StudioIntent::EditImage);

    let initial_r = s.app.brush.radius;
    tap(&mut s, egui::Key::CloseBracket, egui::Modifiers::NONE);
    let grown_r = s.app.brush.radius;
    assert!(grown_r > initial_r && grown_r <= BRUSH_RADIUS_MAX);
    tap(&mut s, egui::Key::OpenBracket, egui::Modifiers::NONE);
    assert!(s.app.brush.radius < grown_r && s.app.brush.radius >= BRUSH_RADIUS_MIN);

    // Clamp verification at both extremes.
    for _ in 0..40 {
        tap(&mut s, egui::Key::CloseBracket, egui::Modifiers::NONE);
    }
    assert!((s.app.brush.radius - BRUSH_RADIUS_MAX).abs() < 1e-6);
    for _ in 0..60 {
        tap(&mut s, egui::Key::OpenBracket, egui::Modifiers::NONE);
    }
    assert!((s.app.brush.radius - BRUSH_RADIUS_MIN).abs() < 1e-6);

    // Brush Ctrl+Z (undo) and Ctrl+Y / Ctrl+Shift+Z (redo).
    let mut mask = Mask::new(256, 256);
    mask.begin((0.3, 0.5), 0.08, 0.0, false);
    s.app.source_mut().unwrap().mask = Some(Painting { mask, shown: None });
    assert!(!s.app.source().unwrap().mask.as_ref().unwrap().mask.can_redo());

    tap(&mut s, egui::Key::Z, ctrl);
    assert!(s.app.source().unwrap().mask.as_ref().unwrap().mask.is_empty());
    assert!(s.app.source().unwrap().mask.as_ref().unwrap().mask.can_redo());

    tap(&mut s, egui::Key::Y, ctrl);
    assert!(!s.app.source().unwrap().mask.as_ref().unwrap().mask.is_empty());
    assert!(!s.app.source().unwrap().mask.as_ref().unwrap().mask.can_redo());

    tap(&mut s, egui::Key::Z, ctrl);
    tap(&mut s, egui::Key::Z, ctrl_shift);
    assert!(!s.app.source().unwrap().mask.as_ref().unwrap().mask.is_empty());

    // Pressing 'B' again exits brush mode.
    tap(&mut s, egui::Key::B, egui::Modifiers::NONE);
    assert!(!s.app.brush.on);

    // Gallery navigation (ArrowLeft / ArrowRight respecting s.adult), 'F' favorite toggle, and 'Delete'.
    let mk_work = |id: &str, adult: bool| {
        Arc::new(Work {
            id: id.into(),
            file: PathBuf::from(format!("{id}.png")),
            sha256: id.into(),
            made_unix: 10,
            task: Task::Picture(create::PictureChoices { prompt: id.into(), ..Default::default() }),
            source: None,
            group: None,
            parents: vec![],
            imported: false,
            adult,
            minor: false,
            favourite: false,
            width: 512,
            height: 512,
            seconds: None,
            bytes: 10,
            model: String::new(),
            warning: None,
            span: None,
            place: None,
            finish: None,
            film: None,
        })
    };
    s.app.s.adult = false;
    s.app.works = vec![mk_work("older_pub", false), mk_work("mid_private", true), mk_work("newer_pub", false)];
    s.app.works_version = s.app.works_version.wrapping_add(1);

    tap(&mut s, egui::Key::Num3, ctrl);
    assert_eq!(s.app.mode, Mode::Gallery);
    assert_eq!(s.app.picked, None);

    // First ArrowRight selects newest visible work ("newer_pub"); next steps to "older_pub", skipping "mid_private"!
    tap(&mut s, egui::Key::ArrowRight, egui::Modifiers::NONE);
    assert_eq!(s.app.picked.as_deref(), Some("newer_pub"));
    tap(&mut s, egui::Key::ArrowRight, egui::Modifiers::NONE);
    assert_eq!(s.app.picked.as_deref(), Some("older_pub"));
    tap(&mut s, egui::Key::ArrowLeft, egui::Modifiers::NONE);
    assert_eq!(s.app.picked.as_deref(), Some("newer_pub"));

    // 'F' toggles favorite on "newer_pub".
    assert!(!s.app.work("newer_pub").unwrap().favourite);
    tap(&mut s, egui::Key::F, egui::Modifiers::NONE);
    assert!(s.app.work("newer_pub").unwrap().favourite);
    tap(&mut s, egui::Key::F, egui::Modifiers::NONE);
    assert!(!s.app.work("newer_pub").unwrap().favourite);

    // 'Delete' opens Recycle Bin confirmation for "newer_pub".
    tap(&mut s, egui::Key::Delete, egui::Modifiers::NONE);
    assert!(matches!(&s.app.ask, Some(Ask::Delete(ids)) if ids == &vec!["newer_pub".to_string()]));
}

#[test]
fn format_window_title_formats_idle_progress_truncation_and_queued() {
    assert_eq!(format_window_title(None, 0), "Cubiculum");
    assert_eq!(format_window_title(None, 4), "Cubiculum");

    let p = Progress { stage: "Step 8 of 20".into(), fraction: Some(0.42), ..Default::default() };
    assert_eq!(format_window_title(Some(&p), 0), "Cubiculum · 42% · Step 8 of 20");
    assert_eq!(format_window_title(Some(&p), 2), "Cubiculum · 42% · Step 8 of 20 · +2 queued");

    let no_frac = Progress { stage: "Loading model".into(), fraction: None, ..Default::default() };
    assert_eq!(format_window_title(Some(&no_frac), 0), "Cubiculum · Loading model");
    assert_eq!(format_window_title(Some(&no_frac), 1), "Cubiculum · Loading model · +1 queued");

    let empty_stage = Progress { stage: "   ".into(), fraction: None, ..Default::default() };
    assert_eq!(format_window_title(Some(&empty_stage), 0), "Cubiculum · Working");

    let long = Progress { stage: "Sampling very detailed cinematic frame pass step 12 of 40".into(), fraction: Some(0.5), ..Default::default() };
    let formatted = format_window_title(Some(&long), 0);
    assert!(formatted.starts_with("Cubiculum · 50% · ") && formatted.ends_with('…'), "{formatted}");

    // App::sync_window_title only emits ViewportCommand::Title when the title changes.
    let mut s = Screen::new();
    s.frame(vec![]);
    assert!(!s.commands.iter().any(|c| matches!(c, egui::ViewportCommand::Title(_))));

    s.app.running = Some((1, Cancel::default(), Progress { stage: "Step 8 of 20".into(), fraction: Some(0.42), ..Default::default() }));
    s.frame(vec![]);
    assert!(s.commands.contains(&egui::ViewportCommand::Title("Cubiculum · 42% · Step 8 of 20".into())));

    // Same progress on next frame does NOT re-emit Title.
    s.frame(vec![]);
    assert!(!s.commands.iter().any(|c| matches!(c, egui::ViewportCommand::Title(_))));

    // Returning to idle restores "Cubiculum".
    s.app.running = None;
    s.frame(vec![]);
    assert!(s.commands.contains(&egui::ViewportCommand::Title("Cubiculum".into())));
}

#[test]
fn recent_prompts_skips_private_blanks_dedups_case_insensitively_and_caps() {
    let mk = |id: &str, prompt: &str, adult: bool| {
        Arc::new(Work {
            id: id.into(),
            file: PathBuf::from(format!("{id}.png")),
            sha256: id.into(),
            made_unix: 1,
            task: Task::Picture(create::PictureChoices { prompt: prompt.into(), ..Default::default() }),
            source: None,
            group: None,
            parents: vec![],
            imported: false,
            adult,
            minor: false,
            favourite: false,
            width: 512,
            height: 512,
            seconds: None,
            bytes: 10,
            model: String::new(),
            warning: None,
            span: None,
            place: None,
            finish: None,
            film: None,
        })
    };

    let works = vec![
        mk("1", "oldest prompt", false),
        mk("2", "   ", false),
        mk("3", "Sunset Bridge", false),
        mk("4", "PRIVATE_SECRET_PROMPT", true),
        mk("5", "Neon Alley", false),
        mk("6", "  sunset bridge  ", false),
        mk("7", "Alpine Cabin", false),
    ];

    let all = recent_prompts(&works, 15);
    assert_eq!(all, vec!["Alpine Cabin", "sunset bridge", "Neon Alley", "oldest prompt"]);
    assert!(!all.iter().any(|p| p.contains("PRIVATE")));

    let capped = recent_prompts(&works, 2);
    assert_eq!(capped, vec!["Alpine Cabin", "sunset bridge"]);
    assert!(recent_prompts(&works, 0).is_empty());
}

#[test]
fn active_still_image_path_and_png_decode_work() {
    let ctx = egui::Context::default();
    let mut app = App::new(&ctx, None);
    app.s = Settings::default();

    // Empty stage has no copyable still image.
    assert_eq!(app.active_still_image_path(), None);

    // Stage image target is copyable; Stage video target is not.
    app.work_on_with("staged.png".into(), TargetKind::Image, StudioIntent::EditImage);
    assert_eq!(app.active_still_image_path().as_deref(), Some(Path::new("staged.png")));
    app.work_on_with("clip.mp4".into(), TargetKind::Video, StudioIntent::EditVideo);
    assert_eq!(app.active_still_image_path(), None);

    let mk = |id: &str, file: &str, adult: bool, is_clip: bool| {
        Arc::new(Work {
            id: id.into(),
            file: PathBuf::from(file),
            sha256: id.into(),
            made_unix: 1,
            task: if is_clip {
                Task::Clip(create::ClipChoices { prompt: "motion".into(), ..Default::default() })
            } else {
                Task::Picture(create::PictureChoices { prompt: "still".into(), ..Default::default() })
            },
            source: None,
            group: None,
            parents: vec![],
            imported: false,
            adult,
            minor: false,
            favourite: false,
            width: 512,
            height: 512,
            seconds: is_clip.then_some(3.0),
            bytes: 10,
            model: String::new(),
            warning: None,
            span: None,
            place: None,
            finish: None,
            film: None,
        })
    };

    app.s.adult = true;
    app.works = vec![
        mk("still1", "still1.png", false, false),
        mk("clip1", "clip1.mp4", false, true),
        mk("priv1", "priv1.png", true, false),
    ];

    // Stage::Work resolves visible still, ignores clip and unrevealed private work.
    app.set_stage(Stage::Work("still1".into()));
    assert_eq!(app.active_still_image_path().as_deref(), Some(Path::new("still1.png")));
    app.set_stage(Stage::Work("clip1".into()));
    assert_eq!(app.active_still_image_path(), None);
    app.set_stage(Stage::Work("priv1".into()));
    assert_eq!(app.active_still_image_path(), None);
    app.revealed.insert("priv1".into());
    assert_eq!(app.active_still_image_path().as_deref(), Some(Path::new("priv1.png")));

    // Gallery selection resolves still and ignores clip.
    app.switch_mode(Mode::Gallery);
    app.picked = Some("still1".into());
    assert_eq!(app.active_still_image_path().as_deref(), Some(Path::new("still1.png")));
    app.picked = Some("clip1".into());
    assert_eq!(app.active_still_image_path(), None);

    // Native PNG decode works without FFmpeg.
    let dir = std::env::temp_dir().join(format!("cubiculum-copy-png-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let png_path = dir.join("sample.png");
    let pixels = vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255];
    let encoded = upscaler::ui::encode_png_rgba(2, 2, &pixels).unwrap();
    std::fs::write(&png_path, &encoded).unwrap();
    let (w, h, rgba) = decode_image_rgba(&png_path, None).unwrap();
    assert_eq!((w, h, rgba), (2, 2, pixels));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn window_geometry_and_last_mode_persist_without_dirtying_idle_frames() {
    let mut s = Screen::new();
    s.frame(vec![]);
    assert_eq!(s.app.mode, Mode::Studio);
    assert!(s.app.settings_dirty_since.is_none(), "idle startup must not mark settings dirty");

    // Switching room updates last_mode and marks settings dirty on autosave poll.
    s.app.switch_mode(Mode::Gallery);
    assert_eq!(s.app.s.last_mode.as_deref(), Some("gallery"));
    s.app.poll_settings_autosave(Instant::now());
    assert!(s.app.settings_dirty_since.is_some());

    // Saving clears dirty state; subsequent idle frame stays clean.
    s.app.save_settings();
    assert!(s.app.settings_dirty_since.is_none());
    s.frame(vec![]);
    assert!(s.app.settings_dirty_since.is_none());

    // Mode key round-trip.
    for m in Mode::ALL {
        assert_eq!(Mode::from_key(m.as_key()), Some(m));
    }
    assert_eq!(Mode::from_key("unknown"), None);
}

#[test]
fn readiness_issue_and_dismissible_studio_strip_behave_cleanly() {
    let mut s = Screen::new();
    // While scanning (models = None), no false readiness issue is shown.
    s.app.models = None;
    assert!(s.app.readiness_issue().is_none());

    // Missing ComfyUI produces a readiness issue and renders the Studio banner.
    s.app.models = Some(Models {
        comfy: Err("ComfyUI is not installed.".into()),
        picture: Err("ComfyUI is not installed.".into()),
        picture_loras: vec![],
        clip: vec![],
        clip_loras: vec![],
        wan: WanInventory::default(),
        wan_loras: vec![],
        v2v: V2vInventory::default(),
        v2v_loras: vec![],
    });
    let (headline, detail) = s.app.readiness_issue().expect("missing ComfyUI readiness issue");
    assert!(headline.contains("ComfyUI"), "{headline}");
    assert!(detail.contains("ComfyUI"), "{detail}");

    s.frame(vec![]);
    assert!(s.shows("COMFYUI NOT FOUND"));
    assert!(s.shows("MODELS & UPDATES"));

    // Clicking MODELS & UPDATES opens the Models & Updates drawer.
    s.click("MODELS & UPDATES");
    assert!(s.app.models_drawer.open);
    s.app.models_drawer.open = false;
    s.frame(vec![]);

    // Dismissing hides the strip for the rest of the session.
    s.app.readiness_dismissed = true;
    s.frame(vec![]);
    assert!(!s.shows("COMFYUI NOT FOUND"));
}

#[test]
fn officina_exe_for_prefers_officina_gui_and_falls_back_to_upscaler_gui() {
    let dir = std::env::temp_dir().join(format!("cubiculum-officina-exe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cur = dir.join("cubiculum.exe");

    assert_eq!(officina_exe_for(&cur), dir.join("upscaler-gui.exe"));
    std::fs::write(dir.join("officina-gui.exe"), b"exe").unwrap();
    assert_eq!(officina_exe_for(&cur), dir.join("officina-gui.exe"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn collapsible_queue_rail_starts_collapsed_and_auto_expands_on_enqueue() {
    let mut s = Screen::new();
    s.frame(vec![]);
    assert!(!s.app.queue_rail_open, "empty queue rail starts collapsed to reclaim canvas space");
    assert!(s.shows("QUEUE [0]"));

    // Clicking the header QUEUE pill expands the rail; clicking ◀ inside the rail collapses it.
    s.click("QUEUE [0]");
    assert!(s.app.queue_rail_open);
    assert!(s.shows("Queue is idle."));
    s.click("◀");
    assert!(!s.app.queue_rail_open);

    // Enqueueing a job via Msg::Checked auto-expands the Queue rail.
    let req = Request {
        task: Task::Picture(create::PictureChoices { prompt: "steel bridge".into(), ..Default::default() }),
        source: None,
        group: None,
        finish: Default::default(),
        film: None,
    };
    let _ = s.app.tx.send(Msg::Checked(vec![req], Ok(())));
    s.frame(vec![]);
    assert!(s.app.queue_rail_open, "enqueuing a job must auto-expand the Queue rail");
    assert_eq!(s.app.queue.jobs.len(), 1);
    assert!(s.shows("QUEUE [1]"));
}

#[test]
fn gallery_media_type_filter_filters_images_and_videos_cleanly() {
    let ctx = egui::Context::default();
    let mut app = App::new(&ctx, None);
    app.s = Settings::default();
    let mk = |id: &str, is_clip: bool| {
        Arc::new(Work {
            id: id.into(),
            file: PathBuf::from(if is_clip { format!("{id}.mp4") } else { format!("{id}.png") }),
            sha256: id.into(),
            made_unix: 1,
            task: if is_clip {
                Task::Clip(create::ClipChoices { prompt: id.into(), ..Default::default() })
            } else {
                Task::Picture(create::PictureChoices { prompt: id.into(), ..Default::default() })
            },
            source: None,
            group: None,
            parents: vec![],
            imported: false,
            adult: false,
            minor: false,
            favourite: false,
            width: 512,
            height: 512,
            seconds: is_clip.then_some(3.0),
            bytes: 10,
            model: String::new(),
            warning: None,
            span: None,
            place: None,
            finish: None,
            film: None,
        })
    };
    app.works = vec![mk("img1", false), mk("vid1", true), mk("img2", false)];
    app.works_version = app.works_version.wrapping_add(1);

    app.media_filter = works::MediaFilter::All;
    let all: Vec<String> = works::shown(&mut app).into_iter().map(|w| w.id.clone()).collect();
    assert_eq!(all, vec!["img2", "vid1", "img1"]);

    app.media_filter = works::MediaFilter::Images;
    let imgs: Vec<String> = works::shown(&mut app).into_iter().map(|w| w.id.clone()).collect();
    assert_eq!(imgs, vec!["img2", "img1"]);

    app.media_filter = works::MediaFilter::Videos;
    let vids: Vec<String> = works::shown(&mut app).into_iter().map(|w| w.id.clone()).collect();
    assert_eq!(vids, vec!["vid1"]);
}

#[test]
fn comfyui_settings_fallback_path_is_used_when_config_is_unset() {
    let ctx = egui::Context::default();
    let mut app = App::new(&ctx, None);
    app.config = Config::default();
    app.s.comfyui_dir = Some(PathBuf::from("D:\\MissingComfyRoot"));
    app.s.comfyui_models_dir = Some(PathBuf::from("D:\\MissingComfyModels"));

    let (root, models) = studio::effective_comfy_paths(&app.config, &app.s);
    assert_eq!(root, PathBuf::from("D:\\MissingComfyRoot"));
    assert_eq!(models, PathBuf::from("D:\\MissingComfyModels"));

    // Models::find probes the Settings fallback path when Config has no explicit comfyui override.
    let probed = Models::find(&app.config, &app.s);
    assert!(probed.comfy.is_err());

    // An explicit officina.toml Config path still takes priority over Settings fallback.
    app.config.comfyui = PathBuf::from("C:\\ConfigComfy");
    let (root2, models2) = studio::effective_comfy_paths(&app.config, &app.s);
    assert_eq!(root2, PathBuf::from("C:\\ConfigComfy"));
    assert_eq!(models2, PathBuf::from("D:\\MissingComfyModels"));
}

/// Presses the × beside a member of the cast. Other parts of the window have one too, and notes
/// such as "ComfyUI was not found" move everything down when they appear.
fn press_cast_x(s: &mut Screen, name: &str) {
    let find = |s: &Screen| {
        let row = s.texts.iter().find(|(t, _)| t == name)?.1.center().y;
        let x = s.texts.iter().filter(|(t, r)| t == "×" && (r.center().y - row).abs() < 12.0).map(|(_, r)| r.center());
        x.max_by(|a, b| a.x.total_cmp(&b.x))
    };
    for _ in 0..200 {
        let before = find(s);
        s.frame(vec![]);
        s.frame(vec![]);
        if let Some(at) = before.filter(|_| find(s) == before) {
            s.press(at, at);
            if matches!(s.app.ask, Some(Ask::DeleteCast { .. })) {
                return;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("no × beside the cast member: {:?}", s.texts);
}

#[test]
fn film_shot_and_cast_deletions_require_confirmation() {
    let mut s = Screen::new();
    let mut f = Film::new("Test Cut");
    f.shots.push(upscaler::studio::film::Shot::default());
    f.add_cast("Elena", CastKind::Character);
    assert_eq!(f.shots.len(), 2);
    assert_eq!(f.cast.len(), 1);

    s.app.room.start(f);
    s.app.switch_mode(Mode::Film);
    s.frame(vec![]);

    // Clicking the Cast member's × button opens Ask::DeleteCast instead of deleting immediately.
    press_cast_x(&mut s, "Elena");
    assert!(matches!(&s.app.ask, Some(Ask::DeleteCast { name, .. }) if name == "Elena"));
    assert_eq!(s.app.room.open.as_ref().unwrap().cast.len(), 1);

    // Cancelling preserves Elena; confirming removes Elena.
    s.wait("REMOVE CAST MEMBER");
    s.click("CANCEL");
    assert!(s.app.ask.is_none());
    assert_eq!(s.app.room.open.as_ref().unwrap().cast.len(), 1);

    press_cast_x(&mut s, "Elena");
    s.wait("REMOVE CAST MEMBER");
    s.click("REMOVE");
    assert!(s.app.ask.is_none());
    assert!(s.app.room.open.as_ref().unwrap().cast.is_empty());

    // Collapse CAST & LOCATIONS so REMOVE THIS SHOT is above the ScrollArea fold.
    s.click("CAST & LOCATIONS");
    s.frame(vec![]);

    // Clicking REMOVE THIS SHOT opens Ask::DeleteShot instead of deleting immediately.
    s.click("REMOVE THIS SHOT");
    assert!(matches!(s.app.ask, Some(Ask::DeleteShot { index: 0, .. })));
    assert_eq!(s.app.room.open.as_ref().unwrap().shots.len(), 2);

    // Cancelling preserves both shots.
    s.wait("REMOVE SHOT");
    s.click("CANCEL");
    assert!(s.app.ask.is_none());
    assert_eq!(s.app.room.open.as_ref().unwrap().shots.len(), 2);

    // Confirming removes the shot cleanly.
    s.click("REMOVE THIS SHOT");
    s.wait("REMOVE SHOT");
    s.click("REMOVE");
    assert!(s.app.ask.is_none());
    assert_eq!(s.app.room.open.as_ref().unwrap().shots.len(), 1);
}

#[test]
fn gallery_shows_global_error_bar_and_shortcuts_button_opens_expanded() {
    let mut s = Screen::new();
    s.app.switch_mode(Mode::Gallery);
    s.app.problem = Some("Clipboard copy failed in Gallery".into());
    s.frame(vec![]);
    assert!(s.shows("ERROR"));
    assert!(s.shows("Clipboard copy failed in Gallery"));

    // Clicking ? opens Settings with KEYBOARD SHORTCUTS expanded immediately.
    s.app.problem = None;
    s.frame(vec![]);
    s.click("?");
    assert!(matches!(s.app.ask, Some(Ask::Settings { .. })));
    s.frame(vec![]);
    assert!(s.shows("Ctrl+1 / 2 / 3"));
}
