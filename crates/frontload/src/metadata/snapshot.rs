//! A Tagform view of one file revision (TAGFORM-MIGRATION.md, M3).
//! Keep every typed tag separate from the lossy, file-wide form rows. Exact
//! key tables, targets and other opaque records use the byte diff's reader
//! on demand, so opening a form never requires a second Matroska walk.

use super::diff::Inventory;
use super::tagform::JUNK_KEYS;
use super::{Value, Values};
use crate::Cause;
use crate::tags::{self, Names, Scope, System, Tags};
use std::fs::File;
use std::path::Path;

/// XMP-only properties with a dedicated global name in Matroska.
pub const MKV_PROPERTIES: &[(&str, &str)] = &[
    ("XMP-iptcExt:LocationCreatedSublocation", "LOCATION_PLACE"),
    ("XMP-iptcExt:LocationCreatedCity", "LOCATION_CITY"),
    ("XMP-iptcExt:LocationCreatedProvinceState", "LOCATION_STATE"),
    ("XMP-iptcExt:LocationCreatedCountryName", "LOCATION_COUNTRY"),
    ("XMP-xmpMM:PreservedFileName", "PRESERVED_NAME"),
];

/// Optional movie readers supplied by the application. Propagate failures:
/// an empty property set must mean that the read succeeded.
pub trait Provider {
    /// Namespace-qualified properties. Scalars and lists are distinct.
    fn xmp(&self, path: &Path) -> Result<Values, Cause>;

    /// Compatibility with ffprobe's format_tags for header timestamps,
    /// duplicate names, localised and non-text values, and uncommon atoms.
    fn format_tags(&self, path: &Path) -> Result<Values, Cause>;
}

/// File identity and limits on reuse of the displayed values.
#[derive(Clone, Debug)]
pub struct Source {
    identity: crate::edit::Identity,
    read_only: Option<String>,
    packet: bool,
}

impl Source {
    /// Even an empty XMP wrapper needs protection during a remux.
    pub fn has_xmp_packet(&self) -> bool {
        self.packet
    }

    pub fn is_current(&self, path: &Path) -> tags::Result<bool> {
        crate::edit::require_clean(path)?;
        Ok(crate::edit::identity(path)? == self.identity)
    }

    pub fn read_only(&self) -> Option<&str> {
        self.read_only.as_deref()
    }

    pub(super) fn check(&self, path: &Path) -> Result<(), Cause> {
        if !self.is_current(path)? {
            return Err("file changed while reading metadata, reopen it".into());
        }
        Ok(())
    }

    /// Load the exact records of this revision, including mdta namespaces
    /// and unused keys. Coverage here refers to the byte walk alone.
    pub fn records(&self, path: &Path) -> Result<Inventory, Cause> {
        self.check(path)?;
        let inventory = Inventory::read(path)?;
        self.check(path)?;
        Ok(inventory)
    }
}

#[derive(Debug)]
pub struct Snapshot {
    pub source: Source,
    /// All scopes and duplicates in file order. Info/Title is a separate
    /// element and participates in the file-wide projection below.
    pub tags: Tags,
    pub atoms: Values,
    /// None when property decoding is unavailable. Matroska uses the equivalent
    /// global fields and never calls a movie provider.
    pub xmp: Option<Values>,
}

impl Snapshot {
    /// Native reads never start a subprocess. Passing a provider adds
    /// property decoding and the compatibility projection for movie files.
    pub fn read(path: &Path, provider: Option<&dyn Provider>) -> Result<Self, Cause> {
        Self::load(path, provider, false)
    }

    /// Decode supported RDF packets directly. A provider can supply unknown
    /// properties or special format tags. Never turn a failed read into absence.
    pub fn read_with_native_xmp(path: &Path, provider: Option<&dyn Provider>) -> Result<Self, Cause> {
        Self::load(path, provider, true)
    }

    fn load(path: &Path, provider: Option<&dyn Provider>, native: bool) -> Result<Self, Cause> {
        crate::edit::require_clean(path)?;
        let mut source = Source { identity: crate::edit::identity(path)?, read_only: None, packet: false };
        let (tags, atoms, xmp) = if crate::probe::sniff(&mut File::open(path)?)? {
            let (tags, atoms, xmp) = match fastmkv::open(path) {
                Ok(m) => {
                    crate::mkv::progressive::guard_edit(path, &m.survey.elements)?;
                    matroska(&m.tags, m.title(), m.global())
                }
                Err(fastmkv::Error::Refused(reason)) => {
                    source.read_only = Some(reason.detail);
                    let m = fastmkv::read(path)?;
                    matroska(&m.tags, m.title.clone(), m.global())
                }
                Err(e) => return Err(e.into()),
            };
            (tags, atoms, Some(xmp))
        } else {
            let (tags, hints) = tags::mp4::read_movie(path, true)?;
            let (mut atoms, special) = movie(&tags);
            let mut packets = tags.tags.iter().filter(|t| t.system == System::Xmp);
            let packet = packets.next();
            source.packet = packet.is_some();
            let ambiguous = hints.ambiguous || conflicting_items(&tags) || packets.next().is_some() || packet.is_some_and(|t| t.scope != Scope::File);
            if ambiguous {
                source.read_only = Some("ambiguous movie metadata, resolve duplicate boxes or keys before editing".into());
            }
            if hints.special || special || hints.ambiguous {
                if let Some(reader) = provider {
                    atoms = reader.format_tags(path)?;
                } else {
                    source.read_only = Some("incomplete movie format tags".into());
                }
            }
            let xmp = if native && !ambiguous {
                match packet {
                    None => Some(Values::new()),
                    Some(t) => super::xmp::project(super::packet::payload(&t.raw)?)?,
                }
            } else {
                None
            };
            let xmp = if let Some(values) = xmp {
                Some(values)
            } else if let Some(reader) = provider {
                let mut properties = reader.xmp(path)?;
                properties.remove("SourceFile");
                properties.remove("XMP-x:XMPToolkit");
                Some(properties)
            } else {
                source.read_only = Some("movie properties were not probed".into());
                None
            };
            (tags, atoms, xmp)
        };
        source.check(path)?;
        Ok(Self { source, tags, atoms, xmp })
    }
}

fn matroska<'a>(raw: &[fastmkv::TagsAt], title: Option<String>, globals: impl Iterator<Item = (&'a str, &'a str)>) -> (Tags, Values, Values) {
    let mut atoms = Values::new();
    let mut xmp = Values::new();
    for (name, text) in globals {
        if let Some((property, _)) = MKV_PROPERTIES.iter().find(|(_, key)| key.eq_ignore_ascii_case(name)) {
            xmp.insert((*property).into(), Value::text(text));
        } else {
            let key = name.to_ascii_lowercase();
            if !JUNK_KEYS.contains(&key.as_str()) {
                atoms.insert(key, Value::text(text));
            }
        }
    }
    if let Some(title) = title.filter(|s| !s.is_empty()) {
        atoms.insert("title".into(), Value::text(title));
    }
    (tags::from_mkv_tags(raw), atoms, xmp)
}

// A file can contain both Apple's and ffmpeg's meta boxes. The same
// stored value at different key indexes is harmless. Differing payloads
// have no authoritative winner. Track-local values are independent.
fn conflicting_items(tags: &Tags) -> bool {
    let mut seen = std::collections::HashMap::new();
    for t in tags.tags.iter().filter(|t| t.scope == Scope::File) {
        match t.system {
            System::Mdta | System::Ilst => {
                let payload = t.raw.get(8..).unwrap_or_default();
                if seen.insert((t.system, t.key.to_ascii_lowercase()), payload).is_some_and(|v| v != payload) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn movie(tags: &Tags) -> (Values, bool) {
    let mut atoms = Values::new();
    let names = Names::default();
    let mut special = false;
    for tag in tags.tags.iter().filter(|t| t.scope == Scope::File && t.system != System::Xmp) {
        let key = match (tag.system, tag.key.as_str()) {
            (System::Mdta, k) => k,
            (System::Ilst, "aART") => "album_artist",
            (System::Ilst, "keyw") => "keywords",
            (System::Ilst, "stik") => "media_type",
            (System::Ilst, "ldes") => "synopsis",
            (System::Ilst, "purl") => "purl",
            (system, k) => {
                special |= system == System::Udta;
                names.common(system, k).unwrap_or_else(|| {
                    special = true;
                    k
                })
            }
        }
        .to_ascii_lowercase();
        if JUNK_KEYS.contains(&key.as_str()) {
            continue;
        }
        let value = match &tag.value {
            tags::Value::Text(s) => {
                special |= s.contains('\0') || s.is_empty() || key == "creation_time";
                s.clone()
            }
            v => {
                special = true;
                match v {
                    tags::Value::Integer(i) => i.to_string(),
                    tags::Value::Float(f) => f.to_string(),
                    _ => continue,
                }
            }
        };
        special |= atoms.insert(key, Value::text(value)).is_some();
    }
    (atoms, special)
}
