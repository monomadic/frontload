//! Progressive Matroska transfer and muxing from independent packet streams.
//!
//! [prepare] preserves existing Clusters. [Mux] creates new Clusters from
//! independently timed tracks. Both paths leave the Segment
//! length unknown until sealed. Checkpoints occupy a dedicated Void, so don't edit partials.
#[path = "progressive/pages.rs"]
pub mod pages;
use super::{Error, Result};
use frontload_containers::matroska::{
    ebml::{Children, read_size, write_id, write_size, write_unknown_size},
    element_ids::{CLUSTER, CRC32, CUES, EBML, INFO, POSITION, SEEK_HEAD, SEGMENT, TRACKS, VOID},
};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
};

const MAGIC: &[u8; 8] = b"FLPART01";
use crate::recovery::{self, Checkpoint, SLOT};
const ROOM: usize = 2 * SLOT + MAGIC.len() + 8;
const LIMIT: usize = 1024 * 1024;

/// A sealed transfer can pass the ordinary editing preflight while its
/// recovery Void is still in use. Protect the reservation even before the
/// first checkpoint and after a torn update. Read only candidate markers.
pub(crate) fn guard_edit(path: &std::path::Path, elements: &[fastmkv::scan::Element]) -> std::io::Result<()> {
    for element in elements.iter().filter(|e| e.id == fastmkv::ebml::VOID && e.size == ROOM as u64) {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(element.data_offset()))?;
        let mut marker = [0; MAGIC.len()];
        file.read_exact(&mut marker)?;
        if &marker == MAGIC {
            return Err(std::io::Error::other("finish the progressive Matroska transfer before editing its recovery space"));
        }
    }
    Ok(())
}

fn invalid(message: &str) -> Error {
    Error::Invalid(message.into())
}

/// Progressive muxing with an unknown final length. Recreate with the
/// same tracks on resume and compare the header before appending. Use
/// [crate::repair::repair] on the completed file to measure duration,
/// remove transient storage and build front Cues without re-encoding.
pub struct Mux {
    writer: frontload_containers::matroska::ClusterWriter,
    header: Vec<u8>,
    slots: Slots,
}

impl Mux {
    /// Build the output track descriptions from readable Matroska inputs.
    pub fn new(tracks: &[&super::Track]) -> Result<Self> {
        Self::with_scale(tracks, super::MuxOptions::default().timestamp_scale)
    }

    /// Preserve the source clock when repackaging an interrupted encode.
    pub fn with_scale(tracks: &[&super::Track], timestamp_scale: u64) -> Result<Self> {
        if tracks.iter().any(|t| !t.frames_readable()) {
            return Err(Error::Unsupported("unreadable track encoding".into()));
        }
        let specs = tracks.iter().map(|t| crate::convert::spec_of(t)).collect();
        Self::from_specs_with_scale(specs, timestamp_scale)
    }

    /// Start an open-ended mux directly from encoder track descriptions.
    /// Supply the same codec private data, timing and track order on restart.
    pub fn from_specs(specs: Vec<super::TrackSpec>) -> Result<Self> {
        Self::from_specs_with_scale(specs, super::MuxOptions::default().timestamp_scale)
    }

    /// Use the encoder's clock in nanoseconds per tick.
    pub fn from_specs_with_scale(specs: Vec<super::TrackSpec>, timestamp_scale: u64) -> Result<Self> {
        if timestamp_scale == 0 || timestamp_scale > 1_000_000_000 {
            return Err(invalid("invalid mux timestamp scale"));
        }
        let opts =
            super::MuxOptions { timestamp_scale, writing_app: "frontload".into(), reserve_bytes: super::DEFAULT_TAG_ROOM, ..Default::default() };
        let writer = frontload_containers::matroska::ClusterWriter::new(specs, opts)?;
        let mut header = writer.header().to_vec();
        let size_at = Children::new(&header).nth(1).ok_or_else(|| invalid("missing Segment"))?.offset + 4;
        let slots = reserve(&mut header, size_at, 0)?;
        Ok(Self { writer, header, slots })
    }

    /// Write once before appending any clusters. The records begin empty.
    pub fn header(&self) -> &[u8] {
        &self.header
    }

    /// Checkpoint storage for this header.
    pub fn slots(&self) -> Slots {
        self.slots
    }

    /// Interleave packets in decode order with absolute presentation times.
    pub fn push(&mut self, track: usize, packet: &super::Packet) -> Result<()> {
        self.writer.push(track, packet)
    }

    /// Return complete clusters ready to append before publishing a checkpoint.
    pub fn drain(&mut self) -> Result<Vec<u8>> {
        self.writer.drain()
    }
}

fn reserve(bytes: &mut Vec<u8>, size_at: usize, expected: u64) -> Result<Slots> {
    write_id(bytes, VOID);
    write_size(bytes, ROOM as u64, 3);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&expected.to_le_bytes());
    let slots = Slots { base: bytes.len(), expected, size_at };
    bytes.resize(bytes.len() + 2 * SLOT, 0);
    if bytes.len() > LIMIT {
        return Err(invalid("front matter exceeds recovery scan limit"));
    }
    Ok(slots)
}

/// First output bytes and corresponding source cursor. Continue with [batch].
pub struct Header {
    /// Write this in place of the original prefix.
    pub bytes: Vec<u8>,
    /// First source Cluster offset.
    pub consumed: usize,
    /// Recovery storage inside the new header.
    pub slots: Slots,
}

/// Build a front reserve from a prefix containing Info, Tracks and at least
/// the first Cluster header. No spare space is required in the input.
pub fn prepare(prefix: &[u8], total: u64) -> Result<Header> {
    let mut roots = Children::new(prefix);
    let ebml = roots.next().filter(|e| e.id == EBML && !e.truncated && !e.unknown_size).ok_or_else(|| invalid("expected EBML"))?;
    let segment = roots.next().filter(|e| e.id == SEGMENT && !e.unknown_size).ok_or_else(|| invalid("expected finite Segment"))?;
    let start = segment.offset + segment.header_len;
    let size = read_size(&prefix[segment.offset + 4..]).and_then(|(s, _)| s.known()).ok_or_else(|| invalid("Segment size"))?;
    if start as u64 + size != total || size + ROOM as u64 + 4 >= (1 << 56) - 1 {
        return Err(invalid("unexpected Segment length"));
    }
    let mut bytes = prefix[..ebml.header_len + ebml.data.len()].to_vec();
    write_id(&mut bytes, SEGMENT);
    let size_at = bytes.len();
    write_unknown_size(&mut bytes, 8);
    let expected = size_at as u64 + 8 + size + ROOM as u64 + 4;
    let mut info = false;
    let mut tracks = false;
    for item in Children::new(segment.data) {
        if item.id == CLUSTER && info && tracks && !item.unknown_size {
            let slots = reserve(&mut bytes, size_at, expected)?;
            return Ok(Header { bytes, consumed: start + item.offset, slots });
        }
        if item.truncated || item.unknown_size || item.id == CLUSTER {
            break;
        }
        if item.id == VOID && item.data.starts_with(MAGIC) && item.data.len() == ROOM {
            return Err(invalid("input already contains recovery storage"));
        }
        info |= item.id == INFO;
        tracks |= item.id == TRACKS;
        append(&mut bytes, item.id, &segment.data[item.offset..item.offset + item.header_len + item.data.len()])?;
    }
    Err(invalid("need Info and Tracks before the first Cluster in the prefix"))
}

fn append(out: &mut Vec<u8>, id: u32, raw: &[u8]) -> Result<()> {
    match id {
        SEEK_HEAD | CUES => {
            // A Void of exactly the same size keeps the source/output delta constant.
            let n = raw.len();
            let width = (1..=8).find(|&w| n > w && ((n - w - 1) as u64) < (1u64 << (7 * w)) - 1).ok_or_else(|| invalid("invalid index length"))?;
            let payload = n - width - 1;
            write_id(out, VOID);
            write_size(out, payload as u64, width);
            out.resize(out.len() + payload, 0);
        }
        CRC32 | SEGMENT | EBML => return Err(invalid("Segment checksum or multiple Segments not supported")),
        _ => out.extend_from_slice(raw),
    }
    Ok(())
}

/// Return the complete level-one prefix, leaving a split element for the
/// next call. Consume exactly the returned byte count from the source.
pub fn batch(data: &[u8], eof: bool) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for item in Children::new(data) {
        if item.unknown_size {
            return Err(invalid("unknown element size"));
        }
        if item.truncated {
            break;
        }
        if item.id == CLUSTER {
            let mut blocks = Children::new(item.data);
            if blocks.any(|b| b.id == POSITION || b.truncated || b.unknown_size) || blocks.damaged() {
                return Err(invalid("positioned or malformed Cluster"));
            }
        }
        append(&mut out, item.id, &data[item.offset..item.offset + item.header_len + item.data.len()])?;
    }
    if eof && out.len() != data.len() {
        return Err(invalid("incomplete final element"));
    }
    Ok(out)
}

/// Two fixed, alternating BLAKE3-protected records. Callers supply increasing
/// generations and must serialise all writes to the file.
#[derive(Clone, Copy, Debug)]
pub struct Slots {
    base: usize,
    expected: u64,
    size_at: usize,
}

impl Slots {
    /// Byte range to exclude from media hashing.
    pub fn range(self) -> std::ops::Range<usize> {
        self.base..self.base + 2 * SLOT
    }

    /// Check the mapping between source and output. Only the new Void and
    /// widening the Segment size field can change the total length.
    pub fn matches(self, source: u64, output: u64, total: u64) -> bool {
        let Some(delta) = self.expected.checked_sub(total) else { return false };
        (ROOM as u64 + 4..=ROOM as u64 + 11).contains(&delta)
            && source <= total
            && output >= self.range().end as u64
            && output.checked_sub(source) == Some(delta)
    }

    /// After validating a complete checkpoint, set the finite Segment size
    /// required by the indexed copy path. Safe to repeat if copying fails.
    pub fn seal(self, file: &mut File) -> Result<()> {
        if self.expected == 0 || file.metadata()?.len() != self.expected {
            return Err(invalid("cannot seal incomplete Segment"));
        }
        let mut size = Vec::new();
        write_size(&mut size, self.expected - self.size_at as u64 - 8, 8);
        file.seek(SeekFrom::Start(self.size_at as u64))?;
        file.write_all(&size)?;
        file.sync_data()?;
        Ok(())
    }

    /// Recompute BLAKE3 up to the committed boundary, skipping the records
    /// and normalizing a sealed Segment to the original unknown size.
    /// Leaves the cursor ready to append.
    pub fn hash_prefix(self, file: &mut File, end: u64) -> Result<blake3::Hasher> {
        let start = self.range().end as u64;
        if end < start || (self.expected != 0 && end > self.expected) || end > file.metadata()?.len() {
            return Err(invalid("invalid prefix length"));
        }
        file.rewind()?;
        let mut hash = blake3::Hasher::new();
        let mut head = vec![0; self.base];
        file.read_exact(&mut head)?;
        let mut size = Vec::new();
        write_unknown_size(&mut size, 8);
        head[self.size_at..self.size_at + 8].copy_from_slice(&size);
        hash.update(&head);
        file.seek(SeekFrom::Start(start))?;
        if std::io::copy(&mut file.take(end - start), &mut hash)? != end - start {
            return Err(invalid("short prefix"));
        }
        Ok(hash)
    }

    /// Flush appended media before replacing one slot. Restores the file cursor.
    pub fn publish(self, file: &mut File, generation: u64, payload: &[u8]) -> Result<()> {
        recovery::publish(file, self.base, generation, payload)?;
        Ok(())
    }

    /// Publish a portable record after writing complete clusters. Supply
    /// the rolling digest from [Self::hash_prefix] updated with appended
    /// bytes. Callers hold the writer lock and increment the generation.
    pub fn publish_checkpoint(self, file: &mut File, generation: u64, record: &Checkpoint) -> Result<()> {
        if record.committed < self.range().end as u64
            || record.committed > file.metadata()?.len()
            || (self.expected != 0 && record.committed > self.expected)
        {
            return Err(invalid("invalid checkpoint boundary"));
        }
        self.publish(file, generation, &record.encode()?)
    }

    /// Verify a portable checkpoint against the committed bytes. Leaves the
    /// file positioned at the boundary without truncating speculative data.
    /// Check owner, schema and all external dependencies before resuming.
    /// Legacy payloads remain available via [Self::recover].
    pub fn verified_checkpoint(file: &mut File) -> Result<(Self, u64, Checkpoint, blake3::Hasher)> {
        let (slots, generation, bytes) = Self::recover(file)?;
        let record = Checkpoint::decode(&bytes)?.ok_or_else(|| invalid("untyped checkpoint"))?;
        let hash = slots.hash_prefix(file, record.committed)?;
        if hash.finalize() != record.digest {
            return Err(invalid("damaged committed media"));
        }
        Ok((slots, generation, record, hash))
    }

    /// Locate the dedicated Void before media and read the newest valid record.
    pub fn recover(file: &mut File) -> Result<(Self, u64, Vec<u8>)> {
        file.rewind()?;
        let mut head = Vec::new();
        file.take(LIMIT as u64).read_to_end(&mut head)?;
        let mut roots = Children::new(&head);
        roots.next().filter(|e| e.id == EBML && !e.unknown_size).ok_or_else(|| invalid("missing EBML header"))?;
        let seg = roots.next().filter(|e| e.id == SEGMENT && e.header_len == 12).ok_or_else(|| invalid("missing Segment"))?;
        let size_at = seg.offset + 4;
        let slot = Children::new(seg.data)
            .take_while(|e| e.id != CLUSTER)
            .find(|e| e.id == VOID && !e.truncated && e.data.len() == ROOM && e.data.starts_with(MAGIC))
            .ok_or_else(|| invalid("missing recovery Void"))?;
        let base = seg.offset + seg.header_len + slot.offset + slot.header_len + MAGIC.len() + 8;
        let expected = u64::from_le_bytes(slot.data[MAGIC.len()..MAGIC.len() + 8].try_into().map_err(|_| invalid("bad length"))?);
        if expected != 0 && (expected < (base + 2 * SLOT) as u64 || expected - size_at as u64 - 8 >= (1 << 56) - 1) {
            return Err(invalid("invalid expected length"));
        }
        let (generation, payload) = recovery::latest(&slot.data[MAGIC.len() + 8..]).ok_or_else(|| invalid("no valid checkpoint"))?;
        Ok((Self { base, expected, size_at }, generation, payload.to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mkv::{MuxOptions, TrackKind, TrackSpec};
    use frontload_containers::matroska::MkvWriter;
    use std::io::Cursor;

    fn fixture() -> Vec<u8> {
        let mut track = TrackSpec::new(TrackKind::Video, "V_UNCOMPRESSED");
        track.video_size = Some((16, 16));
        track.default_duration_ns = Some(40_000_000);
        let mut writer = MkvWriter::new(Cursor::new(Vec::new()), vec![track], MuxOptions::default()).unwrap();
        for i in 0..8 {
            writer.write_frame(0, i * 40_000_000, true, &[1; 32], None).unwrap()
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn mux_reopens_at_a_packet_boundary() {
        let bytes = fixture();
        let mut input = super::super::Demuxer::from_slice(&bytes).unwrap();
        let mut mux = Mux::new(&[&input.tracks()[0]]).unwrap();
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(mux.header()).unwrap();
        for _ in 0..3 {
            mux.push(0, &input.next_packet().unwrap().unwrap()).unwrap();
        }
        file.write_all(&mux.drain().unwrap()).unwrap();
        assert!(mux.drain().unwrap().is_empty());
        let end = file.stream_position().unwrap();
        mux.slots().publish(&mut file, 1, b"cursor").unwrap();
        assert!(mux.slots().seal(&mut file).is_err());
        let (slots, _, _) = Slots::recover(&mut file).unwrap();
        slots.hash_prefix(&mut file, end).unwrap();
        let mut resumed = Mux::new(&[&input.tracks()[0]]).unwrap();
        assert_eq!(resumed.header(), mux.header());
        for packet in input {
            resumed.push(0, &packet.unwrap()).unwrap();
        }
        file.write_all(&resumed.drain().unwrap()).unwrap();
        let mut reader = super::super::Demuxer::new(file).unwrap();
        let packets = reader.by_ref().take(4).collect::<Result<Vec<_>>>().unwrap();
        let cursor = reader.cluster_offset().unwrap();
        assert!(reader.restart_cluster(cursor + 1).is_err());
        reader.restart_cluster(cursor).unwrap();
        assert_eq!(reader.next_packet().unwrap().as_ref(), packets.last());
        assert_eq!(reader.collect::<Result<Vec<_>>>().unwrap().len(), 4);
    }

    #[test]
    fn portable_encoder_checkpoint_survives_copy_and_torn_update() {
        let mut video = super::super::TrackSpec::new(super::super::TrackKind::Video, "V_UNCOMPRESSED");
        video.video_size = Some((16, 16));
        let mut mux = Mux::from_specs(vec![video]).unwrap();
        let data = fixture();
        let mut input = super::super::Demuxer::from_slice(&data).unwrap();
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(mux.header()).unwrap();
        let slots = mux.slots();
        let mut hash = slots.hash_prefix(&mut file, mux.header().len() as u64).unwrap();
        let mut first = None;
        for generation in 1..=2 {
            mux.push(0, &input.next_packet().unwrap().unwrap()).unwrap();
            let bytes = mux.drain().unwrap();
            file.write_all(&bytes).unwrap();
            hash.update(&bytes);
            let c = Checkpoint {
                owner: "abner".into(),
                schema: 1,
                committed: file.stream_position().unwrap(),
                digest: hash.finalize(),
                payload: vec![generation as u8],
            };
            slots.publish_checkpoint(&mut file, generation, &c).unwrap();
            first.get_or_insert(c);
        }
        file.rewind().unwrap();
        let mut copy = tempfile::tempfile().unwrap();
        std::io::copy(&mut file, &mut copy).unwrap();
        assert_eq!(Slots::verified_checkpoint(&mut copy).unwrap().1, 2);
        copy.seek(SeekFrom::Start(slots.base as u64 + 44)).unwrap();
        copy.write_all(&[0]).unwrap();
        let (_, generation, c, resumed) = Slots::verified_checkpoint(&mut copy).unwrap();
        assert_eq!(generation, 1);
        assert_eq!(Some(&c), first.as_ref());
        assert_eq!(resumed.finalize(), c.digest);
        assert_eq!(copy.stream_position().unwrap(), c.committed);
        assert!(copy.metadata().unwrap().len() > c.committed);
        copy.seek(SeekFrom::Start(slots.range().end as u64)).unwrap();
        copy.write_all(&[0]).unwrap();
        assert!(Slots::verified_checkpoint(&mut copy).is_err());
    }

    #[test]
    fn split_at_every_byte() {
        let data = fixture();
        let h = prepare(&data, data.len() as u64).unwrap();
        let rest = &data[h.consumed..];
        let whole = batch(rest, true).unwrap();
        assert_eq!(whole.len(), rest.len());
        assert!(h.slots.matches(h.consumed as u64, h.bytes.len() as u64, data.len() as u64));
        for cut in 0..rest.len() {
            let mut result = batch(&rest[..cut], false).unwrap();
            if result.len() < cut {
                assert!(batch(&rest[..cut], true).is_err())
            }
            result.extend(batch(&rest[result.len()..], true).unwrap());
            assert_eq!(result, whole);
        }
        assert!(prepare(&data, data.len() as u64 + 1).is_err());
        assert!(batch(&[0x1f, 0x43, 0xb6, 0x75, 0x83, 0xa7, 0x81, 0], true).is_err());
    }

    #[test]
    fn torn_records_and_stable_prefix() {
        let data = fixture();
        let h = prepare(&data, data.len() as u64).unwrap();
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&h.bytes).unwrap();
        let end = file.stream_position().unwrap();
        let digest = h.slots.hash_prefix(&mut file, end).unwrap().finalize();
        assert!(h.slots.publish(&mut file, 1, &[0; SLOT]).is_err());
        h.slots.publish(&mut file, 1, b"one").unwrap();
        h.slots.publish(&mut file, 2, b"two").unwrap();
        assert_eq!(file.stream_position().unwrap(), end);
        assert_eq!(Slots::recover(&mut file).unwrap().2, b"two");
        for i in 0..2 {
            file.seek(SeekFrom::Start((h.slots.base + i * SLOT + 44) as u64)).unwrap();
            file.write_all(&[0]).unwrap();
            if i == 0 {
                assert_eq!(Slots::recover(&mut file).unwrap().2, b"one")
            }
        }
        assert!(Slots::recover(&mut file).is_err());
        assert_eq!(h.slots.hash_prefix(&mut file, end).unwrap().finalize(), digest);
        assert!(h.slots.hash_prefix(&mut file, end + 1).is_err());
        assert!(h.slots.seal(&mut file).is_err());
        file.write_all(&batch(&data[h.consumed..], true).unwrap()).unwrap();
        let full = file.stream_position().unwrap();
        let before = h.slots.hash_prefix(&mut file, full).unwrap().finalize();
        h.slots.seal(&mut file).unwrap();
        assert_eq!(h.slots.hash_prefix(&mut file, full).unwrap().finalize(), before);
    }
}
