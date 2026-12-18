//! Subtitles at two levels.
//!
//! **Tracks**: [`tracks`] lists every subtitle track with its format, language, name and
//! flags. This level treats a track as opaque, so it covers picture formats (PGS, VobSub) and
//! captions as well as text.
//!
//! **Cues**: [`Subtitles`] is one view of text subtitles, whatever they came from: [`read`]
//! takes the cues of a text track in an MKV or MP4, and [`parse`] those of a sidecar `.srt`,
//! `.vtt`, `.ass` or `.ssa` file. [`Subtitles::render`] writes a sidecar file in any of those
//! formats, and [`Subtitles::convert`] moves the markup between them. A converted cue keeps
//! the text it came with, so converting back restores it exactly, ASS styling included, as long
//! as the cue was not edited in between.

use std::fs::File;
use std::path::Path;

pub use crate::tags::{Error, Result};

/// A subtitle format.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    /// SubRip: `.srt`, Matroska `S_TEXT/UTF8`.
    SubRip,
    /// WebVTT: `.vtt`, Matroska `S_TEXT/WEBVTT`, MP4 `wvtt`.
    WebVtt,
    /// Advanced SubStation Alpha, or with `ssa` the older SubStation Alpha.
    Ass { ssa: bool },
    /// MP4 and QuickTime timed text: `tx3g` or `text`.
    TimedText,
    /// Blu-ray pictures, Matroska `S_HDMV/PGS`. Track level only.
    Pgs,
    /// DVD pictures, Matroska `S_VOBSUB`. Track level only.
    VobSub,
    /// Closed captions such as CEA-608 (`c608`). Track level only.
    Captions,
    /// Anything else, by its codec ID or sample entry.
    Other(String),
}

impl Format {
    /// Whether this level can read the format's cues.
    pub fn is_text(&self) -> bool {
        matches!(self, Format::SubRip | Format::WebVtt | Format::Ass { .. } | Format::TimedText)
    }

    /// The usual sidecar file extension.
    pub fn extension(&self) -> Option<&'static str> {
        match self {
            Format::SubRip | Format::TimedText => Some("srt"),
            Format::WebVtt => Some("vtt"),
            Format::Ass { ssa: false } => Some("ass"),
            Format::Ass { ssa: true } => Some("ssa"),
            _ => None,
        }
    }

    /// The format for a sidecar file's extension.
    pub fn from_extension(ext: &str) -> Option<Format> {
        match ext.to_ascii_lowercase().as_str() {
            "srt" => Some(Format::SubRip),
            "vtt" => Some(Format::WebVtt),
            "ass" => Some(Format::Ass { ssa: false }),
            "ssa" => Some(Format::Ass { ssa: true }),
            _ => None,
        }
    }
}

/// The fields of an ASS event other than its times and text, by the name its `Format:` line
/// gives them, such as `Layer`, `Style`, `Name`, `MarginL` and `Effect`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AssFields {
    /// `Dialogue`, or `Comment` for an event that is not shown.
    pub kind: String,
    pub fields: Vec<(String, String)>,
}

impl AssFields {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.fields.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// Where a cue came from, so a conversion can be undone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    pub format: Format,
    pub text: String,
    pub ass: Option<AssFields>,
}

/// One subtitle cue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cue {
    pub start_ns: u64,
    pub end_ns: u64,
    /// The text in its format's markup: SubRip or WebVTT tags, ASS override codes. Lines are
    /// separated by `\n`.
    pub text: String,
    /// A WebVTT cue identifier, or the number a SubRip cue had.
    pub id: Option<String>,
    /// WebVTT cue settings, such as `align:start line:10%`.
    pub settings: Option<String>,
    /// ASS event fields.
    pub ass: Option<AssFields>,
    /// What the cue was before its last conversion.
    pub origin: Option<Origin>,
}

impl Cue {
    pub fn new(start_ns: u64, end_ns: u64, text: impl Into<String>) -> Cue {
        Cue { start_ns, end_ns, text: text.into(), id: None, settings: None, ass: None, origin: None }
    }
}

/// Text subtitles in one format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subtitles {
    pub format: Format,
    /// What comes before the cues: an ASS script's sections up to `[Events]` and its `Format:`
    /// line, or a WebVTT file's header and its `STYLE` and `REGION` blocks.
    pub header: Option<String>,
    pub cues: Vec<Cue>,
    /// The header of the format these cues were converted from, kept so converting back
    /// restores it.
    pub original_header: Option<(Format, String)>,
}

// ---- Times ----------------------------------------------------------------------------------

/// `[H:]MM:SS(.|,)fff`, with any number of hour digits and up to nine fraction digits.
fn parse_time(s: &str) -> Option<u64> {
    let s = s.trim();
    let (clock, frac) = match s.find(['.', ',']) {
        Some(i) => (&s[..i], &s[i + 1..]),
        None => (s, ""),
    };
    let parts: Vec<&str> = clock.split(':').collect();
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let mut secs: u64 = 0;
    for p in &parts {
        secs = secs.checked_mul(60)?.checked_add(p.parse().ok()?)?;
    }
    if frac.len() > 9 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let nanos: u64 = if frac.is_empty() { 0 } else { frac.parse::<u64>().ok()? * 10u64.pow(9 - frac.len() as u32) };
    secs.checked_mul(1_000_000_000)?.checked_add(nanos)
}

/// `HH:MM:SS<sep>mmm`, rounded to the millisecond.
fn clock(ns: u64, sep: char) -> String {
    let ms = (ns + 500_000) / 1_000_000;
    format!("{:02}:{:02}:{:02}{sep}{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
}

/// ASS's `H:MM:SS.cc`, rounded to the centisecond.
fn ass_clock(ns: u64) -> String {
    let cs = (ns + 5_000_000) / 10_000_000;
    format!("{}:{:02}:{:02}.{:02}", cs / 360_000, cs / 6000 % 60, cs / 100 % 60, cs % 100)
}

// ---- Markup ---------------------------------------------------------------------------------

/// Text in one format's markup moved to another's. Styling the target cannot express is
/// dropped from the text, which is why a converted cue keeps its [`Origin`].
pub fn convert_markup(text: &str, from: &Format, to: &Format) -> String {
    let neutral = match from {
        Format::Ass { .. } => ass_to_tags(text),
        Format::WebVtt => vtt_to_tags(text),
        _ => text.to_string(),
    };
    match to {
        Format::Ass { .. } => tags_to_ass(&neutral),
        Format::WebVtt => tags_to_vtt(&neutral),
        Format::TimedText => strip_tags(&neutral),
        _ => neutral,
    }
}

/// ASS override codes to SubRip tags: italic, bold and underline survive; everything else in
/// braces is dropped. `\N` and `\n` become line breaks and `\h` a space.
fn ass_to_tags(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('}') else {
            rest = &rest[open..];
            break;
        };
        let block = &rest[open + 1..open + close];
        for code in block.split('\\').skip(1) {
            match code {
                "i1" => out.push_str("<i>"),
                "i0" => out.push_str("</i>"),
                "b1" => out.push_str("<b>"),
                "b0" => out.push_str("</b>"),
                "u1" => out.push_str("<u>"),
                "u0" => out.push_str("</u>"),
                _ => {}
            }
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    out.replace("\\N", "\n").replace("\\n", "\n").replace("\\h", " ")
}

/// SubRip tags to ASS override codes; tags ASS has no code for are dropped.
fn tags_to_ass(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('>') else {
            rest = &rest[open..];
            break;
        };
        let tag = rest[open + 1..open + close].trim().to_ascii_lowercase();
        let code = match tag.as_str() {
            "i" => "{\\i1}",
            "/i" => "{\\i0}",
            "b" => "{\\b1}",
            "/b" => "{\\b0}",
            "u" => "{\\u1}",
            "/u" => "{\\u0}",
            _ => "",
        };
        out.push_str(code);
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    out.replace('\n', "\\N")
}

/// WebVTT to SubRip tags: voice and class spans and inline timestamps are dropped, and the
/// entities WebVTT needs are decoded.
fn vtt_to_tags(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('>') else {
            rest = &rest[open..];
            break;
        };
        let tag = &rest[open + 1..open + close];
        let name = tag.trim_start_matches('/').split(['.', ' ']).next().unwrap_or("");
        if matches!(name, "i" | "b" | "u") {
            out.push('<');
            if tag.starts_with('/') {
                out.push('/');
            }
            out.push_str(name);
            out.push('>');
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", "\u{a0}")
        .replace("&lrm;", "\u{200e}")
        .replace("&rlm;", "\u{200f}")
        .replace("&amp;", "&")
}

/// SubRip tags to WebVTT: `<i>`, `<b>` and `<u>` are kept, other tags dropped, and `&`, `<`
/// and `>` in the text escaped.
fn tags_to_vtt(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    let escape = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    while let Some(open) = rest.find('<') {
        out.push_str(&escape(&rest[..open]));
        let Some(close) = rest[open..].find('>') else {
            rest = &rest[open..];
            break;
        };
        let tag = rest[open + 1..open + close].trim().to_ascii_lowercase();
        if matches!(tag.as_str(), "i" | "/i" | "b" | "/b" | "u" | "/u") {
            out.push('<');
            out.push_str(&tag);
            out.push('>');
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(&escape(rest));
    out
}

fn strip_tags(text: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for c in text.chars() {
        match c {
            '<' => inside = true,
            '>' if inside => inside = false,
            _ if !inside => out.push(c),
            _ => {}
        }
    }
    out
}

impl Subtitles {
    /// The same cues in another format's markup. A cue going back to the format it came from,
    /// unedited, gets back exactly the text and ASS fields it had.
    pub fn convert(&self, to: Format) -> Subtitles {
        if to == self.format {
            return self.clone();
        }
        let mut cues = Vec::with_capacity(self.cues.len());
        for c in &self.cues {
            let restored = c.origin.as_ref().filter(|o| o.format == to && convert_markup(&o.text, &o.format, &self.format) == c.text);
            let cue = match restored {
                Some(o) => Cue { text: o.text.clone(), ass: o.ass.clone(), origin: None, ..c.clone() },
                None => {
                    let origin = c.origin.clone().unwrap_or(Origin { format: self.format.clone(), text: c.text.clone(), ass: c.ass.clone() });
                    Cue {
                        text: convert_markup(&c.text, &self.format, &to),
                        ass: if matches!(to, Format::Ass { .. }) {
                            c.ass.clone().or_else(|| c.origin.as_ref().filter(|o| o.format == to).and_then(|o| o.ass.clone()))
                        } else {
                            None
                        },
                        origin: Some(origin),
                        ..c.clone()
                    }
                }
            };
            cues.push(cue);
        }
        let (header, original_header) = if to == self.format {
            (self.header.clone(), self.original_header.clone())
        } else {
            let back = self.original_header.clone().filter(|(f, _)| *f == to).map(|(_, h)| h);
            let keep = match &self.header {
                Some(h) => Some((self.format.clone(), h.clone())),
                None => self.original_header.clone(),
            };
            (back, keep)
        };
        Subtitles { format: to, header, cues, original_header }
    }

    /// The cues as a sidecar file in this format.
    pub fn render(&self) -> Result<String> {
        match &self.format {
            Format::SubRip | Format::TimedText => Ok(render_srt(&self.cues)),
            Format::WebVtt => Ok(render_vtt(self.header.as_deref(), &self.cues)),
            Format::Ass { ssa } => Ok(render_ass(self.header.as_deref(), *ssa, &self.cues)),
            other => Err(Error::Unsupported(format!("{other:?} has no text form"))),
        }
    }
}

// ---- Sidecar files --------------------------------------------------------------------------

/// The cues of a sidecar file's text, in `format`.
pub fn parse(text: &str, format: Format) -> Result<Subtitles> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text).replace("\r\n", "\n").replace('\r', "\n");
    match format {
        Format::SubRip => parse_srt(&text),
        Format::WebVtt => parse_vtt(&text),
        Format::Ass { ssa } => parse_ass(&text, ssa),
        other => Err(Error::Unsupported(format!("{other:?} is not a sidecar format"))),
    }
}

/// The cues of the sidecar file at `path`, in the format its extension names.
pub fn parse_file(path: &Path) -> Result<Subtitles> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let Some(format) = Format::from_extension(ext) else { return Err(Error::Unsupported(format!("no subtitle format has the extension {ext:?}"))) };
    let bytes = std::fs::read(path)?;
    let text = String::from_utf8(bytes).map_err(|_| Error::Malformed("the file is not UTF-8".into()))?;
    parse(&text, format)
}

fn timing(line: &str) -> Option<(u64, u64, &str)> {
    let (a, rest) = line.split_once("-->")?;
    let rest = rest.trim_start();
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    Some((parse_time(a)?, parse_time(&rest[..end])?, rest[end..].trim()))
}

fn parse_srt(text: &str) -> Result<Subtitles> {
    let mut cues = Vec::new();
    for (n, block) in text.split("\n\n").map(|b| b.trim_matches('\n')).filter(|b| !b.is_empty()).enumerate() {
        let mut lines = block.lines();
        let mut first = lines.next().unwrap_or("");
        let mut id = None;
        if !first.contains("-->") {
            id = Some(first.trim().to_string());
            first = lines.next().unwrap_or("");
        }
        let Some((start, end, _)) = timing(first) else { return Err(Error::Malformed(format!("cue {} has no timing line", n + 1))) };
        let mut cue = Cue::new(start, end, lines.collect::<Vec<_>>().join("\n"));
        cue.id = id;
        cues.push(cue);
    }
    Ok(Subtitles { format: Format::SubRip, header: None, cues, original_header: None })
}

fn render_srt(cues: &[Cue]) -> String {
    let mut out = String::new();
    for (i, c) in cues.iter().enumerate() {
        out.push_str(&format!("{}\n{} --> {}\n{}\n\n", i + 1, clock(c.start_ns, ','), clock(c.end_ns, ','), c.text));
    }
    out
}

fn parse_vtt(text: &str) -> Result<Subtitles> {
    let mut blocks = text.split("\n\n").map(|b| b.trim_matches('\n')).filter(|b| !b.is_empty());
    let Some(head) = blocks.next().filter(|h| h.starts_with("WEBVTT")) else {
        return Err(Error::Malformed("a WebVTT file starts with WEBVTT".into()));
    };
    let mut header = head.to_string();
    let mut cues = Vec::new();
    for block in blocks {
        if block.starts_with("NOTE") {
            continue;
        }
        if (block.starts_with("STYLE") || block.starts_with("REGION")) && cues.is_empty() {
            header.push_str("\n\n");
            header.push_str(block);
            continue;
        }
        let mut lines = block.lines();
        let mut first = lines.next().unwrap_or("");
        let mut id = None;
        if !first.contains("-->") {
            id = Some(first.to_string());
            first = lines.next().unwrap_or("");
        }
        let Some((start, end, settings)) = timing(first) else { return Err(Error::Malformed(format!("a cue has no timing line: {first:?}"))) };
        let mut cue = Cue::new(start, end, lines.collect::<Vec<_>>().join("\n"));
        cue.id = id;
        cue.settings = (!settings.is_empty()).then(|| settings.to_string());
        cues.push(cue);
    }
    Ok(Subtitles { format: Format::WebVtt, header: Some(header), cues, original_header: None })
}

fn render_vtt(header: Option<&str>, cues: &[Cue]) -> String {
    let mut out = header.filter(|h| h.starts_with("WEBVTT")).unwrap_or("WEBVTT").to_string();
    out.push_str("\n\n");
    for c in cues {
        if let Some(id) = &c.id {
            out.push_str(id);
            out.push('\n');
        }
        out.push_str(&format!("{} --> {}", clock(c.start_ns, '.'), clock(c.end_ns, '.')));
        if let Some(s) = &c.settings {
            out.push(' ');
            out.push_str(s);
        }
        out.push('\n');
        out.push_str(&c.text);
        out.push_str("\n\n");
    }
    out
}

const ASS_FORMAT: &str = "Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
const SSA_FORMAT: &str = "Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";

/// A script header for cues that have none: one plain style.
fn default_ass_header(ssa: bool) -> String {
    let (kind, styles, style_format, style) = if ssa {
        (
            "v4.00",
            "[V4 Styles]",
            "Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding",
            "Default,Arial,20,16777215,65535,65535,0,0,0,1,2,0,2,10,10,10,0,1",
        )
    } else {
        (
            "v4.00+",
            "[V4+ Styles]",
            "Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding",
            "Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1",
        )
    };
    format!(
        "[Script Info]\nScriptType: {kind}\n\n{styles}\nFormat: {style_format}\nStyle: {style}\n\n[Events]\nFormat: {}",
        if ssa { SSA_FORMAT } else { ASS_FORMAT }
    )
}

/// The field names of an ASS header's `[Events]` `Format:` line.
fn event_format(header: &str, ssa: bool) -> Vec<String> {
    let line = header.split("[Events]").nth(1).and_then(|events| events.lines().find_map(|l| l.trim().strip_prefix("Format:"))).unwrap_or(if ssa {
        SSA_FORMAT
    } else {
        ASS_FORMAT
    });
    line.split(',').map(|f| f.trim().to_string()).collect()
}

/// An ASS event's fields, by `names`; the last one, the text, keeps its commas.
fn event(body: &str, kind: &str, names: &[String]) -> Option<(u64, u64, String, AssFields)> {
    let values: Vec<&str> = body.splitn(names.len(), ',').collect();
    if values.len() != names.len() {
        return None;
    }
    let mut fields = AssFields { kind: kind.to_string(), fields: Vec::new() };
    let (mut start, mut end, mut text) = (None, None, String::new());
    for (n, v) in names.iter().zip(values) {
        match n.as_str() {
            "Start" => start = parse_time(v),
            "End" => end = parse_time(v),
            "Text" => text = v.to_string(),
            _ => fields.fields.push((n.clone(), v.trim().to_string())),
        }
    }
    Some((start?, end?, text, fields))
}

fn parse_ass(text: &str, ssa: bool) -> Result<Subtitles> {
    let Some(at) = text.find("[Events]") else { return Err(Error::Malformed("an ASS script has an [Events] section".into())) };
    let events = &text[at..];
    let format_end = events.lines().take_while(|l| !l.trim_start().starts_with("Format:")).map(|l| l.len() + 1).sum::<usize>();
    let format_line = events[format_end..].lines().next().unwrap_or("");
    let header = format!("{}{}", &text[..at + format_end], format_line);
    let names = event_format(&header, ssa);
    let mut cues = Vec::new();
    for line in events[format_end..].lines().skip(1) {
        let Some((kind, body)) = line.split_once(':') else { continue };
        let kind = kind.trim();
        if !matches!(kind, "Dialogue" | "Comment") {
            continue;
        }
        let Some((start, end, text, fields)) = event(body.trim_start(), kind, &names) else {
            return Err(Error::Malformed(format!("an event has too few fields: {line:?}")));
        };
        let mut cue = Cue::new(start, end, text);
        cue.ass = Some(fields);
        cues.push(cue);
    }
    Ok(Subtitles { format: Format::Ass { ssa }, header: Some(header), cues, original_header: None })
}

fn render_ass(header: Option<&str>, ssa: bool, cues: &[Cue]) -> String {
    let header = header.filter(|h| h.contains("[Events]")).map_or_else(|| default_ass_header(ssa), str::to_string);
    let names = event_format(&header, ssa);
    let mut out = header.trim_end().to_string();
    out.push('\n');
    for c in cues {
        let f = c.ass.clone().unwrap_or_default();
        let kind = if f.kind.is_empty() { "Dialogue" } else { f.kind.as_str() };
        let values: Vec<String> = names
            .iter()
            .map(|n| match n.as_str() {
                "Start" => ass_clock(c.start_ns),
                "End" => ass_clock(c.end_ns),
                "Text" => c.text.clone(),
                "Style" => f.get(n).unwrap_or("Default").to_string(),
                "Layer" | "Marked" | "MarginL" | "MarginR" | "MarginV" => f.get(n).unwrap_or("0").to_string(),
                _ => f.get(n).unwrap_or("").to_string(),
            })
            .collect();
        out.push_str(&format!("{kind}: {}\n", values.join(",")));
    }
    out
}

// ---- Tracks in containers -------------------------------------------------------------------

/// A subtitle track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Track {
    /// The track's place among all the file's tracks, counting from 0.
    pub index: usize,
    /// The Matroska track number, or the MP4 track ID.
    pub id: u64,
    pub format: Format,
    /// The Matroska codec ID or the MP4 sample entry.
    pub codec: String,
    pub language: Option<String>,
    pub name: Option<String>,
    pub default: bool,
    pub forced: bool,
}

fn is_matroska(path: &Path) -> Result<bool> {
    use std::io::Read;
    let mut head = [0u8; 4];
    let n = File::open(path)?.read(&mut head)?;
    Ok(n == 4 && head == [0x1A, 0x45, 0xDF, 0xA3])
}

fn mkv_format(t: &craft_media::matroska::Track) -> Format {
    use craft_media::matroska::Codec;
    match &t.codec {
        Codec::SubRip => Format::SubRip,
        Codec::WebVtt => Format::WebVtt,
        Codec::Ass { ssa, .. } => Format::Ass { ssa: *ssa },
        _ => match t.codec_id.as_str() {
            "S_HDMV/PGS" => Format::Pgs,
            "S_VOBSUB" => Format::VobSub,
            id => Format::Other(id.to_string()),
        },
    }
}

fn mp4_format(entry: &str) -> Format {
    match entry {
        "tx3g" | "text" => Format::TimedText,
        "wvtt" => Format::WebVtt,
        "c608" | "c708" => Format::Captions,
        other => Format::Other(other.to_string()),
    }
}

/// Every subtitle track of the file at `path`.
pub fn tracks(path: &Path) -> Result<Vec<Track>> {
    if is_matroska(path)? {
        let f = crate::mkv::open(File::open(path)?).map_err(|e| Error::Malformed(e.to_string()))?;
        return Ok(f
            .tracks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.kind == craft_media::matroska::TrackKind::Subtitle)
            .map(|(index, t)| Track {
                index,
                id: t.number,
                format: mkv_format(t),
                codec: t.codec_id.clone(),
                language: Some(t.language_bcp47.clone().unwrap_or_else(|| t.language.clone())).filter(|l| !l.is_empty()),
                name: Some(t.name.clone()).filter(|n| !n.is_empty()),
                default: t.default,
                forced: t.forced,
            })
            .collect());
    }
    let file = File::open(path)?;
    let m = craft_media::isobmff::open(&file).map_err(|e| Error::Malformed(e.to_string()))?;
    let chapter_ids: Vec<u32> =
        m.tracks.iter().flat_map(|t| &t.references).filter(|(k, _)| k == b"chap").flat_map(|(_, ids)| ids.iter().copied()).collect();
    Ok(m.tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.kind == craft_media::isobmff::TrackKind::Subtitle && !chapter_ids.contains(&t.id))
        .map(|(index, t)| {
            let entry = t.entries.first().map(|e| e.format.to_string()).unwrap_or_default();
            Track {
                index,
                id: u64::from(t.id),
                format: mp4_format(&entry),
                codec: entry,
                language: Some(t.language.clone()).filter(|l| !l.is_empty() && l != "und"),
                name: t.name.clone().filter(|n| !n.is_empty()),
                default: t.enabled,
                forced: false,
            }
        })
        .collect())
}

/// The cues of the text subtitle track with this [`Track::index`].
pub fn read(path: &Path, index: usize) -> Result<Subtitles> {
    if is_matroska(path)? { read_mkv(path, index) } else { read_mp4(path, index) }
}

fn read_mkv(path: &Path, index: usize) -> Result<Subtitles> {
    use craft_media::matroska::{Codec, Demuxer};
    let mut d = Demuxer::new(File::open(path)?).map_err(|e| Error::Malformed(e.to_string()))?;
    let Some(t) = d.tracks().get(index).cloned() else { return Err(Error::Unsupported(format!("there is no track {index}"))) };
    let format = mkv_format(&t);
    if !format.is_text() {
        return Err(Error::Unsupported(format!("{format:?} subtitles have no text to read")));
    }
    let header = match &t.codec {
        Codec::Ass { header, .. } => Some(String::from_utf8_lossy(header).trim_end_matches('\0').trim_end().to_string()),
        _ => (!t.codec_private.is_empty()).then(|| String::from_utf8_lossy(&t.codec_private).trim_end_matches('\0').trim().to_string()),
    };
    // Matroska keeps ASS events as ReadOrder, Layer, Style, Name, MarginL, MarginR, MarginV,
    // Effect, Text: the script's own fields, less the times, with a ReadOrder first.
    let ass_names: Vec<String> = match &format {
        Format::Ass { ssa } => {
            let names = event_format(header.as_deref().unwrap_or(""), *ssa);
            std::iter::once("ReadOrder".to_string()).chain(names.into_iter().filter(|n| n != "Start" && n != "End")).collect()
        }
        _ => Vec::new(),
    };
    let mut cues: Vec<(u64, Cue)> = Vec::new();
    while let Some(p) = d.next_packet().map_err(|e| Error::Malformed(e.to_string()))? {
        if p.track != index {
            continue;
        }
        let start = u64::try_from(p.pts_ns).unwrap_or(0);
        let end = start + p.duration_ns;
        let text = String::from_utf8_lossy(&p.data).trim_end_matches('\0').to_string();
        let mut order = cues.len() as u64;
        let cue = if let Format::Ass { .. } = format {
            let values: Vec<&str> = text.splitn(ass_names.len(), ',').collect();
            let mut f = AssFields { kind: "Dialogue".into(), fields: Vec::new() };
            let mut body = String::new();
            for (n, v) in ass_names.iter().zip(values) {
                match n.as_str() {
                    "ReadOrder" => order = v.trim().parse().unwrap_or(order),
                    "Text" => body = v.to_string(),
                    _ => f.fields.push((n.clone(), v.to_string())),
                }
            }
            let mut c = Cue::new(start, end, body);
            c.ass = Some(f);
            c
        } else if t.codec_id.starts_with("D_WEBVTT") {
            // WebM keeps a cue's identifier and settings as the block's first two lines.
            let mut lines = text.splitn(3, '\n');
            let (id, settings) = (lines.next().unwrap_or(""), lines.next().unwrap_or(""));
            let mut c = Cue::new(start, end, lines.next().unwrap_or(""));
            c.id = (!id.is_empty()).then(|| id.to_string());
            c.settings = (!settings.is_empty()).then(|| settings.to_string());
            c
        } else {
            Cue::new(start, end, text)
        };
        cues.push((order, cue));
    }
    if matches!(format, Format::Ass { .. }) {
        cues.sort_by_key(|(o, _)| *o);
    }
    let mut cues: Vec<Cue> = cues.into_iter().map(|(_, c)| c).collect();
    fill_ends(&mut cues);
    let header = match &format {
        Format::Ass { ssa } => Some(header.filter(|h| h.contains("[Events]")).unwrap_or_else(|| default_ass_header(*ssa))),
        Format::WebVtt => header.filter(|h| !h.is_empty()).map(|h| if h.starts_with("WEBVTT") { h } else { format!("WEBVTT\n\n{h}") }),
        _ => None,
    };
    Ok(Subtitles { format, header, cues, original_header: None })
}

/// A cue stored without a duration lasts until the next one starts.
fn fill_ends(cues: &mut [Cue]) {
    for i in 0..cues.len() {
        if cues[i].end_ns <= cues[i].start_ns
            && let Some(next) = cues.get(i + 1).map(|c| c.start_ns)
        {
            cues[i].end_ns = next.max(cues[i].start_ns);
        }
    }
}

fn read_mp4(path: &Path, index: usize) -> Result<Subtitles> {
    let file = File::open(path)?;
    let m = craft_media::isobmff::open(&file).map_err(|e| Error::Malformed(e.to_string()))?;
    let Some(t) = m.tracks.get(index) else { return Err(Error::Unsupported(format!("there is no track {index}"))) };
    let entry = t.entries.first().map(|e| e.format.to_string()).unwrap_or_default();
    let format = mp4_format(&entry);
    if !format.is_text() {
        return Err(Error::Unsupported(format!("{format:?} subtitles have no text to read")));
    }
    let ts = u128::from(t.timescale.max(1));
    // The first edit that shows media says where the track's time starts.
    let shift = t.edits.iter().find(|e| e.media_time >= 0).map_or(0, |e| e.media_time);
    let ns = |v: i64| (u128::from(u64::try_from(v.saturating_sub(shift)).unwrap_or(0)) * 1_000_000_000 / ts) as u64;
    let mut cues = Vec::new();
    for (i, s) in t.samples.iter().enumerate() {
        let data = m.read_sample(&file, index, i).map_err(|e| Error::Malformed(e.to_string()))?;
        let (start, end) = (ns(s.pts), ns(s.pts + i64::from(s.duration)));
        match format {
            Format::WebVtt => cues.extend(wvtt_cues(&data, start, end)),
            _ => {
                let Some((len, rest)) = data.split_first_chunk::<2>() else { continue };
                let text = rest.get(..usize::from(u16::from_be_bytes(*len))).unwrap_or(rest);
                if text.is_empty() {
                    continue;
                }
                let text = match text.strip_prefix(&[0xFE, 0xFF]) {
                    Some(u) => String::from_utf16_lossy(&u.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect::<Vec<_>>()),
                    None => String::from_utf8_lossy(text).into_owned(),
                };
                cues.push(Cue::new(start, end, text.replace("\r\n", "\n").replace('\r', "\n")));
            }
        }
    }
    let header = (format == Format::WebVtt).then(|| "WEBVTT".to_string());
    Ok(Subtitles { format, header, cues, original_header: None })
}

/// The cues in an MP4 WebVTT sample: `vttc` boxes with `payl` text, `sttg` settings and
/// `iden` identifiers. A `vtte` box is an empty gap.
fn wvtt_cues(data: &[u8], start: u64, end: u64) -> Vec<Cue> {
    let mut out = Vec::new();
    let Ok(boxes) = crate::tags::mp4::parse(data) else { return out };
    for b in boxes.iter().filter(|b| &b.kind == b"vttc") {
        let Ok(kids) = crate::tags::mp4::parse(b.payload()) else { continue };
        let text = |k: &[u8; 4]| kids.iter().find(|c| &c.kind == k).map(|c| String::from_utf8_lossy(c.payload()).into_owned());
        let mut cue = Cue::new(start, end, text(b"payl").unwrap_or_default());
        cue.settings = text(b"sttg").filter(|s| !s.is_empty());
        cue.id = text(b"iden").filter(|s| !s.is_empty());
        out.push(cue);
    }
    out
}

/// Write the text track with this [`Track::index`] to a sidecar file at `out`, in the format
/// its extension names, converting the markup when it differs from the track's.
pub fn extract(path: &Path, index: usize, out: &Path) -> Result<()> {
    let ext = out.extension().and_then(|e| e.to_str()).unwrap_or("");
    let Some(format) = Format::from_extension(ext) else { return Err(Error::Unsupported(format!("no subtitle format has the extension {ext:?}"))) };
    let text = read(path, index)?.convert(format).render()?;
    std::fs::write(out, text)?;
    Ok(())
}

// ---- Adding a track -------------------------------------------------------------------------

/// How a new subtitle track is described.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackOptions {
    /// An ISO 639-2 code such as `eng`; `und` when not given.
    pub language: Option<String>,
    pub name: Option<String>,
    /// Shown unless the viewer picks another track.
    pub default: bool,
}

/// What [`add`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Added {
    pub written: Written,
    /// The new track's MP4 track ID.
    pub id: u64,
    /// Cues whose styling the track's format could not hold, kept as plain text.
    pub markup_dropped: usize,
    /// Cues that overlapped another and were shown together with it, as one sample.
    pub overlaps_joined: usize,
}

pub use crate::tags::Written;

/// A `tx3g` sample: the text's length and the text.
fn tx3g_sample(text: &str) -> Vec<u8> {
    let mut s = (text.len() as u16).to_be_bytes().to_vec();
    s.extend(text.as_bytes());
    s
}

/// The `tx3g` sample description ffmpeg writes: centred at the bottom, white Arial at 16 on
/// no background, so players and ffmpeg show the text with no styling of their own.
fn tx3g_entry() -> crate::tags::mp4::Bx {
    let mut p = vec![0, 0, 0, 0, 0, 0, 0, 1];
    p.extend([0, 0, 0, 0]);
    p.extend([1, 0xFF]);
    p.extend([0, 0, 0, 0xFF]);
    p.extend([0; 8]);
    p.extend([0, 0, 0, 0, 0, 1, 0, 0x10, 0xFF, 0xFF, 0xFF, 0xFF]);
    let mut ftab = vec![0, 1, 0, 1, 5];
    ftab.extend(b"Arial");
    p.extend(crate::tags::mp4::Bx::leaf(b"ftab", &ftab).bytes());
    crate::tags::mp4::Bx::new(b"tx3g", p, Vec::new())
}

/// ISO 639-2 packed into 15 bits, as `mdhd` holds it.
fn pack_language(lang: &str) -> Option<u16> {
    let b = lang.as_bytes();
    (b.len() == 3 && b.iter().all(u8::is_ascii_lowercase)).then(|| b.iter().fold(0u16, |acc, c| acc << 5 | u16::from(c - 0x60)))
}

/// Cues as back-to-back samples: an empty one for each gap, and overlapping cues shown
/// together. Times are in milliseconds.
fn timeline(cues: &[Cue]) -> (Vec<(u32, String)>, usize) {
    let ms = |ns: u64| ns / 1_000_000;
    let mut edges: Vec<u64> = cues.iter().flat_map(|c| [ms(c.start_ns), ms(c.end_ns)]).collect();
    edges.push(0);
    edges.sort_unstable();
    edges.dedup();
    let mut out: Vec<(u32, String)> = Vec::new();
    let mut joined = 0;
    for w in edges.windows(2) {
        let (a, b) = (w[0], w[1]);
        let on: Vec<&str> =
            cues.iter().filter(|c| ms(c.start_ns) <= a && ms(c.end_ns) >= b && ms(c.end_ns) > ms(c.start_ns)).map(|c| c.text.as_str()).collect();
        joined += usize::from(on.len() > 1);
        let text = on.join("\n");
        let d = u32::try_from(b - a).unwrap_or(u32::MAX);
        match out.last_mut() {
            Some((len, t)) if *t == text => *len += d,
            _ => out.push((d, text)),
        }
    }
    (out, joined)
}

/// Add `subs` to the MP4 or MOV at `path` as a new timed text (`tx3g`) track, in place when
/// it fits the room after the `moov`, through a checked copy when it does not. Styling timed
/// text cannot hold is dropped from the text and counted in [`Added::markup_dropped`].
pub fn add(path: &Path, subs: &Subtitles, opts: &TrackOptions) -> Result<Added> {
    crate::inplace::recover(path).map_err(Error::InPlace)?;
    if is_matroska(path)? {
        return add_mkv(path, subs, opts);
    }
    let lang = match opts.language.as_deref() {
        None => 0x55C4,
        Some(l) => pack_language(l).ok_or_else(|| Error::Unsupported(format!("{l:?} is not an ISO 639-2 code")))?,
    };
    if let Some(n) = &opts.name
        && n.len() > 255
    {
        return Err(Error::Unsupported("a track name is at most 255 bytes".into()));
    }
    // ASS Comment events are never shown.
    let mut plain = subs.convert(Format::TimedText);
    plain.cues.retain(|c| c.origin.as_ref().and_then(|o| o.ass.as_ref()).is_none_or(|f| f.kind != "Comment"));
    let styled = |t: &str| match subs.format {
        Format::Ass { .. } => t.contains('{'),
        _ => strip_tags(t) != t,
    };
    let markup_dropped = subs.cues.iter().filter(|c| styled(&c.text)).count();
    if let Some(c) = plain.cues.iter().find(|c| c.text.len() > usize::from(u16::MAX)) {
        return Err(Error::Unsupported(format!("a cue at {} ns is longer than timed text holds", c.start_ns)));
    }
    let (samples, overlaps_joined) = timeline(&plain.cues);
    let id = std::cell::Cell::new(0u64);
    let plan = |body: &[u8], family: crate::tags::Family, wide: bool| -> Result<crate::chapters::Mp4Edit> {
        use crate::chapters::{MATRIX, mvhd, trak_handler, u32b};
        use crate::tags::mp4::{Bx, parse};
        let moov = parse(body)?;
        let (_, _, next_id) = mvhd(&moov)?;
        id.set(u64::from(next_id));
        let (w, h) = moov
            .iter()
            .filter(|b| &b.kind == b"trak" && trak_handler(b).as_ref() == Some(b"vide"))
            .find_map(|t| {
                parse(t.payload()).ok()?.into_iter().find(|k| &k.kind == b"tkhd").map(|k| {
                    let p = k.payload();
                    let at = p.len().saturating_sub(8);
                    (
                        u32::from_be_bytes(p[at..at + 4].try_into().unwrap_or_default()) >> 16,
                        u32::from_be_bytes(p[at + 4..].try_into().unwrap_or_default()) >> 16,
                    )
                })
            })
            .unwrap_or((0, 0));
        let qt = family == crate::tags::Family::QuickTime;
        let data: Vec<u8> = samples.iter().flat_map(|(_, t)| tx3g_sample(t)).collect();
        let total: u64 = samples.iter().map(|(d, _)| u64::from(*d)).sum();
        let samples = samples.clone();
        let name = opts.name.clone();
        let default = opts.default;
        let body = body.to_vec();
        let build = move |base: u64| -> Result<Vec<u8>> {
            let mut moov = parse(&body)?;
            let (movie_ts, _, next_id) = mvhd(&moov)?;
            let shown = (u128::from(total) * u128::from(movie_ts) / 1000) as u64;
            let mut tkhd = vec![0, 0, 0, if default { 3 } else { 2 }];
            tkhd.extend([0; 8]);
            tkhd.extend(u32b(next_id));
            tkhd.extend([0; 4]);
            tkhd.extend(u32b(u32::try_from(shown).unwrap_or(u32::MAX)));
            tkhd.extend([0; 8]);
            tkhd.extend([0, 0, 0, 3, 0, 0, 0, 0]);
            MATRIX.iter().for_each(|v| tkhd.extend(v.to_be_bytes()));
            tkhd.extend(u32b(w << 16));
            tkhd.extend(u32b(h << 16));
            let mut mdhd = vec![0u8; 12];
            mdhd.extend(u32b(1000));
            mdhd.extend(u32b(u32::try_from(total).unwrap_or(u32::MAX)));
            mdhd.extend(lang.to_be_bytes());
            mdhd.extend([0; 2]);
            let mut hdlr = vec![0u8; 4];
            hdlr.extend(if qt { *b"mhlr" } else { [0; 4] });
            hdlr.extend(b"sbtl");
            hdlr.extend([0; 12]);
            if qt {
                hdlr.push(15);
                hdlr.extend(b"SubtitleHandler");
            } else {
                hdlr.extend(b"SubtitleHandler\0");
            }
            let mut minf = vec![if qt {
                let mut gmin = vec![0u8; 4];
                gmin.extend(0x40u16.to_be_bytes());
                [0x8000u16; 3].iter().for_each(|v| gmin.extend(v.to_be_bytes()));
                gmin.extend([0; 4]);
                Bx::new(b"gmhd", Vec::new(), vec![Bx::leaf(b"gmin", &gmin)])
            } else {
                Bx::leaf(b"nmhd", &[0; 4])
            }];
            if qt {
                let mut dh = vec![0u8; 4];
                dh.extend(b"dhlrurl ");
                dh.extend([0; 13]);
                minf.push(Bx::leaf(b"hdlr", &dh));
            }
            minf.push(Bx::new(b"dinf", Vec::new(), vec![Bx::new(b"dref", vec![0, 0, 0, 0, 0, 0, 0, 1], vec![Bx::leaf(b"url ", &[0, 0, 0, 1])])]));
            let n = samples.len() as u32;
            let mut stsd = vec![0u8; 4];
            stsd.extend(u32b(1));
            let mut runs: Vec<(u32, u32)> = Vec::new();
            for (d, _) in &samples {
                match runs.last_mut() {
                    Some((c, v)) if v == d => *c += 1,
                    _ => runs.push((1, *d)),
                }
            }
            let mut stts = vec![0u8; 4];
            stts.extend(u32b(runs.len() as u32));
            runs.iter().for_each(|(c, d)| {
                stts.extend(u32b(*c));
                stts.extend(u32b(*d));
            });
            let mut stsc = vec![0u8; 4];
            stsc.extend(u32b(1));
            [1, n, 1].iter().for_each(|v| stsc.extend(u32b(*v)));
            let mut stsz = vec![0u8; 8];
            stsz.extend(u32b(n));
            samples.iter().for_each(|(_, t)| stsz.extend(u32b(tx3g_sample(t).len() as u32)));
            let mut stco = vec![0u8; 4];
            stco.extend(u32b(1));
            let offsets = if wide {
                stco.extend(base.to_be_bytes());
                Bx::leaf(b"co64", &stco)
            } else {
                stco.extend(u32b(base as u32));
                Bx::leaf(b"stco", &stco)
            };
            minf.push(Bx::new(
                b"stbl",
                Vec::new(),
                vec![
                    Bx::new(b"stsd", stsd, vec![tx3g_entry()]),
                    Bx::leaf(b"stts", &stts),
                    Bx::leaf(b"stsc", &stsc),
                    Bx::leaf(b"stsz", &stsz),
                    offsets,
                ],
            ));
            let mdia = Bx::new(b"mdia", Vec::new(), vec![Bx::leaf(b"mdhd", &mdhd), Bx::leaf(b"hdlr", &hdlr), Bx::new(b"minf", Vec::new(), minf)]);
            let mut kids = vec![Bx::leaf(b"tkhd", &tkhd), mdia];
            if let Some(n) = &name {
                kids.push(Bx::new(b"udta", Vec::new(), vec![Bx::leaf(b"name", n.as_bytes())]));
            }
            let last = moov.iter().rposition(|b| &b.kind == b"trak").unwrap_or(moov.len().saturating_sub(1));
            moov.insert(last + 1, Bx::new(b"trak", Vec::new(), kids));
            if let Some(m) = moov.iter_mut().find(|b| &b.kind == b"mvhd") {
                let end = m.raw.len();
                m.raw[end - 4..].copy_from_slice(&u32b(next_id.saturating_add(1)));
            }
            Ok(moov.iter().flat_map(Bx::bytes).collect())
        };
        Ok(crate::chapters::Mp4Edit { body: Box::new(build), samples: data })
    };
    let written = crate::chapters::place(path, &plan)?;
    Ok(Added { written, id: id.get(), markup_dropped, overlaps_joined })
}

/// The Matroska codec ID, codec private data and block payloads for `subs`. Timed text is
/// stored as SubRip; ASS Comment events are left out.
fn matroska_form(subs: &Subtitles) -> (&'static str, Option<Vec<u8>>, Vec<fastmkv::NewBlock>) {
    let block = |c: &Cue, data: Vec<u8>| fastmkv::NewBlock { start_ns: c.start_ns, duration_ns: c.end_ns.saturating_sub(c.start_ns), data };
    match &subs.format {
        Format::Ass { ssa } => {
            let header = subs.header.clone().filter(|h| h.contains("[Events]")).unwrap_or_else(|| default_ass_header(*ssa));
            let names: Vec<String> = event_format(&header, *ssa).into_iter().filter(|n| n != "Start" && n != "End").collect();
            let shown = subs.cues.iter().filter(|c| c.ass.as_ref().is_none_or(|f| f.kind != "Comment"));
            let blocks = shown
                .enumerate()
                .map(|(order, c)| {
                    let f = c.ass.clone().unwrap_or_default();
                    let mut values = vec![order.to_string()];
                    values.extend(names.iter().map(|n| match n.as_str() {
                        "Text" => c.text.clone(),
                        "Style" => f.get(n).unwrap_or("Default").to_string(),
                        "Layer" | "Marked" | "MarginL" | "MarginR" | "MarginV" => f.get(n).unwrap_or("0").to_string(),
                        _ => f.get(n).unwrap_or("").to_string(),
                    }));
                    block(c, values.join(",").into_bytes())
                })
                .collect();
            ("S_TEXT/ASS", Some(header.into_bytes()), blocks)
        }
        Format::WebVtt => {
            let header = subs.header.clone().filter(|h| h.starts_with("WEBVTT")).unwrap_or_else(|| "WEBVTT".into());
            ("S_TEXT/WEBVTT", Some(header.into_bytes()), subs.cues.iter().map(|c| block(c, c.text.clone().into_bytes())).collect())
        }
        _ => ("S_TEXT/UTF8", None, subs.cues.iter().map(|c| block(c, c.text.clone().into_bytes())).collect()),
    }
}

fn add_mkv(path: &Path, subs: &Subtitles, opts: &TrackOptions) -> Result<Added> {
    use fastmkv::ebml::element_min;
    if !subs.format.is_text() {
        return Err(Error::Unsupported(format!("{:?} subtitles have no text to add", subs.format)));
    }
    let before = crate::verify::packets(path).map_err(|e| Error::Malformed(e.to_string()))?;
    let tracks = crate::mkv::open(File::open(path)?).map_err(|e| Error::Malformed(e.to_string()))?.tracks;
    let number = tracks.iter().map(|t| t.number).max().unwrap_or(0) + 1;
    let (codec, private, blocks) = matroska_form(subs);
    let mut entry = vec![
        element_min(0xD7, &fastmkv::ebml::encode_uint(number)),
        element_min(0x73C5, &crate::chapters::new_uid().to_be_bytes()),
        element_min(0x83, &[0x11]),
        element_min(0x88, &[u8::from(opts.default)]),
        element_min(0x9C, &[0]),
        element_min(0x86, codec.as_bytes()),
    ];
    if let Some(p) = &private {
        entry.push(element_min(0x63A2, p));
    }
    match opts.language.as_deref() {
        None => entry.push(element_min(0x22_B59C, b"und")),
        Some(l) if l.len() == 3 && l.bytes().all(|b| b.is_ascii_lowercase()) => entry.push(element_min(0x22_B59C, l.as_bytes())),
        Some(l) => {
            entry.push(element_min(0x22_B59C, b"und"));
            entry.push(element_min(0x22_B59D, l.as_bytes()));
        }
    }
    if let Some(n) = &opts.name {
        entry.push(element_min(0x536E, n.as_bytes()));
    }
    let entry = element_min(fastmkv::ebml::TRACK_ENTRY, &entry.concat());
    let refused = |e: fastmkv::Error| Error::Unsupported(e.to_string());
    let mut mkv = fastmkv::open(path).map_err(refused)?;
    mkv.edit_track_entries(|entries| entries.push(entry)).map_err(refused)?;
    crate::tags::replace_with_copy(path, |tmp| {
        mkv.reseat_adding_blocks(tmp, fastmkv::Padding::default(), number, &blocks).map_err(|e| e.to_string())?;
        // Every track that was there keeps its packets, and the new one has a packet per block.
        let after = crate::verify::packets(tmp).map_err(|e| e.to_string())?;
        let same =
            after.len() == before.len() + 1 && before.iter().zip(&after).all(|(a, b)| format!("{:?}", a.packets) == format!("{:?}", b.packets));
        if !same || after.last().map(|t| t.packets.len()) != Some(blocks.len()) {
            return Err("the copy's packets are not the file's plus the new track's".into());
        }
        Ok(())
    })?;
    Ok(Added { written: Written::Copied, id: number, markup_dropped: 0, overlaps_joined: 0 })
}
