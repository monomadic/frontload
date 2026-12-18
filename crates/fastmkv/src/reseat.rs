//! Re-seating: a copy of the file with its metadata at the front and room
//! left after it.
//!
//! A muxer leaves no padding after the tags, so the first edit that grows
//! them has to put them at the end of the file, where a reader on a slow
//! link must make a second request to find them. Re-seating is the cure,
//! paid once: every later edit fits in the padding and costs kilobytes.
//!
//! It is a copy, not a remux. Every cluster is carried byte for byte and
//! none is opened beyond its first few children. What changes is where the
//! clusters sit, so the three places that record a cluster's position are
//! corrected: the `Cues`, the `SeekHead`, and the optional `Position`
//! inside each cluster. Anything else that holds a position is a refusal,
//! not a guess. A second `SeekHead` is not carried over: the copy gets one
//! index, at the front, of everything but the clusters, which the `Cues`
//! already find.
//!
//! The `Cues` go in front of the clusters too, wherever they were, so a player finds the whole
//! index in the first bytes. A file without `Cues` can be given some, built by the caller from
//! its keyframes ([`Mkv::reseat_with_cues`]).
//!
//! The source is never written to. The result is a new file, and it is
//! only left in place if it passes the same preflight as any file this
//! crate would edit.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::crc::crc32;
use crate::ebml::{self, children, element_min, encode_id, encode_uint, fit, void};
use crate::encode::{tags_body, with_crc};
use crate::error::{refuse, Error, Kind, Result};
use crate::model::split_crc;
use crate::scan::{read_at, read_data, Element};
use crate::Mkv;

const CUE_POINT: u32 = 0xBB;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_CLUSTER_POSITION: u32 = 0xF1;
const CUE_TIME: u32 = 0xB3;
const CUE_TRACK: u32 = 0xF7;
const CUE_CODEC_STATE: u32 = 0xEA;
const CUE_REFERENCE: u32 = 0xDB;
const CLUSTER_TIMESTAMP: u32 = 0xE7;
const CLUSTER_POSITION: u32 = 0xA7;
const CLUSTER_PREV_SIZE: u32 = 0xAB;

/// A cluster that has to be read whole, to redo its checksum, is held in
/// memory. They are a few megabytes; this is a bound, not an expectation.
const MAX_CLUSTER: u64 = 1 << 30;

/// How much room to leave, in bytes of `Void`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Padding {
    /// After the `SeekHead`: each new entry takes about 20.
    pub seek_head: u64,
    /// After `Info`: for a longer title.
    pub info: u64,
    /// After the tags.
    pub tags: u64,
}

impl Default for Padding {
    fn default() -> Self {
        Padding {
            seek_head: 128,
            info: 512,
            tags: 4096,
        }
    }
}

/// How a file is laid out now, for deciding whether to re-seat it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seating {
    /// `Info` and every `Tags` element come before the first cluster.
    pub front: bool,
    /// Bytes of `Void` directly after the last `Tags`, or 0.
    pub tags_padding: u64,
}

enum Source {
    /// Carried from the original, from this offset.
    Copy(u64),
    Bytes(Vec<u8>),
    /// The SeekHead and the Cues hold positions, so their bytes are only
    /// known once everything has a place.
    SeekHead,
    Cues(Element),
    /// Cues for a file that had none, from the caller's cue points.
    NewCues,
    /// A cluster, from this offset, with any blocks to add at its end.
    Cluster(u64, Option<Vec<u8>>),
}

/// A point to seek to: a keyframe of `track` at `time`, in the cluster at `cluster`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CuePoint {
    /// In the segment's timestamp ticks.
    pub time: u64,
    /// The track's number.
    pub track: u64,
    /// Where the cluster's header starts, as an offset in the file.
    pub cluster: u64,
}

/// `Cues` for `points`, with each cluster position looked up in `moved`.
fn new_cues(points: &[CuePoint], old_start: u64, moved: &Moved) -> Result<Vec<u8>> {
    let mut body = Vec::with_capacity(points.len() * 24);
    for p in points {
        let Some(at) = p.cluster.checked_sub(old_start).and_then(|old| moved.get(old)) else {
            return refuse(Kind::Position, "a cue point names something that is not a cluster");
        };
        let positions = [element_min(CUE_TRACK, &encode_uint(p.track)), element_min(CUE_CLUSTER_POSITION, &encode_uint(at))].concat();
        let point = [element_min(CUE_TIME, &encode_uint(p.time)), element_min(CUE_TRACK_POSITIONS, &positions)].concat();
        body.extend(element_min(CUE_POINT, &point));
    }
    Ok(element_min(ebml::CUES, &body))
}

struct Item {
    id: u32,
    /// Where it was, for the elements something may point at.
    old: Option<u64>,
    len: u64,
    source: Source,
}

fn padding(len: u64) -> Option<Item> {
    // A Void cannot be shorter than its own header.
    if len == 0 {
        return None;
    }
    Some(given(ebml::VOID, None, void(len.max(2))?))
}

fn given(id: u32, old: Option<u64>, bytes: Vec<u8>) -> Item {
    Item {
        id,
        old,
        len: bytes.len() as u64,
        source: Source::Bytes(bytes),
    }
}

fn copied(e: &Element) -> Item {
    Item {
        id: e.id,
        old: Some(e.offset),
        len: e.end() - e.offset,
        source: Source::Copy(e.offset),
    }
}

/// Old segment positions to new ones, for everything that was placed.
struct Moved(Vec<(u64, u64)>);

impl Moved {
    fn get(&self, old: u64) -> Option<u64> {
        let i = self.0.binary_search_by_key(&old, |x| x.0).ok()?;
        Some(self.0[i].1)
    }
}

/// `Cues` with every cluster position looked up in `moved`. Everything
/// else in it is carried as it was.
fn cues(data: &[u8], base: u64, moved: &Moved) -> Result<Vec<u8>> {
    fn master(id: u32, data: &[u8], base: u64, moved: &Moved, depth: usize) -> Result<Vec<u8>> {
        let kids = children(data, base)?;
        let (crc, kids) = split_crc(&kids, data);
        if crc.is_some_and(|c| !c.valid) {
            return refuse(Kind::Checksum, "the Cues fail their checksum");
        }
        let mut body = Vec::with_capacity(data.len() + 8);
        for k in kids {
            match (depth, k.id) {
                (0, CUE_POINT) | (1, CUE_TRACK_POSITIONS) => {
                    body.extend(master(k.id, k.data, base, moved, depth + 1)?)
                }
                (2, CUE_CLUSTER_POSITION) => {
                    let new = ebml::read_uint(k.data).and_then(|old| moved.get(old));
                    let Some(new) = new else {
                        return refuse(
                            Kind::Position,
                            "a cue points at something that is not a cluster",
                        );
                    };
                    body.extend(element_min(k.id, &encode_uint(new)));
                }
                // Both hold positions that this crate has no way to
                // follow. ffmpeg writes neither.
                (2, CUE_CODEC_STATE) if ebml::read_uint(k.data) != Some(0) => {
                    return refuse(Kind::Position, "the Cues hold a codec state position");
                }
                (2, CUE_REFERENCE) => {
                    return refuse(Kind::Position, "the Cues hold a cue reference");
                }
                _ => body.extend_from_slice(k.whole),
            }
        }
        Ok(element_min(id, &with_crc(crc.is_some(), body)))
    }
    master(ebml::CUES, data, base, moved, 0)
}

/// The first bytes of a cluster with its `Position` corrected, and how
/// many bytes of the original they stand for. Empty when there is nothing
/// to correct, which is every cluster ffmpeg writes.
fn cluster_head(
    src: &mut File,
    at: u64,
    end: u64,
    old_position: u64,
    new_position: u64,
) -> Result<Option<Vec<u8>>> {
    let head = read_at(src, at, 64.min(end - at) as usize)?;
    let h = ebml::header(&head, at)?;
    let mut pos = h.width() as usize;
    let mut checksummed = false;
    let mut found = None;
    while pos < head.len() {
        let Ok(c) = ebml::header(&head[pos..], at + pos as u64) else {
            break;
        };
        let (Some(size), start) = (c.size, pos + c.width() as usize) else {
            break;
        };
        let stop = start + size as usize;
        match c.id {
            ebml::CRC32 => checksummed = true,
            CLUSTER_TIMESTAMP | CLUSTER_PREV_SIZE | ebml::VOID => {}
            CLUSTER_POSITION if stop <= head.len() => found = Some((start, stop)),
            // The blocks start here, and nothing after them is a header.
            _ => break,
        }
        pos = stop;
    }
    let Some((start, stop)) = found else {
        return Ok(None);
    };
    if ebml::read_uint(&head[start..stop]) != Some(old_position) {
        // It did not say where the cluster was, so it is not corrected to
        // say where it is: it was wrong before and means nothing.
        return Ok(None);
    }
    let wide = encode_uint(new_position);
    if wide.len() > stop - start {
        return refuse(
            Kind::Position,
            "a cluster's Position has no room for where the cluster now is",
        );
    }
    let mut whole = if checksummed {
        let size = end - at;
        if size > MAX_CLUSTER {
            return refuse(
                Kind::TooLarge,
                format!("the cluster at {at} is {size} bytes"),
            );
        }
        read_at(src, at, size as usize)?
    } else {
        head[..stop].to_vec()
    };
    let fill = stop - start - wide.len();
    whole[start..start + fill].fill(0);
    whole[start + fill..stop].copy_from_slice(&wide);
    if checksummed {
        let data = h.width() as usize;
        let kids = children(&whole[data..], at)?;
        let crc = kids[0].whole.len();
        let sum = crc32(&whole[data + crc..]).to_le_bytes();
        whole[data + crc - 4..data + crc].copy_from_slice(&sum);
    }
    Ok(Some(whole))
}

fn write_checked(
    dest: &Path,
    write: impl FnOnce(&mut File) -> Result<()>,
    validate: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let mut out = OpenOptions::new().write(true).create_new(true).open(dest)?;
    let written = write(&mut out).and_then(|()| out.sync_all().map_err(Error::WriteFailed));
    // On SMB, reopening while the writer is live can make the next packet scan slow.
    drop(out);
    let done = written.and_then(|()| validate(dest));
    if done.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    done
}

impl Mkv {
    pub fn seating(&self) -> Seating {
        let s = &self.survey;
        let first = s.cluster_offsets.first().copied().unwrap_or(u64::MAX);
        let mine = |e: &&Element| matches!(e.id, ebml::INFO | ebml::TAGS);
        let front = s.elements.iter().filter(mine).all(|e| e.offset < first);
        let last = s.elements.iter().rfind(|e| e.id == ebml::TAGS);
        let tags_padding = last.map_or(0, |t| {
            let mut end = t.end();
            for v in s.elements.iter().filter(|v| v.offset >= t.end()) {
                if v.id != ebml::VOID || v.offset != end {
                    break;
                }
                end = v.end();
            }
            end - t.end()
        });
        Seating {
            front,
            tags_padding,
        }
    }

    /// Write a re-seated copy to `dest`, with any pending edits made in it.
    ///
    /// `dest` must not exist. The original is only read. If anything goes
    /// wrong, or the result does not pass the preflight, `dest` is removed.
    pub fn reseat(&self, dest: impl AsRef<Path>, padding: Padding) -> Result<()> {
        self.reseat_with_cues(dest, padding, &[])
    }

    /// [`Mkv::reseat`], and when the file has no `Cues`, give the copy ones made of `points`.
    /// `points` is ignored for a file that has `Cues`.
    pub fn reseat_with_cues(
        &self,
        dest: impl AsRef<Path>,
        padding: Padding,
        points: &[CuePoint],
    ) -> Result<()> {
        self.reseat_checked(dest.as_ref(), padding, points, None)
    }

    /// [`Mkv::reseat`], with `blocks` added to the clusters as blocks of track `track`, which
    /// a staged [`Mkv::edit_track_entries`] should add. Each block goes at the end of the last
    /// cluster that starts at or before it, so the clusters' other blocks, and the `Cues` that
    /// point into them, keep their places, and a cluster's checksum is summed again. Clusters
    /// with a `PrevSize` are refused. A block more than 32 767 ticks from its cluster's start
    /// gets a cluster of its own, after that one.
    pub fn reseat_adding_blocks(&self, dest: impl AsRef<Path>, padding: Padding, track: u64, blocks: &[NewBlock]) -> Result<()> {
        self.reseat_checked(dest.as_ref(), padding, &[], Some(&(track, blocks.to_vec())))
    }

    fn reseat_checked(&self, dest: &Path, padding: Padding, points: &[CuePoint], added: Option<&(u64, Vec<NewBlock>)>) -> Result<()> {
        write_checked(
            dest,
            |out| self.reseat_into(out, padding, points, added),
            |path| crate::open(path).map(|_| ()),
        )
    }

    fn reseat_into(&self, out: &mut File, pad: Padding, points: &[CuePoint], added: Option<&(u64, Vec<NewBlock>)>) -> Result<()> {
        let s = &self.survey;
        let mut src = File::open(&self.path)?;
        let old_start = s.segment.data_offset();
        let old_end = old_start + s.segment_size;
        let first_cluster = s.cluster_offsets.first().copied().unwrap_or(old_end);

        // Front: the index, what describes the file, the tags, and room.
        let mut items: Vec<Item> = vec![Item {
            id: ebml::SEEK_HEAD,
            old: None,
            len: 0,
            source: Source::SeekHead,
        }];
        if let Some(info) = &self.info {
            items.push(match info.dirty {
                true => given(ebml::INFO, None, element_min(ebml::INFO, &info.body())),
                false => copied(&info.element),
            });
            items.extend(padding(pad.info));
        }
        let placed_apart =
            |id: u32| matches!(id, ebml::SEEK_HEAD | ebml::VOID | ebml::INFO | ebml::TAGS);
        let carried = |e: &Element| match e.id {
            ebml::TRACKS if self.track_edits.iter().any(|t| t.element == *e) => {
                let t = self.track_edits.iter().find(|t| t.element == *e).unwrap();
                given(
                    ebml::TRACKS,
                    Some(e.offset),
                    element_min(ebml::TRACKS, &t.body),
                )
            }
            ebml::CUES => Item {
                id: e.id,
                old: Some(e.offset),
                len: e.end() - e.offset,
                source: Source::Cues(*e),
            },
            _ => copied(e),
        };
        let others = || s.elements.iter().filter(|e| !placed_apart(e.id));
        // The Cues come to the front, wherever they were.
        items.extend(
            others()
                .filter(|e| e.offset < first_cluster || e.id == ebml::CUES)
                .map(carried),
        );
        let has_cues = s.elements.iter().any(|e| e.id == ebml::CUES);
        if !has_cues && !points.is_empty() {
            items.push(Item {
                id: ebml::CUES,
                old: None,
                len: 0,
                source: Source::NewCues,
            });
        }
        for at in &self.tags {
            match (at.dirty, at.element, tags_body(&at.tags)) {
                (false, Some(e), _) => items.push(copied(&e)),
                (_, _, Some(body)) => {
                    items.push(given(ebml::TAGS, None, element_min(ebml::TAGS, &body)))
                }
                // Emptied by an edit: it is simply not written.
                (_, _, None) => {}
            }
        }
        items.extend(padding(pad.tags));

        // Then everything from the first cluster on, in the order it was.
        let mut tail: Vec<Item> = others()
            .filter(|e| e.offset >= first_cluster && e.id != ebml::CUES)
            .map(carried)
            .collect();
        tail.extend(s.cluster_offsets.iter().map(|&at| Item {
            id: ebml::CLUSTER,
            old: Some(at),
            len: 0,
            source: Source::Cluster(at, None),
        }));
        tail.sort_by_key(|i| i.old);
        // A cluster runs to whatever followed it in the original.
        let mut ends: Vec<u64> = s.elements.iter().map(|e| e.offset).collect();
        ends.extend(&s.cluster_offsets);
        ends.push(old_end);
        ends.sort();
        for c in tail.iter_mut().filter(|i| i.id == ebml::CLUSTER) {
            let at = c.old.unwrap_or(0);
            let next = ends.partition_point(|&e| e <= at);
            c.len = ends[next] - at;
        }
        if let Some((track, blocks)) = added {
            let (mut extra, own) = added_blocks(&mut src, &s.cluster_offsets, self.info.as_ref().map_or(1_000_000, |i| i.timestamp_scale()), *track, blocks)?;
            // A block too far from every cluster's start gets a cluster of its own, after the
            // one it falls in.
            for (after, bytes) in own.into_iter().rev() {
                let at = tail.iter().position(|i| i.id == ebml::CLUSTER && i.old == Some(after)).map_or(tail.len(), |p| p + 1);
                tail.insert(at, given(ebml::CLUSTER, None, bytes));
            }
            for c in tail.iter_mut().filter(|i| i.id == ebml::CLUSTER) {
                let at = c.old.unwrap_or(0);
                let Some(bytes) = extra.remove(&at) else { continue };
                let head = read_at(&mut src, at, 12.min(c.len) as usize)?;
                let width = ebml::header(&head, at)?.width();
                // The cluster gets a new header, its size eight bytes wide, and the blocks at its end.
                c.len = c.len - width + 4 + 8 + bytes.len() as u64;
                c.source = Source::Cluster(at, Some(bytes));
            }
        }
        items.extend(tail);

        // The SeekHead's region is sized for the widest positions, so its
        // length does not depend on where things land.
        let listed = |i: &Item| !matches!(i.id, ebml::SEEK_HEAD | ebml::VOID | ebml::CLUSTER);
        let checksummed = s.seek_head.as_ref().is_some_and(|h| h.crc.is_some());
        let entry = |id: u32, position: &[u8]| {
            element_min(
                ebml::SEEK,
                &[
                    element_min(ebml::SEEK_ID, &id.to_be_bytes()),
                    element_min(ebml::SEEK_POSITION, position),
                ]
                .concat(),
            )
        };
        let widest: Vec<u8> = items
            .iter()
            .filter(|i| listed(i))
            .flat_map(|i| entry(i.id, &[0xFF; 8]))
            .collect();
        let region = element_min(ebml::SEEK_HEAD, &with_crc(checksummed, widest)).len() as u64
            + pad.seek_head.max(2);
        items[0].len = region;

        // The Cues' length depends on the positions in them, and when they
        // sit in front of the clusters those depend on their length. Both
        // only grow together, so this settles.
        let cue_data: Vec<Option<Vec<u8>>> = items
            .iter()
            .map(|i| match &i.source {
                Source::Cues(e) => read_data(&mut src, e).map(Some),
                _ => Ok(None),
            })
            .collect::<Result<_>>()?;
        let mut moved;
        let mut settled = 0;
        loop {
            let mut at = 0u64;
            let mut places = Vec::with_capacity(items.len());
            for i in &items {
                if let Some(old) = i.old {
                    places.push((old - old_start, at));
                }
                at += i.len;
            }
            places.sort();
            moved = Moved(places);

            let mut changed = false;
            for (i, data) in items.iter_mut().zip(&cue_data) {
                let len = match (&i.source, data) {
                    (Source::Cues(e), Some(data)) => cues(data, e.data_offset(), &moved)?.len(),
                    (Source::NewCues, _) => new_cues(points, old_start, &moved)?.len(),
                    _ => continue,
                } as u64;
                changed |= len != i.len;
                i.len = len;
            }
            settled += 1;
            if !changed {
                break;
            }
            if settled > 16 {
                return refuse(Kind::Malformed, "planning bug: the Cues did not settle");
            }
        }

        let total: u64 = items.iter().map(|i| i.len).sum();
        let mut segment = encode_id(ebml::SEGMENT);
        let Some(size) = ebml::encode_size(total, 8) else {
            return refuse(Kind::TooLarge, "the file is too large for a Segment");
        };
        segment.extend(size);

        let mut seek_body = Vec::new();
        let mut at = 0u64;
        for i in &items {
            if listed(i) {
                seek_body.extend(entry(i.id, &encode_uint(at)));
            }
            at += i.len;
        }
        let Some(seek_head) = fit(ebml::SEEK_HEAD, &with_crc(checksummed, seek_body), region)
        else {
            return refuse(Kind::Malformed, "planning bug: the SeekHead region");
        };

        (|| -> Result<()> {
            if let Some(body) = &self.rotation_header {
                out.write_all(&element_min(ebml::EBML, body))?;
                copy(&mut src, out, s.doc.end, s.segment.offset - s.doc.end)?;
            } else {
                copy(&mut src, out, 0, s.segment.offset)?;
            }
            out.write_all(&segment)?;
            let mut at = 0u64;
            for (i, data) in items.iter().zip(&cue_data) {
                match (&i.source, data) {
                    (Source::SeekHead, _) => out.write_all(&seek_head)?,
                    (Source::Bytes(b), _) => out.write_all(b)?,
                    (Source::Copy(from), _) => copy(&mut src, out, *from, i.len)?,
                    (Source::Cues(e), Some(data)) => {
                        out.write_all(&cues(data, e.data_offset(), &moved)?)?
                    }
                    (Source::Cues(_), None) => {}
                    (Source::NewCues, _) => out.write_all(&new_cues(points, old_start, &moved)?)?,
                    (Source::Cluster(from, None), _) => {
                        let head =
                            cluster_head(&mut src, *from, from + i.len, from - old_start, at)?;
                        let done = head.as_ref().map_or(0, |h| h.len() as u64);
                        if let Some(h) = head {
                            out.write_all(&h)?;
                        }
                        copy(&mut src, out, from + done, i.len - done)?;
                    }
                    (Source::Cluster(from, Some(extra)), _) => {
                        // A header is at most 12 bytes, and a checksum after it 6.
                        let first = read_at(&mut src, *from, (i.len - extra.len() as u64).min(18) as usize)?;
                        let width = ebml::header(&first, *from)?.width();
                        let old_len = i.len - 12 - extra.len() as u64 + width;
                        let mut header = encode_id(ebml::CLUSTER);
                        let Some(size) = ebml::encode_size(old_len - width + extra.len() as u64, 8) else {
                            return refuse(Kind::TooLarge, "a cluster is too large");
                        };
                        header.extend(size);
                        out.write_all(&header)?;
                        let checksummed = ebml::header(&first[width as usize..], 0).is_ok_and(|h| h.id == ebml::CRC32);
                        if checksummed {
                            // The checksum covers the whole cluster, so it is read whole and summed again.
                            if old_len > MAX_CLUSTER {
                                return refuse(Kind::TooLarge, format!("the cluster at {from} is {old_len} bytes"));
                            }
                            let whole = match cluster_head(&mut src, *from, from + old_len, from - old_start, at)? {
                                Some(h) if h.len() as u64 == old_len => h,
                                _ => read_at(&mut src, *from, old_len as usize)?,
                            };
                            let mut body = whole[width as usize..].to_vec();
                            body.extend(extra);
                            let crc = children(&body, 0)?.first().map_or(0, |c| c.whole.len());
                            let sum = crc32(&body[crc..]).to_le_bytes();
                            body[crc - 4..crc].copy_from_slice(&sum);
                            out.write_all(&body)?;
                            at += i.len;
                            continue;
                        }
                        let head = cluster_head(&mut src, *from, from + old_len, from - old_start, at)?;
                        let done = match head {
                            Some(h) => {
                                out.write_all(&h[width as usize..])?;
                                h.len() as u64
                            }
                            None => width,
                        };
                        copy(&mut src, out, from + done, old_len - done)?;
                        out.write_all(extra)?;
                    }
                }
                at += i.len;
            }
            Ok(())
        })()
        .map_err(|e| match e {
            Error::Io(e) => Error::WriteFailed(e),
            other => other,
        })
    }
}

/// A block to add, for [`Mkv::reseat_adding_blocks`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewBlock {
    pub start_ns: u64,
    pub duration_ns: u64,
    pub data: Vec<u8>,
}

const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const BLOCK_DURATION: u32 = 0x9B;

/// The `BlockGroup`s to add at the end of each cluster, by the cluster's old offset, and the
/// clusters of their own for blocks too far from any cluster's start, each with the old offset
/// of the cluster it goes after.
#[allow(clippy::type_complexity)]
fn added_blocks(
    src: &mut File,
    clusters: &[u64],
    scale: u64,
    track: u64,
    blocks: &[NewBlock],
) -> Result<(std::collections::HashMap<u64, Vec<u8>>, Vec<(u64, Vec<u8>)>)> {
    let mut starts = Vec::with_capacity(clusters.len());
    let file_len = src.metadata()?.len();
    for &at in clusters {
        let head = read_at(src, at, 64.min(file_len.saturating_sub(at)) as usize)?;
        let h = ebml::header(&head, at)?;
        if h.size.is_none() {
            return refuse(Kind::Malformed, "a cluster of unknown size cannot take new blocks");
        }
        let mut pos = h.width() as usize;
        let mut ts = None;
        while pos < head.len() {
            let Ok(c) = ebml::header(&head[pos..], at + pos as u64) else { break };
            let (Some(size), start) = (c.size, pos + c.width() as usize) else { break };
            let stop = start + size as usize;
            match c.id {
                ebml::CRC32 => {}
                CLUSTER_PREV_SIZE => return refuse(Kind::Position, "a cluster records the previous one's size, which new blocks would change"),
                CLUSTER_TIMESTAMP if stop <= head.len() => ts = ebml::read_uint(&head[start..stop]),
                CLUSTER_POSITION | ebml::VOID => {}
                _ => break,
            }
            pos = stop;
        }
        let Some(ts) = ts else { return refuse(Kind::Malformed, "a cluster has no timestamp in its first bytes") };
        starts.push((ts, at));
    }
    if starts.is_empty() {
        return refuse(Kind::Malformed, "the file has no clusters to add blocks to");
    }
    let mut out: std::collections::HashMap<u64, Vec<u8>> = std::collections::HashMap::new();
    let mut own: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut track_vint = ebml::encode_size(track, ebml_width(track)).unwrap_or_default();
    if track_vint.is_empty() {
        return refuse(Kind::Malformed, "the track number is too large");
    }
    track_vint.truncate(8);
    for b in blocks {
        let tick = (b.start_ns + scale / 2) / scale;
        // The last cluster starting at or before the block; the first one for a block before all.
        let i = starts.partition_point(|(ts, _)| *ts <= tick).saturating_sub(1);
        let (ts, at) = starts[i];
        let rel = i16::try_from(tick as i128 - ts as i128).ok();
        let group = |rel: i16| {
            let mut block = track_vint.clone();
            block.extend(rel.to_be_bytes());
            block.push(0);
            block.extend(&b.data);
            let duration = (b.duration_ns + scale / 2) / scale;
            element_min(BLOCK_GROUP, &[element_min(BLOCK, &block), element_min(BLOCK_DURATION, &encode_uint(duration))].concat())
        };
        match rel {
            Some(rel) => out.entry(at).or_default().extend(group(rel)),
            None => own.push((at, element_min(ebml::CLUSTER, &[element_min(CLUSTER_TIMESTAMP, &encode_uint(tick)), group(0)].concat()))),
        }
    }
    Ok((out, own))
}

/// The fewest bytes a track number takes as an EBML vint.
fn ebml_width(n: u64) -> u8 {
    (1..=8u8).find(|w| n < (1u64 << (7 * u32::from(*w))) - 1).unwrap_or(8)
}

fn copy(src: &mut File, out: &mut File, from: u64, len: u64) -> Result<()> {
    src.seek(SeekFrom::Start(from))?;
    let copied = std::io::copy(&mut src.take(len), out)?;
    if copied != len {
        return refuse(Kind::Malformed, "the original is shorter than it was");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_starts_after_the_writer_closes() {
        let path = std::env::temp_dir().join(format!("fastmkv-close-{}.mkv", std::process::id()));
        let result = write_checked(
            &path,
            |out| {
                // The lock lives exactly as long as the write handle.
                out.try_lock().unwrap();
                out.write_all(b"invalid")?;
                Ok(())
            },
            |dest| {
                let reader = File::open(dest)?;
                reader.try_lock().expect("writer still open during validation");
                crate::open(dest).map(|_| ())
            },
        );
        assert!(matches!(result, Err(Error::Refused(_))));
        assert!(!path.exists(), "failed validation left a partial output");
    }

    #[test]
    fn failed_write_skips_validation_and_removes_partial_output() {
        let path = std::env::temp_dir().join(format!("fastmkv-fail-{}.mkv", std::process::id()));
        let result = write_checked(
            &path,
            |out| {
                out.write_all(b"partial")?;
                Err(Error::WriteFailed(std::io::Error::other("injected")))
            },
            |_| panic!("validated a failed write"),
        );
        assert!(matches!(result, Err(Error::WriteFailed(_))));
        assert!(!path.exists());
    }
}
