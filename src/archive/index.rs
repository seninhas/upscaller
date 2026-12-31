//! What Archivum knows about the files in the chosen folders: one SQLite file. It holds no
//! pictures, only what is needed to find them, and can be deleted at any time.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::sight::{self, DIM, Look};

/// Of the tables. Another version starts anew: everything in it can be made again.
const SCHEMA: i64 = 1;

const TABLES: &str = "
CREATE TABLE files(
    id INTEGER PRIMARY KEY,
    path TEXT NOT NULL UNIQUE,
    size INTEGER NOT NULL,
    modified INTEGER NOT NULL,
    video INTEGER NOT NULL,
    width INTEGER NOT NULL DEFAULT 0,
    height INTEGER NOT NULL DEFAULT 0,
    seconds REAL NOT NULL DEFAULT 0,
    sound INTEGER NOT NULL DEFAULT 0,
    looked INTEGER NOT NULL DEFAULT 0,
    heard INTEGER NOT NULL DEFAULT 0,
    heard_to REAL NOT NULL DEFAULT 0,
    problem TEXT,
    print INTEGER,
    hash BLOB
);
CREATE INDEX files_size ON files(size);
CREATE TABLE looks(id INTEGER PRIMARY KEY AUTOINCREMENT, file INTEGER NOT NULL, at REAL NOT NULL, look BLOB NOT NULL);
CREATE INDEX looks_file ON looks(file);
CREATE VIRTUAL TABLE said USING fts5(words, file UNINDEXED, at UNINDEXED, tokenize = \"unicode61 remove_diacritics 2\");
CREATE TABLE notes(name TEXT PRIMARY KEY, value INTEGER NOT NULL);
INSERT INTO notes VALUES('dropped', 0);
";

pub struct Index {
    db: Connection,
}

/// A file as a search or a list shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub id: i64,
    pub path: PathBuf,
    pub size: u64,
    /// Seconds since 1970.
    pub modified: i64,
    pub video: bool,
    pub width: u32,
    pub height: u32,
    pub seconds: f64,
}

/// A file as the disk has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub path: String,
    pub size: u64,
    pub modified: i64,
    pub video: bool,
}

/// What looking at a file gave.
#[derive(Debug, Clone, Default)]
pub struct Seen {
    pub width: u32,
    pub height: u32,
    pub seconds: f64,
    pub sound: bool,
    /// See [``twins::print``].
    pub print: u64,
    /// Seconds into it, and what is there.
    pub looks: Vec<(f64, Look)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub files: u64,
    pub looked: u64,
    /// Files with sound, and those of them that were listened to.
    pub sound: u64,
    pub heard: u64,
    pub problems: u64,
}

const ENTRY: &str = "f.id, f.path, f.size, f.modified, f.video, f.width, f.height, f.seconds";

fn entry(r: &rusqlite::Row) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: r.get(0)?,
        path: PathBuf::from(r.get::<_, String>(1)?),
        size: r.get::<_, i64>(2)?.max(0) as u64,
        modified: r.get(3)?,
        video: r.get(4)?,
        width: r.get(5)?,
        height: r.get(6)?,
        seconds: r.get(7)?,
    })
}

fn drop_details(t: &Transaction, id: i64) -> rusqlite::Result<()> {
    if t.execute("DELETE FROM looks WHERE file = ?1", [id])? > 0 {
        t.execute("UPDATE notes SET value = value + 1 WHERE name = 'dropped'", [])?;
    }
    t.execute("DELETE FROM said WHERE file = ?1", [id])?;
    Ok(())
}

impl Index {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let what = || format!("opening {}", path.display());
        let mut db = Connection::open(path).with_context(what)?;
        db.busy_timeout(Duration::from_secs(20))?;
        db.pragma_update(None, "journal_mode", "WAL").with_context(what)?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        let t = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version: i64 = t.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version != SCHEMA {
            t.execute_batch("DROP TABLE IF EXISTS files; DROP TABLE IF EXISTS looks; DROP TABLE IF EXISTS said; DROP TABLE IF EXISTS notes;")?;
            t.execute_batch(TABLES)?;
            t.pragma_update(None, "user_version", SCHEMA)?;
        }
        t.commit()?;
        Ok(Self { db })
    }

    /// Takes over what a look at `root` found: new and changed files are waiting to be looked at,
    /// and those that are gone are forgotten, except in the folders that couldn't be read.
    pub fn take(&mut self, root: &Path, found: &[Found], unread: &[PathBuf]) -> Result<()> {
        let t = self.db.transaction()?;
        let mut had: HashMap<String, (i64, i64, i64)> = HashMap::new();
        {
            let mut q = t.prepare("SELECT path, id, size, modified FROM files")?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let path: String = r.get(0)?;
                if Path::new(&path).starts_with(root) {
                    had.insert(path, (r.get(1)?, r.get(2)?, r.get(3)?));
                }
            }
        }
        for f in found {
            match had.remove(&f.path) {
                Some((_, size, modified)) if size == f.size as i64 && modified == f.modified => {}
                Some((id, ..)) => {
                    drop_details(&t, id)?;
                    t.execute("UPDATE files SET size = ?2, modified = ?3, video = ?4, looked = 0, heard = 0, heard_to = 0, problem = NULL, print = NULL, hash = NULL WHERE id = ?1", params![id, f.size as i64, f.modified, f.video])?;
                }
                // Another chosen folder may have it already.
                None => {
                    t.execute("INSERT OR IGNORE INTO files(path, size, modified, video) VALUES(?1, ?2, ?3, ?4)", params![f.path, f.size as i64, f.modified, f.video])?;
                }
            }
        }
        for (path, (id, ..)) in had {
            if unread.iter().any(|u| Path::new(&path).starts_with(u)) {
                continue;
            }
            drop_details(&t, id)?;
            t.execute("DELETE FROM files WHERE id = ?1", [id])?;
        }
        t.commit()?;
        Ok(())
    }

    /// Forgets what is in none of `folders`, or in what is `left_out` of them.
    pub fn keep_only(&mut self, folders: &[PathBuf], left_out: &dyn Fn(&Path) -> bool) -> Result<()> {
        let gone: Vec<i64> = self.all()?.into_iter().filter(|e| !folders.iter().any(|f| e.path.starts_with(f)) || left_out(&e.path)).map(|e| e.id).collect();
        self.forget(&gone)
    }

    pub fn forget(&mut self, files: &[i64]) -> Result<()> {
        let t = self.db.transaction()?;
        for &id in files {
            drop_details(&t, id)?;
            t.execute("DELETE FROM files WHERE id = ?1", [id])?;
        }
        t.commit()?;
        Ok(())
    }

    pub fn all(&self) -> Result<Vec<Entry>> {
        self.list("SELECT {} FROM files f ORDER BY f.modified DESC, f.id DESC", [])
    }

    fn list(&self, sql: &str, p: impl rusqlite::Params) -> Result<Vec<Entry>> {
        let mut q = self.db.prepare(&sql.replace("{}", ENTRY))?;
        Ok(q.query_map(p, entry)?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn entry(&self, id: i64) -> Result<Option<Entry>> {
        Ok(self.list("SELECT {} FROM files f WHERE f.id = ?1", [id])?.pop())
    }

    /// The newest ones, a page at a time.
    pub fn newest(&self, video: Option<bool>, limit: usize) -> Result<Vec<Entry>> {
        self.list("SELECT {} FROM files f WHERE (?1 IS NULL OR f.video = ?1) ORDER BY f.modified DESC, f.id DESC LIMIT ?2", params![video, limit as i64])
    }

    /// Files that nobody has looked at, pictures first since they are quick.
    pub fn to_look(&self) -> Result<Vec<Entry>> {
        self.list("SELECT {} FROM files f WHERE f.looked <> ?1 AND f.problem IS NULL ORDER BY f.video, f.modified DESC", [sight::VERSION])
    }

    /// Looked at, with sound, and not listened to all the way: with the seconds that are done.
    /// Short ones first.
    pub fn to_hear(&self) -> Result<Vec<(Entry, f64)>> {
        let mut q = self.db.prepare(&format!("SELECT {ENTRY}, f.heard_to FROM files f WHERE f.sound AND NOT f.heard AND f.problem IS NULL AND f.looked = ?1 ORDER BY f.seconds - f.heard_to"))?;
        Ok(q.query_map([sight::VERSION], |r| Ok((entry(r)?, r.get(8)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Keeps what was seen in `e`, unless the file changed meanwhile.
    pub fn looked(&mut self, e: &Entry, seen: &Seen) -> Result<()> {
        let t = self.db.transaction()?;
        let same = t.execute(
            "UPDATE files SET looked = ?4, problem = NULL, width = ?5, height = ?6, seconds = ?7, sound = ?8, print = ?9 WHERE id = ?1 AND size = ?2 AND modified = ?3",
            params![e.id, e.size as i64, e.modified, sight::VERSION, seen.width, seen.height, seen.seconds, seen.sound, seen.print.cast_signed()],
        )?;
        if same > 0 {
            if t.execute("DELETE FROM looks WHERE file = ?1", [e.id])? > 0 {
                t.execute("UPDATE notes SET value = value + 1 WHERE name = 'dropped'", [])?;
            }
            let mut q = t.prepare("INSERT INTO looks(file, at, look) VALUES(?1, ?2, ?3)")?;
            for (at, look) in &seen.looks {
                q.execute(params![e.id, at, look.to_bytes()])?;
            }
        }
        t.commit()?;
        Ok(())
    }

    /// Keeps what is said in `e` up to `to`, or in all of it: the seconds, and the words.
    pub fn heard(&mut self, e: &Entry, said: &[(f64, String)], to: f64, all: bool) -> Result<()> {
        let t = self.db.transaction()?;
        let sql = "UPDATE files SET heard = ?4, heard_to = ?5 WHERE id = ?1 AND size = ?2 AND modified = ?3 AND heard_to < ?5";
        if t.execute(sql, params![e.id, e.size as i64, e.modified, all, to])? > 0 {
            for (at, words) in said {
                t.execute("INSERT INTO said(words, file, at) VALUES(?1, ?2, ?3)", params![words, e.id, at])?;
            }
        }
        t.commit()?;
        Ok(())
    }

    /// It couldn't be read. It is tried again when it changes, or with [`Self::try_again`].
    pub fn failed(&self, e: &Entry, why: &str) -> Result<()> {
        self.db.execute("UPDATE files SET problem = ?2 WHERE id = ?1", params![e.id, why])?;
        Ok(())
    }

    pub fn problems(&self) -> Result<Vec<(PathBuf, String)>> {
        let mut q = self.db.prepare("SELECT path, problem FROM files WHERE problem IS NOT NULL ORDER BY path")?;
        Ok(q.query_map([], |r| Ok((PathBuf::from(r.get::<_, String>(0)?), r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn try_again(&self) -> Result<()> {
        self.db.execute("UPDATE files SET problem = NULL", [])?;
        Ok(())
    }

    pub fn counts(&self) -> Result<Counts> {
        let sql = "SELECT COUNT(*), COALESCE(SUM(looked = ?1 AND problem IS NULL), 0), COALESCE(SUM(sound AND problem IS NULL), 0), COALESCE(SUM(sound AND heard AND problem IS NULL), 0), COALESCE(SUM(problem IS NOT NULL), 0) FROM files";
        Ok(self.db.query_row(sql, [sight::VERSION], |r| {
            let n = |i| r.get::<_, i64>(i).map(|n| n as u64);
            Ok(Counts { files: n(0)?, looked: n(1)?, sound: n(2)?, heard: n(3)?, problems: n(4)? })
        })?)
    }

    /// Files whose name or folder has all the words of `text`, newest first.
    pub fn named(&self, text: &str, limit: usize) -> Result<Vec<Entry>> {
        let words: Vec<String> = text.split_whitespace().map(str::to_lowercase).collect();
        if words.is_empty() {
            return Ok(Vec::new());
        }
        // SQLite's own comparison only knows the letters of English.
        let mut hits = self.all()?;
        hits.retain(|e| {
            let name = e.path.to_string_lossy().to_lowercase();
            words.iter().all(|w| name.contains(w.as_str()))
        });
        hits.truncate(limit);
        Ok(hits)
    }

    /// Where the words of `text` are said, the best places first: the file, the seconds and the
    /// words around it.
    pub fn said(&self, text: &str, limit: usize) -> Result<Vec<(Entry, f64, String)>> {
        // Each word in quotes, as the search has a language of its own; the last may be half typed.
        let words: Vec<String> = text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(|w| format!("\"{w}\"*")).collect();
        if words.is_empty() {
            return Ok(Vec::new());
        }
        let mut q = self.db.prepare(&format!("SELECT {ENTRY}, s.at, s.words FROM said s JOIN files f ON f.id = s.file WHERE said MATCH ?1 ORDER BY s.rank LIMIT ?2"))?;
        Ok(q.query_map(params![words.join(" "), limit as i64], |r| Ok((entry(r)?, r.get(8)?, r.get(9)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn hash(&self, id: i64) -> Result<Option<Vec<u8>>> {
        Ok(self.db.query_row("SELECT hash FROM files WHERE id = ?1", [id], |r| r.get(0)).optional()?.flatten())
    }

    pub fn hashed(&self, e: &Entry, hash: &[u8]) -> Result<()> {
        self.db.execute("UPDATE files SET hash = ?4 WHERE id = ?1 AND size = ?2 AND modified = ?3", params![e.id, e.size as i64, e.modified, hash])?;
        Ok(())
    }

    /// Files that are as large as another one, without a checksum yet.
    pub fn to_hash(&self) -> Result<Vec<Entry>> {
        self.list("SELECT {} FROM files f WHERE f.hash IS NULL AND f.size > 0 AND f.size IN (SELECT size FROM files GROUP BY size HAVING COUNT(*) > 1) ORDER BY f.size", [])
    }

    /// Groups of files with the same content.
    pub fn copies(&self) -> Result<Vec<Vec<Entry>>> {
        let all = self.list("SELECT {} FROM files f WHERE f.hash IN (SELECT hash FROM files WHERE hash IS NOT NULL GROUP BY hash HAVING COUNT(*) > 1) ORDER BY f.hash, f.modified, f.id", [])?;
        let mut groups: Vec<(Vec<u8>, Vec<Entry>)> = Vec::new();
        for e in all {
            let h = self.hash(e.id)?.unwrap_or_default();
            match groups.last_mut() {
                Some((last, g)) if *last == h => g.push(e),
                _ => groups.push((h, vec![e])),
            }
        }
        Ok(groups.into_iter().map(|(_, g)| g).collect())
    }

    /// Of every file that was looked at: its number, whether it is a video, its length and print.
    pub fn prints(&self) -> Result<Vec<(i64, bool, f64, u64)>> {
        let mut q = self.db.prepare("SELECT id, video, seconds, print FROM files WHERE print IS NOT NULL ORDER BY id")?;
        Ok(q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)?.cast_unsigned())))?.collect::<rusqlite::Result<_>>()?)
    }
}

/// All vectors in memory, so that a search doesn't read the disk.
#[derive(Default)]
pub struct Shelf {
    files: Vec<i64>,
    at: Vec<f32>,
    looks: Vec<i8>,
    /// One over the length of each vector.
    scale: Vec<f32>,
    last: i64,
    dropped: i64,
}

impl Shelf {
    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Reads what is new since the last time.
    pub fn refresh(&mut self, index: &Index) -> Result<()> {
        let t = index.db.unchecked_transaction()?;
        let dropped: i64 = t.query_row("SELECT value FROM notes WHERE name = 'dropped'", [], |r| r.get(0))?;
        let newest: i64 = t.query_row("SELECT COALESCE(MAX(id), 0) FROM looks", [], |r| r.get(0))?;
        if dropped != self.dropped || newest < self.last {
            *self = Self { dropped, ..Self::default() };
        }
        let mut q = t.prepare("SELECT id, file, at, look FROM looks WHERE id > ?1 ORDER BY id")?;
        let mut rows = q.query([self.last])?;
        while let Some(r) = rows.next()? {
            self.last = r.get(0)?;
            let look = r.get_ref(3)?.as_blob()?;
            if look.len() != DIM {
                continue;
            }
            self.files.push(r.get(1)?);
            self.at.push(r.get::<_, f64>(2)? as f32);
            let from = self.looks.len();
            self.looks.extend(look.iter().map(|b| b.cast_signed()));
            let own: i32 = self.looks[from..].iter().map(|&v| i32::from(v) * i32::from(v)).sum();
            self.scale.push(1.0 / (own as f32).sqrt().max(1.0));
        }
        Ok(())
    }

    /// The files most like `q`, best first, each with its best moment.
    pub fn search(&self, q: &Look, limit: usize) -> Vec<(i64, f64, f32)> {
        if q.0.len() != DIM {
            return Vec::new();
        }
        let own = (q.0.iter().map(|&v| i32::from(v) * i32::from(v)).sum::<i32>() as f32).sqrt().max(1.0);
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 8);
        let part = self.len().div_ceil(threads).max(1);
        let likes: Vec<f32> = std::thread::scope(|s| {
            let parts: Vec<_> = self
                .looks
                .chunks(part * DIM)
                .zip(self.scale.chunks(part))
                .map(|(looks, scale)| {
                    s.spawn(move || {
                        looks.as_chunks::<DIM>().0.iter().zip(scale).map(|(l, k)| l.iter().zip(&q.0).map(|(a, b)| i32::from(*a) * i32::from(*b)).sum::<i32>() as f32 * k / own).collect::<Vec<f32>>()
                    })
                })
                .collect();
            parts.into_iter().flat_map(|p| p.join().unwrap_or_default()).collect()
        });
        let mut best: HashMap<i64, (f32, f32)> = HashMap::new();
        for ((&file, &at), &like) in self.files.iter().zip(&self.at).zip(&likes) {
            let b = best.entry(file).or_insert((at, like));
            if like > b.1 {
                *b = (at, like);
            }
        }
        let mut all: Vec<(i64, f64, f32)> = best.into_iter().map(|(f, (at, like))| (f, f64::from(at), like)).collect();
        all.sort_by(|a, b| b.2.total_cmp(&a.2).then(a.0.cmp(&b.0)));
        all.truncate(limit);
        all
    }

    /// The vectors of one file, in order.
    pub fn of(&self, file: i64) -> Vec<Look> {
        self.files.iter().enumerate().filter(|(_, f)| **f == file).map(|(i, _)| Look(self.looks[i * DIM..(i + 1) * DIM].to_vec())).collect()
    }

    /// The first vector of every file.
    pub fn firsts(&self) -> HashMap<i64, usize> {
        let mut m = HashMap::new();
        for (i, &f) in self.files.iter().enumerate() {
            m.entry(f).or_insert(i);
        }
        m
    }

    /// How alike two vectors are, by their places in [`Self::firsts`].
    pub fn alike(&self, a: usize, b: usize) -> f32 {
        let l = |i: usize| &self.looks[i * DIM..(i + 1) * DIM];
        l(a).iter().zip(l(b)).map(|(a, b)| i32::from(*a) * i32::from(*b)).sum::<i32>() as f32 * self.scale[a] * self.scale[b]
    }
}

/// Whole seconds since 1970.
pub fn seconds(t: std::time::SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs().cast_signed(),
        Err(e) => -e.duration().as_secs().cast_signed(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn temp(name: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("archivum-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A vector that points mostly along `n`.
    pub fn along(n: usize) -> Look {
        Look((0..DIM).map(|i| if i == n % DIM { 127 } else { ((i * 31 + n * 17) % 7) as i8 - 3 }).collect())
    }

    fn found(path: &Path, size: u64, modified: i64) -> Found {
        Found { path: path.to_str().unwrap().into(), size, modified, video: path.extension().is_some_and(|e| e == "mp4") }
    }

    fn seen(looks: Vec<(f64, Look)>) -> Seen {
        Seen { width: 640, height: 480, seconds: 12.0, sound: true, print: u64::MAX - 5, looks }
    }

    #[test]
    fn keeps_what_it_knows_until_a_file_changes_or_goes() {
        let dir = temp("take");
        let mut ix = Index::open(&dir.join("i.db")).unwrap();
        let (one, two) = (dir.join("a").join("Bär im Schnee.jpg"), dir.join("a").join("two.mp4"));
        let other = dir.join("ab").join("three.jpg");
        ix.take(&dir.join("a"), &[found(&one, 5, 10), found(&two, 6, 20)], &[]).unwrap();
        ix.take(&dir.join("ab"), &[found(&other, 7, 30)], &[]).unwrap();
        assert_eq!(ix.to_look().unwrap().iter().map(|e| e.path.clone()).collect::<Vec<_>>(), [other.clone(), one.clone(), two.clone()], "pictures first, then the newest");
        let all = ix.to_look().unwrap();
        for (n, e) in all.iter().enumerate() {
            ix.looked(e, &seen(vec![(0.0, along(n))])).unwrap();
        }
        assert_eq!(ix.prints().unwrap()[0].3, u64::MAX - 5);
        ix.heard(&all[2], &[(1.5, "Guten Morgen, liebe Zuhörer".into()), (4.0, "it's 5 o'clock".into())], 600.0, false).unwrap();
        assert_eq!(ix.to_hear().unwrap().iter().map(|(e, to)| (&e.path, *to)).collect::<Vec<_>>(), [(&two, 600.0), (&one, 0.0), (&other, 0.0)], "the least left to do first");
        // The same piece again doesn't count twice.
        ix.heard(&all[2], &[(1.5, "Guten Morgen".into())], 600.0, false).unwrap();
        ix.heard(&all[2], &[(700.0, "Ende".into())], 700.0, true).unwrap();
        assert_eq!(ix.to_hear().unwrap().len(), 2);
        assert!(ix.to_look().unwrap().is_empty());
        assert_eq!(ix.counts().unwrap(), Counts { files: 3, looked: 3, sound: 3, heard: 1, problems: 0 });
        assert_eq!(ix.named("bär JPG", 9).unwrap()[0].path, one);
        let hits = ix.said("zuhorer guten", 9).unwrap();
        assert_eq!((hits.len(), &hits[0].0.path, hits[0].1), (1, &two, 1.5));
        assert_eq!(ix.said("\"5' o'cl", 9).unwrap()[0].1, 4.0);
        assert!(ix.said("\" ' *", 9).unwrap().is_empty() && ix.said("abend", 9).unwrap().is_empty());

        // The same again changes nothing; a new date does; and one is gone.
        ix.take(&dir.join("a"), &[found(&one, 5, 10), found(&two, 6, 20)], &[]).unwrap();
        assert!(ix.to_look().unwrap().is_empty());
        ix.take(&dir.join("a"), &[found(&two, 6, 21)], &[]).unwrap();
        assert_eq!(ix.to_look().unwrap().iter().map(|e| e.path.clone()).collect::<Vec<_>>(), std::slice::from_ref(&two));
        assert!(ix.said("guten", 9).unwrap().is_empty() && ix.named("bär", 9).unwrap().is_empty());
        // What was seen in the old version isn't kept for the new one.
        ix.looked(&all[2], &seen(vec![(0.0, along(1))])).unwrap();
        assert_eq!(ix.to_look().unwrap().len(), 1);
        ix.failed(&ix.to_look().unwrap()[0], "broken").unwrap();
        assert!(ix.to_look().unwrap().is_empty());
        assert_eq!((ix.problems().unwrap(), ix.counts().unwrap().problems), (vec![(two.clone(), "broken".into())], 1));
        ix.try_again().unwrap();
        assert_eq!(ix.to_look().unwrap().len(), 1);

        // A folder that can't be read keeps what is known about it.
        ix.take(&dir.join("a"), &[], &[dir.join("a")]).unwrap();
        assert_eq!(ix.counts().unwrap().files, 2);

        // Folder "a" is no longer chosen. "ab" isn't inside it.
        ix.keep_only(&[dir.join("ab")], &|_| false).unwrap();
        assert_eq!(ix.all().unwrap().iter().map(|e| e.path.clone()).collect::<Vec<_>>(), std::slice::from_ref(&other));
        ix.keep_only(&[dir.join("ab")], &|p| p.ends_with("three.jpg")).unwrap();
        assert!(ix.all().unwrap().is_empty());
        drop(ix);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_search_gives_each_file_once_at_its_best_moment() {
        let dir = temp("shelf");
        let mut ix = Index::open(&dir.join("i.db")).unwrap();
        let files: Vec<Found> = (0..3).map(|n| found(&dir.join(format!("{n}.mp4")), 5, n)).collect();
        ix.take(&dir, &files, &[]).unwrap();
        let mut shelf = Shelf::default();
        shelf.refresh(&ix).unwrap();
        assert!(shelf.is_empty() && shelf.search(&along(1), 5).is_empty());
        let e: Vec<Entry> = (0..3).map(|n| ix.named(&format!("{n}.mp4"), 1).unwrap().remove(0)).collect();
        ix.looked(&e[0], &seen(vec![(0.0, along(1)), (4.0, along(2)), (8.0, along(3))])).unwrap();
        ix.looked(&e[1], &seen(vec![(0.0, along(9))])).unwrap();
        shelf.refresh(&ix).unwrap();
        ix.looked(&e[2], &seen(vec![(2.0, along(2))])).unwrap();
        shelf.refresh(&ix).unwrap();
        assert_eq!(shelf.len(), 5);
        let hits = shelf.search(&along(3), 9);
        assert_eq!((hits[0].0, hits[0].1, hits.len()), (e[0].id, 8.0, 3));
        assert!(hits[0].2 > 0.99 && hits[1].2 < 0.3);
        assert_eq!(shelf.search(&along(2), 1)[0].1, 4.0);
        assert_eq!(shelf.of(e[0].id), [along(1), along(2), along(3)]);
        let firsts = shelf.firsts();
        assert!(shelf.alike(firsts[&e[2].id], firsts[&e[2].id]) > 0.999);
        // Gone from the list, gone from the search.
        ix.forget(&[e[0].id]).unwrap();
        shelf.refresh(&ix).unwrap();
        assert_eq!((shelf.len(), shelf.search(&along(3), 9).len()), (2, 2));
        drop(ix);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn copies_are_found_by_their_checksum() {
        let dir = temp("copies");
        let mut ix = Index::open(&dir.join("i.db")).unwrap();
        ix.take(&dir, &[found(&dir.join("a.jpg"), 5, 1), found(&dir.join("b.jpg"), 5, 2), found(&dir.join("c.jpg"), 5, 3), found(&dir.join("d.jpg"), 6, 4)], &[]).unwrap();
        let same = ix.to_hash().unwrap();
        assert_eq!(same.len(), 3, "only those with the size of another");
        for e in &same {
            ix.hashed(e, if e.path.ends_with("c.jpg") { b"y" } else { b"x" }).unwrap();
        }
        assert!(ix.to_hash().unwrap().is_empty());
        let groups = ix.copies().unwrap();
        assert_eq!(groups.iter().map(|g| g.iter().map(|e| e.path.file_name().unwrap().to_str().unwrap().to_string()).collect::<Vec<_>>()).collect::<Vec<_>>(), [["a.jpg", "b.jpg"]]);
        drop(ix);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `cargo test --release --lib a_hundred_thousand -- --ignored --nocapture`
    #[test]
    #[ignore = "takes a while and 200 MB; run with --ignored"]
    fn a_hundred_thousand_entries_are_searched_quickly() {
        let dir = temp("many");
        let mut ix = Index::open(&dir.join("i.db")).unwrap();
        let files: Vec<Found> = (0..100_000).map(|n| found(&dir.join(format!("holiday {n}.jpg")), 5, n)).collect();
        let since = std::time::Instant::now();
        ix.take(&dir, &files, &[]).unwrap();
        println!("listed in {:.2?}", since.elapsed());
        let t = ix.db.transaction().unwrap();
        t.execute("UPDATE files SET looked = ?1", [sight::VERSION]).unwrap();
        for n in 1..=100_000usize {
            t.execute("INSERT INTO looks(file, at, look) VALUES(?1, 0, ?2)", params![n as i64, along(n).to_bytes()]).unwrap();
        }
        t.commit().unwrap();
        let since = std::time::Instant::now();
        let mut shelf = Shelf::default();
        shelf.refresh(&ix).unwrap();
        println!("loaded in {:.2?}", since.elapsed());
        let since = std::time::Instant::now();
        let hits = shelf.search(&along(5), 200);
        let took = since.elapsed();
        println!("searched in {took:.2?}");
        assert_eq!(hits.len(), 200);
        assert!(took < Duration::from_millis(500), "{took:?}");
        let since = std::time::Instant::now();
        assert_eq!(ix.named("holiday 99999", 9).unwrap().len(), 1);
        let took = since.elapsed();
        println!("names in {took:.2?}");
        assert!(took < Duration::from_millis(500), "{took:?}");
        drop(ix);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
