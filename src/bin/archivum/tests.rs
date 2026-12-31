use super::*;
use egui::{Rect, Vec2};
use upscaler::ui::test_harness::Screen;
use upscaler::units;

fn entry(id: i64) -> Entry {
    Entry { id, path: format!("{id}.jpg").into(), size: 1, modified: 1, video: false, width: 1, height: 1, seconds: 0.0 }
}

#[test]
fn something_of_every_group_stays() {
    let twins = [Twins { exact: true, files: vec![entry(1), entry(2)] }, Twins { exact: false, files: vec![entry(1), entry(2), entry(3)] }, Twins { exact: false, files: vec![entry(4), entry(5)] }];
    let ids = |e: &[Entry]| e.iter().map(|e| e.id).collect::<Vec<_>>();
    let sorted = |ticked: &[i64]| duplicates::sorted(&twins, &ticked.iter().copied().collect()).map(|g| g.iter().map(|(s, g)| (ids(s), ids(g))).collect::<Vec<_>>());
    assert_eq!(sorted(&[]), Ok(vec![]));
    assert_eq!(sorted(&[2]), Ok(vec![(vec![1], vec![2]), (vec![1, 3], vec![])]));
    assert_eq!(sorted(&[1, 2]), Err(1), "a copy of both is still there, but it looks only alike");
    assert_eq!(sorted(&[1, 2, 3]), Err(2));
    assert_eq!(sorted(&[5]), Ok(vec![(vec![4], vec![5])]));
}

/// Processor only. Needs a throwaway APPDATA and LOCALAPPDATA, UPSCALER_CONFIG with FFmpeg and a
/// models folder, and UPSCALER_TEST_LIBRARY, a folder with a fox in the snow, a film with sound
/// that has the fox in its middle, and copies. Leaves pictures of the window in APPDATA.
#[test]
#[ignore]
fn whole_window_finds_things() {
    let var = |n: &str| PathBuf::from(std::env::var_os(n).unwrap_or_else(|| panic!("{n} isn't set")));
    let (data, library) = (var("APPDATA"), var("UPSCALER_TEST_LIBRARY"));
    assert!(data.to_string_lossy().contains("scratchpad") && var("LOCALAPPDATA").to_string_lossy().contains("scratchpad"), "this would use your own library");
    let _ = std::fs::remove_dir_all(archive::data_dir().unwrap());
    let _ = std::fs::remove_dir_all(archive::index_path().unwrap().parent().unwrap());
    let program = std::env::current_exe().unwrap().parent().unwrap().with_file_name("archivum.exe");
    assert!(program.is_file(), "build it first: cargo build --bin archivum");
    let mut s = Screen::new(Vec2::new(1280.0, 820.0), |ctx| App::new(ctx, None, Some(program)));
    s.wait("Nothing is read before you add a folder");
    s.picture(&data.join("start.png"));

    s.app.change(|c| {
        c.add_folder(&library);
        c.speech = true;
    });
    s.until("the first round", 150, |s| s.app.worker.is_none() && s.app.counts.looked > 0 && s.app.counts.heard == s.app.counts.sound, |s| format!("{:?} {:?} {:?}", s.app.news, s.app.counts, s.app.problem));
    println!("{:?}", s.app.counts);
    assert_eq!(s.app.problems.len(), 1);
    s.picture(&data.join("folders.png"));

    s.click("SEARCH");
    let ready = |s: &Screen<App>| !s.app.finding && s.app.typed.is_none();
    s.until("the newest", 20, ready, |_| String::new());
    assert!(s.app.hits.len() > 40);
    // Typing, as a person does it.
    let field = Rect::from_min_size(egui::pos2(60.0, 60.0), Vec2::new(200.0, 30.0)).center();
    s.press(field, field);
    s.frame(vec![egui::Event::Text("a fox yawning in the snow".into())], false);
    assert_eq!(s.app.query.text, "a fox yawning in the snow");
    s.frame(Vec::new(), false);
    s.until("the fox", 20, ready, |_| String::new());
    let film = s.app.hits.iter().find(|h| h.entry.video).expect("the film").clone();
    assert!((8.0..16.0).contains(&film.at), "{film:?}");
    let shown = |s: &Screen<App>| !s.texts.iter().any(|(t, _)| t == "…");
    s.until("small pictures", 60, shown, |_| String::new());
    s.picture(&data.join("search.png"));

    // The film, at the moment with the fox.
    s.click(&format!("▶ {} / {}", units::duration(film.at), units::duration(film.entry.seconds)));
    s.frame(Vec::new(), false);
    assert_eq!(s.app.open.as_ref().unwrap().at, film.at);
    s.until("the large picture", 30, shown, |_| String::new());
    s.picture(&data.join("detail.png"));
    s.click("LOOK AT IT MOVING");
    s.frame(Vec::new(), false);
    s.until("the moving picture", 30, shown, |_| String::new());
    s.click("STOP");
    s.click("FIND SIMILAR");
    s.until("similar ones", 20, |s| !s.app.finding && s.app.query.like.is_some(), |_| String::new());
    assert!(s.app.hits.iter().all(|h| h.entry.id != film.entry.id) && !s.app.hits.is_empty());

    // What is said.
    s.app.open = None;
    s.click("WHAT IS SAID");
    s.app.query.text = "lighthouse".into();
    s.app.search();
    s.until("the words", 20, ready, |_| String::new());
    assert!(s.app.hits[0].words.as_ref().unwrap().to_lowercase().contains("lighthouse"));
    s.until("small pictures", 60, shown, |_| String::new());
    s.picture(&data.join("speech.png"));

    // Twins. Nothing is removed here: that would fill the real Recycle Bin.
    s.click("DUPLICATES");
    s.until("the groups", 30, |s| s.app.twins.as_ref().is_some_and(|t| t.len() == 2), |s| format!("{:?}", s.app.twins));
    s.click("TICK ALL EXACT COPIES BUT ONE");
    s.frame(Vec::new(), false);
    s.frame(Vec::new(), false);
    s.until("small pictures", 60, shown, |_| String::new());
    assert!(s.shows("1 file ticked"));
    s.click("MOVE TO THE RECYCLE BIN…");
    s.frame(Vec::new(), false);
    s.frame(Vec::new(), false);
    assert!(s.shows("YES, MOVE 1 FILE") && !s.app.removing);
    s.picture(&data.join("duplicates.png"));
    s.click("NO");
    assert!(!s.app.sure);

    // Closing remembers the folder; the next start finds everything at once.
    eframe::App::on_exit(&mut s.app, None);
    let mut s = Screen::new(Vec2::new(860.0, 560.0), |ctx| App::new(ctx, None, None));
    s.until("the newest", 20, |s| s.app.hits.len() > 40, |_| String::new());
    assert!(s.app.page == Page::Search && s.app.settings.folders == [library]);
    s.until("small pictures", 60, shown, |_| String::new());
    s.picture(&data.join("small.png"));
}
