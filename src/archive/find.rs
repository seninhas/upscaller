//! One search over everything the index knows.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::index::{Entry, Index, Shelf, seconds};
use super::sight::{self, Look, Reader};
use super::twins::{self, Twins};
use super::Private;

/// What the words of a search are compared with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum By {
    /// What is in the picture.
    #[default]
    Look,
    /// What is said.
    Speech,
    Name,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Query {
    pub text: String,
    pub by: By,
    /// Only videos, or only pictures.
    pub video: Option<bool>,
    /// Instead of the words: what looks like this file.
    pub like: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub entry: Entry,
    /// Seconds into a video.
    pub at: f64,
    /// What is said there.
    pub words: Option<String>,
    /// How well it fits, for [`By::Look`].
    pub fits: f32,
}

/// Of a group of twins: what stays, and what goes.
pub type Sorted = (Vec<Entry>, Vec<Entry>);

/// Results that are listed at most.
pub const SHOWN: usize = 300;
/// Below this, a picture has nothing to do with the words. Right ones were at 0.11 and above.
const UNRELATED: f32 = 0.045;
/// And below this part of the best one, it is a much worse fit.
const WORSE: f32 = 0.35;
/// The model for reading a search takes 400 MB, so it isn't kept forever.
const KEPT: Duration = Duration::from_secs(300);

pub struct Finder {
    index: Index,
    shelf: Shelf,
    models: PathBuf,
    reader: Option<(Reader, Instant)>,
    private: Private,
    read_private: fn() -> Result<Private>,
    checked: Option<Instant>,
}

fn hit(entry: Entry) -> Hit {
    Hit { entry, at: 0.0, words: None, fits: 0.0 }
}

impl Finder {
    /// `read_private` is [`Private::read`], except in tests.
    pub fn open(index: &Path, models: &Path, read_private: fn() -> Result<Private>) -> Result<Self> {
        Ok(Self { index: Index::open(index)?, shelf: Shelf::default(), models: models.to_path_buf(), reader: None, private: Private::default(), read_private, checked: None })
    }

    /// Something may have become private since the folders were last looked through.
    fn check_private(&mut self) -> Result<()> {
        if self.checked.is_none_or(|t| t.elapsed() > Duration::from_secs(5)) {
            self.private = (self.read_private)()?;
            self.checked = Some(Instant::now());
        }
        Ok(())
    }

    pub fn index(&mut self) -> &mut Index {
        &mut self.index
    }

    /// Frees memory that wasn't needed for a while.
    pub fn rest(&mut self) {
        if self.reader.as_ref().is_some_and(|(_, used)| used.elapsed() > KEPT) {
            self.reader = None;
        }
    }

    fn read(&mut self, text: &str) -> Result<Look> {
        if self.reader.is_none() {
            let Some([_, model, words]) = sight::installed(&self.models) else { bail!("The models for searching pictures aren't there yet.") };
            self.reader = Some((Reader::open(&model, &words, 4)?, Instant::now()));
        }
        let (reader, used) = self.reader.as_mut().context("no reader")?;
        *used = Instant::now();
        reader.read(text)
    }

    pub fn find(&mut self, q: &Query) -> Result<Vec<Hit>> {
        self.check_private()?;
        let private = self.private.clone();
        let fits = |e: &Entry| q.video.is_none_or(|v| v == e.video) && !private.has(&e.path);
        if let Some(id) = q.like {
            self.shelf.refresh(&self.index)?;
            let looks = self.shelf.of(id);
            // The middle of a video says more about it than its beginning.
            let Some(look) = looks.get(looks.len() / 2) else { return Ok(Vec::new()) };
            return self.alike(look, 0.6, &fits, Some(id));
        }
        let text = q.text.trim();
        if text.is_empty() {
            return Ok(self.index.newest(q.video, SHOWN)?.into_iter().filter(fits).map(hit).collect());
        }
        match q.by {
            By::Look => {
                let look = self.read(text)?;
                self.shelf.refresh(&self.index)?;
                self.alike(&look, UNRELATED, &fits, None)
            }
            By::Speech => Ok(self.index.said(text, SHOWN * 2)?.into_iter().filter(|(e, ..)| fits(e)).take(SHOWN).map(|(entry, at, words)| Hit { entry, at, words: Some(words), fits: 0.0 }).collect()),
            By::Name => {
                let mut all = self.index.named(text, usize::MAX)?;
                all.retain(fits);
                all.truncate(SHOWN);
                Ok(all.into_iter().map(hit).collect())
            }
        }
    }

    fn alike(&self, look: &Look, least: f32, wanted: &dyn Fn(&Entry) -> bool, but: Option<i64>) -> Result<Vec<Hit>> {
        let mut hits = Vec::new();
        let mut best = None;
        for (id, at, fits) in self.shelf.search(look, usize::MAX) {
            if Some(id) == but {
                continue;
            }
            if fits < least.max(best.unwrap_or(0.0) * WORSE) || hits.len() == SHOWN {
                break;
            }
            if let Some(entry) = self.index.entry(id)?.filter(|e| wanted(e)) {
                best.get_or_insert(fits);
                hits.push(Hit { entry, at, words: None, fits });
            }
        }
        Ok(hits)
    }

    /// Removes files through `bin`, and forgets those that are gone. Every group is a list of
    /// what stays and what goes. A group is refused unless something of it stays, and so is a
    /// file that changed since it was compared. Gives what is gone, and what went wrong.
    pub fn remove(&mut self, groups: &[Sorted], bin: &dyn Fn(&[PathBuf]) -> Result<(), String>) -> (Vec<i64>, Vec<String>) {
        let same = |e: &Entry| std::fs::metadata(&e.path).is_ok_and(|m| m.is_file() && m.len() == e.size && m.modified().is_ok_and(|t| seconds(t) == e.modified));
        let mut wrong = Vec::new();
        let mut go: Vec<&Entry> = Vec::new();
        for (stays, goes) in groups {
            if !stays.iter().any(same) {
                wrong.extend(goes.first().map(|e| format!("{} was left alone: its other version isn't there any more, or changed.", e.path.display())));
                continue;
            }
            for e in goes {
                match (stays.iter().any(|s| s.id == e.id), same(e)) {
                    (false, true) => go.push(e),
                    _ => wrong.push(format!("{} was left alone: it changed since it was compared.", e.path.display())),
                }
            }
        }
        let paths: Vec<PathBuf> = go.iter().map(|e| e.path.clone()).collect();
        if !paths.is_empty() {
            wrong.extend(bin(&paths).err());
        }
        let gone: Vec<i64> = go.iter().filter(|e| matches!(e.path.try_exists(), Ok(false))).map(|e| e.id).collect();
        wrong.extend(self.index.forget(&gone).err().map(|e| format!("{e:#}")));
        (gone, wrong)
    }

    pub fn twins(&mut self) -> Result<Vec<Twins>> {
        self.check_private()?;
        self.shelf.refresh(&self.index)?;
        let mut all = twins::find(&self.index, &self.shelf)?;
        all.iter_mut().for_each(|t| t.files.retain(|e| !self.private.has(&e.path)));
        all.retain(|t| t.files.len() > 1);
        Ok(all)
    }
}

#[cfg(test)]
mod tests {
    use super::super::index::tests::{along, temp};
    use super::super::index::{Found, Seen};
    use super::*;

    #[test]
    fn only_removes_what_has_another_version() {
        let dir = temp("remove");
        let mut f = Finder::open(&dir.join("i.db"), &dir, || Ok(Private::default())).unwrap();
        let mut entries = Vec::new();
        for n in ["a.jpg", "a2.jpg", "b.jpg", "b2.jpg", "c.jpg", "c2.jpg"] {
            let p = dir.join(n);
            std::fs::write(&p, "12345").unwrap();
            let modified = seconds(std::fs::metadata(&p).unwrap().modified().unwrap());
            entries.push(Found { path: p.to_str().unwrap().into(), size: 5, modified, video: false });
        }
        f.index().take(&dir, &entries, &[]).unwrap();
        let mut e = |n: &str| f.index().named(n, 9).unwrap().into_iter().find(|e| e.path.ends_with(n)).unwrap();
        let groups = [(vec![e("a.jpg")], vec![e("a2.jpg")]), (vec![e("b.jpg")], vec![e("b2.jpg")]), (vec![], vec![e("c.jpg"), e("c2.jpg")])];
        let a2 = groups[0].1[0].id;
        // The one that was to stay is gone, and one has other contents by now.
        std::fs::remove_file(dir.join("b.jpg")).unwrap();
        let asked = std::cell::RefCell::new(Vec::new());
        let bin = |p: &[PathBuf]| {
            asked.borrow_mut().extend_from_slice(p);
            p.iter().for_each(|p| std::fs::remove_file(p).unwrap());
            Ok(())
        };
        let (gone, wrong) = f.remove(&groups, &bin);
        assert_eq!((gone, wrong.len()), (vec![a2], 2), "{wrong:?}");
        assert_eq!(*asked.borrow(), [dir.join("a2.jpg")]);
        assert!(f.index().entry(a2).unwrap().is_none() && dir.join("b2.jpg").exists() && dir.join("c2.jpg").exists());
        // What Windows wouldn't take stays in the list.
        let c = (vec![groups[2].1[0].clone()], vec![groups[2].1[1].clone()]);
        std::fs::write(dir.join("c.jpg"), "other size").unwrap();
        assert_eq!(f.remove(std::slice::from_ref(&c), &bin).0, [] as [i64; 0]);
        std::fs::write(dir.join("c.jpg"), "12345").unwrap();
        let (gone, wrong) = f.remove(&[(vec![groups[0].0[0].clone()], vec![c.1[0].clone()])], &|_| Err("no bin here".into()));
        assert_eq!((gone.len(), wrong), (0, vec!["no bin here".to_string()]));
        drop(f);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn finds_by_name_speech_and_likeness() {
        let dir = temp("find");
        let index = dir.join("i.db");
        let mut f = Finder::open(&index, &dir, || Ok(Private { files: ["secret".into()].into(), ..Default::default() })).unwrap();
        let file = |n: &str, m| Found { path: dir.join(n).to_str().unwrap().into(), size: 5, modified: m, video: n.ends_with("mp4") };
        f.index().take(&dir, &[file("a.jpg", 1), file("b.jpg", 2), file("c.mp4", 3), file("d.jpg", 4)], &[]).unwrap();
        for (n, looks) in [("a.jpg", vec![(0.0, along(1))]), ("b.jpg", vec![(0.0, along(9))]), ("c.mp4", vec![(0.0, along(3)), (4.0, along(1)), (8.0, along(4))]), ("d.jpg", vec![(0.0, along(1))])] {
            let e = f.index().named(n, 1).unwrap().remove(0);
            f.index().looked(&e, &Seen { looks, sound: true, seconds: 12.0, ..Default::default() }).unwrap();
            if n == "c.mp4" {
                f.index().heard(&e, &[(4.5, "happy birthday to you".into())], 600.0, true).unwrap();
            }
        }
        let names = |hits: Vec<Hit>| hits.iter().map(|h| h.entry.path.file_name().unwrap().to_str().unwrap().to_string()).collect::<Vec<_>>();
        let q = |text: &str, by, video| Query { text: text.into(), by, video, like: None };
        assert_eq!(names(f.find(&q(" ", By::Look, None)).unwrap()), ["d.jpg", "c.mp4", "b.jpg", "a.jpg"], "the newest without words");
        assert_eq!(names(f.find(&q("", By::Look, Some(true))).unwrap()), ["c.mp4"]);
        assert_eq!(names(f.find(&q("jpg", By::Name, Some(false))).unwrap()), ["d.jpg", "b.jpg", "a.jpg"]);
        let said = f.find(&q("birthday", By::Speech, None)).unwrap();
        assert_eq!((said.len(), said[0].at, said[0].words.as_deref()), (1, 4.5, Some("happy birthday to you")));
        let a = f.index().named("a.jpg", 1).unwrap()[0].id;
        let like = f.find(&Query { like: Some(a), ..Default::default() }).unwrap();
        assert_eq!((like[0].at, like[1].at, names(like)), (4.0, 0.0, vec!["c.mp4".into(), "d.jpg".into()]), "not itself, and the video at its best moment");
        // One of them becomes private: it is gone from every kind of search.
        let c = f.index().named("c.mp4", 1).unwrap()[0].path.to_string_lossy().to_lowercase();
        f.private.files.insert(c);
        assert_eq!(names(f.find(&q("", By::Look, None)).unwrap()), ["d.jpg", "b.jpg", "a.jpg"]);
        assert!(f.find(&q("birthday", By::Speech, None)).unwrap().is_empty() && f.find(&q("mp4", By::Name, None)).unwrap().is_empty());
        assert_eq!(names(f.find(&Query { like: Some(a), ..Default::default() }).unwrap()), ["d.jpg"]);
        assert!(f.find(&q("a fox", By::Look, None)).unwrap_err().to_string().contains("aren't there yet"));
        drop(f);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
