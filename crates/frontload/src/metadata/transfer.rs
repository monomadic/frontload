//! Field-level transfers for the Tagform profile (TAGFORM-MIGRATION.md, M6).
//! Resolve names once per source but consider the target before assigning
//! shared keys. Raw restoration deliberately bypasses this projection.

use super::tagform::{self, FIELDS, JUNK_KEYS, MKV_PROPERTIES, field_by_id};
use super::{Value, Values, atom_text};
use crate::Cause;
use std::path::Path;

/// Unclaimed reverse-DNS atoms may identify the recording device or pair a
/// Live Photo. The profile claims specific exceptions such as ISO 6709.
pub fn device_key(key: &str) -> bool {
    key.contains('.')
}

/// The same row IDs are used for manual edits and clone comparisons.
pub fn row(key: &str, atoms: &Values, xmp: &Values) -> Option<Value> {
    match key.split_once(':') {
        Some(("xmp", name)) => xmp.get(name).cloned(),
        Some(("custom", name)) => atoms.get(name).cloned(),
        _ => tagform::lookup(field_by_id(key)?, atoms, xmp),
    }
}

fn source_rows(atoms: &Values, xmp: &Values) -> Values {
    let mut rows = Values::new();
    for field in FIELDS {
        if let Some(value) = tagform::lookup(field, atoms, xmp).filter(|v| !v.is_empty()) {
            rows.insert(field.id.into(), value);
        }
    }
    let claimed = tagform::claimed_atom_keys();
    for (key, value) in atoms {
        if !claimed.contains(&key.as_str()) && !JUNK_KEYS.contains(&key.as_str()) && !device_key(key) && !value.is_empty() {
            rows.insert(format!("custom:{key}"), value.clone());
        }
    }
    let claimed = tagform::claimed_xmp_tags();
    for (key, value) in xmp {
        if !claimed.contains(&key.as_str()) && !value.is_empty() {
            rows.insert(format!("xmp:{key}"), value.clone());
        }
    }
    rows
}

/// A selection by stable field ID, custom:KEY or xmp:TAG. Reuse across a
/// batch. Missing rows are reported in request order and never clear a target.
pub struct CloneSelection {
    rows: Values,
    pub missing: Vec<String>,
    conflicts: Vec<tagform::Conflict>,
}

impl CloneSelection {
    pub fn new(atoms: &Values, xmp: &Values, only: Option<&[String]>) -> Self {
        let mut rows = source_rows(atoms, xmp);
        // The dedicated Artist owns its key even when --only omits it.
        // Determine ownership before discarding unselected source fields.
        let conflicts = tagform::conflicts(&rows);
        let mut missing = Vec::new();
        if let Some(ids) = only {
            missing.extend(ids.iter().filter(|id| !rows.contains_key(*id)).cloned());
            rows.retain(|key, _| ids.contains(key));
        }
        Self { rows, missing, conflicts }
    }

    /// Return ordinary staged rows. For a split cast, update the independent
    /// actors atom and any existing XMP cast without fanning out into artist.
    pub fn changes(&self, atoms: &Values, xmp: &Values) -> Values {
        let mut edits = Values::new();
        let mut stage = |key: &str, value: &Value| {
            if row(key, atoms, xmp).is_none_or(|old| atom_text(&old) != atom_text(value)) {
                edits.insert(key.to_owned(), value.clone());
            }
        };
        // A single-key field owns its destination. Keep an unselected
        // owner on the target even when the source has no value for it.
        let reserved = |key: &str| {
            FIELDS.iter().any(|owner| {
                owner.mdta == [key]
                    && (self.conflicts.iter().any(|c| c.key == key)
                        || (!self.rows.contains_key(owner.id) && atoms.contains_key(&key.to_ascii_lowercase())))
            })
        };
        for (id, value) in &self.rows {
            if let Some(field) = field_by_id(id)
                && field.mdta.len() > 1
                && field.mdta.iter().any(|key| reserved(key))
            {
                for &key in field.mdta.iter().filter(|key| !reserved(key)) {
                    stage(&format!("custom:{key}"), value);
                }
                for &tag in field.xmp {
                    if xmp.contains_key(tag) {
                        stage(&format!("xmp:{tag}"), value);
                    }
                }
            } else {
                stage(id, value);
            }
        }
        edits
    }
}

/// A source property that the Tagform Matroska projection cannot carry.
#[derive(Debug, PartialEq, Eq)]
pub enum MetadataLoss {
    DeviceKey(String),
    Xmp(String),
    /// This custom atom would be read back as a different field.
    ReservedKey(String),
}

/// The metadata half of an MP4/MOV to Matroska conversion. The client owns
/// stream selection, consent to losses and publication of the checked copy.
pub struct MatroskaConversion {
    pub carried: Vec<String>,
    pub losses: Vec<MetadataLoss>,
    pub atoms: Vec<(String, String)>,
    pub xmp: Vec<(String, Vec<String>)>,
}

impl MatroskaConversion {
    pub fn new(atoms: &Values, xmp: &Values) -> Self {
        let claimed = tagform::claimed_atom_keys();
        let mut losses: Vec<_> =
            atoms.keys().filter(|k| device_key(k) && !claimed.contains(&k.as_str())).cloned().map(MetadataLoss::DeviceKey).collect();
        let blank = Values::new();
        let mut staged = CloneSelection::new(atoms, xmp, None).changes(&blank, &blank);
        staged.retain(|id, _| {
            if let Some(tag) = id.strip_prefix("xmp:") {
                losses.push(MetadataLoss::Xmp(tag.into()));
                return false;
            }
            if let Some(key) = id.strip_prefix("custom:")
                && MKV_PROPERTIES.iter().any(|(_, name)| key.eq_ignore_ascii_case(name))
            {
                losses.push(MetadataLoss::ReservedKey(key.into()));
                return false;
            }
            true
        });
        let (atoms, xmp) = tagform::keys(&blank, &staged);
        Self { carried: staged.into_keys().collect(), losses, atoms, xmp }
    }

    /// Apply to a newly muxed Matroska file and write a padded sibling.
    /// The original movie and the private mux remain read-only.
    pub fn write_metadata(&self, muxed: &Path, output: &Path) -> Result<(), Cause> {
        let mut file = fastmkv::open(muxed)?;
        super::matroska::stage(&mut file, &self.atoms, &self.xmp)?;
        file.reseat(output, fastmkv::Padding::default())?;
        Ok(())
    }

    /// Check the title's storage location and the chapters transferred by
    /// the stream muxer before the caller publishes the new file.
    pub fn verify_layout(&self, movie: &Path, output: &Path) -> Result<(), Cause> {
        let mkv = fastmkv::open(output)?;
        let title = self.atoms.iter().find(|(k, _)| k == "title").map(|(_, v)| v.as_str());
        if mkv.title().as_deref() != title || mkv.global().any(|(k, _)| k.eq_ignore_ascii_case("title")) {
            return Err("conversion did not preserve the single Matroska segment title".into());
        }
        let before = crate::chapters::read(movie)?.marks();
        let after = crate::chapters::read(output)?.marks();
        // The QuickTime chapter track and Matroska can use different ticks.
        let same_time = |a: u64, b: u64| a.abs_diff(b) <= 1_000_000;
        if before.len() != after.len()
            || before.iter().zip(&after).any(|(a, b)| {
                a.title != b.title || !same_time(a.start_ns, b.start_ns) || matches!((a.end_ns,b.end_ns), (Some(x),Some(y)) if !same_time(x,y))
            })
        {
            return Err("conversion changed chapters".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{CloneSelection, MatroskaConversion, MetadataLoss, source_rows};
    use crate::metadata::{Value, Values, tagform};

    fn rows(pairs: &[(&str, &str)]) -> Values {
        pairs.iter().map(|&(k, v)| (k.into(), Value::text(v))).collect()
    }

    #[test]
    fn fields_and_unclaimed_values_use_the_profile() {
        let atoms = rows(&[
            ("title", "T"),
            ("keywords", "a, b"),
            ("sound_designer", "S"),
            ("encoder", "technical"),
            ("com.apple.quicktime.content.identifier", "pair"),
            ("com.apple.quicktime.location.iso6709", "+12+013/"),
        ]);
        let xmp = rows(&[("XMP-iptcExt:LocationCreatedCity", "Makati"), ("XMP-exif:GPSLatitude", "14.5")]);
        let values = source_rows(&atoms, &xmp);
        assert_eq!(
            values.keys().map(String::as_str).collect::<Vec<_>>(),
            ["coordinates", "custom:sound_designer", "location", "tags", "title", "xmp:XMP-exif:GPSLatitude"]
        );
        assert_eq!(values["tags"], Value::List(vec!["a".into(), "b".into()]));
        let selection = CloneSelection::new(&atoms, &xmp, Some(&["genre".into(), "title".into(), "custom:sound_designer".into()]));
        assert_eq!(selection.missing, ["genre"]);
        let target = rows(&[("genre", "Keep"), ("title", "T")]);
        assert_eq!(selection.changes(&target, &Values::new()), rows(&[("custom:sound_designer", "S")]));
    }

    #[test]
    fn artist_owns_its_key_before_selection_and_existing_xmp_stays_in_sync() {
        let source = rows(&[("actors", "One, Two"), ("artist", "Someone Else")]);
        let target = rows(&[("artist", "Keep"), ("actors", "One, Two")]);
        let xmp = rows(&[("XMP-iptcExt:PersonInImage", "Old")]);
        let blank = Values::new();
        let all = CloneSelection::new(&source, &blank, None).changes(&blank, &blank);
        assert_eq!(all["artist"], Value::text("Someone Else"));
        assert_eq!(all["custom:actors"], Value::List(vec!["One".into(), "Two".into()]));
        assert!(tagform::conflicts(&all).is_empty());
        assert_eq!(tagform::keys(&blank, &all).0.len(), 2);
        let only = CloneSelection::new(&source, &blank, Some(&["actors".into()]));
        assert_eq!(only.changes(&blank, &blank).keys().collect::<Vec<_>>(), ["custom:actors"]);
        let edits = only.changes(&target, &xmp);
        assert_eq!(edits.keys().collect::<Vec<_>>(), ["xmp:XMP-iptcExt:PersonInImage"]);
        let actual = Values::from([("XMP-iptcExt:PersonInImage".into(), all["custom:actors"].clone())]);
        assert!(only.changes(&target, &actual).is_empty());
    }

    #[test]
    fn cast_does_not_erase_an_artist_absent_from_the_source() {
        let blank = Values::new();
        let target = rows(&[("artist", "Keep")]);
        let source = rows(&[("actors", "One"), ("keywords", "#")]);
        let edits = CloneSelection::new(&source, &blank, None).changes(&target, &blank);
        assert_eq!(tagform::keys(&blank, &edits).0, [("actors".into(), "One".into())]);
        let agreeing = rows(&[("actors", "One"), ("artist", "One")]);
        let edits = CloneSelection::new(&agreeing, &blank, None).changes(&blank, &blank);
        assert_eq!(edits.keys().collect::<Vec<_>>(), ["actors", "artist"]);
    }

    #[test]
    fn conversion_lists_losses_and_keeps_the_mapped_location_and_title() {
        let atoms = rows(&[("title", "Old"), ("com.example.id", "camera"), ("location_city", "shadow"), ("extra", "custom")]);
        let xmp = rows(&[("XMP-dc:Title", "New"), ("XMP-dc:Rights", "mine"), ("XMP-iptcExt:LocationCreatedCity", "Lisbon")]);
        let plan = MatroskaConversion::new(&atoms, &xmp);
        assert_eq!(
            plan.losses,
            [
                MetadataLoss::DeviceKey("com.example.id".into()),
                MetadataLoss::ReservedKey("location_city".into()),
                MetadataLoss::Xmp("XMP-dc:Rights".into())
            ]
        );
        assert_eq!(plan.atoms, [("extra".into(), "custom".into()), ("title".into(), "New".into())]);
        assert_eq!(plan.xmp, [("XMP-iptcExt:LocationCreatedCity".into(), vec!["Lisbon".into()])]);
        assert_eq!(plan.carried, ["custom:extra", "location", "title"]);
    }
}
