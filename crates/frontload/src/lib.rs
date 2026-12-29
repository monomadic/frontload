//! One codebase for reading and writing MKV, MP4 and MOV.
//!
//! Every app in the ecosystem reads and writes containers through this crate, and the crate
//! holds the container policy so no app has to:
//!
//! - **Reserve space up front.** An MKV file gets a Void right after `Tracks` that holds the
//!   Cues and leaves room for tags. An MP4 or MOV file gets its `moov` at the front, in space
//!   reserved from the expected sample count, followed by a `free` box.
//! - **Never write a Duration of 0.** A Matroska Duration of 0 reads as unknown, so a writer
//!   leaves Duration out until it knows a real one.
//! - **Never write fragmented MP4.** Only the progressive writer is offered.
//! - **Readers treat a Duration of 0 as unknown.**
//!
//! The point is fast seeking on slow network drives (the whole index is in the first bytes)
//! and editing metadata in place (the spare room absorbs the change, nothing is rewritten).
//!
//! The demuxers and muxers come from `frontload-containers`, forked from
//! [storytold/craft-libs](https://github.com/storytold/craft-libs) into `crates/media`.
//! [`check()`] verifies a file against the policy, [`verify`] proves a copy lost nothing, and
//! [`inplace`] edits a file so that a failure part-way never damages it. See `POLICY.md` for the rules in full.
//!
//! On top of that:
//!
//! - [`tags`], [`chapters`], [`subtitles`] and [`tracks`] read and change metadata in every
//!   system the containers have, in place when the spare room allows, through a checked copy
//!   when it does not; [`edit`] plans and applies several of them as one write.
//! - [`mkv::copy`] and [`mp4::copy`] copy a file losslessly into the policy layout.
//! - [`repair`] diagnoses and fixes damaged or badly laid out files.
//! - [`convert`] moves the packets between Matroska and MP4/MOV without re-encoding, with
//!   sidecars for what the target cannot hold, and restores them when converting back.
//! - [`trim`] writes a new file with only the packets of a range, and says which files can
//!   take a soft trim ([`presentation`]) instead.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

/// A nested error preserved for downcasting and source traversal.
pub type Cause = Box<dyn std::error::Error + Send + Sync>;
pub mod chapters;
pub mod check;
pub mod convert;
pub mod edit;
pub mod presentation;
pub mod inplace;
pub mod inspect;
pub mod metadata;
pub mod mkv;
pub mod mp4;
pub mod probe;
pub mod recovery;
pub mod repair;
pub mod subtitles;
pub mod tags;
pub mod tracks;
pub mod trim;
pub mod verify;

pub use check::{Finding, Report, check};
pub use probe::{Container, Info, probe};

/// The underlying demuxers and muxers, for what this crate does not wrap. Writing through them
/// directly bypasses the policy.
pub use frontload_containers as media;
