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

pub(super) fn strip_tags(text: &str) -> String {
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
            other => Err(Error::Unsupported(format!("{other:?} has no text form").into())),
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
        other => Err(Error::Unsupported(format!("{other:?} is not a sidecar format").into())),
    }
}

/// The cues of the sidecar file at `path`, in the format its extension names.
pub fn parse_file(path: &Path) -> Result<Subtitles> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let Some(format) = Format::from_extension(ext) else {
        return Err(Error::Unsupported(format!("no subtitle format has the extension {ext:?}").into()));
    };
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
        let Some((start, end, _)) = timing(first) else { return Err(Error::Malformed(format!("cue {} has no timing line", n + 1).into())) };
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
        let Some((start, end, settings)) = timing(first) else { return Err(Error::Malformed(format!("a cue has no timing line: {first:?}").into())) };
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
pub(super) fn default_ass_header(ssa: bool) -> String {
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
pub(super) fn event_format(header: &str, ssa: bool) -> Vec<String> {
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
            return Err(Error::Malformed(format!("an event has too few fields: {line:?}").into()));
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
