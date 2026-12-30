//! The tag layer: reading every system, editing in place when the change fits, and through a
//! checked copy when it does not.

use std::path::{Path, PathBuf};

use frontload::media::isobmff::{AvcConfig, Mp4Writer};
use frontload::mkv::{self, MuxOptions, TrackKind, TrackSpec};
use frontload::mp4::{self, Brand, SampleEntry, TrackConfig, WriteSample, WriterOptions};
use frontload::tags::{self, Change, Family, ImageFormat, Names, Scope, System, Value, Written};
use frontload::verify::{Difference, verify};

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("frontload-tags-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    let _ = std::fs::remove_file(&p);
    p
}

fn rw(path: &Path) -> std::fs::File {
    std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path).unwrap()
}

fn entry() -> SampleEntry {
    SampleEntry::avc(AvcConfig::new(vec![vec![0x67, 0x42, 0, 0x1E]], vec![vec![0x68, 0xCE]], 4), 64, 48)
}

fn sample(i: u32) -> WriteSample<'static> {
    static DATA: [u8; 64] = [7; 64];
    WriteSample { data: &DATA, duration: 1, composition_offset: 0, is_sync: i.is_multiple_of(25) }
}

/// frontload's own MP4 or MOV: the moov in front with room after it.
fn roomy(path: &Path, brand: Brand) {
    let mut w = mp4::Writer::new(rw(path), WriterOptions::new(brand), mp4::Plan::new(100, 1)).unwrap();
    let v = w.add_track(TrackConfig::new(entry(), 25)).unwrap();
    for i in 0..100 {
        w.write_sample(v, sample(i)).unwrap();
    }
    w.finish().unwrap();
}

/// The moov after the media with no room, as most tools leave it.
fn tight(path: &Path) {
    let mut w = Mp4Writer::new(rw(path), WriterOptions::new(Brand::Mp4)).unwrap();
    let v = w.add_track(TrackConfig::new(entry(), 25)).unwrap();
    for i in 0..100 {
        w.write_sample(v, sample(i)).unwrap();
    }
    w.finish().unwrap();
}

fn mkv_file(path: &Path) {
    let mut v = TrackSpec::new(TrackKind::Video, "V_UNCOMPRESSED");
    v.default_duration_ns = Some(40_000_000);
    v.video_size = Some((16, 16));
    let mut w = mkv::Writer::new(rw(path), vec![v], MuxOptions::default(), mkv::Plan::new(4_000_000_000)).unwrap();
    for i in 0..100u64 {
        w.write_frame(0, (i * 40_000_000) as i64, i % 25 == 0, &[i as u8; 64], None).unwrap();
    }
    w.finish().unwrap();
}

fn set(system: System, key: &str, value: Value) -> Change {
    Change::Set { system, scope: Scope::File, key: key.into(), value }
}

fn text(system: System, key: &str, value: &str) -> Change {
    set(system, key, Value::Text(value.into()))
}

/// The values under `key` in `system`, in file order.
fn values(path: &Path, system: System, key: &str) -> Vec<Value> {
    tags::read(path).unwrap().tags.into_iter().filter(|t| t.system == system && t.key == key).map(|t| t.value).collect()
}

/// Every difference between the files other than tags.
fn beyond_tags(a: &Path, b: &Path) -> Vec<Difference> {
    let tag = |p: &str| ["moov/udta", "moov/meta", "moov/trak/udta", "moov/trak/meta", "Tags"].iter().any(|k| p.starts_with(k));
    verify(a, b).unwrap().differences.into_iter().filter(|d| !matches!(d, Difference::Missing(i) if tag(&i.path))).collect()
}

#[test]
fn every_mp4_system_is_written_in_place_and_read_back() {
    let p = temp("roomy.mp4");
    roomy(&p, Brand::Mp4);
    let before = temp("roomy-before.mp4");
    std::fs::copy(&p, &before).unwrap();
    let len = std::fs::metadata(&p).unwrap().len();

    let changes = [
        text(System::Ilst, "©nam", "An ilst title"),
        text(System::Ilst, "----:com.example:mood", "calm"),
        set(System::Ilst, "tmpo", Value::Integer(120)),
        set(System::Ilst, "covr", Value::Image { format: ImageFormat::Png, data: vec![0x89, b'P', b'N', b'G'] }),
        text(System::Mdta, "com.apple.quicktime.title", "An mdta title"),
        text(System::Mdta, "com.example.free form", "anything"),
        text(System::Udta, "©nam", "A udta title"),
        set(System::Mdta, "com.example.rating", Value::Float(4.5)),
    ];
    assert!(matches!(tags::write(&p, &changes).unwrap(), Written::InPlace(_)));
    assert_eq!(std::fs::metadata(&p).unwrap().len(), len);
    assert_eq!(values(&p, System::Ilst, "©nam"), [Value::Text("An ilst title".into())]);
    assert_eq!(values(&p, System::Ilst, "----:com.example:mood"), [Value::Text("calm".into())]);
    assert_eq!(values(&p, System::Ilst, "tmpo"), [Value::Integer(120)]);
    assert!(matches!(&values(&p, System::Ilst, "covr")[..], [Value::Image { format: ImageFormat::Png, .. }]));
    assert_eq!(values(&p, System::Mdta, "com.example.free form"), [Value::Text("anything".into())]);
    assert_eq!(values(&p, System::Mdta, "com.example.rating"), [Value::Float(4.5)]);
    let udta = tags::read(&p).unwrap().tags.into_iter().find(|t| t.system == System::Udta).unwrap();
    assert_eq!((udta.value, udta.language.as_deref()), (Value::Text("A udta title".into()), Some("und")));
    assert!(frontload::check(&p).unwrap().ok());
    assert!(beyond_tags(&before, &p).is_empty());

    // Setting replaces in place of the first; removing an mdta key renumbers the rest.
    tags::write(
        &p,
        &[
            text(System::Mdta, "com.apple.quicktime.title", "Second"),
            Change::Remove { system: System::Mdta, scope: Scope::File, key: "com.example.free form".into() },
        ],
    )
    .unwrap();
    let mdta: Vec<_> = tags::read(&p).unwrap().tags.into_iter().filter(|t| t.system == System::Mdta).map(|t| (t.key, t.value)).collect();
    assert_eq!(mdta, [("com.apple.quicktime.title".into(), Value::Text("Second".into())), ("com.example.rating".into(), Value::Float(4.5))]);
}

#[test]
fn a_change_too_big_for_the_room_goes_through_a_copy() {
    let p = temp("tight.mp4");
    tight(&p);
    let before = temp("tight-before.mp4");
    std::fs::copy(&p, &before).unwrap();
    assert!(!frontload::check(&p).unwrap().ok());
    assert_eq!(tags::write(&p, &[text(System::Ilst, "©nam", "Moved")]).unwrap(), Written::Copied);
    assert_eq!(values(&p, System::Ilst, "©nam"), [Value::Text("Moved".into())]);
    // The copy put the moov in front with room, so the next change fits.
    assert!(frontload::check(&p).unwrap().ok(), "{:?}", frontload::check(&p).unwrap().findings);
    assert!(beyond_tags(&before, &p).is_empty());
    assert!(matches!(tags::write(&p, &[text(System::Ilst, "©nam", "Fits")]).unwrap(), Written::InPlace(_)));
    assert!(!p.with_file_name(".tight.mp4.frontload-copy").exists());
}

#[test]
fn a_common_name_updates_every_system_that_holds_it() {
    let p = temp("common.mov");
    roomy(&p, Brand::Mov);
    let names = Names::default();
    // None holds a title yet, so it goes to mdta.
    tags::set_common(&p, &names, "title", "First").unwrap();
    let t = tags::read(&p).unwrap();
    assert_eq!(t.family, Family::QuickTime);
    assert_eq!(t.get_common(&names, "title").map(|t| (t.system, t.key.as_str())), Some((System::Mdta, "com.apple.quicktime.title")));
    // Once udta has one too, both change.
    tags::write(&p, &[text(System::Udta, "©nam", "Old")]).unwrap();
    tags::set_common(&p, &names, "Title", "Both").unwrap();
    assert_eq!(values(&p, System::Mdta, "com.apple.quicktime.title"), [Value::Text("Both".into())]);
    assert_eq!(values(&p, System::Udta, "©nam"), [Value::Text("Both".into())]);
}

#[test]
fn track_tags_and_refusals() {
    let p = temp("track.mp4");
    roomy(&p, Brand::Mp4);
    let c = Change::Set { system: System::Udta, scope: Scope::Track(1), key: "©nam".into(), value: Value::Text("Track one".into()) };
    tags::write(&p, &[c]).unwrap();
    let t = tags::read(&p).unwrap().tags;
    assert!(t.iter().any(|t| t.scope == Scope::Track(1) && t.value == Value::Text("Track one".into())));

    let before = std::fs::read(&p).unwrap();
    for bad in [
        text(System::Ilst, "title", "not four characters"),
        text(System::Xmp, "XMP", "<x/>"),
        text(System::Matroska, "TITLE", "wrong container"),
        Change::Set { system: System::Udta, scope: Scope::Track(9), key: "©nam".into(), value: Value::Text("no such track".into()) },
    ] {
        assert!(matches!(tags::write(&p, &[bad]), Err(tags::Error::Unsupported(_))));
    }
    assert_eq!(std::fs::read(&p).unwrap(), before);
}

#[test]
fn matroska_tags_are_read_and_written() {
    let p = temp("tags.mkv");
    mkv_file(&p);
    let names = Names::default();
    assert!(matches!(tags::set_common(&p, &names, "artist", "Someone").unwrap(), Written::InPlace(_)));
    assert_eq!(values(&p, System::Matroska, "ARTIST"), [Value::Text("Someone".into())]);
    let t = tags::read(&p).unwrap();
    let artist = t.get_common(&names, "artist").unwrap();
    assert!(!artist.raw.is_empty() && artist.scope == Scope::File);

    // Bigger than the room: copied, with everything else kept.
    let before = temp("tags-before.mkv");
    std::fs::copy(&p, &before).unwrap();
    let long = "x".repeat(40_000);
    assert_eq!(tags::write(&p, &[text(System::Matroska, "COMMENT", &long)]).unwrap(), Written::Copied);
    assert_eq!(values(&p, System::Matroska, "COMMENT"), [Value::Text(long)]);
    assert!(beyond_tags(&before, &p).is_empty());
    assert!(matches!(tags::write(&p, &[text(System::Ilst, "©nam", "x")]), Err(tags::Error::Unsupported(_))));
}

#[test]
fn an_mkv_tag_too_big_for_the_room_goes_through_a_copy() {
    let p = temp("big.mkv");
    mkv_file(&p);
    let long = "x".repeat(100_000);
    let w = tags::write(&p, &[text(System::Matroska, "DESCRIPTION", &long)]).unwrap();
    assert_eq!(w, Written::Copied);
    assert_eq!(values(&p, System::Matroska, "DESCRIPTION"), [Value::Text(long)]);
}

#[test]
fn removing_every_track_leaves_source_untouched() {
    use frontload::tracks::{Changes, Error, change};
    let p = temp("last.mp4");
    roomy(&p, Brand::Mp4);
    let before = std::fs::read(&p).unwrap();
    assert!(matches!(change(&p, &Changes { order: Some(vec![]), ..Default::default() }), Err(Error::Unsupported(_))));
    assert_eq!(before, std::fs::read(&p).unwrap());
}

#[test]
fn removed_samples_survive_ordinary_copy() {
    use frontload::tracks::{Changes, change};
    let p = temp("retain.mp4");
    let out = temp("retain-copy.mp4");
    let mut w = mp4::Writer::new(rw(&p), WriterOptions::new(Brand::Mp4), mp4::Plan::new(2, 2)).unwrap();
    let a = w.add_track(TrackConfig::new(entry(), 25)).unwrap();
    let b = w.add_track(TrackConfig::new(entry(), 25)).unwrap();
    let marker = b"unreferenced second track payload";
    w.write_sample(a, sample(0)).unwrap();
    w.write_sample(b, WriteSample { data: marker, ..sample(0) }).unwrap();
    w.finish().unwrap();

    change(&p, &Changes { order: Some(vec![0]), ..Default::default() }).unwrap();
    mp4::copy::copy(&p, &out, Default::default()).unwrap();
    for file in [p, out] {
        assert_eq!(frontload::verify::packets(&file).unwrap().len(), 1);
        assert!(std::fs::read(file).unwrap().windows(marker.len()).any(|w| w == marker));
    }
}

#[test]
fn edits_normalize_tail_headers_and_replenish_small_reserves() {
    let p = temp("tail.mp4");
    tight(&p);
    // A same-size flag edit fits the tail header but must move it to the front.
    let remove = frontload::tracks::Changes { edits: vec![(0, frontload::tracks::Edit { default: Some(false), ..Default::default() })], order: None };
    assert_eq!(frontload::tracks::change(&p, &remove).unwrap(), Written::Copied);
    assert!(frontload::check(&p).unwrap().ok());
    let small = temp("small.mp4");
    mp4::copy::copy(&p, &small, mp4::copy::Options { room: 4096 }).unwrap();
    assert_eq!(tags::write(&small, &[text(System::Ilst, "©nam", "grow")]).unwrap(), Written::Copied);
    assert!(frontload::check(&small).unwrap().ok());
}

#[test]
fn edit_errors_keep_typed_causes() {
    use std::error::Error as _;
    let p = temp("missing-source.mp4");
    let err = tags::set_common(&p, &Names::default(), "title", "x").unwrap_err();
    let io = err.source().unwrap().downcast_ref::<std::io::Error>().unwrap();
    assert_eq!(io.kind(), std::io::ErrorKind::NotFound);
    std::fs::write(&p, b"not a container").unwrap();
    let err = frontload::chapters::read(&p).unwrap_err();
    assert!(err.source().unwrap().is::<frontload::mp4::Error>());
}

#[test]
fn combined_preview_and_apply() {
    use frontload::{
        chapters::{Chapters, Mark},
        edit::{Changes, Method},
        tracks::Edit,
    };
    for (i, mkv) in [false, false, true].into_iter().enumerate() {
        let p = temp(&format!("combined-{i}"));
        match i {
            0 => roomy(&p, Brand::Mp4),
            1 => tight(&p),
            _ => mkv_file(&p),
        }
        let before = std::fs::read(&p).unwrap();
        let (system, key) = if mkv { (System::Matroska, "TITLE") } else { (System::Ilst, "©nam") };
        let mut changes = Changes {
            tags: vec![text(system, key, "new")],
            chapters: Some(Chapters::from_marks(&[Mark { start_ns: 0, end_ns: None, title: "intro".into() }])),
            ..Default::default()
        };
        changes.tracks.edits.push((0, Edit { language: Some("fra".into()), ..Default::default() }));
        let plan = changes.plan(&p).unwrap();
        assert_eq!(before, std::fs::read(&p).unwrap());
        assert!(plan.bytes_changed > 0 && plan.temporary_bytes > 0);
        if i == 0 {
            assert_eq!(plan.method, Method::InPlace);
            assert!(plan.remaining_reserve >= 4096);
        }
        if i == 1 {
            assert_eq!(plan.method, Method::Copy);
            assert!(!plan.warnings.is_empty());
        }
        let stale = changes.plan(&p).unwrap();
        plan.apply().unwrap();
        assert!(stale.apply().is_err());
        assert_eq!(values(&p, system, key), [Value::Text("new".into())]);
        assert_eq!(frontload::chapters::read(&p).unwrap().marks()[0].title, "intro");
        let file = std::fs::File::open(&p).unwrap();
        if mkv {
            assert_eq!(mkv::open(file).unwrap().tracks[0].language, "fra");
        } else {
            assert_eq!(mp4::open(file).unwrap().tracks[0].language, "fra");
        }
    }
}

#[test]
fn competing_editors_keep_both_edits() {
    let p = temp("competing.mp4");
    roomy(&p, Brand::Mp4);
    let gate = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for key in ["©nam", "©ART"] {
            let p = &p;
            let gate = &gate;
            scope.spawn(move || {
                gate.wait();
                tags::write(p, &[text(System::Ilst, key, "saved")]).unwrap();
            });
        }
    });
    for key in ["©nam", "©ART"] {
        assert_eq!(values(&p, System::Ilst, key), [Value::Text("saved".into())]);
    }
}

#[test]
fn matroska_title_rotation_tags_and_chapters_commit_together() {
    use frontload::{
        chapters::{Chapters, Mark},
        edit::{Changes, Matroska, Method},
    };
    let path = temp("combined-headers.mkv");
    mkv_file(&path);
    let extra = Matroska { title: Some(Some("Segment".into())), rotation: Some((1, Some(90.0))) };
    let movie = temp("reject-matroska.mp4");
    roomy(&movie, Brand::Mp4);
    assert!(Changes::default().plan_matroska(&movie, extra.clone()).is_err());
    let mut chapters = Chapters::from_marks(&[Mark { start_ns: 0, end_ns: None, title: "intro".into() }]);
    chapters.editions[0].uid = Some(17);
    chapters.editions[0].chapters[0].uid = 42;
    let mut changes = Changes { chapters: Some(chapters.clone()), ..Default::default() };
    let payload = "x".repeat(128 * 1024);
    changes.tags = vec![text(System::Matroska, "DOCUMENT", &payload)];
    let plan = changes.plan_matroska(&path, extra.clone()).unwrap();
    assert_eq!(plan.method, Method::Copy);
    let stale = changes.plan_matroska(&path, extra).unwrap();
    assert_eq!(plan.apply().unwrap(), Written::Copied);
    assert!(stale.apply().is_err());
    assert_eq!(mkv::edit::open(&path).unwrap().title().as_deref(), Some("Segment"));
    assert_eq!(mkv::edit::read(&path).unwrap().get("DOCUMENT"), Some(payload.as_str()));
    assert_eq!(frontload::chapters::read(&path).unwrap().editions, chapters.editions);
    let roll = || mkv::open(std::fs::File::open(&path).unwrap()).unwrap().tracks[0].video.as_ref().unwrap().projection.as_ref().map(|p| p.roll);
    assert_eq!(roll(), Some(90.0));
    let extra = Matroska { title: Some(Some("Changed".into())), rotation: Some((1, Some(180.0))) };
    let plan = changes.plan_matroska(&path, extra).unwrap();
    assert_eq!(plan.method, Method::InPlace);
    plan.apply().unwrap();
    assert_eq!(roll(), Some(180.0));
    assert_eq!(mkv::edit::open(&path).unwrap().title().as_deref(), Some("Changed"));
    chapters.editions[0].uid = None;
    changes.chapters = Some(chapters.clone());
    changes.plan(&path).unwrap().apply().unwrap();
    assert_eq!(frontload::chapters::read(&path).unwrap().editions, chapters.editions);
}

#[test]
fn metadata_diff_checks_bytes_before_decoding_and_ignores_relocation() {
    use frontload::metadata::diff;
    let a = temp("raw.mp4");
    let b = temp("raw-copy.mp4");
    tight(&a);
    let copy = || mp4::copy::copy(&a, &b, Default::default()).unwrap();
    copy();
    assert!(diff(&a, &b).unwrap().identical());
    let tag = text(System::Mdta, "rating", "4");
    tags::write(&a, &[tag]).unwrap();
    tags::write(&b, &[set(System::Mdta, "rating", Value::Integer(4))]).unwrap();
    let report = diff(&a, &b).unwrap();
    assert!(!report.identical());
    assert_eq!(report.differences.len(), 1);
    let d = &report.differences[0];
    let (left, right) = (d.left.as_ref().unwrap(), d.right.as_ref().unwrap());
    assert_ne!(left.data.bytes, right.data.bytes);
    assert_eq!(left.annotation(), right.annotation());
    assert_eq!(left.annotation().unwrap().value.as_deref(), Some("4"));
    for (file, record) in [(&a, left), (&b, right)] {
        let bytes = std::fs::read(file).unwrap();
        for span in [&record.data, record.context.as_ref().unwrap()] {
            let start = span.offset as usize;
            assert_eq!(&bytes[start..start + span.bytes.len()], &*span.bytes);
        }
    }

    // Only the key changes. The ilst item itself still says "4".
    let mut raw = std::fs::read(&a).unwrap();
    let name = left.context.as_ref().unwrap().offset as usize + 8;
    raw[name..name + 6].copy_from_slice(b"custom");
    std::fs::write(&b, &raw).unwrap();
    let keyed = diff(&a, &b).unwrap();
    assert!(keyed.differences.iter().any(|d| d.left.as_ref().is_some_and(|l| l.annotation().is_some_and(|a| a.name == "rating"))));

    // Relocate all metadata by changing the spare room before a private UUID.
    let private = [0u32.to_be_bytes().as_slice(), b"uuid", &[7; 16], b"binary"].concat();
    raw.extend(&private);
    std::fs::write(&a, &raw).unwrap();
    let c = temp("raw-relocated.mp4");
    mp4::copy::copy(&a, &c, mp4::copy::Options { room: 8192 }).unwrap();
    assert!(diff(&a, &c).unwrap().identical());
    *raw.last_mut().unwrap() ^= 1;
    std::fs::write(&b, &raw).unwrap();
    let opaque = diff(&a, &b).unwrap();
    assert_eq!(opaque.differences.len(), 1);
    assert!(opaque.differences[0].left.as_ref().unwrap().annotation().is_none());
}

#[test]
fn metadata_diff_detects_segment_title_and_raw_mkv_tags() {
    use frontload::{
        edit::{Changes, Matroska},
        metadata::diff,
    };
    let a = temp("raw.mkv");
    let b = temp("raw-copy.mkv");
    mkv_file(&a);
    std::fs::copy(&a, &b).unwrap();
    let mut changes = Changes::default();
    changes.tags.push(text(System::Matroska, "TITLE", "One"));
    changes.plan_matroska(&b, Matroska { title: Some(Some("Two".into())), ..Default::default() }).unwrap().apply().unwrap();
    let r = diff(&a, &b).unwrap();
    assert_eq!(r.incomplete, [None, None]);
    let names: Vec<_> = r.differences.iter().filter_map(|d| d.right.as_ref()?.annotation()).map(|a| a.name).collect();
    assert_eq!(names, ["Info/Title", "TITLE"]);
    assert!(r.differences.iter().all(|d| d.left.is_none()));
    assert!(diff(&b, &a).unwrap().differences.iter().all(|d| d.right.is_none()));
    assert!(diff(&b, &b).unwrap().identical());
}

#[test]
fn repeated_metadata_names_do_not_hide_one_changed_record() {
    use frontload::metadata::diff;
    let a = temp("repeated.mkv");
    let b = temp("changed.mkv");
    mkv_file(&a);
    tags::write(&a, &[text(System::Matroska, "ONE", "first"), text(System::Matroska, "TWO", "second")]).unwrap();
    let mut bytes = std::fs::read(&a).unwrap();
    let at = bytes.windows(3).position(|w| w == b"TWO").unwrap();
    bytes[at..at + 3].copy_from_slice(b"ONE");
    std::fs::write(&a, &bytes).unwrap();
    let changed = bytes.windows(6).position(|w| w == b"second").unwrap();
    bytes[changed] = b'S';
    std::fs::write(&b, bytes).unwrap();
    let result = diff(&a, &b).unwrap();
    assert_eq!(result.differences.len(), 1);
    let d = &result.differences[0];
    assert!(d.path.ends_with("ONE[1]"));
    assert_eq!(d.left.as_ref().unwrap().annotation().unwrap().value.as_deref(), Some("second"));
    assert_eq!(d.right.as_ref().unwrap().annotation().unwrap().value.as_deref(), Some("Second"));
}

#[test]
fn snapshot_keeps_typed_values_duplicate_spelling_and_namespace() {
    use frontload::metadata::{Value as Row, tagform::Snapshot};
    let path = temp("snapshot.mp4");
    roomy(&path, Brand::Mp4);
    tags::write(
        &path,
        &[
            text(System::Ilst, "©nam", "From iTunes"),
            text(System::Udta, "©ART", "From user data"),
            text(System::Mdta, "Note", "one"),
            text(System::Mdta, "Else", "two"),
            set(System::Mdta, "Stars", Value::Integer(5)),
        ],
    )
    .unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    let at = bytes.windows(8).position(|w| w == b"mdtaElse").unwrap();
    bytes[at..at + 8].copy_from_slice(b"testNote");
    std::fs::write(&path, &bytes).unwrap();
    let snap = Snapshot::read(&path, None).unwrap();
    assert!(snap.xmp.is_none() && snap.source.read_only().is_some());
    assert_eq!(snap.atoms["title"], Row::text("From iTunes"));
    assert_eq!(snap.atoms["artist"], Row::text("From user data"));
    assert_eq!(snap.atoms["stars"], Row::text("5"));
    assert!(snap.tags.tags.iter().any(|t| t.key == "Stars" && t.value == Value::Integer(5)));
    assert_eq!(snap.tags.tags.iter().filter(|t| t.key == "Note").count(), 2);
    let records = snap.source.records(&path).unwrap().records;
    let namespaces: Vec<_> = records.values().filter_map(|r| r.context.as_ref()?.bytes.get(4..)).filter(|b| b.ends_with(b"Note")).collect();
    assert_eq!(namespaces, [b"mdtaNote", b"testNote"]);
    // A same-size replacement with the old timestamp is still a different file.
    let replacement = temp("snapshot-replaced.mp4");
    std::fs::copy(&path, &replacement).unwrap();
    std::fs::File::options().write(true).open(&replacement).unwrap().set_modified(std::fs::metadata(&path).unwrap().modified().unwrap()).unwrap();
    std::fs::rename(replacement, &path).unwrap();
    assert!(snap.source.records(&path).is_err());
}

#[test]
fn snapshot_distinguishes_empty_failed_and_stale_property_reads() {
    use frontload::{
        Cause,
        metadata::{
            Values,
            tagform::{Provider, Snapshot},
        },
    };
    enum Reader {
        Empty,
        Fail,
        Replace,
    }
    impl Provider for Reader {
        fn xmp(&self, path: &Path) -> Result<Values, Cause> {
            match self {
                Self::Empty => (),
                Self::Fail => return Err("cannot read XMP".into()),
                Self::Replace => std::fs::write(path, b"changed")?,
            }
            Ok(Values::new())
        }
        fn format_tags(&self, _: &Path) -> Result<Values, Cause> {
            panic!("ordinary mdta must be read natively")
        }
    }
    let path = temp("properties.mp4");
    roomy(&path, Brand::Mp4);
    tags::write(&path, &[text(System::Mdta, "Custom", "Value")]).unwrap();
    let s = Snapshot::read(&path, Some(&Reader::Empty)).unwrap();
    assert!(s.source.read_only().is_none());
    assert_eq!(s.atoms["custom"], frontload::metadata::Value::text("Value"));
    assert_eq!(s.xmp, Some(Values::new()));
    assert_eq!(Snapshot::read(&path, Some(&Reader::Fail)).unwrap_err().to_string(), "cannot read XMP");
    assert!(Snapshot::read(&path, Some(&Reader::Replace)).unwrap_err().to_string().contains("changed"));
}

#[test]
fn snapshot_projects_only_global_matroska_names_and_prefers_info() {
    use frontload::{
        edit::{Changes, Matroska},
        metadata::{Value as Row, tagform::Snapshot},
    };
    let path = temp("matroska-with-movie-extension.mp4");
    mkv_file(&path);
    let mut changes = Changes::default();
    for (name, value) in
        [("Title", "fallback"), ("LOCATION_CITY", "Lisbon"), ("PRESERVED_NAME", "source.mov"), ("ARTIST", "first"), ("artist", "last")]
    {
        changes.tags.push(text(System::Matroska, name, value));
    }
    changes.plan(&path).unwrap().apply().unwrap();
    let s = Snapshot::read(&path, None).unwrap();
    assert_eq!(s.atoms["title"], Row::text("fallback"));
    assert_eq!(s.atoms["artist"], Row::text("last"));
    assert!(!s.atoms.contains_key("location_city"));
    let xmp = s.xmp.unwrap();
    assert_eq!(xmp["XMP-iptcExt:LocationCreatedCity"], Row::text("Lisbon"));
    assert_eq!(xmp["XMP-xmpMM:PreservedFileName"], Row::text("source.mov"));
    Changes::default().plan_matroska(&path, Matroska { title: Some(Some("preferred".into())), rotation: None }).unwrap().apply().unwrap();
    assert_eq!(Snapshot::read(&path, None).unwrap().atoms["title"], Row::text("preferred"));
}

#[test]
fn previews_leave_pending_journals_and_files_untouched() {
    use frontload::{
        edit::{Changes, Matroska},
        inplace,
        metadata::tagform::Snapshot,
    };
    let movie = temp("pending.mp4");
    let segment = temp("pending.mkv");
    roomy(&movie, Brand::Mp4);
    mkv_file(&segment);
    for path in [&movie, &segment] {
        let snapshot = Snapshot::read(path, None).unwrap();
        let bytes = std::fs::read(path).unwrap();
        let changes = Changes::default();
        assert!(changes.preview(path).is_ok());
        let journal = inplace::journal_path(path);
        std::fs::write(&journal, b"pending").unwrap();
        assert!(changes.preview(path).unwrap_err().to_string().contains("Recover"));
        assert!(changes.preview_matroska(path, Matroska::default()).unwrap_err().to_string().contains("Recover"));
        assert!(Snapshot::read(path, None).is_err());
        assert!(snapshot.source.is_current(path).is_err());
        assert_eq!(std::fs::read(&journal).unwrap(), b"pending");
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        std::fs::remove_file(journal).unwrap();
    }
}

#[test]
fn tagform_matroska_preview_is_read_only_and_combines_title_and_global_edits() {
    use frontload::metadata::tagform::{MatroskaLayout, Snapshot};
    let path = temp("title-cleanup.mkv");
    mkv_file(&path);
    tags::write(
        &path,
        &[
            text(System::Matroska, "TITLE", "One"),
            text(System::Matroska, "Title", "Two"),
            text(System::Matroska, "Artist", "old"),
            text(System::Matroska, "artist", "latest"),
            text(System::Matroska, "Keep", "untouched"),
        ],
    )
    .unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let source = Snapshot::read(&path, None).unwrap().source;
    let fields = [("title".into(), "Only".into()), ("artist".into(), "new".into()), ("custom".into(), "New".into())];
    let location = [("XMP-iptcExt:LocationCreatedCity".into(), vec!["Porto".into()])];
    let preview = source.preview_matroska(&path, &fields, &location, true).unwrap();
    assert!(source.preview_matroska(&path, &[], &[("XMP-unknown:Test".into(), vec![])], false).is_err());
    let estimate = preview.changes.preview_matroska(&path, preview.extra.clone()).unwrap();
    assert!(estimate.bytes_changed > 0);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let plan = preview.changes.plan_matroska(&path, preview.extra).unwrap();
    assert_eq!(plan.method, estimate.method);
    assert_eq!(plan.bytes_changed, estimate.bytes_changed);
    plan.apply().unwrap();
    let file = mkv::edit::open(&path).unwrap();
    assert_eq!(file.title().as_deref(), Some("Only"));
    assert!(!file.global().any(|(k, _)| k.eq_ignore_ascii_case("title")));
    assert_eq!(file.get("Artist"), None);
    assert_eq!(file.get("artist"), Some("new"));
    assert_eq!(file.get("Keep"), Some("untouched"));
    assert_eq!(file.get("CUSTOM"), Some("New"));
    assert_eq!(file.get("LOCATION_CITY"), Some("Porto"));
    assert!(source.preview_matroska(&path, &fields, &location, true).is_err());
    let fresh = Snapshot::read(&path, None).unwrap();
    for pad in [false, true] {
        assert_eq!(fresh.source.preview_matroska(&path, &fields, &location, pad).unwrap().layout, MatroskaLayout::Unchanged);
    }
}

#[test]
fn sealed_progressive_storage_is_not_tag_padding() {
    use frontload::{edit::Changes, metadata::tagform::Snapshot, mkv::progressive};
    use std::io::Write;
    let path = temp("checkpoint.mkv");
    mkv_file(&path);
    let bytes = std::fs::read(&path).unwrap();
    let header = progressive::prepare(&bytes, bytes.len() as u64).unwrap();
    let mut output = rw(&path);
    output.write_all(&header.bytes).unwrap();
    output.write_all(&progressive::batch(&bytes[header.consumed..], true).unwrap()).unwrap();
    header.slots.publish(&mut output, 1, b"transfer").unwrap();
    header.slots.seal(&mut output).unwrap();
    drop(output);
    assert!(mkv::edit::open(&path).is_ok());
    let sealed = std::fs::read(&path).unwrap();
    let mut changes = Changes::default();
    changes.tags.push(text(System::Matroska, "LABEL", "must be refused"));
    assert!(changes.preview(&path).unwrap_err().to_string().contains("progressive"));
    assert!(changes.plan(&path).is_err());
    assert!(tags::write(&path, &changes.tags).is_err());
    assert!(Snapshot::read(&path, None).unwrap_err().to_string().contains("progressive"));
    assert_eq!(std::fs::read(&path).unwrap(), sealed);
}

#[test]
fn movie_preview_protects_precise_coordinates_and_conflicting_keys() {
    use frontload::metadata::{
        Values,
        tagform::{MovieEdit, MovieRoute, Provider, RewriteReason, Snapshot},
    };
    struct Reader;
    impl Provider for Reader {
        fn xmp(&self, _: &Path) -> Result<Values, frontload::Cause> {
            Ok(Values::new())
        }
        fn format_tags(&self, _: &Path) -> Result<Values, frontload::Cause> {
            Ok(Values::new())
        }
    }
    let path = temp("movie-preview.mp4");
    roomy(&path, Brand::Mp4);
    let key = "com.apple.quicktime.location.ISO6709";
    tags::write(&path, &[text(System::Mdta, key, "+12.345-123.456/"), text(System::Mdta, "first", "a"), text(System::Mdta, "other", "b")]).unwrap();
    let before = std::fs::read(&path).unwrap();
    let snapshot = Snapshot::read(&path, Some(&Reader)).unwrap();
    let edits = [(key.into(), "+12.34500-123.45600+004.0/".into())];
    let mut request =
        MovieEdit { existing: &snapshot.atoms, atoms: &edits, has_xmp: false, edits_xmp: false, move_index: false, can_update: |_| true };
    assert_eq!(snapshot.source.preview_movie(&path, &request).unwrap(), MovieRoute::Rewrite { adds_key: false });
    request.edits_xmp = true;
    assert_eq!(request.route(false), MovieRoute::Remux { reason: RewriteReason::UnsupportedKey, restore_xmp: true });
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let mut duplicate = before;
    let at = duplicate.windows(9).position(|w| w == b"mdtaother").unwrap();
    duplicate[at + 4..at + 9].copy_from_slice(b"first");
    std::fs::write(&path, &duplicate).unwrap();
    let s = Snapshot::read(&path, Some(&Reader)).unwrap();
    assert!(s.source.preview_movie(&path, &request).unwrap_err().to_string().contains("ambiguous"));
    assert_eq!(std::fs::read(&path).unwrap(), duplicate);
}

#[test]
fn native_packet_creation_recovery_and_removal_preserve_media() {
    use frontload::metadata::{Value as Row, tagform::Snapshot};
    for (brand, name) in [(Brand::Mp4, "packet.mp4"), (Brand::Mov, "packet.mov")] {
        let path = temp(name);
        roomy(&path, brand);
        let read = || Snapshot::read_with_native_xmp(&path, None).unwrap();
        let blank = std::fs::read(&path).unwrap();
        let changes = [("XMP-xmp:Rating".into(), vec!["5".into()])];
        let tx = read().source.begin_edit(&path).unwrap();
        std::fs::copy(&path, tx.output()).unwrap();
        tx.movie_xmp_with(&changes, |_| panic!("unexpected compatibility call")).unwrap();
        tx.publish(&[], &changes, false).unwrap();
        assert_eq!(read().xmp.unwrap()["XMP-xmp:Rating"], Row::text("5"));
        let stored = std::fs::read(&path).unwrap();

        // Model a muxer that kept the media and discarded every XMP byte.
        let tx = read().source.begin_edit(&path).unwrap();
        std::fs::write(tx.output(), &blank).unwrap();
        tx.movie_xmp(&[]).unwrap();
        tx.publish(&[], &[], true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), stored);

        let clear = [("XMP-xmp:Rating".into(), vec![])];
        let tx = read().source.begin_edit(&path).unwrap();
        std::fs::copy(&path, tx.output()).unwrap();
        tx.movie_xmp(&clear).unwrap();
        tx.publish(&[], &clear, false).unwrap();
        assert!(read().source.has_xmp_packet());
        assert!(read().xmp.unwrap().is_empty());
    }
}

#[test]
fn extended_uuid_and_duplicate_movie_packets() {
    use frontload::metadata::{Value as Row, tagform::Snapshot};
    use std::io::Write;
    let path = temp("wide-uuid.mp4");
    roomy(&path, Brand::Mp4);
    let read = || Snapshot::read_with_native_xmp(&path, None).unwrap();
    let tx = read().source.begin_edit(&path).unwrap();
    std::fs::copy(&path, tx.output()).unwrap();
    tx.movie_xmp(&[("XMP-xmp:Rating".into(), vec!["4".into()])]).unwrap();
    let packet = tags::read(tx.output()).unwrap().tags.into_iter().find(|t| t.system == System::Xmp).unwrap().raw;
    drop(tx);
    let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(b"\0\0\0\x01uuid").unwrap();
    f.write_all(&(packet.len() as u64 + 8).to_be_bytes()).unwrap();
    f.write_all(&packet[8..]).unwrap();
    assert_eq!(read().xmp.unwrap()["XMP-xmp:Rating"], Row::text("4"));
    f.write_all(&packet).unwrap();
    assert!(read().source.begin_edit(&path).is_err());
}

#[test]
fn restore_movie_groups_preserve_typed_items_track_scope_and_unselected_bytes() {
    use frontload::metadata::{diff, restore};
    use std::os::unix::fs::MetadataExt;
    let src = temp("restore-source.mp4");
    let dst = temp("restore-target.mp4");
    roomy(&src, Brand::Mp4);
    std::fs::copy(&src, &dst).unwrap();
    let changes = [
        text(System::Mdta, "com.example.subject", "café"),
        set(System::Mdta, "com.example.score", Value::Float(1.25)),
        text(System::Ilst, "----:example:mood", "quiet"),
        set(System::Ilst, "tmpo", Value::Integer(120)),
        Change::Set { system: System::Udta, scope: Scope::Track(1), key: "©nam".into(), value: Value::Text("Camera".into()) },
    ];
    tags::write(&src, &changes).unwrap();
    tags::write(&dst, &[text(System::Mdta, "com.example.subject", "old"), text(System::Udta, "©cmt", "keep")]).unwrap();
    let original = std::fs::read(&src).unwrap();
    let modified = dst.metadata().unwrap().modified().unwrap();
    let one = restore(&src, &dst, &["/moov[0]/meta[0]".into()]).unwrap();
    assert!(one.changed);
    assert!(one.remaining.differences.iter().all(|r| !r.path.starts_with("/moov[0]/meta[0]/")));
    assert!(one.remaining.differences.iter().any(|r| r.path.contains("trak#1")));
    assert!(values(&dst, System::Ilst, "tmpo").is_empty());
    let all = restore(&src, &dst, &[]).unwrap();
    assert!(all.changed);
    assert_eq!(all.remaining.differences.len(), 1);
    assert_eq!(all.remaining.differences[0].path, "/moov[0]/udta[0]/%A9cmt[0]");
    assert_eq!(values(&dst, System::Udta, "©cmt"), [Value::Text("keep".into())]);
    assert_eq!(values(&dst, System::Ilst, "tmpo"), [Value::Integer(120)]);
    assert_eq!(dst.metadata().unwrap().modified().unwrap(), modified);
    let inode = dst.metadata().unwrap().ino();
    assert!(!restore(&src, &dst, &[]).unwrap().changed);
    assert_eq!(dst.metadata().unwrap().ino(), inode);
    assert_eq!(diff(&src, &dst).unwrap().differences.len(), 1);
    assert_eq!(std::fs::read(&src).unwrap(), original);
}

#[test]
fn restore_movie_rejects_unrelated_freeforms_bad_selections_and_wrong_family_atomically() {
    use frontload::metadata::restore;
    let src = temp("restore-abort.mp4");
    let dst = temp("restore-abort-copy.mp4");
    roomy(&src, Brand::Mp4);
    roomy(&dst, Brand::Mp4);
    tags::write(&src, &[text(System::Ilst, "----:one:rating", "5"), text(System::Mdta, "title", "source")]).unwrap();
    tags::write(&dst, &[text(System::Ilst, "----:two:rating", "1")]).unwrap();
    let before = std::fs::read(&dst).unwrap();
    assert!(restore(&src, &dst, &[]).err().unwrap().to_string().contains("discard"));
    assert!(restore(&src, &dst, &["/moov[0]/meta[0]".into(), "/bad".into()]).is_err());
    assert!(restore(&src, &src, &[]).is_err());
    let mov = temp("restore-abort.mov");
    roomy(&mov, Brand::Mov);
    assert!(restore(&mov, &dst, &[]).is_err());
    let mkv = temp("restore-abort.mkv");
    mkv_file(&mkv);
    assert!(restore(&mkv, &dst, &[]).is_err());
    assert_eq!(std::fs::read(&dst).unwrap(), before);
}

#[test]
fn restore_movie_copies_extended_xmp_bytes_and_refuses_uuid_collisions() {
    use frontload::metadata::restore;
    use std::io::Write;
    let src = temp("restore-uuid.mp4");
    let dst = temp("restore-uuid-copy.mp4");
    roomy(&src, Brand::Mp4);
    std::fs::copy(&src, &dst).unwrap();
    let append = |p: &Path, id: &[u8]| {
        let mut f = std::fs::OpenOptions::new().append(true).open(p).unwrap();
        f.write_all(b"\0\0\0\x01uuid").unwrap();
        f.write_all(&36u64.to_be_bytes()).unwrap();
        f.write_all(id).unwrap();
        f.write_all(b"\0\xff!?").unwrap();
    };
    let adobe = b"\xbe\x7a\xcf\xcb\x97\xa9\x42\xe8\x9c\x71\x99\x94\x91\xe3\xaf\xac";
    append(&src, adobe);
    append(&dst, &[9; 16]);
    let before = std::fs::read(&dst).unwrap();
    assert!(restore(&src, &dst, &[]).is_err());
    assert_eq!(std::fs::read(&dst).unwrap(), before);
    roomy(&dst, Brand::Mp4);
    assert!(restore(&src, &dst, &["/uuid[0]".into()]).unwrap().remaining.identical());
    assert_eq!(std::fs::read(&src).unwrap(), std::fs::read(&dst).unwrap());
    append(&src, adobe);
    assert!(restore(&src, &dst, &[]).is_err());
}

#[test]
fn movie_repair_review_uses_raw_group_paths_before_publication() {
    use frontload::repair;
    let src = temp("restore-review.mov");
    let dst = temp("restore-reviewed.mov");
    roomy(&src, Brand::Mov);
    tags::write(&src, &[text(System::Udta, "©nam", "original")]).unwrap();
    let mut review = repair::stage(&src, &dst, repair::Options { salvage: false }).unwrap();
    assert!(review.restore(&["/moov[0]/udta[0]/unknown[0]".into()]).is_err());
    assert!(!review.restore(&["/moov[0]/udta[0]/%A9nam[0]".into()]).unwrap());
    assert!(review.metadata().identical());
    assert!(!dst.exists());
    review.publish().unwrap();
    assert!(frontload::metadata::diff(&src, &dst).unwrap().identical());
}

#[test]
fn restore_movie_rejects_unused_destination_keys_and_a_retargeted_track() {
    use frontload::metadata::restore;
    let src = temp("restore-slots.mp4");
    let dst = temp("restore-slots-copy.mp4");
    roomy(&src, Brand::Mp4);
    roomy(&dst, Brand::Mp4);
    tags::write(
        &src,
        &[
            text(System::Mdta, "title", "source"),
            Change::Set { system: System::Udta, scope: Scope::Track(1), key: "©nam".into(), value: Value::Text("Track".into()) },
        ],
    )
    .unwrap();
    tags::write(&dst, &[text(System::Mdta, "title", "old"), text(System::Mdta, "other", "unused")]).unwrap();
    let mut bytes = std::fs::read(&dst).unwrap();
    // Leave both key entries in place but remove their value list.
    let list = bytes.windows(4).position(|w| w == b"ilst").unwrap();
    bytes[list..list + 4].copy_from_slice(b"free");
    let tkhd = bytes.windows(4).position(|w| w == b"tkhd").unwrap() + 4;
    let id = tkhd + if bytes[tkhd] == 1 { 20 } else { 12 };
    bytes[id..id + 4].copy_from_slice(&2u32.to_be_bytes());
    std::fs::write(&dst, &bytes).unwrap();
    for (path, reason) in [("/moov[0]/meta[0]", "discard"), ("/moov[0]/trak#1[0]/udta[0]/%A9nam[0]", "track 1")] {
        let err = restore(&src, &dst, &[path.into()]).err().unwrap();
        assert!(err.to_string().contains(reason), "{err}");
        assert_eq!(std::fs::read(&dst).unwrap(), bytes);
    }
}

#[test]
fn remux_times_require_a_private_stage_before_xmp() {
    use frontload::metadata::tagform::Snapshot;
    let src = temp("movie-time-source.mp4");
    let neighbor = temp("movie-time-neighbor.mp4");
    roomy(&src, Brand::Mp4);
    roomy(&neighbor, Brand::Mp4);
    let before = std::fs::read(&src).unwrap();
    for path in [&src, &neighbor] {
        let source = Snapshot::read_with_native_xmp(&src, None).unwrap().source;
        let tx = source.begin_edit(&src).unwrap();
        std::fs::hard_link(path, tx.output()).unwrap();
        assert!(tx.restore_movie_times().is_err());
    }
    let source = Snapshot::read_with_native_xmp(&src, None).unwrap().source;
    let tx = source.begin_edit(&src).unwrap();
    std::fs::copy(&src, tx.output()).unwrap();
    tx.restore_movie_times().unwrap();
    tx.movie_xmp(&[]).unwrap();
    assert!(tx.restore_movie_times().is_err());
    assert_eq!(std::fs::read(&src).unwrap(), before);
}

#[test]
fn profile_preview_refuses_a_title_with_two_storage_targets() {
    use frontload::metadata::{
        Value as Row, Values,
        tagform::{Provider, Snapshot, WritePlan},
    };
    struct Reader;
    impl Provider for Reader {
        fn xmp(&self, _: &Path) -> Result<Values, frontload::Cause> {
            Ok(Values::new())
        }
        fn format_tags(&self, _: &Path) -> Result<Values, frontload::Cause> {
            Ok(Values::from([("title".into(), Row::text("old"))]))
        }
    }
    let path = temp("ambiguous-title.mp4");
    roomy(&path, Brand::Mp4);
    tags::write(&path, &[text(System::Mdta, "title", "old"), text(System::Ilst, "©nam", "old")]).unwrap();
    let before = std::fs::read(&path).unwrap();
    let snapshot = Snapshot::read_with_native_xmp(&path, Some(&Reader)).unwrap();
    let plan = WritePlan::new(snapshot.xmp.as_ref().unwrap(), &Values::from([("title".into(), Row::text("new"))]));
    let edit = plan.movie_edit(&snapshot.atoms, false, false);
    let error = snapshot.source.preview_movie(&path, &edit).unwrap_err();
    assert!(error.to_string().contains("ambiguous"), "{error}");
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[test]
fn logical_readback_requires_reader_agreement_and_the_same_stage_at_publication() {
    use frontload::metadata::{
        Value as Row, Values,
        tagform::{Provider, Snapshot, WritePlan},
    };
    struct Missing;
    impl Provider for Missing {
        fn xmp(&self, _: &Path) -> Result<Values, frontload::Cause> {
            Ok(Values::new())
        }
        fn format_tags(&self, _: &Path) -> Result<Values, frontload::Cause> {
            Ok(Values::new())
        }
    }
    let path = temp("profile-stage.mp4");
    roomy(&path, Brand::Mp4);
    tags::write(&path, &[text(System::Mdta, "title", "original")]).unwrap();
    let before = std::fs::read(&path).unwrap();
    let snapshot = Snapshot::read_with_native_xmp(&path, None).unwrap();
    let plan = WritePlan::new(&Values::new(), &Values::from([("title".into(), Row::text("original"))]));
    let tx = snapshot.source.begin_edit(&path).unwrap();
    std::fs::copy(&path, tx.output()).unwrap();
    let error = tx.verify_metadata(&plan, Some(&Missing)).unwrap_err();
    assert!(error.to_string().contains("independent format tags"), "{error}");
    tx.verify_metadata(&plan, None).unwrap();
    // Same bytes, different revision. Raw comparison alone would accept this.
    let replacement = tx.output().with_extension("replacement");
    std::fs::copy(&path, &replacement).unwrap();
    std::fs::rename(replacement, tx.output()).unwrap();
    let error = tx.publish(plan.atoms(), plan.xmp(), false).unwrap_err();
    assert!(error.to_string().contains("changed after metadata verification"), "{error}");
    assert_eq!(std::fs::read(path).unwrap(), before);
}
