//! Descriptive photo metadata beyond EXIF: keywords, captions, titles and places, as written by
//! photo managers and taggers (Lightroom, digiKam, Photo Mechanic, exiftool, AI taggers) into XMP
//! and IPTC. EXIF holds camera data; this is where the words people search for live.
//!
//! - XMP: an RDF/XML packet, in a JPEG APP1 segment, a PNG `iTXt` chunk, or (TIFF, WebP, HEIC…)
//!   somewhere near the start of the file, found by a bounded byte search.
//! - IPTC IIM: binary records in a JPEG APP13 "Photoshop 3.0" resource block (id 0x0404).
//!
//! The output is `[IMAGE:keywords] …`, `[IMAGE:description] …`, `[IMAGE:title] …`,
//! `[IMAGE:headline] …` and `[IMAGE:location] …` parts, each present only when found. XMP and
//! IPTC usually repeat each other; values are merged and de-duplicated.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use quick_xml::events::{BytesStart, Event};
use quick_xml::name::ResolveResult;
use quick_xml::NsReader;

/// How much of a non-JPEG/PNG file to search for an XMP packet.
const XMP_SCAN_LIMIT: u64 = 4 * 1024 * 1024;
/// Largest XMP packet or PNG chunk read into memory.
const MAX_BLOCK: u64 = 4 * 1024 * 1024;
/// Longest keyword list or text value kept (a guard against junk, not a real limit).
const MAX_VALUES: usize = 200;
const MAX_TEXT: usize = 4000;

const NS_DC: &str = "http://purl.org/dc/elements/1.1/";
const NS_RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const NS_PHOTOSHOP: &str = "http://ns.adobe.com/photoshop/1.0/";
const NS_IPTC_CORE: &str = "http://iptc.org/std/Iptc4xmpCore/1.0/xmlns/";

/// The descriptive fields found in a file.
#[derive(Debug, Default, PartialEq)]
pub struct PhotoMeta {
    pub keywords: Vec<String>,
    pub description: Vec<String>,
    pub title: Vec<String>,
    pub headline: Vec<String>,
    /// Sublocation, city, state, country: most specific first.
    pub location: Vec<String>,
}

impl PhotoMeta {
    /// `[IMAGE:…] value` parts for the metadata line.
    pub fn parts(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.keywords.is_empty() {
            out.push(format!("[IMAGE:keywords] {}", self.keywords.join(", ")));
        }
        for d in &self.description {
            out.push(format!("[IMAGE:description] {d}"));
        }
        for t in &self.title {
            out.push(format!("[IMAGE:title] {t}"));
        }
        for h in &self.headline {
            out.push(format!("[IMAGE:headline] {h}"));
        }
        if !self.location.is_empty() {
            out.push(format!("[IMAGE:location] {}", self.location.join(", ")));
        }
        out
    }

    fn merge(&mut self, other: Fields) {
        push_all(&mut self.keywords, other.keywords);
        push_all(&mut self.description, other.description);
        push_all(&mut self.title, other.title);
        push_all(&mut self.headline, other.headline);
        let place = [
            other.sublocation,
            other.city,
            other.state,
            other.country,
        ];
        for p in place.into_iter().flatten() {
            push_all(&mut self.location, vec![p]);
        }
    }
}

/// Adds `values` to `into`, skipping blanks and case-insensitive duplicates.
fn push_all(into: &mut Vec<String>, values: Vec<String>) {
    for v in values {
        let v = clean(&v);
        if v.is_empty() || into.len() >= MAX_VALUES {
            continue;
        }
        if !into.iter().any(|e| e.eq_ignore_ascii_case(&v)) {
            into.push(v);
        }
    }
}

/// One line, whitespace collapsed, bounded length.
fn clean(s: &str) -> String {
    let mut out = String::new();
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
        if out.len() >= MAX_TEXT {
            let mut end = MAX_TEXT;
            while !out.is_char_boundary(end) {
                end -= 1;
            }
            out.truncate(end);
            break;
        }
    }
    out
}

/// Fields from one source (an XMP packet or an IPTC block).
#[derive(Debug, Default)]
struct Fields {
    keywords: Vec<String>,
    description: Vec<String>,
    title: Vec<String>,
    headline: Vec<String>,
    sublocation: Option<String>,
    city: Option<String>,
    state: Option<String>,
    country: Option<String>,
}

/// Reads XMP and IPTC from `path`. Never fails: a file with no readable metadata gives an empty
/// result (EXIF extraction carries on regardless).
pub fn read(path: &Path) -> PhotoMeta {
    let mut meta = PhotoMeta::default();
    let Ok(file) = File::open(path) else {
        return meta;
    };
    let mut r = BufReader::new(file);
    let mut head = [0u8; 8];
    let n = read_up_to(&mut r, &mut head);
    let blocks = if n >= 2 && head[..2] == [0xFF, 0xD8] {
        // Segments start right after the 2-byte SOI marker.
        if r.seek(SeekFrom::Start(2)).is_err() {
            return meta;
        }
        jpeg_blocks(&mut r)
    } else if n == 8 && head == *b"\x89PNG\r\n\x1a\n" {
        png_blocks(&mut r)
    } else {
        scan_for_xmp(&mut r)
    };
    for block in blocks {
        match block {
            Block::Xmp(xml) => meta.merge(parse_xmp(&xml)),
            Block::Iptc(data) => meta.merge(parse_iptc(&data)),
        }
    }
    meta
}

enum Block {
    Xmp(Vec<u8>),
    Iptc(Vec<u8>),
}

fn read_up_to(r: &mut impl Read, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    n
}

fn read_exact_vec(r: &mut impl Read, len: u64) -> Option<Vec<u8>> {
    if len > MAX_BLOCK {
        return None;
    }
    let mut v = vec![0u8; len as usize];
    r.read_exact(&mut v).ok()?;
    Some(v)
}

/// Walks JPEG segments up to the image data (SOS), collecting XMP (APP1) and IPTC (APP13).
fn jpeg_blocks<R: Read + Seek>(r: &mut R) -> Vec<Block> {
    const XMP_SIG: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
    const PS_SIG: &[u8] = b"Photoshop 3.0\0";
    let mut blocks = Vec::new();
    for _ in 0..1000 {
        let mut b = [0u8; 1];
        if r.read_exact(&mut b).is_err() || b[0] != 0xFF {
            break;
        }
        // Skip fill bytes.
        let mut marker = 0xFFu8;
        while marker == 0xFF {
            if r.read_exact(&mut b).is_err() {
                return blocks;
            }
            marker = b[0];
        }
        match marker {
            0xD8 | 0x01 | 0xD0..=0xD7 => continue, // no length
            0xDA | 0xD9 => break,                  // image data / end
            _ => {}
        }
        let mut len = [0u8; 2];
        if r.read_exact(&mut len).is_err() {
            break;
        }
        let len = u16::from_be_bytes(len) as u64;
        if len < 2 {
            break;
        }
        let body_len = len - 2;
        if marker == 0xE1 || marker == 0xED {
            let Some(body) = read_exact_vec(r, body_len) else {
                break;
            };
            if marker == 0xE1 && body.starts_with(XMP_SIG) {
                blocks.push(Block::Xmp(body[XMP_SIG.len()..].to_vec()));
            } else if marker == 0xED && body.starts_with(PS_SIG) {
                if let Some(iptc) = photoshop_iptc(&body[PS_SIG.len()..]) {
                    blocks.push(Block::Iptc(iptc));
                }
            }
        } else if r.seek(SeekFrom::Current(body_len as i64)).is_err() {
            break;
        }
    }
    blocks
}

/// The IPTC-NAA record (resource 0x0404) in a run of Photoshop "8BIM" image resources.
fn photoshop_iptc(mut d: &[u8]) -> Option<Vec<u8>> {
    while d.len() >= 12 && &d[..4] == b"8BIM" {
        let id = u16::from_be_bytes([d[4], d[5]]);
        // Pascal-string name, padded to an even length (length byte included).
        let name_len = d[6] as usize;
        let name_total = (1 + name_len + 1) & !1;
        let at = 6 + name_total;
        if d.len() < at + 4 {
            return None;
        }
        let size = u32::from_be_bytes([d[at], d[at + 1], d[at + 2], d[at + 3]]) as usize;
        let start = at + 4;
        let end = start.checked_add(size)?;
        if end > d.len() {
            return None;
        }
        if id == 0x0404 {
            return Some(d[start..end].to_vec());
        }
        let next = end + (size & 1);
        d = d.get(next..)?;
    }
    None
}

/// Walks PNG chunks, collecting uncompressed XMP from `iTXt` chunks keyed `XML:com.adobe.xmp`.
/// Image data is skipped without reading it.
fn png_blocks<R: Read + Seek>(r: &mut R) -> Vec<Block> {
    let mut blocks = Vec::new();
    for _ in 0..10_000 {
        let mut hdr = [0u8; 8];
        if r.read_exact(&mut hdr).is_err() {
            break;
        }
        let len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let kind = &hdr[4..8];
        if kind == b"IEND" {
            break;
        }
        if kind == b"iTXt" {
            let Some(data) = read_exact_vec(r, len) else {
                break;
            };
            if let Some(xml) = itxt_xmp(&data) {
                blocks.push(Block::Xmp(xml));
            }
            if r.seek(SeekFrom::Current(4)).is_err() {
                break; // CRC
            }
        } else if r.seek(SeekFrom::Current(len as i64 + 4)).is_err() {
            break;
        }
    }
    blocks
}

fn itxt_xmp(data: &[u8]) -> Option<Vec<u8>> {
    const KEY: &[u8] = b"XML:com.adobe.xmp";
    let rest = data.strip_prefix(KEY)?.strip_prefix(&[0])?;
    let (&compressed, rest) = rest.split_first()?;
    if compressed != 0 {
        return None; // rare; would need zlib
    }
    let rest = rest.get(1..)?; // compression method
    let lang_end = rest.iter().position(|&b| b == 0)?;
    let rest = &rest[lang_end + 1..];
    let trans_end = rest.iter().position(|&b| b == 0)?;
    Some(rest[trans_end + 1..].to_vec())
}

/// Searches the start of any other file for an XMP packet.
fn scan_for_xmp<R: Read + Seek>(r: &mut R) -> Vec<Block> {
    let mut buf = Vec::new();
    if r.seek(SeekFrom::Start(0)).is_err() || r.take(XMP_SCAN_LIMIT).read_to_end(&mut buf).is_err()
    {
        return Vec::new();
    }
    const OPEN: &[u8] = b"<x:xmpmeta";
    const CLOSE: &[u8] = b"</x:xmpmeta>";
    let Some(start) = find(&buf, OPEN) else {
        return Vec::new();
    };
    let Some(len) = find(&buf[start..], CLOSE) else {
        return Vec::new();
    };
    vec![Block::Xmp(buf[start..start + len + CLOSE.len()].to_vec())]
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Which field an XMP property feeds.
#[derive(Clone, Copy, PartialEq)]
enum Prop {
    Keywords,
    Description,
    Title,
    Headline,
    Sublocation,
    City,
    State,
    Country,
}

fn prop_for(ns: &str, local: &str) -> Option<Prop> {
    Some(match (ns, local) {
        (NS_DC, "subject") => Prop::Keywords,
        (NS_DC, "description") => Prop::Description,
        (NS_DC, "title") => Prop::Title,
        (NS_PHOTOSHOP, "Headline") => Prop::Headline,
        (NS_PHOTOSHOP, "City") => Prop::City,
        (NS_PHOTOSHOP, "State") => Prop::State,
        (NS_PHOTOSHOP, "Country") => Prop::Country,
        (NS_IPTC_CORE, "Location") => Prop::Sublocation,
        _ => return None,
    })
}

fn add(fields: &mut Fields, prop: Prop, value: String) {
    let value = clean(&value);
    if value.is_empty() {
        return;
    }
    let first = |slot: &mut Option<String>| {
        slot.get_or_insert(value.clone());
    };
    match prop {
        Prop::Keywords => fields.keywords.push(value),
        Prop::Description => fields.description.push(value),
        Prop::Title => fields.title.push(value),
        Prop::Headline => fields.headline.push(value),
        Prop::Sublocation => first(&mut fields.sublocation),
        Prop::City => first(&mut fields.city),
        Prop::State => first(&mut fields.state),
        Prop::Country => first(&mut fields.country),
    }
}

/// Reads the properties we index from an XMP packet. Values come as element text, `rdf:li` items
/// of a Bag/Seq/Alt, or attributes of `rdf:Description` (the short form). A malformed packet
/// gives whatever was read before the error.
fn parse_xmp(xml: &[u8]) -> Fields {
    let mut fields = Fields::default();
    // Strip any trailing NULs/padding and decode leniently.
    let text = String::from_utf8_lossy(xml);
    let mut reader = NsReader::from_str(&text);
    // No trim_text: it trims each piece of text around an entity ("Fish &amp; Chips" would lose
    // its spaces). Values are whitespace-collapsed by `clean` instead.
    // The property currently open, and how deep we are inside it.
    let mut current: Option<(Prop, usize)> = None;
    let mut depth = 0usize;
    let mut text_buf = String::new();
    loop {
        match reader.read_resolved_event() {
            Ok((ns, Event::Start(e))) => {
                depth += 1;
                if current.is_none() {
                    if let ResolveResult::Bound(ns) = &ns {
                        if let Some(p) = prop_for(ns.0, e.local_name().as_ref()) {
                            current = Some((p, depth));
                            text_buf.clear();
                            continue;
                        }
                    }
                    attributes(&reader, &e, &mut fields);
                }
            }
            Ok((ns, Event::Empty(e))) => {
                if current.is_none() {
                    let _ = ns;
                    attributes(&reader, &e, &mut fields);
                }
            }
            Ok((_, Event::Text(t))) => {
                if current.is_some() {
                    text_buf.push_str(&t.xml10_content());
                }
            }
            Ok((_, Event::GeneralRef(r))) => {
                // Entity and character references (&amp;, &#233;) arrive apart from the text.
                if current.is_some() {
                    if let Ok(Some(c)) = r.resolve_char_ref() {
                        text_buf.push(c);
                    } else {
                        let ent = format!("&{};", r.xml10_content());
                        if let Ok(s) = quick_xml::escape::unescape(&ent) {
                            text_buf.push_str(&s);
                        }
                    }
                }
            }
            Ok((_, Event::End(_))) => {
                if let Some((prop, at)) = current {
                    // The end of an rdf:li (one item) or of the property itself.
                    if depth == at + 2 || depth == at {
                        let value = std::mem::take(&mut text_buf);
                        add(&mut fields, prop, value);
                    }
                    if depth == at {
                        current = None;
                    }
                }
                depth = depth.saturating_sub(1);
            }
            Ok((_, Event::Eof)) | Err(_) => break,
            _ => {}
        }
    }
    fields
}

/// Short-form properties: `<rdf:Description photoshop:City="Lisbon" …>`.
fn attributes(reader: &NsReader<&[u8]>, e: &BytesStart, fields: &mut Fields) {
    let (ns, local) = reader.resolver().resolve_element(e.name());
    if !matches!(&ns, ResolveResult::Bound(n) if n.0 == NS_RDF)
        || local.as_ref() != "Description"
    {
        return;
    }
    for attr in e.attributes().flatten() {
        let (ans, alocal) = reader.resolver().resolve_attribute(attr.key);
        let ResolveResult::Bound(ans) = ans else {
            continue;
        };
        if let Some(p) = prop_for(ans.0, alocal.as_ref()) {
            if let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0) {
                add(fields, p, v.into_owned());
            }
        }
    }
}

/// Reads IPTC IIM records: tag marker 0x1C, record, dataset, length (2 bytes, or an extended
/// length), data. Record 1 dataset 90 says whether text is UTF-8; otherwise it's taken as UTF-8
/// when valid, else Latin-1.
fn parse_iptc(mut d: &[u8]) -> Fields {
    let mut fields = Fields::default();
    let mut utf8 = false;
    let mut records: Vec<(u8, u8, &[u8])> = Vec::new();
    while d.len() >= 5 && d[0] == 0x1C {
        let (rec, ds) = (d[1], d[2]);
        let raw_len = u16::from_be_bytes([d[3], d[4]]) as usize;
        let (len, start) = if raw_len & 0x8000 != 0 {
            let n = raw_len & 0x7FFF;
            if n == 0 || n > 4 || d.len() < 5 + n {
                break;
            }
            let mut l = 0usize;
            for &b in &d[5..5 + n] {
                l = (l << 8) | b as usize;
            }
            (l, 5 + n)
        } else {
            (raw_len, 5)
        };
        let Some(data) = d.get(start..start + len) else {
            break;
        };
        if rec == 1 && ds == 90 && data == b"\x1b%G" {
            utf8 = true;
        }
        records.push((rec, ds, data));
        d = &d[start + len..];
    }
    let text = |b: &[u8]| -> String {
        match std::str::from_utf8(b) {
            Ok(s) => s.to_string(),
            Err(_) if utf8 => String::from_utf8_lossy(b).into_owned(),
            Err(_) => b.iter().map(|&c| c as char).collect(),
        }
    };
    for (rec, ds, data) in records {
        if rec != 2 {
            continue;
        }
        let prop = match ds {
            25 => Prop::Keywords,
            120 => Prop::Description,
            5 => Prop::Title,
            105 => Prop::Headline,
            92 => Prop::Sublocation,
            90 => Prop::City,
            95 => Prop::State,
            101 => Prop::Country,
            _ => continue,
        };
        add(&mut fields, prop, text(data));
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const XMP: &str = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
    xmlns:dc="http://purl.org/dc/elements/1.1/"
    xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/"
    xmlns:Iptc4xmpCore="http://iptc.org/std/Iptc4xmpCore/1.0/xmlns/"
    photoshop:City="Lisbon" photoshop:Country="Portugal">
   <dc:subject><rdf:Bag><rdf:li>tram</rdf:li><rdf:li>street</rdf:li><rdf:li>Fish &amp; Chips</rdf:li></rdf:Bag></dc:subject>
   <dc:description><rdf:Alt><rdf:li xml:lang="x-default">A yellow tram climbs a hill.</rdf:li></rdf:Alt></dc:description>
   <dc:title><rdf:Alt><rdf:li xml:lang="x-default">Tram 28</rdf:li></rdf:Alt></dc:title>
   <Iptc4xmpCore:Location>Alfama</Iptc4xmpCore:Location>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;

    fn iptc_record(rec: u8, ds: u8, data: &[u8]) -> Vec<u8> {
        let mut v = vec![0x1C, rec, ds];
        v.extend_from_slice(&(data.len() as u16).to_be_bytes());
        v.extend_from_slice(data);
        v
    }

    fn iptc_block() -> Vec<u8> {
        let mut v = iptc_record(1, 90, b"\x1b%G");
        v.extend(iptc_record(2, 25, b"tram"));
        v.extend(iptc_record(2, 25, "caf\u{e9}".as_bytes()));
        v.extend(iptc_record(2, 120, b"A yellow tram climbs a hill."));
        v.extend(iptc_record(2, 90, b"Lisbon"));
        v
    }

    /// A JPEG with an XMP APP1 and an IPTC APP13 (no image data needed: parsing stops at SOS).
    fn jpeg_with(xmp: &str, iptc: &[u8]) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        let seg = |out: &mut Vec<u8>, marker: u8, body: &[u8]| {
            out.extend_from_slice(&[0xFF, marker]);
            out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(body);
        };
        seg(&mut out, 0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        let mut app1 = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
        app1.extend_from_slice(xmp.as_bytes());
        seg(&mut out, 0xE1, &app1);
        let mut app13 = b"Photoshop 3.0\08BIM\x04\x04\0\0".to_vec();
        app13.extend_from_slice(&(iptc.len() as u32).to_be_bytes());
        app13.extend_from_slice(iptc);
        if iptc.len() % 2 == 1 {
            app13.push(0);
        }
        seg(&mut out, 0xED, &app13);
        out.extend_from_slice(&[0xFF, 0xDA, 0, 2, 0xFF, 0xD9]);
        out
    }

    fn png_with(xmp: &str) -> Vec<u8> {
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let chunk = |out: &mut Vec<u8>, kind: &[u8], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0, 0, 0, 0]); // CRC (not checked)
        };
        chunk(&mut out, b"IHDR", &[0; 13]);
        chunk(&mut out, b"IDAT", &[0; 64]);
        let mut itxt = b"XML:com.adobe.xmp\0\0\0\0\0".to_vec();
        itxt.extend_from_slice(xmp.as_bytes());
        chunk(&mut out, b"iTXt", &itxt);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    fn file(bytes: &[u8], suffix: &str) -> tempfile::NamedTempFile {
        let mut f = tempfile::Builder::new().suffix(suffix).tempfile().unwrap();
        f.write_all(bytes).unwrap();
        f
    }

    #[test]
    fn jpeg_xmp_and_iptc_are_merged_without_duplicates() {
        let f = file(&jpeg_with(XMP, &iptc_block()), ".jpg");
        let m = read(f.path());
        assert_eq!(m.keywords, vec!["tram", "street", "Fish & Chips", "café"]);
        assert_eq!(m.description, vec!["A yellow tram climbs a hill."]);
        assert_eq!(m.title, vec!["Tram 28"]);
        assert_eq!(m.location, vec!["Alfama", "Lisbon", "Portugal"]);
        let parts = m.parts();
        assert_eq!(parts[0], "[IMAGE:keywords] tram, street, Fish & Chips, café");
        assert!(parts.contains(&"[IMAGE:description] A yellow tram climbs a hill.".to_string()));
        assert!(parts.contains(&"[IMAGE:location] Alfama, Lisbon, Portugal".to_string()));
    }

    #[test]
    fn png_xmp_after_the_image_data_is_found() {
        let f = file(&png_with(XMP), ".png");
        let m = read(f.path());
        assert_eq!(m.keywords, vec!["tram", "street", "Fish & Chips"]);
        assert_eq!(m.description, vec!["A yellow tram climbs a hill."]);
    }

    #[test]
    fn other_formats_are_searched_for_a_packet() {
        let mut bytes = b"II*\0 some tiff-ish bytes ".to_vec();
        bytes.extend_from_slice(XMP.as_bytes());
        bytes.extend_from_slice(b" trailing");
        let f = file(&bytes, ".tif");
        assert_eq!(read(f.path()).title, vec!["Tram 28"]);
    }

    #[test]
    fn latin1_iptc_without_a_charset_is_decoded() {
        let mut iptc = iptc_record(2, 25, b"caf\xe9");
        iptc.extend(iptc_record(2, 101, b"Espa\xf1a"));
        let f = file(&jpeg_with("", &iptc), ".jpg");
        let m = read(f.path());
        assert_eq!(m.keywords, vec!["café"]);
        assert_eq!(m.location, vec!["España"]);
    }

    #[test]
    fn junk_and_missing_metadata_give_nothing() {
        for bytes in [
            b"\xFF\xD8\xFF\xE1\x00".to_vec(),         // truncated segment
            b"\x89PNG\r\n\x1a\n\0\0\0\x05".to_vec(),   // truncated chunk
            b"<x:xmpmeta><rdf:RDF".to_vec(),           // unterminated packet
            Vec::new(),
        ] {
            let f = file(&bytes, ".jpg");
            assert_eq!(read(f.path()), PhotoMeta::default());
        }
        assert_eq!(read(Path::new("/no/such/file.jpg")), PhotoMeta::default());
    }

    #[test]
    fn malformed_xmp_keeps_what_was_read() {
        let broken = XMP.replace("</dc:title>", "");
        let f = file(&jpeg_with(&broken, &[]), ".jpg");
        let m = read(f.path());
        assert_eq!(m.keywords, vec!["tram", "street", "Fish & Chips"]);
    }
}
