//! The Tagform subset of RDF/XML (migration M8). Match expanded names, but
//! splice the original UTF-8 ranges. A projection cannot reproduce arbitrary
//! third-party properties, translations, padding or processing instructions.

use super::{Value, Values};
use crate::Cause;
use roxmltree::{Document, Node, ParsingOptions};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const DC: &str = "http://purl.org/dc/elements/1.1/";
const IPTC: &str = "http://iptc.org/std/Iptc4xmpExt/2008-02-29/";
const XMP: &str = "http://ns.adobe.com/xap/1.0/";
const MM: &str = "http://ns.adobe.com/xap/1.0/mm/";
const DM: &str = "http://ns.adobe.com/xmp/1.0/DynamicMedia/";
const LANG: (&str, &str) = ("http://www.w3.org/XML/1998/namespace", "lang");

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Text,
    Date,
    Alt,
    Bag,
    Seq,
    Location,
}

struct Property(&'static str, &'static str, &'static str, Shape);
static PROPERTIES: &[Property] = &[
    Property("XMP-dc:Title", DC, "title", Shape::Alt),
    Property("XMP-dc:Description", DC, "description", Shape::Alt),
    Property("XMP-dc:Rights", DC, "rights", Shape::Alt),
    Property("XMP-dc:Creator", DC, "creator", Shape::Seq),
    Property("XMP-dc:Subject", DC, "subject", Shape::Bag),
    Property("XMP-xmp:Rating", XMP, "Rating", Shape::Text),
    Property("XMP-xmp:CreateDate", XMP, "CreateDate", Shape::Date),
    Property("XMP-xmpMM:PreservedFileName", MM, "PreservedFileName", Shape::Text),
    Property("XMP-xmpDM:Album", DM, "album", Shape::Text),
    Property("XMP-iptcExt:PersonInImage", IPTC, "PersonInImage", Shape::Bag),
    Property("XMP-iptcExt:LocationCreatedSublocation", IPTC, "Sublocation", Shape::Location),
    Property("XMP-iptcExt:LocationCreatedCity", IPTC, "City", Shape::Location),
    Property("XMP-iptcExt:LocationCreatedProvinceState", IPTC, "ProvinceState", Shape::Location),
    Property("XMP-iptcExt:LocationCreatedCountryName", IPTC, "CountryName", Shape::Location),
];

pub(super) fn supported(key: &str) -> bool {
    PROPERTIES.iter().any(|p| p.0 == key)
}

fn property(ns: Option<&str>, name: &str, location: bool) -> Option<&'static Property> {
    PROPERTIES.iter().find(|p| Some(p.1) == ns && p.2 == name && (p.3 == Shape::Location) == location)
}

// ExifTool's numeric mode still displays ISO dates with EXIF separators.
fn date(s: &str, xml: bool) -> String {
    let mut out = s.to_owned();
    for (i, from, to) in [(4, "-", ":"), (7, "-", ":"), (10, "T", " ")] {
        let (from, to) = if xml { (to, from) } else { (from, to) };
        if out.get(i..i + 1) == Some(from) {
            out.replace_range(i..i + 1, to);
        }
    }
    out
}

enum Site {
    Element(Range<usize>),
    Attribute(Range<usize>, Range<usize>),
    // Replace only the default translation. Keep other languages in place.
    Default(Range<usize>),
}

#[derive(Default)]
struct Packet {
    values: Values,
    sites: BTreeMap<&'static str, Site>,
    rdf_end: usize,
    location_end: Option<usize>,
    unknown: bool,
}

fn end(xml: &str, node: Node<'_, '_>) -> Result<usize, Cause> {
    let r = node.range();
    Ok(r.start + xml[r].rfind("</").ok_or("self-closing XMP container")?)
}

fn text(node: Node<'_, '_>) -> Result<String, Cause> {
    if node.children().any(|n| !n.is_text()) {
        return Err("qualified XMP value".into());
    }
    Ok(node.children().filter_map(|n| n.text()).collect())
}

fn only<'a, 'b>(node: Node<'a, 'b>, name: &str) -> Result<Node<'a, 'b>, Cause> {
    let mut children = node.children().filter(Node::is_element);
    let child = children.next().ok_or("missing RDF container")?;
    if children.next().is_some() || !child.has_tag_name((RDF, name)) {
        return Err(format!("expected a single rdf:{name}").into());
    }
    Ok(child)
}

fn value(items: &[String]) -> Value {
    if let [one] = items { Value::text(one) } else { Value::List(items.to_vec()) }
}

impl Packet {
    fn parse(xml: &str) -> Result<Self, Cause> {
        let doc = Document::parse_with_options(xml, ParsingOptions { nodes_limit: 100_000, ..Default::default() })?;
        let mut roots = doc.descendants().filter(|n| n.has_tag_name((RDF, "RDF")));
        let root = roots.next().ok_or("missing rdf:RDF")?;
        if roots.next().is_some() {
            return Err("multiple RDF roots".into());
        }
        let mut packet = Self { rdf_end: end(xml, root)?, ..Self::default() };
        for desc in root.children().filter(Node::is_element) {
            if !desc.has_tag_name((RDF, "Description")) || desc.attribute((RDF, "about")).is_some_and(|s| !s.is_empty()) {
                return Err("unsupported RDF subject".into());
            }
            packet.fields(xml, desc, false)?;
        }
        Ok(packet)
    }

    fn fields(&mut self, xml: &str, parent: Node<'_, '_>, location: bool) -> Result<(), Cause> {
        for attr in parent.attributes() {
            if attr.namespace() == Some(RDF) && attr.name() == if location { "parseType" } else { "about" } {
                continue;
            }
            if let Some(p) = property(attr.namespace(), attr.name(), location) {
                self.add(p, Value::text(attr.value()), Site::Attribute(attr.range(), attr.range_value()))?;
            } else {
                self.unknown = true;
            }
        }
        for n in parent.children().filter(Node::is_element) {
            if !location && n.has_tag_name((IPTC, "LocationCreated")) {
                let li = only(only(n, "Bag")?, "li")?;
                if li.attribute((RDF, "parseType")) != Some("Resource") || self.location_end.replace(end(xml, li)?).is_some() {
                    return Err("ambiguous IPTC location".into());
                }
                self.fields(xml, li, true)?;
            } else if let Some(p) = property(n.tag_name().namespace(), n.tag_name().name(), location) {
                self.element(p, n)?;
            } else {
                self.unknown = true;
            }
        }
        Ok(())
    }

    fn add(&mut self, p: &'static Property, mut v: Value, site: Site) -> Result<(), Cause> {
        if self.sites.insert(p.0, site).is_some() {
            return Err(format!("duplicate XMP property {}", p.0).into());
        }
        if p.3 == Shape::Date
            && let Value::Text(s) = &mut v
        {
            *s = date(s, false);
        }
        self.values.insert(p.0.into(), v);
        Ok(())
    }

    fn element(&mut self, p: &'static Property, n: Node<'_, '_>) -> Result<(), Cause> {
        if n.attributes().len() != 0 {
            return Err(format!("qualified property {}", p.0).into());
        }
        let mut site = Site::Element(n.range());
        let kind = match p.3 {
            Shape::Alt => "Alt",
            Shape::Bag => "Bag",
            Shape::Seq => "Seq",
            _ => return self.add(p, Value::text(text(n)?), site),
        };
        let container = only(n, kind)?;
        if container.attributes().len() != 0 {
            return Err("qualified RDF collection".into());
        }
        let mut items = Vec::new();
        let multilingual = p.3 == Shape::Alt && container.children().filter(Node::is_element).nth(1).is_some();
        for li in container.children().filter(Node::is_element) {
            if !li.has_tag_name((RDF, "li")) {
                return Err("unexpected RDF collection member".into());
            }
            if p.3 == Shape::Alt {
                let lang = li.attribute(LANG).ok_or("missing XMP language")?;
                if li.attributes().len() != 1 {
                    return Err("qualified XMP translation".into());
                }
                if lang != "x-default" {
                    if self.values.insert(format!("{}-{lang}", p.0), Value::text(text(li)?)).is_some() {
                        return Err("duplicate translation".into());
                    }
                    continue;
                }
                if multilingual {
                    site = Site::Default(li.range());
                }
            } else if li.attributes().len() != 0 {
                return Err("qualified list member".into());
            }
            items.push(text(li)?);
        }
        if p.3 == Shape::Alt && items.len() != 1 {
            return Err("expected one x-default translation".into());
        }
        self.add(p, value(&items), site)
    }
}

pub(super) fn project(raw: &[u8]) -> Result<Option<Values>, Cause> {
    let packet = Packet::parse(std::str::from_utf8(raw)?)?;
    Ok((!packet.unknown).then_some(packet.values))
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
        .replace('\r', "&#13;")
        .replace('\n', "&#10;")
        .replace('\t', "&#9;")
}

fn render(p: &Property, items: &[String], site: Option<&Site>) -> Result<String, Cause> {
    if items.is_empty() {
        if matches!(site, Some(Site::Default(_))) {
            return Err("cannot clear a translated XMP field without choosing a language".into());
        }
        return Ok(String::new());
    }
    let array = matches!(p.3, Shape::Bag | Shape::Seq);
    if items.len() != 1 && (!array || matches!(site, Some(Site::Attribute(..)))) {
        return Err(format!("{} requires one value", p.0).into());
    }
    let scalar = if p.3 == Shape::Date { escape(&date(&items[0], true)) } else { escape(&items[0]) };
    if matches!(site, Some(Site::Attribute(..))) {
        return Ok(scalar);
    }
    let content = if p.3 == Shape::Alt {
        let li = format!("<rdf:li xmlns:rdf='{RDF}' xml:lang='x-default'>{scalar}</rdf:li>");
        if matches!(site, Some(Site::Default(_))) {
            return Ok(li);
        }
        format!("<rdf:Alt>{li}</rdf:Alt>")
    } else if array {
        let kind = if p.3 == Shape::Bag { "Bag" } else { "Seq" };
        let entries: String = items.iter().map(|s| format!("<rdf:li>{}</rdf:li>", escape(s))).collect();
        format!("<rdf:{kind}>{entries}</rdf:{kind}>")
    } else {
        scalar
    };
    Ok(format!("<p:{0} xmlns:p='{1}' xmlns:rdf='{RDF}'>{content}</p:{0}>", p.2, p.1))
}

pub(super) fn update(original: Option<&[u8]>, changes: &[(String, Vec<String>)]) -> Result<Option<Vec<u8>>, Cause> {
    if changes.is_empty() {
        return Ok(original.map(<[u8]>::to_vec));
    }
    let empty = format!(
        "<?xpacket begin='\u{feff}' id='W5M0MpCehiHzreSzNTczkc9d'?><x:xmpmeta xmlns:x='adobe:ns:meta/'><rdf:RDF xmlns:rdf='{RDF}'></rdf:RDF></x:xmpmeta><?xpacket end='w'?>"
    );
    let mut xml = std::str::from_utf8(original.unwrap_or(empty.as_bytes()))?.to_owned();
    let packet = Packet::parse(&xml)?;
    let mut expected = packet.values;
    let mut seen = BTreeSet::new();
    let mut edits = Vec::new();
    let mut additions = String::new();
    let mut location = String::new();
    for (key, items) in changes {
        let p = PROPERTIES.iter().find(|p| p.0 == key).ok_or_else(|| format!("unsupported XMP property {key}"))?;
        if !seen.insert(key) {
            return Err(format!("duplicate XMP edit {key}").into());
        }
        if items.is_empty() {
            if expected.remove(key).is_none() {
                continue;
            }
        } else if expected.insert(key.clone(), value(items)) == Some(value(items)) {
            continue;
        }
        let site = packet.sites.get(p.0);
        let replacement = render(p, items, site)?;
        match site {
            Some(Site::Attribute(full, inner)) => edits.push((if items.is_empty() { full } else { inner }.clone(), replacement)),
            Some(Site::Element(r) | Site::Default(r)) => edits.push((r.clone(), replacement)),
            None if p.3 == Shape::Location => location.push_str(&replacement),
            None => additions.push_str(&replacement),
        }
    }
    if !location.is_empty() {
        if let Some(i) = packet.location_end {
            edits.push((i..i, location));
        } else {
            additions.push_str(&format!(
                "<i:LocationCreated xmlns:i='{IPTC}'><rdf:Bag><rdf:li rdf:parseType='Resource'>{location}</rdf:li></rdf:Bag></i:LocationCreated>"
            ));
        }
    }
    if !additions.is_empty() {
        edits.push((packet.rdf_end..packet.rdf_end, format!("<rdf:Description xmlns:rdf='{RDF}' rdf:about=''>{additions}</rdf:Description>")));
    }
    if edits.is_empty() && original.is_none() {
        return Ok(None);
    }
    edits.sort_by_key(|(range, _)| range.start);
    for (range, replacement) in edits.into_iter().rev() {
        xml.replace_range(range, &replacement);
    }
    if Packet::parse(&xml)?.values != expected {
        return Err("XMP property verification failed".into());
    }
    Ok(Some(xml.into_bytes()))
}

#[cfg(test)]
mod tests {
    use super::{DC, RDF, Value, XMP, project, update, value};

    fn doc(body: &str) -> String {
        format!("<r:RDF xmlns:r='{RDF}' xmlns:d='{DC}' xmlns:m='{XMP}'>{body}</r:RDF>")
    }

    #[test]
    fn namespace_aliases_escapes_and_translations_survive() {
        let translation = "<r:li xml:lang='fr'>Plage &amp; mer</r:li>";
        let s = doc(&format!(
            "<r:Description m:Rating='3'><d:title><r:Alt><r:li xml:lang='x-default'>Old</r:li>{translation}</r:Alt></d:title></r:Description>"
        ));
        let changes = [("XMP-dc:Title".into(), vec!["A < B & 'C'\r\n海".into()]), ("XMP-xmp:Rating".into(), vec!["4".into()])];
        let bytes = update(Some(s.as_bytes()), &changes).unwrap().unwrap();
        let xml = std::str::from_utf8(&bytes).unwrap();
        assert!(xml.contains(translation) && xml.contains("m:Rating='4'"));
        let values = project(&bytes).unwrap().unwrap();
        assert_eq!(values["XMP-dc:Title-fr"], Value::text("Plage & mer"));
        assert_eq!(values["XMP-dc:Title"], Value::text("A < B & 'C'\r\n海"));
        assert_eq!(update(Some(&bytes), &changes).unwrap().unwrap(), bytes);
        assert!(update(Some(&bytes), &[("XMP-dc:Title".into(), vec![])]).is_err());
    }

    #[test]
    fn unknown_namespaces_require_a_provider_but_are_opaque_during_edits() {
        let vendor = "<d:title xmlns:d='urn:vendor' a='3'><!--unchanged--><thing/></d:title>";
        let s = doc(&format!("<r:Description m:Rating='4'>{vendor}</r:Description>"));
        assert_eq!(project(s.as_bytes()).unwrap(), None);
        let bytes = update(Some(s.as_bytes()), &[("XMP-xmp:Rating".into(), vec![])]).unwrap().unwrap();
        assert_eq!(bytes, s.replace("m:Rating='4'", "").as_bytes());
        assert_eq!(update(Some(s.as_bytes()), &[]).unwrap().unwrap(), s.as_bytes());
    }

    #[test]
    fn every_profile_destination_round_trips_in_one_packet() {
        let mut edits = Vec::new();
        for &key in super::super::tagform::FIELDS.iter().flat_map(|f| f.xmp) {
            let items = match key {
                "XMP-xmp:CreateDate" => vec!["2026:02:03 12:00:00Z".into()],
                "XMP-dc:Subject" | "XMP-iptcExt:PersonInImage" => vec!["first, one".into(), "last".into()],
                _ => vec![key.to_owned()],
            };
            edits.push((key.to_owned(), items));
        }
        let bytes = update(None, &edits).unwrap().unwrap();
        let values = project(&bytes).unwrap().unwrap();
        for (name, items) in &edits {
            assert_eq!(values[name], value(items));
        }
        let clear: Vec<_> = edits.into_iter().map(|(k, _)| (k, vec![])).collect();
        let cleared = update(Some(&bytes), &clear).unwrap().unwrap();
        assert!(project(&cleared).unwrap().unwrap().is_empty());
        assert_eq!(update(None, &clear).unwrap(), None);
    }

    #[test]
    fn bad_or_ambiguous_data_is_never_absence() {
        let duplicate = doc("<r:Description m:Rating='3'><m:Rating>4</m:Rating></r:Description>");
        for bytes in [b"<broken".as_slice(), b"\xff", duplicate.as_bytes(), b"<!DOCTYPE x [<!ENTITY v 'hi'>]><x>&v;</x>"] {
            assert!(project(bytes).is_err());
            assert!(update(Some(bytes), &[("XMP-xmp:Rating".into(), vec!["5".into()])]).is_err());
        }
        assert!(update(None, &[("XMP-xmp:Rating".into(), vec!["a".into(), "b".into()])]).is_err());
    }
}
