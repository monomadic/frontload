//! A sibling copy is private through the last provider and verification pass.
//! Hold the editor lock from confirmation through rename. A pending journal
//! requires recovery and a fresh preview, never an implicit retry (M5).

use super::matroska::MatroskaLayout;
use super::snapshot::Source;
use crate::{Cause, edit, inplace};
use std::fs::File;
use std::path::{Path, PathBuf};

pub struct Transaction {
    path: PathBuf,
    original: edit::Identity,
    stage: inplace::Stage,
    lock: File,
    verified_xmp: std::cell::OnceCell<edit::Identity>,
    verified_metadata: std::cell::OnceCell<edit::Identity>,
}

impl Source {
    /// Hold this handle across a provider's single in-place update. This
    /// path retains the inode and extended attributes. It cannot roll back.
    pub fn lock_in_place(&self, path: &Path) -> Result<File, Cause> {
        if let Some(reason) = self.read_only() {
            return Err(reason.into());
        }
        self.check(path)?;
        let lock = inplace::lock_current(path)?;
        self.check(path)?;
        Ok(lock)
    }

    pub fn begin_edit(&self, path: &Path) -> Result<Transaction, Cause> {
        if let Some(reason) = self.read_only() {
            return Err(reason.into());
        }
        self.check(path)?;
        let transaction = Transaction::begin(path)?;
        self.check(path)?;
        Ok(transaction)
    }
}

impl Transaction {
    pub(super) fn begin(path: &Path) -> Result<Self, Cause> {
        edit::require_clean(path)?;
        if !path.symlink_metadata()?.is_file() {
            return Err("editing requires a regular file".into());
        }
        let original = edit::identity(path)?;
        let lock = inplace::lock_current(path)?;
        let mut stage = inplace::Stage::beside(path)?;
        if let Some(ext) = path.extension() {
            stage.path.set_extension(ext);
        }
        let tx = Self { path: path.into(), original, stage, lock, verified_xmp: Default::default(), verified_metadata: Default::default() };
        tx.check()?;
        Ok(tx)
    }

    fn check(&self) -> Result<(), Cause> {
        edit::require_clean(&self.path)?;
        if self.original != edit::identity(&self.path)? {
            return Err("file changed during edit, reopen it".into());
        }
        Ok(())
    }

    /// The provider may write only here. The directory is removed on abort.
    pub fn output(&self) -> &Path {
        &self.stage.path
    }

    pub fn matroska(&self, source: &Source, atoms: &[(String, String)], properties: &[(String, Vec<String>)], pad: bool) -> Result<bool, Cause> {
        let preview = source.preview_matroska(&self.path, atoms, properties, pad)?;
        if preview.layout == MatroskaLayout::Unchanged {
            return Ok(false);
        }
        let mut file = fastmkv::open(&self.path)?;
        if let Some(title) = preview.extra.title {
            file.set_title(title.as_deref())?;
        }
        crate::tags::stage(&mut file, &preview.changes.tags)?;
        if preview.layout == MatroskaLayout::Reseat {
            file.reseat(self.output(), fastmkv::Padding::default())?;
        } else {
            std::fs::copy(&self.path, self.output())?;
            file.plan()?.apply_to(self.output())?;
        }
        fastmkv::open(self.output())?;
        Ok(true)
    }

    pub fn movie(&self, writes: &[(String, String)], faststart: bool) -> Result<(), Cause> {
        let survey = crate::mp4::tags::survey(&self.path)?.ok_or("unsupported native movie layout")?;
        crate::mp4::tags::rewrite(&self.path, self.output(), &survey, writes, faststart)?;
        Ok(())
    }

    /// Restore the source mvhd creation and modification times to every
    /// movie, track and media header in a private remux. Run before XMP.
    /// Publication verifies the final headers again after any provider edits.
    pub fn restore_movie_times(&self) -> Result<(), Cause> {
        use std::os::unix::fs::MetadataExt;
        self.check()?;
        let path = self.output();
        if self.verified_xmp.get().is_some() || !path.symlink_metadata()?.is_file() {
            return Err("expected a private movie stage before XMP".into());
        }
        let mut file = File::options().read(true).write(true).open(path)?;
        let meta = file.metadata()?;
        if meta.nlink() != 1 || [meta.dev(), meta.ino()] == self.original[..2] {
            return Err("expected an independent movie stage".into());
        }
        crate::mp4::headers::restore(&mut file, crate::mp4::movie_times(&self.path)?)?;
        self.check()
    }

    /// Restore the original movie packet with just the requested edits.
    /// Run after the container writer, including after a destructive remux.
    pub fn movie_xmp(&self, changes: &[(String, Vec<String>)]) -> Result<(), Cause> {
        self.movie_xmp_with(changes, |_| Err("unsupported XMP property".into()))
    }

    /// A custom key outside the profile requires a compatibility writer.
    /// Restore the original packet first and let that writer handle the whole
    /// edit on the stage. Never switch writers after a native edit fails.
    pub fn movie_xmp_with(&self, changes: &[(String, Vec<String>)], custom: impl FnOnce(&Path) -> Result<(), Cause>) -> Result<(), Cause> {
        self.check()?;
        let path = self.output();
        if self.verified_xmp.get().is_some() || !path.symlink_metadata()?.is_file() || edit::identity(path)?[..2] == self.original[..2] {
            return Err("expected a private, unedited XMP stage".into());
        }
        if changes.iter().all(|(key, _)| super::xmp::supported(key)) {
            super::packet::stage(&self.path, path, changes)?;
        } else {
            super::packet::stage(&self.path, path, &[])?;
            custom(path)?;
        }
        self.verified_xmp.set(edit::identity(self.output())?).map_err(|_| "XMP was already staged")?;
        self.check()
    }

    /// Verify the entire edit on a private copy before updating the locked
    /// inode. Both the native atom writer and a custom XMP provider operate
    /// only on that copy. The caller independently checks the requested values.
    pub fn movie_in_place(
        self,
        atoms: &[(String, String)],
        properties: &[(String, Vec<String>)],
        custom: impl FnOnce(&Path) -> Result<(), Cause>,
        verify: impl FnOnce(&Path) -> Result<(), Cause>,
    ) -> Result<(), Cause> {
        self.check()?;
        if crate::probe::sniff(&mut File::open(&self.path)?)? {
            return Err("movie edits require MP4 or MOV".into());
        }
        if self.output().try_exists()? {
            return Err("stage already exists".into());
        }
        reflink_copy::reflink_or_copy(&self.path, self.output())?;
        if !properties.is_empty() {
            self.movie_xmp_with(properties, custom)?;
        }
        let mut tx = self;
        let output = tx.output();
        if !output.symlink_metadata()?.is_file() || edit::identity(output)?[..2] == tx.original[..2] {
            return Err("invalid movie staging output".into());
        }
        let packet = || Ok::<_, Cause>(super::packet::packet(output)?.map(|s| s.bytes));
        let expected = packet()?;
        let stored = super::movie::update(output, atoms)?;
        let verified = edit::identity(output)?;
        if packet()? != expected {
            return Err("atom edit changed the XMP packet".into());
        }
        verify(output)?;
        // The atom pass changed the stage revision after XMP was verified.
        // Its exact packet has just been checked against that first pass.
        tx.verified_xmp.take();
        tx.publish_checked(&stored, properties, false, Some(verified))
    }

    /// Bind the logical read-back to the exact revision that publication
    /// must check for raw record and packet preservation.
    pub fn verify_metadata(&self, plan: &super::tagform::WritePlan, provider: Option<&dyn super::tagform::Provider>) -> Result<(), Cause> {
        self.check()?;
        let revision = edit::identity(self.output())?;
        plan.verify(self.output(), provider)?;
        if revision != edit::identity(self.output())? {
            return Err("output changed during metadata verification".into());
        }
        self.check()?;
        self.verified_metadata.set(revision).map_err(|_| "metadata already verified".into())
    }

    /// Verify the final provider output against the original, including
    /// unknown and targeted records. The caller verifies requested values
    /// with its own readers while the original is still locked.
    pub fn publish(self, atoms: &[(String, String)], properties: &[(String, Vec<String>)], remux: bool) -> Result<(), Cause> {
        self.publish_checked(atoms, properties, remux, None)
    }

    fn publish_checked(
        self,
        atoms: &[(String, String)],
        properties: &[(String, Vec<String>)],
        remux: bool,
        in_place: Option<edit::Identity>,
    ) -> Result<(), Cause> {
        self.check()?;
        let report = super::diff(&self.path, self.output())?;
        if report.incomplete.iter().any(Option::is_some) {
            return Err("incomplete metadata verification".into());
        }
        for d in &report.differences {
            if d.path.ends_with("/keys[0]")
                && let Some(old) = &d.left
            {
                let keep = old.untouched_keys(atoms)?;
                let actual = d.right.as_ref().map(|r| r.untouched_keys(atoms)).transpose()?.unwrap_or_default();
                if keep != actual {
                    return Err(format!("unplanned key table change at {}", d.path).into());
                }
            }
            if in_place.is_some()
                && d.path.starts_with("/moov[0]/udta[0]/%A9")
                && d.left
                    .iter()
                    .chain(&d.right)
                    .all(|r| r.data.bytes.get(4..8).is_some_and(|kind| atoms.iter().any(|(key, _)| key == &crate::mp4::boxes::latin1(kind))))
            {
                continue;
            }
            if !(permitted(d, atoms, properties, remux) || (remux && moved_text(d, &report, atoms))) {
                return Err(format!("unexpected metadata change at {}", d.path).into());
            }
        }
        if remux {
            crate::mp4::headers::verify(&mut File::open(self.output())?, crate::mp4::movie_times(&self.path)?)?;
            if crate::chapters::read(&self.path)?.marks() != crate::chapters::read(self.output())?.marks() {
                return Err("remux changed chapters".into());
            }
        }
        self.finish_checked(
            || Ok(()),
            &|p| {
                (remux && remux_structure(p))
                    || p.starts_with("Tags/")
                    || p == "Tags"
                    || p == "Info/7BA9"
                    || p.contains("/meta/")
                    || p.contains("/uuid:")
                    || p.ends_with("/XMP_")
                    || p.starts_with("uuid:")
                    || (in_place.is_some() && p.strip_prefix("moov/udta/").is_some_and(|name| atoms.iter().any(|(key, _)| key == name)))
            },
            in_place,
        )
    }

    pub(super) fn finish(self, source_check: impl FnOnce() -> Result<(), Cause>, expected: &dyn Fn(&str) -> bool) -> Result<(), Cause> {
        self.finish_checked(source_check, expected, None)
    }

    fn finish_checked(
        self,
        source_check: impl FnOnce() -> Result<(), Cause>,
        expected: &dyn Fn(&str) -> bool,
        in_place: Option<edit::Identity>,
    ) -> Result<(), Cause> {
        self.check()?;
        let output = self.output();
        if !output.symlink_metadata()?.is_file() {
            return Err("invalid staging output".into());
        }
        let revision = edit::identity(output)?;
        if self.verified_metadata.get().is_some_and(|id| *id != revision) {
            return Err("output changed after metadata verification".into());
        }
        if self.verified_xmp.get().is_some_and(|id| *id != revision) {
            return Err("output changed after XMP verification".into());
        }
        if crate::probe::sniff(&mut File::open(&self.path)?)? != crate::probe::sniff(&mut File::open(output)?)? {
            return Err("edit changed the container family".into());
        }
        if in_place.is_some() {
            inplace::movie::validate_stage(&self.path, output)?;
        } else {
            inplace::validate_container(output)?;
        }
        let comparison = crate::verify::verify_except(&self.path, output, expected)?;
        if !comparison.lossless() {
            return Err(format!("copy verification failed: {:?}", comparison.differences).into());
        }
        if edit::identity(output)? != revision {
            return Err("output changed during verification".into());
        }
        if let Some(verified) = in_place {
            if verified != revision {
                return Err("movie changed during independent verification".into());
            }
            self.check()?;
            inplace::movie::commit(&self.path, &self.lock, output, self.original, verified, None)?;
            return Ok(());
        }
        File::open(output)?.set_modified(self.lock.metadata()?.modified()?)?;
        self.check()?;
        self.stage.publish_checked(&self.path, || {
            source_check().map_err(std::io::Error::other)?;
            edit::require_clean(&self.path).map_err(std::io::Error::other)?;
            if edit::identity(&self.path).map_err(std::io::Error::other)? != self.original {
                return Err(std::io::Error::other("file changed before replacement"));
            }
            Ok(())
        })?;
        Ok(())
    }
}

// A neighbouring deletion can shift a SimpleTag position or renumber
// mdta item IDs. Require the original key/Targets and every payload byte.
fn renumbered(a: &super::Record, b: &super::Record) -> bool {
    let context = |r: &super::Record| r.context.as_ref().map(|s| s.bytes.clone());
    if context(a) != context(b) {
        return false;
    }
    let (x, y) = (&a.data.bytes, &b.data.bytes);
    x == y || (a.is_indexed_item() && b.is_indexed_item() && x[..4] == y[..4] && x[8..] == y[8..])
}

fn permitted(d: &super::Difference, atoms: &[(String, String)], properties: &[(String, Vec<String>)], remux: bool) -> bool {
    let p = d.path.as_str();
    if let (Some(a), Some(b)) = (&d.left, &d.right)
        && renumbered(a, b)
    {
        return true;
    }
    if p.contains("/trak#") {
        return false;
    }
    if p.ends_with("/keys[0]") {
        return true;
    }
    if remux && (p.ends_with("/version") || p.ends_with("/hdlr[0]")) {
        return true;
    }
    if p.contains("/Targets[") {
        return d.left.iter().chain(&d.right).all(|r| r.global_targets());
    }
    d.left.iter().chain(&d.right).all(|r| {
        if r.is_xmp() {
            return !properties.is_empty() || remux;
        }
        let Some(a) = r.annotation() else {
            return false;
        };
        let name = a.name.as_str();
        if p.starts_with("Segment/") {
            if !r.global_targets() {
                return false;
            }
            if properties.iter().any(|(key, _)| super::snapshot::MKV_PROPERTIES.iter().any(|&(k, n)| k == key && name.eq_ignore_ascii_case(n))) {
                return true;
            }
        } else if remux && name == "©too" {
            return true;
        }
        atoms.iter().any(|(key, _)| name.eq_ignore_ascii_case(key) || (name == "Info/Title" && key == "title"))
    })
}

// The compatibility muxer represents known iTunes text as mdta. An
// unedited value must still be present under its exact destination name.
fn moved_text(d: &super::Difference, report: &super::Diff, atoms: &[(String, String)]) -> bool {
    let Some(record) = d.left.as_ref().or(d.right.as_ref()) else {
        return false;
    };
    if d.left.is_some() == d.right.is_some() || d.path.contains("/trak#") {
        return false;
    }
    let Some(a) = record.annotation() else {
        return false;
    };
    let Some(value) = a.value else {
        return false;
    };
    let mappings = [("©nam", "title"), ("©ART", "artist"), ("©day", "date"), ("©gen", "genre"), ("©cmt", "comment")];
    let from = d.left.is_some();
    let Some(&(old, new)) = mappings.iter().find(|&&(old, new)| a.name == if from { old } else { new }) else {
        return false;
    };
    if from && atoms.iter().any(|(k, _)| k == new) {
        return true;
    }
    report.differences.iter().any(|other| {
        let opposite = if from { other.right.as_ref() } else { other.left.as_ref() };
        !other.path.contains("/trak#")
            && opposite.and_then(|r| r.annotation()).is_some_and(|b| b.name == if from { new } else { old } && b.value.as_ref() == Some(&value))
    })
}

// FFmpeg rebuilds these indexes and timing/header boxes. Keep the ordinary
// inventory guard for opaque vendor boxes even on a compatibility remux.
fn remux_structure(p: &str) -> bool {
    matches!(
        p,
        "ftyp"
            | "moof"
            | "moov/mvhd"
            | "moov/mvex/trex"
            | "moov/mvex/mehd"
            | "moov/trak/tkhd"
            | "moov/trak/edts/elst"
            | "moov/trak/mdia/mdhd"
            | "moov/trak/mdia/hdlr"
            | "moov/trak/mdia/minf/dinf/dref"
            | "moov/trak/mdia/minf/vmhd"
            | "moov/trak/mdia/minf/smhd"
    ) || p
        .strip_prefix("moov/trak/mdia/minf/stbl/")
        .is_some_and(|k| matches!(k, "stsd" | "stsz" | "stts" | "ctts" | "stss" | "stsc" | "sgpd" | "sbgp" | "sdtp"))
}
