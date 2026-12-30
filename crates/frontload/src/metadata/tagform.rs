//! Tagform's explicit file-wide field profile. Input atom keys are lower-case
//! as reported by its probe. XMP property names keep their namespace and case.
//! Raw metadata comparison must never use these normalised values.

pub use super::matroska::{MatroskaLayout, MatroskaPreview};
pub use super::movie::{MovieEdit, MovieRoute, REWRITE_ONLY_KEYS, RewriteReason};
pub use super::snapshot::{MKV_PROPERTIES, Provider, Snapshot, Source};
pub use super::transaction::Transaction;
pub use super::transfer::{CloneSelection, MatroskaConversion, MetadataLoss, device_key, row};
pub use super::write_plan::{WritePlan, can_update_in_place};
use super::{Field, Shape, Value, Values, atom_text, xmp_values};
use std::collections::BTreeMap;

// Named definitions let the application attach controls without depending on
// array positions. FIELDS also exposes the complete profile to other clients.
macro_rules! fields {
    ($($name:ident: $id:literal, $shape:ident, $mdta:expr, $read:expr, $xmp:expr, $ilst:expr;)*) => {
        $(pub static $name: Field = Field {
            id: $id, shape: Shape::$shape, mdta: $mdta, read: $read, xmp: $xmp, ilst: $ilst,
        };)*
        pub static FIELDS: &[&Field] = &[$(&$name),*];
    };
}

// ID, value shape, written keys, read aliases, XMP properties, iTunes atom.
fields! {
    CATEGORY: "category", Choice, &["category"], &["category"], &[], None;
    // Legacy files still use type.
    VARIANT: "variant", Choice, &["variant"], &["variant", "type"], &[], None;
    TITLE: "title", Text, &["title"], &["title"], &["XMP-dc:Title"], Some("©nam");
    ORIENTATION: "orientation", Choice, &["orientation"], &["orientation"], &[], None;
    TRACK: "track", Text, &["track"], &["track"], &[], None;
    // Actors and Artist share one destination. Reject conflicting manual writes.
    ACTORS: "actors", List, &["actors", "artist"], &["actors", "cast", "artist"], &["XMP-iptcExt:PersonInImage"], Some("©ART");
    ARTIST: "artist", Text, &["artist"], &["artist"], &[], Some("©ART");
    // The 0–5 rating is independent of the QuickTime rating.user float (0–100).
    RATING: "rating", Text, &["rating"], &["rating"], &["XMP-xmp:Rating"], None;
    QUALITY: "quality", Text, &["quality"], &["quality"], &[], None;
    DESCRIPTION: "description", Text, &["description"], &["description"], &["XMP-dc:Description"], Some("desc");
    URL: "url", Text,
        &["webpage_url", "source_url", "purl", "comment", "original_url"],
        &["webpage_url", "source_url", "purl", "original_url", "comment"], &[], Some("purl");
    CHANNEL: "channel", Text, &["channel", "album_artist", "album"], &["channel", "album_artist", "album"], &["XMP-xmpDM:Album"], Some("aART");
    TAGS: "tags", Hashtags, &["keywords"], &["keywords", "keyw"], &["XMP-dc:Subject"], Some("keyw");
    GENRE: "genre", Text, &["genre"], &["genre"], &[], Some("©gen");
    KIND: "kind", Choice, &["media_type"], &["media_type"], &[], Some("stik");
    // creation_time is a last-resort capture time. Never write it as an atom.
    DATE: "date", Text, &["date"], &["date", "com.apple.quicktime.creationdate", "creation_time"], &["XMP-xmp:CreateDate"], Some("©day");
    DATE_ADDED: "date_added", Text, &["date_added"], &["date_added"], &[], None;
    SYNOPSIS: "synopsis", Text, &["synopsis"], &["synopsis"], &[], Some("ldes");
    ORIGIN: "origin", Text, &["origin"], &["origin"], &[], None;
    LOCATION_PLACE: "location_place", Text, &[], &[], &["XMP-iptcExt:LocationCreatedSublocation"], None;
    // The location atom holds coordinates. A city belongs in IPTC.
    LOCATION: "location", Text, &[], &[], &["XMP-iptcExt:LocationCreatedCity"], None;
    // Preserve the case of the QuickTime key when writing the full ISO 6709 string.
    COORDINATES: "coordinates", Text,
        &["com.apple.quicktime.location.ISO6709"],
        &["com.apple.quicktime.location.iso6709", "location", "location-eng"], &[], None;
    LOCATION_STATE: "location_state", Text, &[], &[], &["XMP-iptcExt:LocationCreatedProvinceState"], None;
    LOCATION_COUNTRY: "location_country", Text, &[], &[], &["XMP-iptcExt:LocationCreatedCountryName"], None;
    PRESERVED_NAME: "preserved_name", Text, &[], &[], &["XMP-xmpMM:PreservedFileName"], None;
}

/// Muxer bookkeeping excluded from the profile's custom rows.
pub static JUNK_KEYS: &[&str] = &["major_brand", "minor_version", "compatible_brands", "encoder", "handler_name", "vendor_id"];

/// Every XMP tag any field claims, for splitting known from custom. Without
/// this, XMP tags no field knows about are invisible: they survive a write, but
/// nothing shows they are there.
pub fn claimed_xmp_tags() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = FIELDS.iter().flat_map(|f| f.xmp.iter().copied()).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Resolve a stable field ID.
pub fn field_by_id(id: &str) -> Option<&'static Field> {
    FIELDS.iter().copied().find(|f| f.id == id)
}

pub fn claimed_atom_keys() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = FIELDS.iter().flat_map(|f| f.read.iter().chain(f.mdta.iter()).copied()).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The same canonical values are used by configuration and stored tags.
pub fn normalize_choice(value: &str) -> String {
    let v = value.trim();
    match v.to_ascii_lowercase().as_str() {
        "camera footage" => "Footage".to_string(),
        // "Media" said nothing: every file here is media. The value has always
        // meant the adult material this library was built around, so the label
        // now says it.
        "media" => "Adult".to_string(),
        // "VJ Clip" named the operator, not the thing -- and half of these do
        // not loop, so none of the shorter words fit either. A live visual is
        // image material played behind or over a performance: no narrative, no
        // runtime that matters, not a work you sit and watch.
        "vj clip" => "Live Visual".to_string(),
        // "Master" was ambiguous: in this library a master is the good copy,
        // but everywhere else it is the *source* -- the opposite of a
        // remastered or upscaled derivative, which is what this value means.
        "master" => "Enhanced".to_string(),
        _ => v.to_string(),
    }
}

/// Comma-separated, matching what yt-dlp's `%(cast)l` writes and what ytform's
/// SplitList parses.
pub fn split_list(s: &str) -> Vec<String> {
    s.split(',').map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect()
}

/// Comma- or space-separated, leading '#' tolerated, so a value pasted as
/// "#a #b" round-trips (ytform's SplitTags).
fn split_tags(s: &str) -> Vec<String> {
    s.split([',', ' ']).map(|p| p.trim().trim_start_matches('#').to_string()).filter(|p| !p.is_empty()).collect()
}

/// XMP lists have real item boundaries. Only split scalar inputs.
pub fn normalize(value: Value, shape: Shape) -> Value {
    match (shape, value) {
        (Shape::List, Value::Text(s)) => Value::List(split_list(&s)),
        (Shape::Hashtags, Value::Text(s)) => Value::List(split_tags(&s)),
        (Shape::Choice, Value::Text(s)) => Value::Text(normalize_choice(&s)),
        (_, other) => other,
    }
}

/// Prefer authored XMP to an older atom. Empty aliases never mask a value.
pub fn lookup(field: &Field, atoms: &Values, xmp: &Values) -> Option<Value> {
    field
        .xmp
        .iter()
        .filter_map(|k| xmp.get(*k))
        .chain(field.read.iter().filter_map(|k| atoms.get(*k)))
        .find(|v| !v.is_empty())
        .map(|v| normalize(v.clone(), field.shape))
}

/// Report both original values. The movie creation time can be a different
/// local rendering of the XMP instant, so it cannot establish a dispute.
pub fn dispute(field: &Field, atoms: &Values, xmp: &Values) -> Option<(Value, Value)> {
    let x = field.xmp.iter().find_map(|k| xmp.get(*k)).filter(|v| !v.is_empty())?;
    let a = field.read.iter().filter(|k| **k != "creation_time").find_map(|k| atoms.get(*k)).filter(|v| !v.is_empty())?;
    (x != a).then(|| (x.clone(), a.clone()))
}

/// Two staged fields want different values at the same destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub key: String,
    /// Field ids, in staged key order.
    pub fields: Vec<&'static str>,
}

/// Every container key that two or more staged fields want different
/// values for. Empty for a form that can be written as staged.
pub fn conflicts(staged: &Values) -> Vec<Conflict> {
    let mut by_key: BTreeMap<&str, Vec<(&'static str, String)>> = BTreeMap::new();
    for (row_key, value) in staged {
        let Some(def) = field_by_id(row_key) else {
            continue;
        };
        for k in def.mdta {
            by_key.entry(k).or_default().push((def.id, atom_text(value)));
        }
    }
    by_key
        .into_iter()
        .filter(|(_, writers)| writers.iter().any(|(_, v)| v != &writers[0].1))
        .map(|(key, writers)| Conflict { key: key.to_string(), fields: writers.into_iter().map(|(id, _)| id).collect() })
        .collect()
}

/// Container key -> value, and XMP tag -> values.
pub type Keys = (Vec<(String, String)>, Vec<(String, Vec<String>)>);

/// The container keys and XMP tags a set of staged rows comes to: each
/// field fanned out to every key it writes. Pass validated profile IDs,
/// `custom:KEY` or `xmp:TAG`. Unknown IDs are ignored. Check [`conflicts`]
/// before using the result for a write.
pub fn keys(existing_xmp: &Values, staged: &Values) -> Keys {
    let mut atoms: Vec<(String, String)> = Vec::new();
    let mut xmp: Vec<(String, Vec<String>)> = Vec::new();

    for (row_key, value) in staged {
        // Unclaimed keys go back where they came from. An XMP tag written as an
        // atom of the same name would be a new key that shadows nothing and is
        // read by nobody.
        if let Some(custom) = row_key.strip_prefix("custom:") {
            atoms.push((custom.to_string(), atom_text(value)));
            continue;
        }
        if let Some(tag) = row_key.strip_prefix("xmp:") {
            xmp.push((tag.to_string(), xmp_values(value)));
            continue;
        }
        let Some(def) = field_by_id(row_key) else {
            continue;
        };
        for k in def.mdta {
            atoms.push((k.to_string(), atom_text(value)));
        }
        // Normally only touch XMP the file already has: inventing it on a plain
        // download would make ffprobe and exiftool disagree about the same file
        // forever. The exception is a field whose only home *is* XMP -- the
        // place name and the rest of the IPTC location block -- where writing
        // nothing would silently discard the edit.
        let xmp_only = def.mdta.is_empty();
        let tag = if xmp_only { def.xmp.first().copied() } else { def.xmp.iter().copied().find(|t| existing_xmp.contains_key(*t)) };
        if let Some(tag) = tag {
            xmp.push((tag.to_string(), xmp_values(value)));
        }
    }
    atoms.sort();
    atoms.dedup();
    (atoms, xmp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(pairs: &[(&str, &str)]) -> Values {
        pairs.iter().map(|(k, v)| (k.to_string(), Value::text(*v))).collect()
    }

    #[test]
    fn ordered_aliases_and_disputes() {
        let atoms = rows(&[("date", "2020"), ("creation_time", "2019"), ("type", "Master"), ("category", "New kind")]);
        let xmp = rows(&[("XMP-xmp:CreateDate", "2021")]);
        assert_eq!(lookup(&DATE, &atoms, &xmp), Some(Value::text("2021")));
        assert_eq!(dispute(&DATE, &atoms, &xmp), Some((Value::text("2021"), Value::text("2020"))));
        assert_eq!(dispute(&DATE, &rows(&[("creation_time", "2019")]), &xmp), None);
        assert_eq!(lookup(&VARIANT, &atoms, &xmp), Some(Value::text("Enhanced")));
        assert_eq!(lookup(&CATEGORY, &atoms, &xmp), Some(Value::text("New kind")));
        assert_eq!(lookup(&RATING, &rows(&[("com.apple.quicktime.rating.user", "80")]), &xmp), None);
    }

    #[test]
    fn destinations_and_custom_values() {
        let staged = rows(&[("url", "u"), ("rating", "4"), ("quality", "5"), ("custom:other", "a"), ("xmp:unknown", "b")]);
        let (atoms, xmp) = keys(&rows(&[("XMP-xmp:Rating", "3")]), &staged);
        let atoms: Values = atoms.into_iter().map(|(k, v)| (k, Value::text(v))).collect();
        assert_eq!(
            atoms,
            rows(&[
                ("webpage_url", "u"),
                ("source_url", "u"),
                ("comment", "u"),
                ("original_url", "u"),
                ("purl", "u"),
                ("rating", "4"),
                ("quality", "5"),
                ("other", "a")
            ])
        );
        assert_eq!(xmp, vec![("XMP-xmp:Rating".into(), vec!["4".to_string()]), ("unknown".into(), vec!["b".to_string()])]);
        assert_eq!(conflicts(&rows(&[("actors", "A"), ("artist", "B")]))[0].key, "artist");
    }

    #[test]
    fn lists_keep_authored_boundaries() {
        let mut xmp = Values::new();
        let people = Value::List(vec!["Lee, Tom".into()]);
        xmp.insert("XMP-iptcExt:PersonInImage".into(), people.clone());
        assert_eq!(lookup(&ACTORS, &rows(&[("artist", "Lee, Tom")]), &xmp), Some(people));
        assert_eq!(lookup(&TAGS, &rows(&[("keywords", "#sea, #surf")]), &xmp), Some(Value::List(vec!["sea".into(), "surf".into()])));
    }
}
