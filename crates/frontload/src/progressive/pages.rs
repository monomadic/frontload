//! Append-only application data in Matroska level-one Void elements.
//! Append between complete clusters. Publish the returned reference in a
//! checkpoint only after all page writes succeed. The checkpoint sync covers
//! the pages too. A failed write requires rolling back to the last checkpoint.
//! Readers follow strictly decreasing, non-overlapping offsets. Hashes check
//! integrity, never authority to execute imported data.
use super::{Result, Slots, invalid};
use frontload_containers::matroska::ebml::write_size;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
};

const MAGIC: &[u8; 8] = b"FLPAGE01";
const LINK: usize = 48;
const HEADER: usize = 1 + 8 + 8 + LINK;
/// Maximum application bytes per page.
pub const MAX_PAGE: usize = 4 * 1024 * 1024;
/// Hard ceilings even when the caller requests more.
pub const MAX_BYTES: usize = 128 * 1024 * 1024;
/// Maximum number of linked pages in one read.
pub const MAX_PAGES: usize = 65536;

/// Little-endian file offset and element length followed by BLAKE3 of
/// the full Void element, including its link to the previous page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageRef([u8; LINK]);

impl PageRef {
    /// Compact bytes suitable for embedding in a checkpoint.
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
    /// Decode a reference. Bounds and digest are verified by [Slots::read_pages].
    pub fn parse(data: &[u8]) -> Result<Self> {
        Ok(Self(data.try_into().map_err(|_| invalid("invalid page reference"))?))
    }
    fn bounds(self) -> Result<(u64, u64)> {
        let offset = u64::from_le_bytes(self.0[..8].try_into().map_err(|_| invalid("offset"))?);
        let len = u64::from_le_bytes(self.0[8..16].try_into().map_err(|_| invalid("length"))?);
        if len <= HEADER as u64 || len > (HEADER + MAX_PAGE) as u64 {
            return Err(invalid("invalid page size"));
        }
        Ok((offset, len))
    }
}

fn header(len: usize) -> Vec<u8> {
    let mut bytes = vec![0xec];
    write_size(&mut bytes, (len - 9) as u64, 8);
    bytes.extend_from_slice(MAGIC);
    bytes
}

impl Slots {
    /// Append a single page to an open-ended mux and update its rolling
    /// prefix digest. Hold the writer lock and position the file at EOF.
    pub fn append_page(self, file: &mut File, hash: &mut blake3::Hasher, previous: Option<PageRef>, data: &[u8]) -> Result<PageRef> {
        let offset = file.stream_position()?;
        if self.expected != 0 || offset < self.range().end as u64 || offset != file.metadata()?.len() || data.is_empty() || data.len() > MAX_PAGE {
            return Err(invalid("invalid recovery append"));
        }
        if let Some(prev) = previous {
            let (at, len) = prev.bounds()?;
            if at < self.range().end as u64 || at.checked_add(len).is_none_or(|end| end > offset) {
                return Err(invalid("invalid previous page"));
            }
        }
        let mut bytes = header(HEADER + data.len());
        bytes.extend_from_slice(&previous.map_or([0; LINK], |p| p.0));
        bytes.extend_from_slice(data);
        let mut link = [0; LINK];
        link[..8].copy_from_slice(&offset.to_le_bytes());
        link[8..16].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
        link[16..].copy_from_slice(blake3::hash(&bytes).as_bytes());
        file.write_all(&bytes)?;
        hash.update(&bytes);
        Ok(PageRef(link))
    }

    /// Read oldest first within a verified checkpoint boundary. Enforce the
    /// caller's total byte and page budgets before allocating each page.
    /// Restores the original cursor even on a malformed link.
    pub fn read_pages(self, file: &mut File, committed: u64, root: PageRef, byte_limit: usize, page_limit: usize) -> Result<Vec<Vec<u8>>> {
        let pos = file.stream_position()?;
        let result = (|| {
            if committed > file.metadata()?.len() {
                return Err(invalid("truncated recovery file"));
            }
            let mut upper = committed;
            let mut left = byte_limit.min(MAX_BYTES);
            let mut pages = Vec::new();
            let mut link = root;
            loop {
                let (offset, len) = link.bounds()?;
                if pages.len() >= page_limit.min(MAX_PAGES)
                    || len as usize - HEADER > left
                    || offset < self.range().end as u64
                    || offset.checked_add(len).is_none_or(|end| end > upper)
                {
                    return Err(invalid("page outside checkpoint or budget"));
                }
                file.seek(SeekFrom::Start(offset))?;
                let mut bytes = vec![0; len as usize];
                file.read_exact(&mut bytes)?;
                if !bytes.starts_with(&header(bytes.len())) || blake3::hash(&bytes).as_bytes() != &link.0[16..] {
                    return Err(invalid("damaged recovery page"));
                }
                link = PageRef::parse(&bytes[HEADER - LINK..HEADER])?;
                left -= bytes.len() - HEADER;
                pages.push(bytes.split_off(HEADER));
                upper = offset;
                if link.0 == [0; LINK] {
                    break;
                }
            }
            pages.reverse();
            Ok(pages)
        })();
        file.seek(SeekFrom::Start(pos))?;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        mkv::{TrackKind, TrackSpec, progressive::Mux},
        recovery::Checkpoint,
    };

    #[test]
    fn portable_pages_are_bounded_and_recover_across_a_torn_append() {
        let mut spec = TrackSpec::new(TrackKind::Video, "V_UNCOMPRESSED");
        spec.video_size = Some((16, 16));
        let mux = Mux::from_specs(vec![spec]).unwrap();
        let slots = mux.slots();
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(mux.header()).unwrap();
        let mut hash = slots.hash_prefix(&mut file, mux.header().len() as u64).unwrap();
        let mut root = None;
        for n in 1..=3 {
            let link = slots.append_page(&mut file, &mut hash, root, &vec![n; 64000]).unwrap();
            root = Some(link);
            let c = Checkpoint {
                owner: "abner".into(),
                schema: 1,
                committed: file.stream_position().unwrap(),
                digest: hash.finalize(),
                payload: link.bytes().to_vec(),
            };
            slots.publish_checkpoint(&mut file, n as u64, &c).unwrap();
        }
        let torn = slots.append_page(&mut file, &mut hash, root, b"unpublished").unwrap();
        file.set_len(file.metadata().unwrap().len() - 1).unwrap();
        let (slots, g, c, _) = Slots::verified_checkpoint(&mut file).unwrap();
        assert_eq!(g, 3);
        let root = PageRef::parse(&c.payload).unwrap();
        let read = |f: &mut File, r, b, n| slots.read_pages(f, c.committed, r, b, n);
        assert_eq!(read(&mut file, root, 192000, 3).unwrap(), vec![vec![1; 64000], vec![2; 64000], vec![3; 64000]]);
        assert!(read(&mut file, root, 191999, 3).is_err());
        assert!(read(&mut file, root, 192000, 2).is_err());
        assert!(read(&mut file, torn, 192000, 3).is_err());
        let mut bad = root;
        bad.0[..8].fill(0xff);
        assert!(read(&mut file, bad, 192000, 3).is_err());
        assert_eq!(file.stream_position().unwrap(), c.committed);
        file.seek(SeekFrom::Start(c.committed - 1)).unwrap();
        file.write_all(&[0]).unwrap();
        assert!(read(&mut file, root, 192000, 3).is_err());
    }
}
