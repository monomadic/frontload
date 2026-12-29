//! Migration fixtures shared with Tagform. Exercise the raw API before layering
//! field precedence on it. TAGFORM_M1_DIR exports newly generated specimens for
//! the CLI checks. Never read or overwrite user-supplied media.

use std::path::Path;
use std::process::Command;
use std::{fs, io};

use frontload::metadata::{Value, tagform::Snapshot};
use frontload::mkv::edit::{self, ebml};
use frontload::repair::{self, Class, Options};
use frontload::tags::{self, Names, Scope, System};

fn run(tool: &str, args: &[&str], path: &Path) -> String {
    let out = Command::new(tool).args(args).arg("--").arg(path).output().unwrap();
    assert!(out.status.success(), "{tool}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

fn generate(path: &Path, metadata: &[&str]) {
    let mut args = vec!["-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc2=s=160x90:r=24:d=1", "-c:v", "mpeg4"];
    args.extend_from_slice(metadata);
    run("ffmpeg", &args, path);
}

fn title_conflicts(dir: &Path) {
    let names = Names::default();
    let mkv = dir.join("segment.mkv");
    generate(&mkv, &["-metadata", "title=Segment title", "-metadata", "keywords=sand, surf"]);
    assert!(tags::read(&mkv).unwrap().get_common(&names, "title").is_none());
    tags::set_common(&mkv, &names, "title", "New title").unwrap();
    assert_eq!(edit::open(&mkv).unwrap().title().as_deref(), Some("Segment title"));
    assert_eq!(edit::read(&mkv).unwrap().get("TITLE"), Some("New title"));

    let mp4 = dir.join("ocean.mp4");
    generate(
        &mp4,
        &[
            "-movflags",
            "use_metadata_tags",
            "-metadata",
            "title=Original",
            "-metadata",
            "keywords=sea, surf",
            "-metadata",
            "rating=3",
            "-metadata",
            "quality=5",
            "-metadata",
            "purl=https://example.com/ocean",
            "-metadata",
            "custom_test=extra data",
            "-metadata",
            "com.example.device=camera",
        ],
    );
    run("exiftool", &["-overwrite_original", "-XMP-dc:Title=XMP title", "-XMP-xmp:Rating=4", "-XMP-iptcExt:LocationCreatedCity=Lisbon"], &mp4);
    let packet = || tags::read(&mp4).unwrap().tags.into_iter().find(|t| t.system == System::Xmp).unwrap().raw;
    let original = packet();
    tags::set_common(&mp4, &names, "title", "New title").unwrap();
    assert_eq!(packet(), original);
    let title = run("ffprobe", &["-v", "error", "-show_entries", "format_tags=title", "-of", "default=nw=1:nk=1"], &mp4);
    assert_eq!(title.trim(), "New title");
    // A space in an XMP packet can change while the displayed title stays
    // the same. Compare the exact UUID bytes without parsing the XML.
    let changed = dir.join("packet.mp4");
    let mut bytes = fs::read(&mp4).unwrap();
    let xmp = bytes.windows(original.len()).position(|w| w == original).unwrap();
    let pos = original.windows(2).rposition(|w| w == b"  ").unwrap();
    bytes[xmp + pos] = b'\t';
    fs::write(&changed, bytes).unwrap();
    let report = frontload::metadata::diff(&mp4, &changed).unwrap();
    assert_eq!(report.differences.len(), 1);
    let record = report.differences[0].left.as_ref().unwrap();
    assert_eq!(&*record.data.bytes, original);
    assert_eq!(record.annotation().unwrap().name, "XMP");
    assert_eq!(run("exiftool", &["-s3", "-XMP-dc:Title"], &mp4).trim(), "XMP title");
}

fn readable_tail(dir: &Path) {
    let src = dir.join("damaged.mkv");
    generate(&src, &["-metadata", "title=Blue Bay"]);
    // Grow Tags beyond the muxer's reserve. SeekHead will still point to
    // the appended Tags when the sequential scan stops at the broken Cues.
    let mut file = edit::open(&src).unwrap();
    file.set("QUALITY", "5").unwrap();
    file.set("KEYWORDS", "water, waves").unwrap();
    file.set("CUSTOM_TEST", "extra data").unwrap();
    file.plan().unwrap().apply().unwrap();
    let elements = edit::open(&src).unwrap().survey.elements;
    let cues = elements.iter().find(|e| e.id == ebml::CUES).unwrap();
    assert!(elements.iter().any(|e| e.id == ebml::TAGS && e.offset >= cues.end()));
    let mut bytes = fs::read(&src).unwrap();
    // Hide the index from the quick reader without moving the appended
    // tags. The full walk still has to find the actual file-wide values.
    let unlisted = dir.join("unlisted.mkv");
    let mut tail = bytes.clone();
    for index in elements.iter().filter(|e| e.id == ebml::SEEK_HEAD) {
        tail[index.offset as usize..index.end() as usize].copy_from_slice(&ebml::void(index.end() - index.offset).unwrap());
    }
    fs::write(&unlisted, tail).unwrap();
    assert_eq!(edit::read(&unlisted).unwrap().get("QUALITY"), None);
    let full = Snapshot::read(&unlisted, None).unwrap();
    assert_eq!(full.atoms["quality"], Value::text("5"));
    assert!(!full.atoms.contains_key("duration"));
    assert!(full.source.read_only().is_none());

    let good = dir.join("complete.mkv");
    fs::write(&good, &bytes).unwrap();
    bytes[cues.offset as usize] = 0;
    fs::write(&src, &bytes).unwrap();

    let partial = Snapshot::read(&src, None).unwrap();
    assert!(partial.source.read_only().is_some());
    assert_eq!(partial.atoms["quality"], Value::text("5"));
    assert!(partial.source.records(&src).unwrap().incomplete.is_some());
    let before = tags::read(&src).unwrap();
    assert!(before.tags.iter().any(|t| t.key == "ENCODER" && t.scope == Scope::File));
    assert!(before.tags.iter().any(|t| t.key == "DURATION" && matches!(t.scope, Scope::Track(_))));
    assert_eq!(edit::read(&src).unwrap().get("QUALITY"), Some("5"));
    let dst = dir.join("salvaged.mkv");
    assert!(matches!(repair::repair(&src, &dst, Options::default()), Err(repair::Error::NotRepaired(_))));
    assert!(!dst.exists());
    let opts = Options { salvage: true };
    assert!(matches!(repair::repair(&src, &dst, opts), Err(repair::Error::Metadata(_))));
    assert!(!dst.exists());
    let review = repair::stage(&src, &dst, opts).unwrap();
    assert_eq!(review.metadata().differences.len(), 8);
    let done = review.publish_reviewed().unwrap();
    restore_review(dir, &src, opts);
    restoration_checks(dir, &good, &dst);
    reviewed_revision(dir, &src);
    assert!(done.fixed.iter().any(|p| p.class == Class::Salvage));
    assert_eq!((done.blocks_kept, done.blocks_lost), (24, 0));
    assert_eq!(fs::read(&src).unwrap(), bytes);
    assert_eq!(edit::read(&dst).unwrap().title.as_deref(), Some("Blue Bay"));
    // Keep the explicitly accepted loss for the client replay.
    assert!(tags::read(&dst).unwrap().tags.is_empty());
    let partial = frontload::metadata::diff(&src, &src).unwrap();
    assert!(partial.differences.is_empty());
    assert!(!partial.identical(), "an incomplete walk cannot establish equality");
    let report = frontload::metadata::diff(&src, &dst).unwrap();
    assert!(report.incomplete[0].is_some() && report.incomplete[1].is_none());
    let missing: Vec<_> = report.differences.iter().filter_map(|d| d.left.as_ref()?.annotation()).map(|a| a.name).collect();
    for key in ["QUALITY", "CUSTOM_TEST", "ENCODER", "DURATION"] {
        assert!(missing.iter().any(|name| name == key), "{missing:?}");
    }
}

fn restore_review(dir: &Path, src: &Path, opts: Options) {
    let restored = dir.join("restored.mkv");
    let mut review = repair::stage(src, &restored, opts).unwrap();
    assert!(review.restore(&["Segment/Tags[0]/Tag[0]".into()]).unwrap());
    assert_eq!(review.metadata().differences.len(), 3);
    assert!(review.restore(&[]).unwrap());
    assert!(review.metadata().differences.is_empty());
    assert!(review.metadata().incomplete[0].is_some());
    assert!(!review.restore(&[]).unwrap());
    assert!(!restored.exists());
    review.publish_reviewed().unwrap();
    assert!(frontload::metadata::diff(src, &restored).unwrap().differences.is_empty());
    assert_eq!(frontload::verify::packets(&restored).unwrap()[0].packets.len(), 24);
}
fn restoration_checks(dir: &Path, good: &Path, dst: &Path) {
    use frontload::metadata::restore_matroska;
    let copy = dir.join("copy.mkv");
    fs::copy(dst, &copy).unwrap();
    let before = fs::read(&copy).unwrap();
    let stale = dir.join("stale.mkv");
    let mut bytes = fs::read(good).unwrap();
    let e = edit::open(good).unwrap().tags[0].element.unwrap();
    let tags = &mut bytes[e.data_offset() as usize..e.end() as usize];
    let pos = tags.windows(8).position(|b| b == b"00:00:01").unwrap();
    tags[pos + 7] = b'9';
    if tags.starts_with(&[0xbf, 0x84]) {
        let crc = fastmkv::crc::crc32(&tags[6..]);
        tags[2..6].copy_from_slice(&crc.to_le_bytes());
    }
    fs::write(&stale, bytes).unwrap();
    let error = restore_matroska(&stale, &copy, &[]).err().unwrap().to_string();
    assert!(error.contains("stale DURATION"), "{error}");
    let unrelated = dir.join("different-track.mkv");
    generate(&unrelated, &[]);
    let error = restore_matroska(&unrelated, &copy, &[]).err().unwrap().to_string();
    assert!(error.contains("missing track UID"), "{error}");
    assert!(restore_matroska(good, &copy, &["bogus".into()]).is_err());
    assert_eq!(fs::read(&copy).unwrap(), before);
    assert!(restore_matroska(good, &copy, &[]).unwrap().remaining.identical());
    assert!(!restore_matroska(good, &copy, &[]).unwrap().changed);
    // A destination-only field must not disappear inside a replaced group.
    let mut f = edit::open(&copy).unwrap();
    f.set("DESTINATION", "keep").unwrap();
    f.plan().unwrap().apply().unwrap();
    assert!(restore_matroska(good, &copy, &["Segment/Tags[0]/Tag[0]".into()]).is_err());
    assert_eq!(edit::read(&copy).unwrap().get("DESTINATION"), Some("keep"));
}

fn reviewed_revision(dir: &Path, source: &Path) {
    let out = dir.join("review.mkv");
    let src = dir.join("review-source.mkv");
    fs::copy(source, &src).unwrap();
    let review = repair::stage(&src, &out, Options { salvage: true }).unwrap();
    fs::write(&src, b"replacement").unwrap();
    assert!(review.publish_reviewed().is_err());
    assert!(!out.exists());
    let review = repair::stage(source, &out, Options { salvage: true }).unwrap();
    fs::write(&out, b"competing writer").unwrap();
    assert!(review.publish_reviewed().is_err());
    assert_eq!(fs::read(out).unwrap(), b"competing writer");
}

#[test]
fn tagform_migration_fixtures() {
    let export = std::env::var_os("TAGFORM_M1_DIR");
    for tool in ["ffmpeg", "ffprobe", "exiftool"] {
        if let Err(e) = Command::new(tool).arg(if tool == "exiftool" { "-ver" } else { "-version" }).output() {
            if export.is_none() && e.kind() == io::ErrorKind::NotFound {
                eprintln!("skipping Tagform fixtures without {tool}");
                return;
            }
            panic!("{tool}: {e}");
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    title_conflicts(tmp.path());
    readable_tail(tmp.path());
    if let Some(export) = export {
        let dir = Path::new(&export);
        fs::create_dir(dir).unwrap();
        for name in ["segment.mkv", "ocean.mp4", "damaged.mkv", "salvaged.mkv", "complete.mkv"] {
            fs::copy(tmp.path().join(name), dir.join(name)).unwrap();
        }
    }
}
