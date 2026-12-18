//! One tag layer over every tag system: Matroska `SimpleTag`, QuickTime `mdta` keys, iTunes
//! `ilst`, QuickTime `udta` text, XMP and ID3.
//!
//! [`read`] lists every tag in file order, duplicates included, each with the bytes it was
//! stored as. [`write`] applies [`Change`]s: in place through [`crate::inplace`] when they fit
//! the file's spare room, otherwise through a verified copy that then replaces the file.
//!
//! Keys are free-form. A key a system cannot spell is refused, never altered. Common names
//! such as `title` map to each system's own key through [`Names`], a table an app can extend.

use std::fs;
use std::path::{Path, PathBuf};

use crate::inplace;

#[path = "tags_mp4.rs"]
pub(crate) mod mp4;

/// Where a tag is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum System {
    /// Matroska and WebM `Tags/Tag/SimpleTag`.
    Matroska,
    /// QuickTime metadata: a `meta` with an `mdta` handler, `keys` and `ilst`. Keys look like
    /// `com.apple.quicktime.title`.
    Mdta,
    /// iTunes metadata: `udta/meta` with an `mdir` handler and `ilst`. Keys are four
    /// characters, such as `©nam`, or `----:mean:name` for free-form ones.
    Ilst,
    /// QuickTime user data text, such as `udta/©nam`.
    Udta,
    /// An XMP packet. Read only, for now; the packet is always copied as it is.
    Xmp,
    /// An ID3 tag in an `ID32` box. Read only, for now.
    Id3,
}

/// What a tag describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    /// The whole file.
    File,
    /// One track: its MP4 track ID, or its Matroska TrackUID.
    Track(u64),
    /// A Matroska target this layer does not name, such as a chapter or an attachment.
    Other,
}

/// The kind of picture in [`Value::Image`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    Jpeg,
    Png,
    Bmp,
}

/// A tag's value.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Text(String),
    Integer(i64),
    Float(f64),
    Image { format: ImageFormat, data: Vec<u8> },
    Binary(Vec<u8>),
}

impl Value {
    /// The text, when this is text.
    pub fn text(&self) -> Option<&str> {
        match self {
            Value::Text(s) => Some(s),
            _ => None,
        }
    }
}

/// One tag.
#[derive(Clone, Debug, PartialEq)]
pub struct Tag {
    pub system: System,
    pub scope: Scope,
    /// The key as the system spells it.
    pub key: String,
    pub value: Value,
    /// The tag's language, as stored: ISO 639-2 or BCP 47. `None` when the system has none
    /// or the tag gives none.
    pub language: Option<String>,
    /// Matroska tags nested under this one.
    pub nested: Vec<Tag>,
    /// The tag exactly as the file stores it: the `SimpleTag` element, the `ilst` item, the
    /// `udta` box or the XMP or ID3 box. Empty for a tag an edit made.
    pub raw: Vec<u8>,
}

/// The container family of a file's tags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Matroska,
    /// MP4: new tags go to [`System::Mdta`] unless the caller picks another system.
    Mp4,
    /// QuickTime MOV.
    QuickTime,
}

/// Every tag of a file, in file order.
#[derive(Clone, Debug, PartialEq)]
pub struct Tags {
    pub family: Family,
    pub tags: Vec<Tag>,
}

/// A change for [`write`].
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// Give `key` this one value. The first tag with the key takes it and keeps its place;
    /// any other is removed, so no stale duplicate is left to be read instead. With none, the
    /// tag is added at the end.
    Set { system: System, scope: Scope, key: String, value: Value },
    /// Remove every tag with `key`.
    Remove { system: System, scope: Scope, key: String },
}

/// How [`write`] wrote the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Written {
    /// The changes fit the spare room and were written in place.
    InPlace(inplace::Method),
    /// They did not fit, so a copy with fresh room was made, checked and renamed over the file.
    Copied,
    /// The changes left the tags as they were.
    Unchanged,
}

/// Errors from [`read`] and [`write`].
#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// The file is not one this layer reads, or is damaged.
    Malformed(String),
    /// A change this layer cannot make, such as a key the system cannot spell or a system the
    /// file's container does not hold.
    Unsupported(String),
    /// Writing in place failed. The file is as it was, or its journal restores it.
    InPlace(inplace::Error),
    /// The copy could not be made. The file is as it was.
    Copy(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Malformed(why) => write!(f, "malformed: {why}"),
            Error::Unsupported(why) => write!(f, "unsupported: {why}"),
            Error::InPlace(e) => write!(f, "writing in place failed: {e}"),
            Error::Copy(why) => write!(f, "the copy failed: {why}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn unsupported<T>(why: impl Into<String>) -> Result<T> {
    Err(Error::Unsupported(why.into()))
}

fn is_matroska(path: &Path) -> Result<bool> {
    use std::io::Read;
    let mut head = [0u8; 4];
    let n = fs::File::open(path)?.read(&mut head)?;
    Ok(n == 4 && head == [0x1A, 0x45, 0xDF, 0xA3])
}

/// Every tag of the file at `path`.
pub fn read(path: &Path) -> Result<Tags> {
    if is_matroska(path)? { read_mkv(path) } else { mp4::read(path) }
}

/// Apply `changes` to the file at `path`.
pub fn write(path: &Path, changes: &[Change]) -> Result<Written> {
    crate::inplace::recover(path).map_err(Error::InPlace)?;
    if changes.is_empty() {
        return Ok(Written::Unchanged);
    }
    if is_matroska(path)? { write_mkv(path, changes) } else { mp4::write(path, changes) }
}

/// Set the common tag `name` (see [`Names`]) to `value`, in every system that already holds
/// it, or in the family's default system when none does. A system with no key for the name
/// is left alone.
pub fn set_common(path: &Path, names: &Names, name: &str, value: &str) -> Result<Written> {
    crate::inplace::recover(path).map_err(Error::InPlace)?;
    let tags = read(path)?;
    write(path, &tags.set_common(names, name, value)?)
}

impl Tags {
    /// The first file-wide tag for the common `name`, in whatever system holds it.
    pub fn get_common(&self, names: &Names, name: &str) -> Option<&Tag> {
        let keys = names.keys(name);
        self.tags.iter().find(|t| t.scope == Scope::File && keys.iter().any(|(s, k)| *s == t.system && k == &t.key))
    }

    /// The changes that set the common `name` to `value`: one for each system that already
    /// holds it, or one for the family's default system when none does.
    pub fn set_common(&self, names: &Names, name: &str, value: &str) -> Result<Vec<Change>> {
        let keys = names.keys(name);
        if keys.is_empty() {
            return unsupported(format!("no system has a key for {name:?}"));
        }
        let set = |system: System, key: &str| Change::Set { system, scope: Scope::File, key: key.to_string(), value: Value::Text(value.to_string()) };
        let mut changes: Vec<Change> = Vec::new();
        for (system, key) in keys {
            if self.tags.iter().any(|t| t.scope == Scope::File && t.system == *system && &t.key == key) {
                changes.push(set(*system, key));
            }
        }
        if changes.is_empty() {
            let default = match self.family {
                Family::Matroska => System::Matroska,
                Family::Mp4 | Family::QuickTime => System::Mdta,
            };
            let Some((system, key)) = keys.iter().find(|(s, _)| *s == default) else {
                return unsupported(format!("{name:?} has no key in {default:?}"));
            };
            changes.push(set(*system, key));
        }
        Ok(changes)
    }
}

/// Common tag names and each system's keys for them. [`Names::default`] holds the usual ones;
/// an app can add or replace entries. A system can have more than one key for a name, such as
/// Apple's `com.apple.quicktime.title` and ffmpeg's `title` in `mdta`: every one a file holds
/// is updated, and a new tag takes the first.
#[derive(Clone, Debug)]
pub struct Names {
    entries: Vec<(String, Vec<(System, String)>)>,
}

const COMMON: &[(&str, &[(System, &str)])] = {
    use System::*;
    &[
        ("title", &[(Matroska, "TITLE"), (Mdta, "com.apple.quicktime.title"), (Mdta, "title"), (Ilst, "©nam"), (Udta, "©nam")]),
        ("artist", &[(Matroska, "ARTIST"), (Mdta, "com.apple.quicktime.artist"), (Mdta, "artist"), (Ilst, "©ART"), (Udta, "©ART")]),
        ("album", &[(Matroska, "ALBUM"), (Mdta, "com.apple.quicktime.album"), (Mdta, "album"), (Ilst, "©alb"), (Udta, "©alb")]),
        ("comment", &[(Matroska, "COMMENT"), (Mdta, "com.apple.quicktime.comment"), (Mdta, "comment"), (Ilst, "©cmt"), (Udta, "©cmt")]),
        (
            "description",
            &[(Matroska, "DESCRIPTION"), (Mdta, "com.apple.quicktime.description"), (Mdta, "description"), (Ilst, "desc"), (Udta, "©des")],
        ),
        ("date", &[(Matroska, "DATE_RELEASED"), (Mdta, "com.apple.quicktime.creationdate"), (Mdta, "date"), (Ilst, "©day"), (Udta, "©day")]),
        ("genre", &[(Matroska, "GENRE"), (Mdta, "com.apple.quicktime.genre"), (Mdta, "genre"), (Ilst, "©gen"), (Udta, "©gen")]),
        ("copyright", &[(Matroska, "COPYRIGHT"), (Mdta, "com.apple.quicktime.copyright"), (Mdta, "copyright"), (Ilst, "cprt"), (Udta, "©cpy")]),
        ("encoder", &[(Matroska, "ENCODER"), (Mdta, "com.apple.quicktime.software"), (Mdta, "encoder"), (Ilst, "©too"), (Udta, "©swr")]),
        ("keywords", &[(Matroska, "KEYWORDS"), (Mdta, "com.apple.quicktime.keywords"), (Udta, "©key")]),
        ("composer", &[(Matroska, "COMPOSER"), (Mdta, "com.apple.quicktime.composer"), (Mdta, "composer"), (Ilst, "©wrt"), (Udta, "©com")]),
        ("director", &[(Matroska, "DIRECTOR"), (Mdta, "com.apple.quicktime.director"), (Udta, "©dir")]),
        ("location", &[(Matroska, "RECORDING_LOCATION"), (Mdta, "com.apple.quicktime.location.ISO6709"), (Udta, "©xyz")]),
        ("make", &[(Mdta, "com.apple.quicktime.make"), (Udta, "©mak")]),
        ("model", &[(Mdta, "com.apple.quicktime.model"), (Udta, "©mod")]),
    ]
};

impl Default for Names {
    fn default() -> Self {
        Self { entries: COMMON.iter().map(|(n, ks)| (n.to_string(), ks.iter().map(|(s, k)| (*s, k.to_string())).collect())).collect() }
    }
}

impl Names {
    /// Each system's key for `name`, matched without regard to case.
    pub fn keys(&self, name: &str) -> &[(System, String)] {
        self.entries.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map_or(&[], |(_, ks)| ks)
    }

    /// The common name for this system's key, if the table has one.
    pub fn common(&self, system: System, key: &str) -> Option<&str> {
        self.entries.iter().find(|(_, ks)| ks.iter().any(|(s, k)| *s == system && k == key)).map(|(n, _)| n.as_str())
    }

    /// Map `name` to `key` in `system`, in place of any keys it had there.
    pub fn set(&mut self, name: &str, system: System, key: &str) {
        let i = match self.entries.iter().position(|(n, _)| n.eq_ignore_ascii_case(name)) {
            Some(i) => i,
            None => {
                self.entries.push((name.to_string(), Vec::new()));
                self.entries.len() - 1
            }
        };
        let ks = &mut self.entries[i].1;
        ks.retain(|(s, _)| *s != system);
        ks.push((system, key.to_string()));
    }
}

// ---- Matroska -------------------------------------------------------------------------------

fn read_mkv(path: &Path) -> Result<Tags> {
    let md = fastmkv::read(path).map_err(|e| Error::Malformed(e.to_string()))?;
    let mut tags = Vec::new();
    for at in &md.tags {
        for tag in at.tags.tags() {
            let scope = match tag.targets() {
                None => Scope::File,
                Some(t) if t.is_segment_wide() => Scope::File,
                Some(t) if t.edition_uids.iter().chain(&t.chapter_uids).chain(&t.attachment_uids).all(|&u| u == 0) => {
                    match t.track_uids.iter().find(|&&u| u != 0) {
                        Some(&u) => Scope::Track(u),
                        None => Scope::Other,
                    }
                }
                Some(_) => Scope::Other,
            };
            for s in tag.simple_tags() {
                tags.push(simple(s, scope));
            }
        }
    }
    Ok(Tags { family: Family::Matroska, tags })
}

fn simple(s: &fastmkv::SimpleTag, scope: Scope) -> Tag {
    let value = match s.value() {
        fastmkv::TagValue::String(v) => Value::Text(v.to_string()),
        fastmkv::TagValue::Binary(b) => Value::Binary(b.to_vec()),
        fastmkv::TagValue::None => Value::Text(String::new()),
    };
    Tag {
        system: System::Matroska,
        scope,
        key: s.name().to_string(),
        value,
        language: Some(s.language().to_string()),
        nested: s.nested().map(|n| simple(n, scope)).collect(),
        raw: s.raw().map(<[u8]>::to_vec).unwrap_or_default(),
    }
}

fn write_mkv(path: &Path, changes: &[Change]) -> Result<Written> {
    let mut mkv = fastmkv::open(path).map_err(|e| Error::Unsupported(e.to_string()))?;
    for c in changes {
        let r = match c {
            Change::Set { system: System::Matroska, scope: Scope::File, key, value: Value::Text(v) } => mkv.set(key, v),
            Change::Remove { system: System::Matroska, scope: Scope::File, key } => mkv.remove(key),
            Change::Set { system: System::Matroska, scope: Scope::File, .. } => return unsupported("Matroska tags can be set to text only, for now"),
            Change::Set { system: System::Matroska, .. } | Change::Remove { system: System::Matroska, .. } => {
                return unsupported("Matroska tags can be changed for the whole file only, for now");
            }
            Change::Set { system, .. } | Change::Remove { system, .. } => return unsupported(format!("a Matroska file has no {system:?} tags")),
        };
        r.map_err(|e| Error::Unsupported(e.to_string()))?;
    }
    match crate::mkv::plan_and_write(&mkv) {
        Ok(None) => Ok(Written::Unchanged),
        Ok(Some(m)) => Ok(Written::InPlace(m)),
        Err(crate::mkv::Planned::NeedsCopy) => {
            replace_with_copy(path, |tmp| {
                mkv.reseat(tmp, fastmkv::Padding::default()).map_err(|e| e.to_string())?;
                let c = crate::verify::verify(path, tmp).map_err(|e| e.to_string())?;
                let lost: Vec<_> =
                    c.differences.iter().filter(|d| !matches!(d, crate::verify::Difference::Missing(i) if i.path.starts_with("Tags"))).collect();
                if lost.is_empty() { Ok(()) } else { Err(format!("the copy lost {lost:?}")) }
            })?;
            Ok(Written::Copied)
        }
        Err(crate::mkv::Planned::InPlace(e)) => Err(Error::InPlace(e)),
        Err(crate::mkv::Planned::Refused(e)) => Err(Error::Unsupported(e.to_string())),
    }
}

// ---- Replacing a file with a checked copy ---------------------------------------------------

/// Where a copy is made before it replaces `path`: beside it, so the rename stays on one
/// file system.
fn copy_path(path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!(".{name}.frontload-copy"))
}

/// Make a copy with `make`, which must write and check it, then rename it over `path`. The
/// copy is deleted if anything fails, and `path` is left as it was.
pub(crate) fn replace_with_copy(path: &Path, make: impl FnOnce(&Path) -> std::result::Result<(), String>) -> Result<()> {
    let tmp = copy_path(path);
    let _ = fs::remove_file(&tmp);
    let done = make(&tmp).and_then(|()| {
        let perms = fs::metadata(path).map_err(|e| e.to_string())?.permissions();
        fs::set_permissions(&tmp, perms).map_err(|e| e.to_string())?;
        fs::File::open(&tmp).and_then(|f| f.sync_all()).map_err(|e| e.to_string())?;
        fs::rename(&tmp, path).map_err(|e| e.to_string())?;
        inplace::sync_dir(path).map_err(|e| e.to_string())
    });
    if let Err(why) = done {
        let _ = fs::remove_file(&tmp);
        return Err(Error::Copy(why));
    }
    Ok(())
}
