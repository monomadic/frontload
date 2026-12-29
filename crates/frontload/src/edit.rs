//! Preview and apply tags, track changes and chapters as one transaction.
use crate::presentation::Edit;
use crate::{
    chapters, inplace,
    mp4::edit::{self, Mp4Edit, Placement},
    tags::{self, Error, Result, Written},
    tracks,
};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default)]
pub struct Changes {
    pub tags: Vec<tags::Change>,
    pub tracks: tracks::Changes,
    pub chapters: Option<chapters::Chapters>,
}

/// Matroska-only fields staged in the same transaction as tags, tracks and chapters.
#[derive(Clone, Debug, Default)]
pub struct Matroska {
    /// Info/Title, independent of the TITLE tag. Some(None) removes it.
    pub title: Option<Option<String>>,
    /// TrackNumber and counterclockwise degrees. A missing angle removes display rotation.
    pub rotation: Option<(u64, Option<f64>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Unchanged,
    InPlace,
    Copy,
}

/// Read-only estimate. Cannot be applied. A writer must plan again on its actual target.
#[derive(Debug)]
pub struct Preview {
    pub method: Method,
    pub bytes_changed: u64,
    pub temporary_bytes: u64,
    pub remaining_reserve: u64,
    pub warnings: Vec<String>,
}

#[derive(Debug)]
pub struct Plan {
    pub method: Method,
    /// Logical patch bytes or estimated full output bytes for a copy.
    pub bytes_changed: u64,
    /// Estimated workspace, counting journal bytes but excluding filesystem overhead.
    pub temporary_bytes: u64,
    pub remaining_reserve: u64,
    pub warnings: Vec<String>,
    path: PathBuf,
    identity: Identity,
    changes: Changes,
    extra: Option<Matroska>,
    presentation: Option<Edit>,
}

// Include change time because a metadata writer may restore mtime.
pub(crate) type Identity = [u64; 7];

pub(crate) fn identity(path: &Path) -> Result<Identity> {
    let m = fs::metadata(path)?;
    Ok([m.dev(), m.ino(), m.len(), m.mtime() as u64, m.mtime_nsec() as u64, m.ctime() as u64, m.ctime_nsec() as u64])
}

/// A read-only caller must never trigger journal recovery. Even a dangling
/// link at the journal name prevents a new journal from being created.
pub(crate) fn require_clean(path: &Path) -> Result<()> {
    match fs::symlink_metadata(inplace::journal_path(path)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(_) => Err(Error::Unsupported("Recover the pending edit and reopen the file".into())),
    }
}

impl Changes {
    fn movie(&self, body: &[u8], family: tags::Family, wide: bool, op: Option<Edit>) -> Result<Mp4Edit> {
        if let Some(op) = op {
            return op.movie(body);
        }
        let tagged = tags::mp4::edit_moov(body, &self.tags, family)?;
        let tracks = tracks::plan_mp4(&tagged, &self.tracks)?;
        match &self.chapters {
            None => Ok(tracks),
            Some(c) => chapters::plan_mp4(&(tracks.body)(0)?, c, family, wide),
        }
    }

    fn matroska(&self, path: &Path, extra: Option<&Matroska>, op: Option<Edit>) -> Result<fastmkv::Mkv> {
        let mut file = fastmkv::open(path).map_err(|e| Error::Malformed(e.into()))?;
        crate::mkv::progressive::guard_edit(path, &file.survey.elements)?;
        if let Some(op) = op {
            op.matroska(path, &mut file)?;
        }
        tags::stage(&mut file, &self.tags)?;
        if self.tracks.order.is_some() || !self.tracks.edits.is_empty() {
            if let Some(order) = &self.tracks.order {
                let count = crate::mkv::open_with(fs::File::open(path)?, &crate::mkv::OpenOptions { index: false, ..Default::default() })
                    .map_err(|e| Error::Malformed(e.into()))?
                    .tracks
                    .len();
                if order.len() != count || order.iter().any(|i| *i >= count) {
                    return Err(Error::Unsupported("Matroska needs a permutation of every track".into()));
                }
            }
            tracks::stage(&mut file, &self.tracks).map_err(Error::Unsupported)?;
        }
        if let Some(c) = &self.chapters {
            file.set_chapters((!c.editions.is_empty()).then(|| chapters::matroska_body(&c.editions))).map_err(|e| Error::Unsupported(e.into()))?;
        }
        if let Some(extra) = extra {
            if let Some(title) = &extra.title {
                file.set_title(title.as_deref()).map_err(|e| Error::Unsupported(e.into()))?;
            }
            if let Some((number, degrees)) = extra.rotation {
                file.set_rotation(number, degrees).map_err(|e| Error::Unsupported(e.into()))?;
            }
        }
        Ok(file)
    }

    /// Read metadata and plan without writing media. Resolve pending journals first.
    pub fn plan(&self, path: &Path) -> Result<Plan> {
        self.prepare(path, None, None)
    }

    /// Plan a Matroska transaction. Reject other containers before staging edits.
    pub fn plan_matroska(&self, path: &Path, extra: Matroska) -> Result<Plan> {
        self.prepare(path, Some(extra), None)
    }

    pub(crate) fn prepare(&self, path: &Path, extra: Option<Matroska>, presentation: Option<Edit>) -> Result<Plan> {
        let _guard = inplace::begin(path)?;
        self.inspect(path, extra, presentation)
    }

    /// Estimate metadata, track and chapter edits without acquiring a
    /// write handle, recovering journals or returning an applicable plan.
    pub fn preview(&self, path: &Path) -> Result<Preview> {
        self.preview_with(path, None, None)
    }

    /// Include Info/Title or track rotation in the same read-only estimate.
    pub fn preview_matroska(&self, path: &Path, extra: Matroska) -> Result<Preview> {
        self.preview_with(path, Some(extra), None)
    }

    pub(crate) fn preview_with(&self, path: &Path, extra: Option<Matroska>, op: Option<Edit>) -> Result<Preview> {
        require_clean(path)?;
        let p = self.inspect(path, extra, op)?;
        require_clean(path)?;
        if identity(path)? != p.identity {
            return Err(Error::InPlace(inplace::Error::Changed { offset: 0 }));
        }
        Ok(Preview {
            method: p.method,
            bytes_changed: p.bytes_changed,
            temporary_bytes: p.temporary_bytes,
            remaining_reserve: p.remaining_reserve,
            warnings: p.warnings,
        })
    }

    fn inspect(&self, path: &Path, extra: Option<Matroska>, presentation: Option<Edit>) -> Result<Plan> {
        tracks::validate_changes(&self.tracks)?;
        let id = identity(path)?;
        let mut warnings = Vec::new();
        let mkv = crate::probe::sniff(&mut fs::File::open(path)?).map_err(|e| Error::Malformed(e.into()))?;
        let placement = if mkv {
            let file = self.matroska(path, extra.as_ref(), presentation)?;
            match file.plan() {
                Ok(p) if p.new_len == p.old_len => {
                    let room = void_after(&file, &p);
                    Placement::Fits(p.patches.into_iter().map(|p| inplace::Patch::new(p.offset, p.bytes)).collect(), room)
                }
                Ok(p) => Placement::Copy(p.new_len.saturating_sub(p.old_len)),
                Err(e) if e.kind() == Some(fastmkv::Kind::NeedsReseat) => Placement::Copy(0),
                Err(e) => return Err(Error::Unsupported(e.into())),
            }
        } else {
            if extra.is_some() {
                return Err(Error::Unsupported("Matroska fields require a Matroska file".into()));
            }
            if self.tracks.order.is_some() {
                warnings.push("Reordering or omitting tracks keeps the original media bytes".into());
            }
            edit::prepare(path, &|b, f, w| self.movie(b, f, w, presentation))?
        };
        let (method, bytes_changed, temporary_bytes, remaining_reserve) = match placement {
            Placement::Fits(p, r) if p.is_empty() => (Method::Unchanged, 0, 0, r),
            Placement::Fits(p, r) => {
                let n = p.iter().map(|p| p.bytes.len() as u64).sum::<u64>();
                if r < crate::check::MIN_SPARE_ROOM {
                    warnings.push("Little front padding remains".into());
                }
                (Method::InPlace, n, 40 + 12 * p.len() as u64 + 2 * n, r)
            }
            Placement::Copy(n) => {
                warnings.push("A full copy is required. Size and remaining reserve are estimates".into());
                let r = if mkv { fastmkv::Padding::default().tags } else { crate::mp4::DEFAULT_METADATA_ROOM };
                let size = id[2].saturating_add(n).saturating_add(r);
                (Method::Copy, size, size, r)
            }
        };
        Ok(Plan {
            path: path.to_owned(),
            identity: id,
            changes: self.clone(),
            extra,
            presentation,
            method,
            bytes_changed,
            temporary_bytes,
            remaining_reserve,
            warnings,
        })
    }
}

// Sum front Voids that survive and those produced by the staged element replacements.
fn void_after(file: &fastmkv::Mkv, plan: &fastmkv::Plan) -> u64 {
    let end = file.survey.cluster_offsets.first().copied().unwrap_or(plan.old_len);
    let mut room = file
        .survey
        .elements
        .iter()
        .filter(|e| {
            e.id == fastmkv::ebml::VOID
                && e.offset < end
                && !plan.patches.iter().any(|p| p.offset < e.end() && p.offset + p.bytes.len() as u64 > e.offset)
        })
        .map(|e| e.end() - e.offset)
        .sum::<u64>();
    for p in &plan.patches {
        if p.offset < end
            && let Ok(kids) = fastmkv::ebml::children(&p.bytes, 0)
        {
            room += kids.iter().filter(|e| e.id == fastmkv::ebml::VOID).map(|e| e.whole.len() as u64).sum::<u64>();
        }
    }
    room
}

impl Plan {
    pub fn apply(self) -> Result<Written> {
        let path = &self.path;
        let _guard = inplace::begin(path)?;
        if identity(path)? != self.identity {
            return Err(Error::InPlace(inplace::Error::Changed { offset: 0 }));
        }
        let c = &self.changes;
        if !crate::probe::sniff(&mut fs::File::open(path)?).map_err(|e| Error::Malformed(e.into()))? {
            return edit::place(path, &|b, f, w| c.movie(b, f, w, self.presentation));
        }
        let file = c.matroska(path, self.extra.as_ref(), self.presentation)?;
        match crate::mkv::plan_and_write(&file) {
            Ok(None) => Ok(Written::Unchanged),
            Ok(Some(m)) => Ok(Written::InPlace(m)),
            Err(crate::mkv::Planned::InPlace(e)) => Err(Error::InPlace(e)),
            Err(crate::mkv::Planned::Refused(e)) => Err(Error::Unsupported(e.into())),
            Err(crate::mkv::Planned::NeedsCopy) => {
                tags::replace_with_copy(path, |tmp| {
                    file.reseat(tmp, fastmkv::Padding::default())?;
                    if let Some(ch) = &c.chapters {
                        let mut copy = fastmkv::open(tmp)?;
                        copy.set_chapters((!ch.editions.is_empty()).then(|| chapters::matroska_body(&ch.editions)))?;
                        copy.plan()?.apply()?;
                    }
                    let before = crate::verify::packets(path)?;
                    let after = crate::verify::packets(tmp)?;
                    if !crate::verify::same_packets(&before, &after, c.tracks.order.as_deref()) {
                        return Err("combined edit changed media packets".into());
                    }
                    Ok(())
                })?;
                Ok(Written::Copied)
            }
        }
    }
}
