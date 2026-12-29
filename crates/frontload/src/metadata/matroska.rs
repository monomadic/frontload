//! Matroska placement and conversion for the Tagform profile (TAGFORM-MIGRATION.md, M4 and M6).
//! Determine spelling and placement on the same full walk. Keep one ordered
//! set of tag edits and the Info change for the combined transaction.

use super::snapshot::{MKV_PROPERTIES, Source};
use crate::Cause;
use crate::edit::{Changes, Matroska};
use crate::tags::{self, Change, Scope, System, Value};
use fastmkv::{Kind, Mkv};
use std::path::Path;

/// Placement describes where tags land. The client may still stage a copy
/// for verification even when the metadata fits in place.
#[derive(Debug, PartialEq, Eq)]
pub enum MatroskaLayout {
    Unchanged,
    InPlace,
    Append,
    Reseat,
}

#[derive(Debug)]
pub struct MatroskaPreview {
    pub layout: MatroskaLayout,
    pub changes: Changes,
    pub extra: Matroska,
}

impl Source {
    /// Preview already expanded profile keys. Never recover a journal or
    /// treat a refused full walk as permission to overwrite unseen tags.
    pub fn preview_matroska(
        &self,
        path: &Path,
        atoms: &[(String, String)],
        properties: &[(String, Vec<String>)],
        pad: bool,
    ) -> Result<MatroskaPreview, Cause> {
        self.check(path)?;
        if let Some(reason) = self.read_only() {
            return Err(reason.into());
        }
        let mut file = fastmkv::open(path)?;
        crate::mkv::progressive::guard_edit(path, &file.survey.elements)?;
        let (changes, extra) = stage(&mut file, atoms, properties)?;
        let layout = placement(&file, pad)?;
        self.check(path)?;
        Ok(MatroskaPreview { layout, changes, extra })
    }
}

// Edits and conversions share title cleanup, property mapping and spelling.
pub(super) fn stage(file: &mut Mkv, atoms: &[(String, String)], properties: &[(String, Vec<String>)]) -> Result<(Changes, Matroska), Cause> {
    let mut changes = Changes::default();
    let mut extra = Matroska::default();
    for (key, value) in atoms {
        if key.eq_ignore_ascii_case("title") {
            extra.title = Some((!value.is_empty()).then(|| value.clone()));
            global(file, &mut changes, key, "");
        } else {
            global(file, &mut changes, key, value);
        }
    }
    for (property, values) in properties {
        let Some((_, key)) = MKV_PROPERTIES.iter().find(|(p, _)| p == property) else {
            return Err(format!("Matroska has no mapping for {property}").into());
        };
        global(file, &mut changes, key, &values.join(", "));
    }
    if let Some(title) = &extra.title {
        file.set_title(title.as_deref())?;
    }
    tags::stage(file, &changes.tags)?;
    Ok((changes, extra))
}

// Only unlocalised file-wide names participate. The tag editor refuses a
// destructive removal of a nested value or an edit to a binary tag.
fn global(file: &Mkv, changes: &mut Changes, key: &str, value: &str) {
    let mut names = Vec::new();
    for (name, _) in file.global() {
        if name.eq_ignore_ascii_case(key) && !names.contains(&name) {
            names.push(name);
        }
    }
    let keep = (!value.is_empty()).then(|| names.pop().map_or_else(|| key.to_uppercase(), str::to_owned));
    for name in names {
        changes.tags.push(Change::Remove { system: System::Matroska, scope: Scope::File, key: name.into() });
    }
    if let Some(key) = keep {
        changes.tags.push(Change::Set { system: System::Matroska, scope: Scope::File, key, value: Value::Text(value.into()) });
    }
}

fn placement(file: &Mkv, pad: bool) -> fastmkv::Result<MatroskaLayout> {
    let seat = file.seating();
    match file.plan() {
        Ok(p) if p.is_empty() => Ok(MatroskaLayout::Unchanged),
        Ok(p) if pad && (p.new_len != p.old_len || !seat.front || seat.tags_padding == 0) => Ok(MatroskaLayout::Reseat),
        Ok(p) if p.new_len != p.old_len => Ok(MatroskaLayout::Append),
        Ok(_) => Ok(MatroskaLayout::InPlace),
        Err(e) if matches!(e.kind(), Some(Kind::NeedsReseat | Kind::NoRoom | Kind::SeekHead)) => Ok(MatroskaLayout::Reseat),
        Err(e) => Err(e),
    }
}
