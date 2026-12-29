//! Container-independent recovery records for unfinished media.
//!
//! The container locates two fixed slots. Each stores a BLAKE3 checksum,
//! generation (u64 LE), payload length (u32 LE), then zero-padded payload.
//! A portable payload adds a format marker, owner length (u8), application
//! schema (u32 LE), committed file length (u64 LE), BLAKE3 prefix digest,
//! ASCII owner and opaque application bytes. Never execute an imported recipe
//! or trust its paths. Checksums detect corruption, not authorship.
use std::{
    fs::File,
    io::{self, Seek, SeekFrom, Write},
};

pub(crate) const SLOT: usize = 16384;
const HEADER: usize = 44;
const MAGIC: &[u8; 8] = b"FLRECOV1";
const FIXED: usize = 8 + 1 + 4 + 8 + 32;

/// Application checkpoint for a durable, playable prefix. Keep large recipes
/// or frame maps outside the fixed record and reference them by offset and hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    /// Stable application identifier, e.g. `abner` or `yt-download`.
    pub owner: String,
    /// Version of the owner's opaque payload.
    pub schema: u32,
    /// End of the committed media, exclusive. Bytes beyond it can be speculative.
    pub committed: u64,
    /// Container-normalised digest through `committed`.
    pub digest: blake3::Hash,
    /// Bytes interpreted only by a reader that understands this owner and schema.
    pub payload: Vec<u8>,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn valid_owner(name: &str) -> bool {
    (1..=255).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
}

impl Checkpoint {
    /// Maximum payload bytes for a given ASCII owner identifier.
    pub fn capacity(owner: &str) -> Option<usize> {
        valid_owner(owner).then(|| SLOT - HEADER - FIXED - owner.len())
    }

    /// Encode the portable payload. The outer slot supplies the checksum.
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let limit = Self::capacity(&self.owner).ok_or_else(|| invalid("invalid checkpoint owner"))?;
        if self.payload.len() > limit {
            return Err(invalid("checkpoint too large"));
        }
        let mut bytes = MAGIC.to_vec();
        bytes.push(self.owner.len() as u8);
        bytes.extend(self.schema.to_le_bytes());
        bytes.extend(self.committed.to_le_bytes());
        bytes.extend(self.digest.as_bytes());
        bytes.extend(self.owner.as_bytes());
        bytes.extend(&self.payload);
        Ok(bytes)
    }

    /// Legacy untyped payloads return None. Reject unknown envelope versions
    /// instead of guessing a schema or silently using a previous generation.
    pub fn decode(bytes: &[u8]) -> io::Result<Option<Self>> {
        if !bytes.starts_with(b"FLRECOV") {
            return Ok(None);
        }
        if !bytes.starts_with(MAGIC) || bytes.len() < FIXED || bytes.len() > SLOT - HEADER {
            return Err(invalid("unsupported or malformed checkpoint envelope"));
        }
        let end = FIXED + usize::from(bytes[8]);
        let name = bytes.get(FIXED..end).ok_or_else(|| invalid("short owner"))?;
        let owner = std::str::from_utf8(name).map_err(|_| invalid("invalid owner"))?;
        if !valid_owner(owner) {
            return Err(invalid("invalid owner"));
        }
        Ok(Some(Self {
            owner: owner.to_owned(),
            schema: u32::from_le_bytes(bytes[9..13].try_into().map_err(|_| invalid("short schema"))?),
            committed: u64::from_le_bytes(bytes[13..21].try_into().map_err(|_| invalid("short boundary"))?),
            digest: blake3::Hash::from_bytes(bytes[21..FIXED].try_into().map_err(|_| invalid("short digest"))?),
            payload: bytes[end..].to_vec(),
        }))
    }
}

pub(crate) fn publish(file: &mut File, base: usize, generation: u64, payload: &[u8]) -> io::Result<()> {
    if payload.len() > SLOT - HEADER {
        return Err(invalid("checkpoint too large"));
    }
    let mut buf = vec![0; SLOT];
    buf[32..40].copy_from_slice(&generation.to_le_bytes());
    buf[40..HEADER].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    buf[HEADER..HEADER + payload.len()].copy_from_slice(payload);
    let hash = blake3::hash(&buf[32..]);
    buf[..32].copy_from_slice(hash.as_bytes());
    let pos = file.stream_position()?;
    file.sync_data()?;
    file.seek(SeekFrom::Start((base + (generation % 2) as usize * SLOT) as u64))?;
    file.write_all(&buf)?;
    file.sync_data()?;
    file.seek(SeekFrom::Start(pos))?;
    Ok(())
}

pub(crate) fn latest(slots: &[u8]) -> Option<(u64, &[u8])> {
    if slots.len() != 2 * SLOT {
        return None;
    }
    slots
        .as_chunks::<SLOT>()
        .0
        .iter()
        .filter_map(|buf| {
            if blake3::hash(&buf[32..]).as_bytes() != &buf[..32] {
                return None;
            }
            let generation = u64::from_le_bytes(buf[32..40].try_into().ok()?);
            let len = u32::from_le_bytes(buf[40..HEADER].try_into().ok()?) as usize;
            Some((generation, buf[HEADER..].get(..len)?))
        })
        .max_by_key(|(generation, _)| *generation)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn portable_format_bounds_and_legacy() {
        let mut c = Checkpoint {
            owner: "abner".into(),
            schema: 17,
            committed: 999,
            digest: blake3::hash(b"media"),
            payload: vec![42; Checkpoint::capacity("abner").unwrap()],
        };
        let bytes = c.encode().unwrap();
        assert_eq!(Checkpoint::decode(&bytes).unwrap().as_ref(), Some(&c));
        assert!(Checkpoint::decode(br#"{"version":3}"#).unwrap().is_none());
        assert!(Checkpoint::decode(b"FLRECOV2").is_err());
        for n in 7..FIXED + 5 {
            assert!(Checkpoint::decode(&bytes[..n]).is_err())
        }
        c.payload.push(1);
        assert!(c.encode().is_err());
        assert_eq!(Checkpoint::capacity("../abner"), None);
    }
}
