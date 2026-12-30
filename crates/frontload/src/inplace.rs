//! Safe write in place: change a few bytes of a file so that a failure part-way, even a power
//! cut or a drive pulled out, never leaves it damaged.
//!
//! Public patches never change the file's length. They overwrite bytes that are already there,
//! such as a tag growing into the spare room beside it. Two methods, picked per file:
//!
//! - **Clone and swap**, where the file system can clone a file without copying its data (APFS,
//!   Btrfs, XFS): clone the file, edit the clone, flush and verify it, then rename it over the
//!   original. Any failure leaves the file fully old or fully new.
//! - **Journal**, everywhere else (exFAT, SMB, NFS) and for a file with more than one hard
//!   link, which a swap would split: save the old and new bytes to a journal beside the file and
//!   flush it, write the new bytes, flush, read them back, then delete the journal. A failure can
//!   leave the file half-written; [`recover`] puts it right from the journal, and runs before
//!   every write.
//!
//! A flush is [`File::sync_all`], which on macOS asks the drive to empty its own cache too
//! (`F_FULLFSYNC`), not only the kernel's.
//!
//! A verified movie transaction may also resize the tail. Its journal
//! records both lengths and the original mtime for interrupted updates.
//! Cooperating editors lock the source from recovery through publication.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

use fastmkv::crc::crc32;

pub(crate) mod movie;

const CONTAINER: &[u8; 8] = b"FLMEDIA2";
const MAGIC: &[u8; 8] = b"FLJRNL02";

/// Bytes to put at an offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Patch {
    /// Where the bytes go.
    pub offset: u64,
    /// What must be there now, if the caller knows. The write is refused when it is not.
    pub expect: Option<Vec<u8>>,
    /// What goes there.
    pub bytes: Vec<u8>,
}

impl Patch {
    /// Put `bytes` at `offset`, whatever is there now.
    pub fn new(offset: u64, bytes: Vec<u8>) -> Self {
        Self { offset, expect: None, bytes }
    }

    /// Put `bytes` at `offset`, only if `old` is there now.
    pub fn expecting(offset: u64, old: Vec<u8>, bytes: Vec<u8>) -> Self {
        Self { offset, expect: Some(old), bytes }
    }

    fn end(&self) -> u64 {
        self.offset.saturating_add(self.bytes.len() as u64)
    }
}

/// How a write was made safe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// Cloned, edited and swapped in: atomic.
    Clone,
    /// Journaled and written in place: recoverable.
    Journal,
}

/// What [`recover`] found and did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    /// No interrupted write.
    Clean,
    /// The journal was cut short, so the file was never touched. The journal was deleted.
    Discarded,
    /// Every byte of the edit had landed. The journal was deleted.
    Completed,
    /// The edit was part-way. The old bytes were put back and the journal deleted.
    RolledBack,
}

/// Errors from a safe write.
#[derive(Debug)]
pub enum Error {
    /// Reading or writing failed. Nothing is damaged: a later write, or [`recover`], finishes
    /// any journal left behind.
    Io(io::Error),
    /// The patches overlap, or reach past the end of the file. Nothing was written.
    Patches(String),
    /// A patch's `expect` does not match the file. Nothing was written.
    Changed {
        /// The patch's offset.
        offset: u64,
    },
    /// What was written does not read back. The file is fully old: the swap was not made, or the
    /// journal put the old bytes back.
    ReadBack,
    /// The edit changes the file's length, so it cannot be made in place. Copy the file with
    /// more room instead.
    NeedsCopy,
    /// The identity or bytes of the target cannot be confirmed. It is
    /// left in place for a person to look at.
    ForeignJournal(PathBuf),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Patches(why) => write!(f, "bad patches: {why}"),
            Error::Changed { offset } => write!(f, "the file changed at {offset} since the edit was planned"),
            Error::ReadBack => write!(f, "the bytes written did not read back"),
            Error::NeedsCopy => write!(f, "the edit changes the file's length, so it needs a copy with more room"),
            Error::ForeignJournal(p) => write!(f, "{} cannot be matched to this file", p.display()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

type Result<T> = std::result::Result<T, Error>;

/// Where the journal of `path` lives: beside it, hidden, so any machine that opens the folder can
/// finish the recovery.
pub fn journal_path(path: &Path) -> PathBuf {
    sibling(path, "frontload-journal")
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

/// Write `patches` to the file at `path` safely, by whichever method the file allows.
pub fn write(path: &Path, patches: &[Patch]) -> Result<Method> {
    write_with(path, patches, None, None)
}

/// Write `patches` by the journal, even where the file could be cloned.
pub fn write_journaled(path: &Path, patches: &[Patch]) -> Result<()> {
    write_with(path, patches, Some(Method::Journal), None).map(|_| ())
}

/// A point to stop at, for tests that stand in for a crash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    /// Clone: after the clone was edited, before the swap.
    BeforeSwap,
    /// Journal: half of the journal written.
    HalfJournal,
    /// Journal: after the journal, before the file.
    AfterJournal,
    /// Journal: half of the first patch written.
    HalfPatch,
    /// Journal: every patch written, journal not yet deleted.
    BeforeDelete,
}

pub(crate) fn write_with(path: &Path, patches: &[Patch], method: Option<Method>, stop: Option<Stop>) -> Result<Method> {
    let _guard = begin(path)?;
    apply(path, patches, method, stop, false)
}

pub(crate) fn write_container(path: &Path, patches: &[Patch]) -> Result<Method> {
    apply(path, patches, None, None, true)
}

pub(crate) fn validate_container(path: &Path) -> io::Result<()> {
    let mut file = File::open(path)?;
    let mkv = crate::probe::sniff(&mut file).map_err(io::Error::other)?;
    if mkv {
        let opts = crate::mkv::OpenOptions { index: false, verify_crc: true, ..Default::default() };
        let opened = crate::mkv::open_with(file, &opts).map_err(io::Error::other)?;
        if opened.tracks.is_empty() || !opened.crc_errors.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "no Matroska tracks or invalid metadata checksum"));
        }
    } else {
        moover::verify::validate_output(path)?;
    }
    Ok(())
}

fn apply(path: &Path, patches: &[Patch], method: Option<Method>, stop: Option<Stop>, container: bool) -> Result<Method> {
    if patches.is_empty() {
        return Ok(method.unwrap_or(Method::Clone));
    }
    let len = fs::metadata(path)?.len();
    validate(patches, len)?;
    let shared = fs::metadata(path)?.nlink() > 1;
    if method != Some(Method::Journal) && !shared {
        match by_clone(path, patches, stop, container) {
            Err(Error::Io(e)) if method.is_none() && cannot_clone(&e) => {}
            done => return done.map(|()| Method::Clone),
        }
    }
    by_journal(path, patches, len, stop, container).map(|()| Method::Journal)
}

fn cannot_clone(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::Unsupported | io::ErrorKind::CrossesDevices) || e.raw_os_error() == Some(45) || e.raw_os_error() == Some(95)
}

fn validate(patches: &[Patch], len: u64) -> Result<()> {
    let mut sorted: Vec<&Patch> = patches.iter().collect();
    sorted.sort_by_key(|p| p.offset);
    for p in &sorted {
        if p.end() > len {
            return Err(Error::Patches(format!("the patch at {} runs past the end of the file", p.offset)));
        }
        if p.expect.as_ref().is_some_and(|e| e.len() != p.bytes.len()) {
            return Err(Error::Patches(format!("the patch at {} expects a different length than it writes", p.offset)));
        }
    }
    if let Some(w) = sorted.windows(2).find(|w| w[0].end() > w[1].offset) {
        return Err(Error::Patches(format!("the patches at {} and {} overlap", w[0].offset, w[1].offset)));
    }
    Ok(())
}

fn read_exact_at(f: &File, at: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    f.read_exact_at(&mut buf, at)?;
    Ok(buf)
}

/// The bytes each patch replaces, checked against its `expect`.
fn current(f: &File, patches: &[Patch]) -> Result<Vec<Vec<u8>>> {
    patches
        .iter()
        .map(|p| {
            let old = read_exact_at(f, p.offset, p.bytes.len())?;
            match &p.expect {
                Some(e) if *e != old => Err(Error::Changed { offset: p.offset }),
                _ => Ok(old),
            }
        })
        .collect()
}

fn reads_back(f: &File, patches: &[Patch]) -> Result<bool> {
    for p in patches {
        if read_exact_at(f, p.offset, p.bytes.len())? != p.bytes {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn sync_dir(path: &Path) -> io::Result<()> {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let dir = File::open(dir)?;
    match dir.sync_all() {
        // Some SMB servers support directory fsync but reject F_FULLFSYNC.
        #[cfg(target_os = "macos")]
        Err(e) if e.raw_os_error() == Some(rustix::io::Errno::NOTSUP.raw_os_error()) => rustix::fs::fsync(&dir).map_err(Into::into),
        other => other,
    }
}

/// A private directory lets writers use create_new without deleting a sibling first.
pub(crate) struct Stage {
    _dir: tempfile::TempDir,
    pub(crate) path: PathBuf,
}

impl Stage {
    pub(crate) fn beside(target: &Path) -> io::Result<Self> {
        let parent = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let dir = tempfile::Builder::new().prefix(".frontload-").tempdir_in(parent)?;
        let path = dir.path().join("media");
        Ok(Self { _dir: dir, path })
    }

    pub(crate) fn publish(self, target: &Path) -> io::Result<()> {
        self.publish_checked(target, || Ok(()))
    }

    pub(crate) fn publish_checked(self, target: &Path, check: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        fs::set_permissions(&self.path, fs::metadata(target)?.permissions())?;
        File::open(&self.path)?.sync_all()?;
        check()?;
        fs::rename(&self.path, target)?;
        sync_dir(target)
    }
}

fn by_clone(path: &Path, patches: &[Patch], stop: Option<Stop>, container: bool) -> Result<()> {
    let stage = Stage::beside(path)?;
    reflink_copy::reflink(path, &stage.path)?;
    let tmp = &stage.path;
    let f = OpenOptions::new().read(true).write(true).open(tmp)?;
    current(&f, patches)?;
    for p in patches {
        f.write_all_at(&p.bytes, p.offset)?;
    }
    f.sync_all()?;
    if !reads_back(&f, patches)? {
        return Err(Error::ReadBack);
    }
    if stop == Some(Stop::BeforeSwap) {
        return Ok(());
    }
    drop(f);
    if container {
        validate_container(tmp)?;
    }
    stage.publish(path)?;
    Ok(())
}

struct Entry {
    offset: u64,
    old: Vec<u8>,
    new: Vec<u8>,
}

fn encode(len: u64, meta: &fs::Metadata, entries: &[Entry], container: bool, movie: Option<&movie::Resize>) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(if container { CONTAINER } else { MAGIC });
    b.extend_from_slice(&len.to_le_bytes());
    b.extend_from_slice(&meta.dev().to_le_bytes());
    b.extend_from_slice(&meta.ino().to_le_bytes());
    b.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for e in entries {
        b.extend_from_slice(&e.offset.to_le_bytes());
        b.extend_from_slice(&(e.new.len() as u32).to_le_bytes());
        b.extend_from_slice(&e.old);
        b.extend_from_slice(&e.new);
    }
    if let Some(resize) = movie {
        resize.encode(&mut b);
    }
    let sum = crc32(&b);
    b.extend_from_slice(&sum.to_le_bytes());
    b
}

struct Journal {
    len: u64,
    dev: u64,
    ino: u64,
    entries: Vec<Entry>,
    resize: Option<movie::Resize>,
}

fn decode(b: &[u8]) -> Option<Journal> {
    let (body, sum) = b.split_at_checked(b.len().checked_sub(4)?)?;
    if crc32(body).to_le_bytes() != sum || (body.get(..8)? != MAGIC && body.get(..8)? != CONTAINER) {
        return None;
    }
    let mut at = 8usize;
    let mut take = |n: usize| -> Option<&[u8]> {
        let s = body.get(at..at.checked_add(n)?)?;
        at += n;
        Some(s)
    };
    let len = u64::from_le_bytes(take(8)?.try_into().ok()?);
    let dev = u64::from_le_bytes(take(8)?.try_into().ok()?);
    let ino = u64::from_le_bytes(take(8)?.try_into().ok()?);
    let count = u32::from_le_bytes(take(4)?.try_into().ok()?);
    let mut entries = Vec::new();
    for _ in 0..count {
        let offset = u64::from_le_bytes(take(8)?.try_into().ok()?);
        let n = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
        let old = take(n)?.to_vec();
        let new = take(n)?.to_vec();
        entries.push(Entry { offset, old, new });
    }
    let resize = if at == body.len() { None } else { Some(movie::Resize::decode(&body[at..])?) };
    Some(Journal { len, dev, ino, entries, resize })
}

fn by_journal(path: &Path, patches: &[Patch], len: u64, stop: Option<Stop>, container: bool) -> Result<()> {
    let f = OpenOptions::new().read(true).write(true).open(path)?;
    let olds = current(&f, patches)?;
    let entries: Vec<Entry> = patches.iter().zip(olds).map(|(p, old)| Entry { offset: p.offset, old, new: p.bytes.clone() }).collect();
    let journal = journal_path(path);
    let bytes = encode(len, &f.metadata()?, &entries, container, None);
    {
        let mut j = OpenOptions::new().write(true).create_new(true).open(&journal)?;
        if stop == Some(Stop::HalfJournal) {
            j.write_all(&bytes[..bytes.len() / 2])?;
            return Ok(());
        }
        j.write_all(&bytes)?;
        j.sync_all()?;
    }
    sync_dir(path)?;
    if stop == Some(Stop::AfterJournal) {
        return Ok(());
    }
    for (i, p) in patches.iter().enumerate() {
        if i == 0 && stop == Some(Stop::HalfPatch) {
            f.write_all_at(&p.bytes[..p.bytes.len() / 2], p.offset)?;
            return Ok(());
        }
        f.write_all_at(&p.bytes, p.offset)?;
    }
    f.sync_all()?;
    if !reads_back(&f, patches)? {
        drop(f);
        recover_locked(path)?;
        return Err(Error::ReadBack);
    }
    if stop == Some(Stop::BeforeDelete) {
        return Ok(());
    }
    if container && let Err(err) = validate_container(path) {
        restore(&f, &entries)?;
        fs::remove_file(&journal)?;
        sync_dir(path)?;
        return Err(err.into());
    }
    fs::remove_file(&journal)?;
    sync_dir(path)?;
    Ok(())
}

fn restore(f: &File, entries: &[Entry]) -> Result<()> {
    for e in entries {
        f.write_all_at(&e.old, e.offset)?;
    }
    f.sync_all()?;
    for e in entries {
        if read_exact_at(f, e.offset, e.old.len())? != e.old {
            return Err(Error::ReadBack);
        }
    }
    Ok(())
}

/// Finish any safe write to `path` that was interrupted. Every write runs this first; a reader
/// should too, before trusting the file's metadata.
pub fn recover(path: &Path) -> Result<Recovery> {
    let _guard = lock_current(path)?;
    recover_locked(path)
}

pub(crate) fn begin(path: &Path) -> Result<File> {
    loop {
        let guard = lock_current(path)?;
        if recover_locked(path)? != Recovery::RolledBack {
            return Ok(guard);
        }
        // SMB may publish the restored mtime only when the last writable
        // handle closes. Reacquire the live name and recheck the journal
        // before a transaction records its identity for stale-plan checks.
        drop(guard);
    }
}

// A waiter may hold a descriptor for the old inode after clone-and-swap.
// Retry against the live name before reading any metadata or journal.
pub(crate) fn lock_current(path: &Path) -> io::Result<File> {
    loop {
        let f = OpenOptions::new().read(true).write(true).open(path)?;
        f.lock()?;
        let a = f.metadata()?;
        let b = fs::metadata(path)?;
        if (a.dev(), a.ino()) == (b.dev(), b.ino()) {
            return Ok(f);
        }
    }
}

/// Explicit recovery for a verified movie transaction. Leave unrecognised,
/// damaged and older journals in place for their original recovery path.
pub fn recover_movie(path: &Path) -> Result<Recovery> {
    if !path.symlink_metadata()?.is_file() {
        return Err(Error::Patches("recovery requires a regular file".into()));
    }
    let _guard = lock_current(path)?;
    recover_journal(path, true)
}

fn recover_locked(path: &Path) -> Result<Recovery> {
    recover_journal(path, false)
}

fn recover_journal(path: &Path, movie_only: bool) -> Result<Recovery> {
    let journal = journal_path(path);
    if movie_only {
        match journal.symlink_metadata() {
            Ok(m) if !m.is_file() || m.len() > 129 * 1024 * 1024 => return Err(Error::ForeignJournal(journal)),
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Recovery::Clean),
            Err(e) => return Err(e.into()),
        }
    }
    let mut bytes = Vec::new();
    match File::open(&journal) {
        Ok(mut j) => j.read_to_end(&mut bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Recovery::Clean),
        Err(e) => return Err(e.into()),
    };
    // Older journals carry no identity. Keep them for manual recovery.
    if bytes.starts_with(b"FLJRNL01") {
        return Err(Error::ForeignJournal(journal));
    }
    let Some(Journal { len, dev, ino, entries, resize }) = decode(&bytes) else {
        // Movie journals are published atomically. A damaged trailer
        // may be the only way to recover a partially resized file.
        if movie_only || bytes.starts_with(CONTAINER) {
            return Err(Error::ForeignJournal(journal));
        }
        // The file is only written once the whole journal is on disk.
        fs::remove_file(&journal)?;
        sync_dir(path)?;
        return Ok(Recovery::Discarded);
    };
    if movie_only && resize.is_none() {
        return Err(Error::ForeignJournal(journal));
    }
    let f = OpenOptions::new().read(true).write(true).open(path)?;
    let meta = f.metadata()?;
    if let Some(resize) = resize {
        if (meta.dev(), meta.ino()) != (dev, ino) || !bytes.starts_with(CONTAINER) {
            return Err(Error::ForeignJournal(journal));
        }
        return movie::recover(path, &f, len, &entries, &resize);
    }
    if (meta.len(), meta.dev(), meta.ino()) != (len, dev, ino) {
        return Err(Error::ForeignJournal(journal));
    }
    let mut landed = true;
    for e in &entries {
        let current = read_exact_at(&f, e.offset, e.new.len())?;
        if current.iter().enumerate().any(|(i, b)| *b != e.old[i] && *b != e.new[i]) {
            return Err(Error::ForeignJournal(journal));
        }
        landed &= current == e.new;
    }
    let outcome = if landed && (!bytes.starts_with(CONTAINER) || validate_container(path).is_ok()) {
        Recovery::Completed
    } else {
        restore(&f, &entries)?;
        Recovery::RolledBack
    };
    fs::remove_file(&journal)?;
    sync_dir(path)?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("frontload-inplace-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn file(name: &str) -> (PathBuf, Vec<u8>) {
        let p = dir().join(name);
        let data: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(&p, &data).unwrap();
        let _ = fs::remove_file(journal_path(&p));
        (p, data)
    }

    fn patches() -> Vec<Patch> {
        vec![Patch::new(100, vec![0xAA; 300]), Patch::new(9000, vec![0xBB; 5000])]
    }

    fn applied(mut data: Vec<u8>) -> Vec<u8> {
        for p in patches() {
            data[p.offset as usize..p.end() as usize].copy_from_slice(&p.bytes);
        }
        data
    }

    fn sample_movie(p: &Path) {
        use crate::mp4::*;
        use frontload_containers::isobmff::AvcConfig;
        let mut w = Writer::new(File::create(p).unwrap(), WriterOptions::new(Brand::Mp4), Plan::new(1, 1)).unwrap();
        let entry = SampleEntry::avc(AvcConfig::new(vec![vec![0x67, 0x42, 0, 0x1E]], vec![vec![0x68, 0xCE]], 4), 64, 48);
        let v = w.add_track(TrackConfig::new(entry, 25)).unwrap();
        w.write_sample(v, WriteSample { data: &[7; 64], duration: 1, composition_offset: 0, is_sync: true }).unwrap();
        w.finish().unwrap();
    }

    #[test]
    fn second_process_cannot_take_the_editor_lock() {
        let key = "FRONTLOAD_LOCK_CHILD";
        if let Some(path) = std::env::var_os(key) {
            let f = OpenOptions::new().read(true).write(true).open(path).unwrap();
            assert!(matches!(f.try_lock(), Err(fs::TryLockError::WouldBlock)));
            return;
        }
        let (p, _) = file("locked");
        let guard = begin(&p).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("second_process_cannot_take_the_editor_lock")
            .env(key, &p)
            .status()
            .unwrap();
        assert!(result.success());
        drop(guard);
        assert!(begin(&p).is_ok());
    }

    #[test]
    fn mixed_movie_edits_recover_both_lengths_and_keep_links_and_mtime() {
        use crate::{edit, metadata::tagform::Snapshot, tags};
        let (path, _) = file("movie-journal.mp4");
        sample_movie(&path);
        tags::write(
            &path,
            &[tags::Change::Set {
                system: tags::System::Mdta,
                scope: tags::Scope::File,
                key: "title".into(),
                value: tags::Value::Text("Old".into()),
            }],
        )
        .unwrap();
        let source = Snapshot::read_with_native_xmp(&path, None).unwrap().source;
        let old = fs::read(&path).unwrap();
        let tx = source.begin_edit(&path).unwrap();
        let atoms = [("title".into(), "New title".into())];
        let xmp = [("XMP-dc:Title".into(), vec!["New title".into()])];
        tx.movie_in_place(
            &atoms,
            &xmp,
            |_| panic!("provider"),
            |out| {
                let result = Snapshot::read_with_native_xmp(out, None)?;
                assert_eq!(result.atoms["title"], crate::metadata::Value::text("New title"));
                assert_eq!(result.xmp.unwrap()["XMP-dc:Title"], crate::metadata::Value::text("New title"));
                Ok(())
            },
        )
        .unwrap();
        let new = fs::read(&path).unwrap();
        assert!(new.len() > old.len());
        let stage = Stage::beside(&path).unwrap();
        let link = stage.path.with_extension("link");
        fs::hard_link(&path, &link).unwrap();
        let time = std::time::UNIX_EPOCH + std::time::Duration::new(800000000, 456123000);
        for (before, after) in [(&old, &new), (&new, &old)] {
            for stop in [Stop::AfterJournal, Stop::HalfPatch, Stop::BeforeDelete] {
                fs::write(&path, before).unwrap();
                fs::write(&stage.path, after).unwrap();
                let guard = lock_current(&path).unwrap();
                guard.set_modified(time).unwrap();
                let id = edit::identity(&path).unwrap();
                movie::commit(&path, &guard, &stage.path, id, edit::identity(&stage.path).unwrap(), Some(stop)).unwrap();
                drop(guard);
                assert!(Snapshot::read_with_native_xmp(&path, None).is_err());
                if stop == Stop::HalfPatch {
                    let torn = fs::read(&path).unwrap();
                    assert!(torn != *before && torn != *after);
                }
                let complete = stop == Stop::BeforeDelete;
                assert_eq!(recover_movie(&path).unwrap(), if complete { Recovery::Completed } else { Recovery::RolledBack });
                assert_eq!(fs::read(&link).unwrap(), *if complete { after } else { before });
                assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), time);
                assert_eq!(recover_movie(&path).unwrap(), Recovery::Clean);
            }
        }
    }

    #[test]
    fn interrupted_movie_journal_rejects_unrelated_bytes() {
        let (path, _) = file("foreign-movie.mp4");
        sample_movie(&path);
        let stage = Stage::beside(&path).unwrap();
        fs::copy(&path, &stage.path).unwrap();
        let mut tail = OpenOptions::new().append(true).open(&stage.path).unwrap();
        tail.write_all(b"\0\0\0\x08free").unwrap();
        let guard = lock_current(&path).unwrap();
        movie::commit(
            &path,
            &guard,
            &stage.path,
            crate::edit::identity(&path).unwrap(),
            crate::edit::identity(&stage.path).unwrap(),
            Some(Stop::HalfPatch),
        )
        .unwrap();
        guard.write_all_at(&[99], guard.metadata().unwrap().len() - 1).unwrap();
        drop(guard);
        let before = fs::read(&path).unwrap();
        assert!(matches!(recover_movie(&path), Err(Error::ForeignJournal(_))));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(journal_path(&path).exists());
    }

    #[test]
    fn interrupted_share_write() {
        let root = std::env::var_os("FRONTLOAD_SHARE").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let dir = tempfile::tempdir_in(root).unwrap();
        let path = dir.path().join("interrupted");
        let data = vec![7; 20000];
        fs::write(&path, &data).unwrap();
        write_with(&path, &patches(), Some(Method::Journal), Some(Stop::HalfPatch)).unwrap();
        assert_eq!(recover(&path).unwrap(), Recovery::RolledBack);
        assert_eq!(fs::read(&path).unwrap(), data);
    }

    #[test]
    fn interrupted_matroska_document_recovers_before_the_next_plan() {
        use crate::{edit, mkv, tags};
        let root = std::env::var_os("FRONTLOAD_SHARE").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let dir = tempfile::tempdir_in(root).unwrap();
        let path = dir.path().join("document.mkv");
        let mut video = mkv::TrackSpec::new(mkv::TrackKind::Video, "V_UNCOMPRESSED");
        video.default_duration_ns = Some(40_000_000);
        video.video_size = Some((16, 16));
        let file = File::create(&path).unwrap();
        let mut writer = mkv::Writer::new(file, vec![video], mkv::MuxOptions::default(), mkv::Plan::new(40_000_000)).unwrap();
        writer.write_frame(0, 0, true, &[7; 64], None).unwrap();
        writer.finish().unwrap();
        let old = "a".repeat(128 * 1024);
        let tag = tags::Change::Set {
            system: tags::System::Matroska,
            scope: tags::Scope::File,
            key: "DOCUMENT".into(),
            value: tags::Value::Text(old.clone()),
        };
        tags::write(&path, &[tag]).unwrap();
        let before = fs::read(&path).unwrap();
        let mut staged = fastmkv::open(&path).unwrap();
        staged.set("DOCUMENT", &"b".repeat(old.len())).unwrap();
        let plan = staged.plan().unwrap();
        assert_eq!(plan.old_len, plan.new_len);
        let patches: Vec<_> = plan.patches.into_iter().map(|p| Patch::new(p.offset, p.bytes)).collect();
        by_journal(&path, &patches, plan.old_len, Some(Stop::HalfPatch), true).unwrap();
        assert!(journal_path(&path).exists());
        assert!(fs::read(&path).unwrap() != before);
        let changes = edit::Matroska { title: Some(Some("Recovered".into())), ..Default::default() };
        let next = edit::Changes::default().plan_matroska(&path, changes).unwrap();
        assert!(!journal_path(&path).exists());
        assert!(fs::read(&path).unwrap() == before);
        next.apply().unwrap();
        assert_eq!(fastmkv::open(&path).unwrap().title().as_deref(), Some("Recovered"));
        assert!(fastmkv::read(&path).unwrap().get("DOCUMENT") == Some(old.as_str()));
    }

    #[test]
    fn invalid_edit_is_never_committed() {
        let (p, _) = file("invalid");
        sample_movie(&p);
        let before = fs::read(&p).unwrap();
        let at = before.windows(4).position(|w| w == b"trak").unwrap();
        let patches = [Patch::new(at as u64, b"free".to_vec())];
        for method in [None, Some(Method::Journal)] {
            assert!(apply(&p, &patches, method, None, true).is_err());
            assert_eq!(fs::read(&p).unwrap(), before);
            assert!(!journal_path(&p).exists());
        }
        apply(&p, &patches, Some(Method::Journal), Some(Stop::BeforeDelete), true).unwrap();
        assert_eq!(recover(&p).unwrap(), Recovery::RolledBack);
        assert_eq!(fs::read(&p).unwrap(), before);
        assert!(
            crate::tags::replace_with_copy(&p, |tmp| {
                fs::write(tmp, b"invalid").unwrap();
                Ok(())
            })
            .is_err()
        );
        assert_eq!(fs::read(&p).unwrap(), before);
    }

    #[test]
    fn public_tag_edit_recovers_before_parsing() {
        let (p, _) = file("public-edit");
        sample_movie(&p);
        write_with(&p, &[Patch::new(0, vec![255; 8])], Some(Method::Journal), Some(Stop::HalfPatch)).unwrap();
        crate::tags::set_common(&p, &Default::default(), "title", "Recovered").unwrap();
        assert!(!journal_path(&p).exists());
        assert!(fs::read(&p).unwrap().windows(9).any(|w| w == b"Recovered"));
    }

    #[test]
    fn failed_copy_cleans_only_its_own_stage() {
        let (p, data) = file("collision");
        let sibling = sibling(&p, "frontload-copy");
        fs::write(&sibling, b"keep").unwrap();
        let first = Stage::beside(&p).unwrap();
        let mut staged = PathBuf::new();
        let result = crate::tags::replace_with_copy(&p, |tmp| {
            assert_ne!(tmp, first.path);
            staged = tmp.to_owned();
            fs::write(tmp, b"partial").unwrap();
            Err("injected failure".into())
        });
        assert!(result.is_err());
        assert!(!staged.exists());
        assert_eq!(fs::read(&sibling).unwrap(), b"keep");
        assert_eq!(fs::read(&p).unwrap(), data);
    }

    #[test]
    fn a_clean_write_lands_by_either_method() {
        for method in [None, Some(Method::Journal)] {
            let (p, data) = file(&format!("clean-{method:?}"));
            write_with(&p, &patches(), method, None).unwrap();
            assert_eq!(fs::read(&p).unwrap(), applied(data));
            assert!(!journal_path(&p).exists());
        }
    }

    #[test]
    fn every_interruption_recovers_to_fully_old_or_fully_new() {
        let cases = [
            (Method::Clone, Stop::BeforeSwap, false),
            (Method::Journal, Stop::HalfJournal, false),
            (Method::Journal, Stop::AfterJournal, false),
            (Method::Journal, Stop::HalfPatch, false),
            (Method::Journal, Stop::BeforeDelete, true),
        ];
        for (method, stop, new) in cases {
            let (p, data) = file(&format!("stop-{stop:?}"));
            write_with(&p, &patches(), Some(method), Some(stop)).unwrap();
            recover(&p).unwrap();
            let want = if new { applied(data.clone()) } else { data.clone() };
            assert!(fs::read(&p).unwrap() == want, "{stop:?} left the file neither old nor new");
            assert!(!journal_path(&p).exists());
            // And the next write still lands.
            write(&p, &patches()).unwrap();
            assert_eq!(fs::read(&p).unwrap(), applied(data));
        }
    }

    #[test]
    fn a_write_refuses_bad_patches_and_changed_files() {
        let (p, data) = file("refuse");
        let past_end = [Patch::new(19_990, vec![0; 20])];
        assert!(matches!(write(&p, &past_end), Err(Error::Patches(_))));
        let overlap = [Patch::new(0, vec![0; 20]), Patch::new(10, vec![0; 20])];
        assert!(matches!(write(&p, &overlap), Err(Error::Patches(_))));
        let stale = [Patch::expecting(0, vec![9; 4], vec![1; 4])];
        assert!(matches!(write(&p, &stale), Err(Error::Changed { offset: 0 })));
        assert!(matches!(write_journaled(&p, &stale), Err(Error::Changed { offset: 0 })));
        assert_eq!(fs::read(&p).unwrap(), data);
        let fresh = [Patch::expecting(0, data[..4].to_vec(), vec![1; 4])];
        write(&p, &fresh).unwrap();
        assert_eq!(fs::read(&p).unwrap()[..4], [1; 4]);
    }

    #[test]
    fn a_hard_linked_file_is_journaled_so_its_links_stay_together() {
        let (p, data) = file("linked");
        let link = dir().join("linked-2");
        let _ = fs::remove_file(&link);
        fs::hard_link(&p, &link).unwrap();
        assert_eq!(write(&p, &patches()).unwrap(), Method::Journal);
        assert_eq!(fs::read(&link).unwrap(), applied(data));
    }

    #[test]
    fn recovery_refuses_replacement_and_unrelated_edits() {
        for replace in [true, false] {
            let (p, data) = file("stale");
            write_with(&p, &patches(), Some(Method::Journal), Some(Stop::HalfPatch)).unwrap();
            if replace {
                let other = dir().join("other");
                fs::write(&other, applied(data)).unwrap();
                fs::rename(other, &p).unwrap();
            } else {
                File::options().write(true).open(&p).unwrap().write_all_at(&[255], 9000).unwrap();
            }
            let before = fs::read(&p).unwrap();
            assert!(matches!(recover(&p), Err(Error::ForeignJournal(_))));
            assert_eq!(fs::read(&p).unwrap(), before);
            assert!(journal_path(&p).exists());
        }
    }

    #[test]
    fn a_journal_for_another_file_length_is_left_alone() {
        let (p, _) = file("foreign");
        fs::write(journal_path(&p), encode(5, &fs::metadata(&p).unwrap(), &[], false, None)).unwrap();
        assert!(matches!(recover(&p), Err(Error::ForeignJournal(_))));
        assert!(journal_path(&p).exists());
        fs::remove_file(journal_path(&p)).unwrap();
    }

    #[test]
    fn the_clone_method_is_used_where_the_file_system_clones() {
        let (p, _) = file("method");
        let probe = dir().join("probe-clone");
        let _ = fs::remove_file(&probe);
        let clones = reflink_copy::reflink(&p, &probe).is_ok();
        let _ = fs::remove_file(&probe);
        let want = if clones { Method::Clone } else { Method::Journal };
        assert_eq!(write(&p, &patches()).unwrap(), want);
    }
}
