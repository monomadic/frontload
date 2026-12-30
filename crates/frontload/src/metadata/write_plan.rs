//! Tagform write policy (TAGFORM-MIGRATION.md, M11). Keep requested edits
//! separate from rewrite-only cleanup and from the full expected XMP state.
//! Neither cleanup keys nor retained properties are user edits.

use super::tagform::{self, MatroskaConversion, MovieEdit, Provider, Snapshot};
use super::{Value, Values, atom_text, xmp_values};
use crate::Cause;
use std::collections::BTreeSet;
use std::path::Path;

/// Existing text keys the profile permits in place. Older files use
/// "type" and "location". Unclaimed keys and precise coordinates need
/// a rewrite. The actual stored item must also pass the movie checks.
pub fn can_update_in_place(key: &str) -> bool {
    !tagform::REWRITE_ONLY_KEYS.contains(&key)
        && (matches!(key, "type" | "location") || tagform::FIELDS.iter().any(|field| field.mdta.contains(&key)))
}

/// Expanded field edits and read-back expectations for one file. Keep this
/// plan with the Source used for preview through confirmation and execution.
#[derive(Clone, Debug, Default)]
pub struct WritePlan {
    atoms: Vec<(String, String)>,
    xmp: Vec<(String, Vec<String>)>,
    retained_xmp: Vec<(String, Vec<String>)>,
    had_xmp: bool,
}

impl WritePlan {
    /// Staged rows override the snapshot. Keep explicit clears in the
    /// expectations so a failed deletion cannot pass as an omitted edit.
    pub fn new(existing_xmp: &Values, staged: &Values) -> Self {
        let (atoms, xmp) = tagform::keys(existing_xmp, staged);
        // Check each requested value, even if two rows target the same
        // property. Collecting edits into a map could hide a conflict.
        let changed: BTreeSet<_> = xmp.iter().map(|(tag, _)| tag).collect();
        let retained_xmp = existing_xmp.iter().filter(|(k, _)| !changed.contains(k)).map(|(k, v)| (k.clone(), xmp_values(v))).collect();
        Self { atoms, xmp, retained_xmp, had_xmp: !existing_xmp.is_empty() }
    }

    pub fn atoms(&self) -> &[(String, String)] {
        &self.atoms
    }

    pub fn xmp(&self) -> &[(String, Vec<String>)] {
        &self.xmp
    }

    pub fn is_empty(&self) -> bool {
        self.atoms.is_empty() && self.xmp.is_empty()
    }

    /// Supply the same eligibility rules for a native survey or an offline
    /// route estimate. Even a packet with no visible fields needs protection.
    pub fn movie_edit<'a>(&'a self, existing: &'a Values, has_packet: bool, move_index: bool) -> MovieEdit<'a> {
        MovieEdit {
            existing,
            atoms: &self.atoms,
            has_xmp: self.had_xmp || has_packet,
            edits_xmp: !self.xmp.is_empty(),
            move_index,
            can_update: can_update_in_place,
        }
    }

    /// Native rewrites and compatibility remuxes clear muxer bookkeeping
    /// before applying the requested keys. Suppress a promoted creation_time
    /// copy too. The actual capture date belongs in the movie headers.
    pub fn rewrite_atoms(&self) -> Vec<(String, String)> {
        tagform::JUNK_KEYS
            .iter()
            .copied()
            .chain(["creation_time"])
            .map(|name| (name.to_owned(), String::new()))
            .chain(self.atoms.iter().cloned())
            .collect()
    }

    /// Verify a private output, including untouched XMP. A supplied provider
    /// also checks the requested atoms through its format-tag reader.
    pub fn verify(&self, path: &Path, provider: Option<&dyn Provider>) -> Result<(), Cause> {
        verify(path, provider, &self.atoms, self.xmp.iter().chain(&self.retained_xmp))
    }
}

impl MatroskaConversion {
    /// Check the fields mapped into a new destination. Source
    /// properties omitted with explicit loss consent are not expectations.
    pub fn verify_metadata(&self, path: &Path, provider: Option<&dyn Provider>) -> Result<(), Cause> {
        verify(path, provider, &self.atoms, self.xmp.iter())
    }
}

fn verify<'a>(
    path: &Path,
    provider: Option<&dyn Provider>,
    atoms: &[(String, String)],
    properties: impl Iterator<Item = &'a (String, Vec<String>)>,
) -> Result<(), Cause> {
    let got = Snapshot::read_with_native_xmp(path, provider)?;
    if let Some(reason) = got.source.read_only() {
        return Err(format!("incomplete metadata after write: {reason}").into());
    }
    verify_atoms(&got.atoms, atoms)?;
    let xmp = got.xmp.as_ref().ok_or("missing XMP property read")?;
    for (tag, wanted) in properties {
        verify_property(xmp, tag, wanted)?;
    }
    if let Some(reader) = provider {
        let independent = reader.format_tags(path)?;
        verify_atoms(&independent, atoms).map_err(|e| format!("independent format tags: {e}"))?;
    }
    got.source.check(path)
}

fn verify_atoms(got: &Values, wanted: &[(String, String)]) -> Result<(), Cause> {
    for (name, text) in wanted {
        let actual = got.get(&name.to_ascii_lowercase()).map(atom_text);
        if text.is_empty() {
            if let Some(value) = actual.filter(|v| !v.is_empty()) {
                return Err(format!("{name} should have been removed but still reads {value:?}").into());
            }
        } else if actual.as_ref() != Some(text) {
            return Err(format!("{name} did not round-trip: wrote {text:?}, read back {actual:?}").into());
        }
    }
    Ok(())
}

fn verify_property(got: &Values, tag: &str, wanted: &[String]) -> Result<(), Cause> {
    let actual = got.get(tag);
    if wanted.iter().all(String::is_empty) {
        if actual.is_some_and(|v| !v.is_empty()) {
            return Err(format!("XMP {tag} should have been removed but still reads {actual:?}").into());
        }
    } else {
        let matches = match actual {
            Some(Value::List(items)) => items == wanted,
            Some(Value::Text(text)) => std::slice::from_ref(text) == wanted,
            None => false,
        };
        if !matches {
            return Err(format!("XMP {tag} did not survive: wanted {wanted:?}, read back {actual:?}").into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tagform::{MovieRoute, RewriteReason};

    fn values(items: &[(&str, &str)]) -> Values {
        items.iter().map(|(key, value)| (key.to_string(), Value::text(*value))).collect()
    }

    #[test]
    fn profile_owns_eligibility_and_rewrite_only_cleanup() {
        for key in ["title", "type", "location", "track"] {
            assert!(can_update_in_place(key));
        }
        for key in ["com.apple.quicktime.location.ISO6709", "vendor", "creation_time", "encoder"] {
            assert!(!can_update_in_place(key));
        }
        let staged = values(&[("custom:vendor", "new")]);
        let plan = WritePlan::new(&Values::new(), &staged);
        let existing = values(&[("vendor", "old")]);
        let edit = plan.movie_edit(&existing, true, false);
        assert_eq!(edit.route(true), MovieRoute::Rewrite { adds_key: false });
        assert_eq!(edit.route(false), MovieRoute::Remux { reason: RewriteReason::UnsupportedKey, restore_xmp: true });
        let writes = plan.rewrite_atoms();
        assert_eq!(plan.atoms(), &[("vendor".into(), "new".into())]);
        assert_eq!(writes.last(), plan.atoms().first());
        for key in tagform::JUNK_KEYS.iter().copied().chain(["creation_time"]) {
            assert!(writes.contains(&(key.into(), String::new())));
        }
    }

    #[test]
    fn xmp_expectations_distinguish_clear_set_and_untouched_lists() {
        let mut old = values(&[("XMP-dc:Title", "old"), ("XMP-xmp:Rating", "3")]);
        old.insert("XMP-dc:Creator".into(), Value::List(vec!["A".into(), "B".into()]));
        let plan = WritePlan::new(&old, &values(&[("title", "new"), ("rating", "")]));
        assert_eq!(plan.xmp.len(), 2);
        assert_eq!(plan.retained_xmp, [("XMP-dc:Creator".into(), vec!["A".into(), "B".into()])]);
        let check = |got: &Values| plan.xmp.iter().chain(&plan.retained_xmp).try_for_each(|(k, v)| verify_property(got, k, v));
        let mut got = old.clone();
        assert!(check(&got).is_err());
        got.insert("XMP-dc:Title".into(), Value::List(vec!["new".into()]));
        assert!(check(&got).is_err());
        got.remove("XMP-xmp:Rating");
        check(&got).unwrap();
        got.insert("XMP-dc:Creator".into(), Value::List(vec!["B".into(), "A".into()]));
        assert!(check(&got).is_err());
        got.remove("XMP-dc:Creator");
        assert!(check(&got).is_err());
    }

    #[test]
    fn atom_checks_keep_case_insensitive_names_and_exact_values() {
        let mut got = values(&[("key", "Case")]);
        got.insert("cast".into(), Value::List(vec!["Alice".into(), "Bob".into()]));
        verify_atoms(&got, &[("KEY".into(), "Case".into()), ("cast".into(), "Alice, Bob".into()), ("empty".into(), String::new())]).unwrap();
        for wrong in ["", "case", "Case "] {
            assert!(verify_atoms(&got, &[("key".into(), wrong.into())]).is_err());
        }
    }
}
