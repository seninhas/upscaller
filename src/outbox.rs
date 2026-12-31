//! What is on its way from this PC to a phone: files, links and text.
//!
//! Kept in `%APPDATA%\Officina\outbox.json`, where the window, the command line and Explorer's
//! "Send to" menu add to it. Whichever server runs notices, and tells the phone. A file is sent
//! from where it is, so it has to stay there until it has arrived.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::library::{is_id, new_key, now_unix_ms, phone_tag};
use crate::studio::store::Store;
use crate::{fetch, units};

/// Waiting for one phone at most.
pub const MAX_WAITING: usize = 200;
/// The longest text, in characters.
pub const MAX_TEXT: usize = 20_000;
/// What has arrived stays on the list for a week.
const KEEP_MS: u64 = 7 * 24 * 3600 * 1000;

/// A phone that can get something: one whose app has asked for its post.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Phone {
    /// Opens what is meant for it, so it isn't shown to anyone (see [`Phone::tag`]).
    pub id: String,
    pub name: String,
    pub seen_unix_ms: u64,
}

impl Phone {
    pub fn tag(&self) -> String {
        phone_tag(&self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum What {
    File(PathBuf),
    Link(String),
    Text(String),
}

impl What {
    /// A few words to know it by.
    pub fn label(&self) -> String {
        match self {
            What::File(p) => p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string()),
            What::Link(l) => l.clone(),
            What::Text(t) => {
                let line = t.split_whitespace().collect::<Vec<_>>().join(" ");
                if line.chars().count() > 80 { line.chars().take(79).chain(['…']).collect() } else { line }
            }
        }
    }

    /// From what someone typed or pasted.
    pub fn typed(text: &str) -> Self {
        let t = text.trim();
        if fetch::is_link(t) { What::Link(t.into()) } else { What::Text(t.into()) }
    }

    fn check(&self) -> Result<()> {
        match self {
            What::File(p) => {
                let meta = std::fs::metadata(p).with_context(|| format!("{} can't be read", p.display()))?;
                if !meta.is_file() {
                    bail!("{} is a folder. Only files can be sent.", p.display());
                }
                if is_private(p)? {
                    bail!("{} is one of Cubiculum's private works, and those aren't sent. On the phone they are in the gallery, behind its lock.", self.label());
                }
            }
            What::Link(l) if !fetch::is_link(l) => bail!("That isn't a web link."),
            What::Text(t) if t.trim().is_empty() => bail!("There is nothing to send."),
            What::Link(t) | What::Text(t) if t.chars().count() > MAX_TEXT => bail!("That is too long: up to {MAX_TEXT} characters."),
            _ => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Parcel {
    pub key: String,
    /// The id of the phone it is for.
    pub phone: String,
    pub what: What,
    pub sent_unix_ms: u64,
    #[serde(default)]
    pub arrived_unix_ms: Option<u64>,
}

impl Parcel {
    /// How it stands, in a few words.
    pub fn state(&self) -> String {
        match (&self.what, self.arrived_unix_ms) {
            (_, Some(_)) => "arrived".into(),
            (What::File(p), None) => match std::fs::metadata(p) {
                Ok(m) => format!("waiting · {}", units::bytes(m.len())),
                Err(_) => "the file is gone".into(),
            },
            _ => "waiting".into(),
        }
    }

    /// For the phone. Where the file is on this PC is not its business.
    pub fn for_phone(&self) -> Option<serde_json::Value> {
        let mut v = serde_json::json!({ "key": self.key, "name": self.what.label(), "sent_unix_ms": self.sent_unix_ms });
        match &self.what {
            What::File(p) => {
                let meta = std::fs::metadata(p).ok().filter(|m| m.is_file())?;
                v["kind"] = "file".into();
                v["bytes"] = meta.len().into();
            }
            What::Link(l) => {
                v["kind"] = "link".into();
                v["text"] = l.clone().into();
            }
            What::Text(t) => {
                v["kind"] = "text".into();
                v["text"] = t.clone().into();
            }
        }
        Some(v)
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    phones: Vec<Phone>,
    parcels: Vec<Parcel>,
}

#[derive(Debug, Clone)]
pub struct Outbox(Store);

impl Outbox {
    pub fn open() -> Option<Self> {
        crate::app_data_file("outbox.json").map(Self::at)
    }

    pub fn at(path: PathBuf) -> Self {
        Self(Store::at(path))
    }

    /// When it last changed, by whichever program.
    pub fn changed(&self) -> Option<SystemTime> {
        self.0.changed()
    }

    /// The phones that can get something, the one last seen first.
    pub fn phones(&self) -> Result<Vec<Phone>> {
        let mut all = self.0.read::<Kept>()?.phones;
        all.sort_by_key(|p| std::cmp::Reverse(p.seen_unix_ms));
        Ok(all)
    }

    /// The phone asked for its post. Written down now and then, not each time.
    pub fn seen(&self, id: &str, name: Option<&str>) -> Result<()> {
        if !is_id(id) {
            bail!("that is no phone's id");
        }
        let name: String = name.unwrap_or_default().chars().filter(|c| !c.is_control()).take(40).collect();
        let name = if name.trim().is_empty() { "Phone".to_string() } else { name.trim().to_string() };
        let now = now_unix_ms();
        if self.0.read::<Kept>()?.phones.iter().any(|p| p.id == id && p.name == name && now.saturating_sub(p.seen_unix_ms) < 3600 * 1000) {
            return Ok(());
        }
        self.0.change(|k: &mut Kept| {
            k.phones.retain(|p| p.id != id);
            k.phones.push(Phone { id: id.into(), name, seen_unix_ms: now });
        })
    }

    /// Which phone is meant: by its name or tag, or the only one there is.
    pub fn find(&self, wanted: Option<&str>) -> Result<Phone> {
        let all = self.phones()?;
        let names = || all.iter().map(|p| format!("{} ({})", p.name, p.tag())).collect::<Vec<_>>().join(", ");
        let Some(wanted) = wanted else {
            return match &all[..] {
                [] => bail!("No phone has asked for its post yet. Open Nuntius 1.1 or newer on the phone once."),
                [one] => Ok(one.clone()),
                _ => bail!("Which phone? There are {}.", names()),
            };
        };
        let mut found = all.iter().filter(|p| p.tag() == wanted || p.name.to_lowercase() == wanted.trim().to_lowercase());
        match (found.next(), found.next()) {
            (Some(p), None) => Ok(p.clone()),
            (Some(_), Some(_)) => bail!("There is more than one {wanted}: {}. Use what is in brackets.", names()),
            _ if all.is_empty() => bail!("No phone has asked for its post yet. Open Nuntius 1.1 or newer on the phone once."),
            _ => bail!("There is no phone {wanted}. There are {}.", names()),
        }
    }

    /// Puts it down for the phone, which fetches it by itself.
    pub fn send(&self, phone: &Phone, what: What) -> Result<Parcel> {
        let what = match what {
            What::File(p) => What::File(std::path::absolute(&p).unwrap_or(p)),
            other => other,
        };
        what.check()?;
        let now = now_unix_ms();
        self.0.change(|k: &mut Kept| {
            if !k.phones.iter().any(|p| p.id == phone.id) {
                bail!("{} is no longer paired.", phone.name);
            }
            k.parcels.retain(|p| p.arrived_unix_ms.is_none_or(|t| now.saturating_sub(t) < KEEP_MS));
            if let Some(same) = k.parcels.iter().find(|p| p.phone == phone.id && p.what == what && p.arrived_unix_ms.is_none()) {
                return Ok(same.clone());
            }
            if k.parcels.iter().filter(|p| p.phone == phone.id && p.arrived_unix_ms.is_none()).count() >= MAX_WAITING {
                bail!("{MAX_WAITING} things are waiting for {} already.", phone.name);
            }
            let parcel = Parcel { key: new_key(), phone: phone.id.clone(), what, sent_unix_ms: now, arrived_unix_ms: None };
            k.parcels.push(parcel.clone());
            Ok(parcel)
        })?
    }

    /// Everything on the list, the newest first.
    pub fn all(&self) -> Result<Vec<Parcel>> {
        let mut all = self.0.read::<Kept>()?.parcels;
        all.reverse();
        Ok(all)
    }

    /// What is still to come, the oldest first.
    pub fn waiting(&self) -> Result<Vec<Parcel>> {
        Ok(self.0.read::<Kept>()?.parcels.into_iter().filter(|p| p.arrived_unix_ms.is_none()).collect())
    }

    pub fn arrived(&self, phone: &str, key: &str) -> Result<bool> {
        self.0.change(|k: &mut Kept| match k.parcels.iter_mut().find(|p| p.phone == phone && p.key == key) {
            Some(p) => {
                p.arrived_unix_ms.get_or_insert_with(now_unix_ms);
                true
            }
            None => false,
        })
    }

    pub fn forget(&self, key: &str) -> Result<()> {
        self.0.change(|k: &mut Kept| k.parcels.retain(|p| p.key != key))
    }

    /// The phone goes, with what waits for it. It comes back once it asks again.
    pub fn forget_phone(&self, id: &str) -> Result<()> {
        self.0.change(|k: &mut Kept| {
            k.phones.retain(|p| p.id != id);
            k.parcels.retain(|p| p.phone != id);
        })
    }

    /// After the pairing code was changed, no phone from before gets anything.
    pub fn clear(&self) -> Result<()> {
        self.0.change(|k: &mut Kept| *k = Kept::default())
    }
}

/// Whether the file is one of Cubiculum's private works. If that can't be told, it isn't sent.
fn is_private(file: &Path) -> Result<bool> {
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let file = real(file);
    let settings = crate::studio::settings::Settings::load().context("reading Cubiculum's settings")?;
    if file.starts_with(real(&settings.folder().join("Private"))) {
        return Ok(true);
    }
    let works = crate::studio::gallery::Gallery::open().map(|g| g.all()).transpose().context("reading Cubiculum's gallery")?.unwrap_or_default();
    Ok(works.iter().any(|w| w.adult && w.file.file_name() == file.file_name() && real(&w.file) == file))
}

/// The entry for a phone in Explorer's "Send to" menu.
fn shortcut(phone: &Phone) -> Option<PathBuf> {
    let name: String = phone.name.chars().map(|c| if r#"\/:*?"<>|"#.contains(c) || c.is_control() { ' ' } else { c }).collect();
    let menu = PathBuf::from(std::env::var_os("APPDATA")?).join(r"Microsoft\Windows\SendTo");
    Some(menu.join(format!("{} ({}).lnk", name.trim(), &phone.tag()[..4])))
}

pub fn in_explorer(phone: &Phone) -> bool {
    shortcut(phone).is_some_and(|s| s.is_file())
}

/// Adds the phone to Explorer's "Send to" menu, or takes it out. Takes about a second.
pub fn set_in_explorer(phone: &Phone, on: bool, program: &Path) -> Result<()> {
    let link = shortcut(phone).context("there is no \"Send to\" menu")?;
    if !on {
        return match std::fs::remove_file(&link) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("deleting {}", link.display())),
            _ => Ok(()),
        };
    }
    if let Some(dir) = link.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    // Only Windows' own objects write shortcuts. The names go in beside the script, not into it.
    let script = "$s = (New-Object -ComObject WScript.Shell).CreateShortcut($env:OFFICINA_LINK); $s.TargetPath = $env:OFFICINA_EXE; $s.Arguments = $env:OFFICINA_ARGS; $s.Save()";
    let out = crate::tools::command(Path::new("powershell.exe"))
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("OFFICINA_LINK", &link)
        .env("OFFICINA_EXE", program)
        .env("OFFICINA_ARGS", format!("{TO_PHONE} {}", phone.tag()))
        .output()
        .context("starting PowerShell")?;
    if !out.status.success() || !link.is_file() {
        bail!("the \"Send to\" entry could not be made: {}", String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("no reason given"));
    }
    Ok(())
}

/// How Explorer starts the window program with files for a phone: this, the phone's tag, the files.
pub const TO_PHONE: &str = "--to-phone";

/// Sends files that came from Explorer, and says how that went, in a title and a line.
pub fn from_explorer(outbox: &Outbox, tag: &str, files: &[PathBuf]) -> (String, String) {
    let phone = match outbox.find(Some(tag)) {
        Ok(p) => p,
        Err(_) => return ("Not sent".into(), "That phone is no longer paired. Open Nuntius on it once.".into()),
    };
    let mut sent = 0;
    let mut why = None;
    for f in files {
        match outbox.send(&phone, What::File(f.clone())) {
            Ok(_) => sent += 1,
            Err(e) => {
                why.get_or_insert_with(|| format!("{e:#}"));
            }
        }
    }
    let of = if sent == 1 { "1 file".to_string() } else { format!("{sent} files") };
    match why {
        None => (format!("On its way to {}", phone.name), format!("{of}. Keep them where they are until they have arrived.").replace("1 file. Keep them where they are until they have", "1 file. Keep it where it is until it has")),
        Some(why) if sent == 0 => ("Not sent".into(), why),
        Some(why) => (format!("{of} on the way to {}", phone.name), format!("The others weren't sent: {why}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outbox(name: &str) -> (PathBuf, Outbox) {
        let dir = std::env::temp_dir().join(format!("officina-outbox-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let o = Outbox::at(dir.join("outbox.json"));
        (dir, o)
    }

    const A: &str = "aaaaaaaaaaaaaaaa-1";
    const B: &str = "bbbbbbbbbbbbbbbb-2";

    #[test]
    fn things_wait_for_the_phone_they_are_for() {
        let (dir, o) = outbox("wait");
        assert!(o.find(None).unwrap_err().to_string().contains("Nuntius 1.1"));
        o.seen(A, Some("Pixel 8")).unwrap();
        let a = o.find(None).unwrap();
        o.seen(B, Some("Old\nTablet")).unwrap();
        assert!(o.find(None).unwrap_err().to_string().contains("Which phone?"));
        let b = o.find(Some("oldtablet")).unwrap();
        assert_eq!((o.find(Some(&a.tag())).unwrap().id, b.id.as_str()), (A.to_string(), B));
        assert!(o.find(Some("nobody")).is_err() && o.seen("../x", None).is_err());

        let file = dir.join("clip.mp4");
        std::fs::write(&file, b"film").unwrap();
        let film = o.send(&a, What::File(file.clone())).unwrap();
        assert_eq!(o.send(&a, What::File(file.clone())).unwrap().key, film.key, "the same thing twice waits once");
        o.send(&b, What::typed(" https://example.com/v ")).unwrap();
        let for_a = film.for_phone().unwrap();
        assert_eq!((for_a["kind"].as_str(), for_a["name"].as_str(), for_a["bytes"].as_u64()), (Some("file"), Some("clip.mp4"), Some(4)));
        assert!(!for_a.to_string().contains("officina-outbox"), "the path stays here");
        assert_eq!(o.waiting().unwrap().len(), 2);
        assert_eq!(o.waiting().unwrap()[1].what, What::Link("https://example.com/v".into()));

        // Only its own phone can say that it has arrived.
        assert!(!o.arrived(B, &film.key).unwrap());
        assert!(o.arrived(A, &film.key).unwrap());
        assert_eq!((o.waiting().unwrap().len(), o.all().unwrap().len()), (1, 2));
        std::fs::remove_file(&file).unwrap();
        assert_eq!(film.state(), "the file is gone");
        assert!(film.for_phone().is_none());

        o.forget_phone(B).unwrap();
        assert!(o.waiting().unwrap().is_empty());
        assert!(o.send(&b, What::Text("hello".into())).unwrap_err().to_string().contains("no longer paired"));
        o.clear().unwrap();
        assert!(o.phones().unwrap().is_empty() && o.all().unwrap().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn what_cant_be_sent_says_why() {
        let (dir, o) = outbox("cant");
        o.seen(A, None).unwrap();
        let phone = o.find(None).unwrap();
        assert_eq!(phone.name, "Phone");
        let why = |w| o.send(&phone, w).unwrap_err().to_string();
        assert!(why(What::File(dir.clone())).contains("folder"));
        assert!(why(What::File(dir.join("none"))).contains("can't be read"));
        assert!(why(What::Link("file:///C:/x".into())).contains("web link"));
        assert!(why(What::Text("  ".into())).contains("nothing"));
        assert!(why(What::Text("x".repeat(MAX_TEXT + 1))).contains("too long"));
        for n in 0..MAX_WAITING {
            o.send(&phone, What::Text(format!("{n}"))).unwrap();
        }
        assert!(why(What::Text("one more".into())).contains("waiting"));

        o.clear().unwrap();
        o.seen(A, Some("Pixel")).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(from_explorer(&o, &phone.tag(), std::slice::from_ref(&file)), ("On its way to Pixel".into(), "1 file. Keep it where it is until it has arrived.".into()));
        assert!(from_explorer(&o, &phone.tag(), &[file, dir.clone()]).1.contains("folder"));
        assert_eq!(from_explorer(&o, "nobody", &[]).0, "Not sent");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
