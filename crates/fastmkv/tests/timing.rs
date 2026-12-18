//! Length and frame rate from the blocks, for files whose headers do not
//! state them.

mod common;
use common::*;
use fastmkv::ebml::{self, encode_uint};

fn uint(id: u32, v: u64) -> Vec<u8> {
    el(id, &encode_uint(v))
}

fn info_with(duration: Option<f64>) -> Vec<u8> {
    let mut kids = vec![uint(ebml::TIMESTAMP_SCALE, 1_000_000)];
    kids.extend(duration.map(|d| el(ebml::DURATION, &d.to_be_bytes())));
    el(ebml::INFO, &cat(&kids))
}

/// Video track 1 with no `DefaultDuration`, audio track 2.
fn tracks() -> Vec<u8> {
    let entry = |number: u64, kind: u64, codec: &str| {
        el(
            ebml::TRACK_ENTRY,
            &cat(&[
                uint(ebml::TRACK_NUMBER, number),
                uint(ebml::TRACK_TYPE, kind),
                el(ebml::CODEC_ID, codec.as_bytes()),
            ]),
        )
    };
    el(
        ebml::TRACKS,
        &cat(&[entry(1, 1, "V_MPEGH/ISO/HEVC"), entry(2, 2, "A_AAC")]),
    )
}

/// A `SimpleBlock` on `track`, `rel` ticks into its cluster, with some
/// payload that is not made of zeros.
fn block(track: u8, rel: i16) -> Vec<u8> {
    let r = rel.to_be_bytes();
    let mut data = vec![0x80 | track, r[0], r[1], 0x80];
    data.extend((0..200u32).map(|i| (i * 7 + 3) as u8));
    el(ebml::SIMPLE_BLOCK, &data)
}

/// A `BlockGroup` with a `BlockDuration`.
fn group(track: u8, rel: i16, duration: u64) -> Vec<u8> {
    let r = rel.to_be_bytes();
    let b = el(ebml::BLOCK, &[0x80 | track, r[0], r[1], 0, 1, 2, 3]);
    el(
        ebml::BLOCK_GROUP,
        &cat(&[b, uint(ebml::BLOCK_DURATION, duration)]),
    )
}

/// One second of 25 fps video from `at` ms.
fn second(at: u64) -> Vec<Vec<u8>> {
    let mut kids = vec![uint(ebml::TIMESTAMP, at)];
    kids.extend((0..25).map(|k| block(1, k * 40)));
    kids
}

fn measure(parts: &[Vec<u8>]) -> fastmkv::Timing {
    let t = write("timing", &file(parts));
    fastmkv::measure(&t.0).unwrap()
}

#[test]
fn a_zero_duration_is_not_stated() {
    let parts = indexed(&[info_with(Some(0.0)), tracks(), cluster()]);
    let t = write("zero", &file(&parts));
    assert_eq!(fastmkv::read(&t.0).unwrap().duration, None);
}

#[test]
fn length_and_rate_come_from_the_blocks() {
    let clusters: Vec<Vec<u8>> = (0..3)
        .map(|s| el(ebml::CLUSTER, &cat(&second(s * 1000))))
        .collect();
    let mut parts = vec![info_with(Some(0.0)), tracks()];
    parts.extend(clusters);
    let m = measure(&indexed(&parts));
    assert_eq!(m.frame_rate, Some(25.0));
    // The last picture starts at 2.96 s and lasts a frame.
    assert_eq!(m.duration, Some(3.0));
}

#[test]
fn pictures_in_decode_order_still_give_the_rate() {
    // I P B B, as stored: 0, 120, 40, 80 and on.
    let mut kids = vec![uint(ebml::TIMESTAMP, 0)];
    for g in 0..10i16 {
        for k in [0, 3, 1, 2] {
            kids.push(block(1, (g * 4 + k) * 40));
        }
    }
    let m = measure(&indexed(&[
        info_with(None),
        tracks(),
        el(ebml::CLUSTER, &cat(&kids)),
    ]));
    assert_eq!(m.frame_rate, Some(25.0));
    assert_eq!(m.duration, Some(1.6));
}

#[test]
fn a_rounded_rate_comes_back_whole() {
    // 29.97 fps in millisecond ticks: steps of 33 and 34.
    let mut kids = vec![uint(ebml::TIMESTAMP, 0)];
    kids.extend((0..60).map(|k| block(1, (k as f64 * 1001.0 / 30.0).round() as i16)));
    let m = measure(&indexed(&[
        info_with(None),
        tracks(),
        el(ebml::CLUSTER, &cat(&kids)),
    ]));
    let r = m.frame_rate.unwrap();
    assert!((r - 29.97).abs() < 0.02, "{r}");
}

#[test]
fn an_unfinished_capture_is_read_to_its_last_whole_block() {
    // Unknown-size clusters, as a live muxer writes them, and the file
    // cut off in the middle of a block.
    let mut a = second(0);
    a.push(group(2, 0, 1500));
    let b = second(1000);
    let mut bytes = file(&indexed(&[
        info_with(Some(0.0)),
        tracks(),
        unknown_size(ebml::CLUSTER, &cat(&a)),
        unknown_size(ebml::CLUSTER, &cat(&b)),
    ]));
    bytes.truncate(bytes.len() - 100);
    let t = write("cut", &bytes);
    let m = fastmkv::measure(&t.0).unwrap();
    // The cut picture (1.96 s) is not counted: the one before it ends at 1.96 s.
    assert_eq!(m.duration, Some(1.96));
}

#[test]
fn a_block_duration_counts() {
    let mut kids = second(0);
    kids.push(group(2, 500, 2000));
    let m = measure(&indexed(&[
        info_with(None),
        tracks(),
        el(ebml::CLUSTER, &cat(&kids)),
    ]));
    assert_eq!(m.duration, Some(2.5));
}

#[test]
fn a_cluster_id_inside_media_is_not_a_cluster() {
    // The last block's payload carries the Cluster ID, with no Timestamp after it.
    let mut fake = vec![0x81, 0, 0, 0x80];
    fake.extend(ebml::CLUSTER.to_be_bytes());
    fake.extend([0x84, 0xA3, 0x82, 0x81, 0x00]);
    let mut kids = second(0);
    kids.push(el(ebml::SIMPLE_BLOCK, &fake));
    let m = measure(&indexed(&[
        info_with(None),
        tracks(),
        el(ebml::CLUSTER, &cat(&kids)),
    ]));
    assert_eq!(m.duration, Some(1.0));
}

#[test]
fn a_subtitle_shown_past_the_last_picture_does_not_count() {
    let sub = el(
        ebml::TRACK_ENTRY,
        &cat(&[
            uint(ebml::TRACK_NUMBER, 3),
            uint(ebml::TRACK_TYPE, 0x11),
            el(ebml::CODEC_ID, b"S_TEXT/WEBVTT"),
        ]),
    );
    let all = el(
        ebml::TRACKS,
        &cat(&[
            el(
                ebml::TRACK_ENTRY,
                &cat(&[
                    uint(ebml::TRACK_NUMBER, 1),
                    uint(ebml::TRACK_TYPE, 1),
                    el(ebml::CODEC_ID, b"V_MPEGH/ISO/HEVC"),
                ]),
            ),
            sub,
        ]),
    );
    let mut a = second(0);
    a.push(group(3, 900, 2500));
    let last = el(
        ebml::CLUSTER,
        &cat(&[uint(ebml::TIMESTAMP, 1500), group(3, 0, 3000)]),
    );
    let m = measure(&indexed(&[
        info_with(None),
        all,
        el(ebml::CLUSTER, &cat(&a)),
        last,
    ]));
    assert_eq!(m.duration, Some(1.0));
}

#[test]
fn no_clusters_no_length() {
    let m = measure(&indexed(&[info_with(None), tracks()]));
    assert_eq!(m, fastmkv::Timing::default());
}

#[test]
fn inspection_samples_only_missing_fields_and_accounts_for_every_range() {
    use fastmkv::inspect::{inspect, Limits};
    let limits = Limits {
        bytes: 1 << 20,
        ranges: 128,
        measure_missing: false,
    };
    for duration in [Some(12.0), None] {
        let cluster = el(ebml::CLUSTER, &cat(&second(0)));
        let bytes = file(&indexed(&[
            info_with(duration.map(|s| s * 1000.0)),
            tracks(),
            cluster.clone(),
        ]));
        let t = write("inspect-timing", &bytes);
        let headers = inspect(&t.0, limits, || false).unwrap();
        assert_eq!(headers.metadata.duration, duration);
        assert_eq!(headers.measured, fastmkv::Timing::default());
        let windows = if duration.is_some() { 1 } else { 2 };
        let exact = Limits {
            bytes: headers.usage.bytes + windows * cluster.len(),
            ranges: headers.usage.ranges + windows,
            measure_missing: true,
        };
        let result = inspect(&t.0, exact, || false).unwrap();
        assert_eq!(result.measured.frame_rate, Some(25.0));
        assert_eq!(result.measured.duration, duration.is_none().then_some(1.0));
        assert_eq!(result.usage.ranges, exact.ranges);
        assert_eq!(result.usage.bytes, exact.bytes);
        assert_eq!(std::fs::read(&t.0).unwrap(), bytes);
    }
}

#[test]
fn inspection_never_returns_partial_metadata_after_a_stop() {
    use fastmkv::inspect::{inspect, Limits};
    use std::io::ErrorKind;
    let t = write(
        "inspect-stop",
        &file(&indexed(&[info_with(Some(3.0)), tracks(), cluster()])),
    );
    let limits = Limits {
        bytes: 1 << 20,
        ranges: 128,
        measure_missing: false,
    };
    let usage = inspect(&t.0, limits, || false).unwrap().usage;
    for short in [
        Limits {
            ranges: usage.ranges - 1,
            ..limits
        },
        Limits {
            bytes: usage.bytes - 1,
            ..limits
        },
    ] {
        assert!(
            matches!(inspect(&t.0, short, || false), Err(fastmkv::Error::Io(e)) if e.kind() == ErrorKind::QuotaExceeded)
        );
    }
    for stop in [1, 3, usage.ranges + 1] {
        let mut calls = 0;
        let result = inspect(&t.0, limits, || {
            calls += 1;
            calls == stop
        });
        assert!(matches!(result, Err(fastmkv::Error::Io(e)) if e.kind() == ErrorKind::Interrupted));
        assert_eq!(calls, stop);
    }
}
