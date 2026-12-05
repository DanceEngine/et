//! PPTX text extraction shared by read tools.
//!
//! Minimal zip + quick-xml implementation:
//! `--- Slide N ---` headers, slide body text with one line per paragraph,
//! and a `Speaker Notes:` section when the slide has notes. Slides are ordered
//! numerically and each slide's notes are matched by slide number.

use std::fmt::Write as _;
use std::io::{Cursor, Read};

use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::Event;
use quick_xml::{Reader, XmlVersion};
use zip::ZipArchive;
use zip::result::ZipError;

/// Cap on the decompressed size of any single XML entry we read.
const MAX_XML_ENTRY_BYTES: u64 = 64 * 1024 * 1024;

/// Extract plain text from PPTX bytes.
pub fn extract_pptx_text_from_bytes(bytes: &[u8]) -> Result<String, String> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| format!("Failed to open PPTX archive: {e}"))?;

    let mut slide_numbers: Vec<u32> = archive
        .file_names()
        .filter_map(|name| {
            name.strip_prefix("ppt/slides/slide")?
                .strip_suffix(".xml")?
                .parse()
                .ok()
        })
        .collect();
    slide_numbers.sort_unstable();

    if slide_numbers.is_empty() {
        return Err("No slides found in PPTX".to_owned());
    }

    let mut all_text = String::new();
    for number in slide_numbers {
        let slide_xml = read_entry(&mut archive, &format!("ppt/slides/slide{number}.xml"))?
            .ok_or_else(|| format!("Failed to read slide {number}"))?;
        let slide_text = extract_drawingml_text(&slide_xml)
            .map_err(|e| format!("Error parsing slide {number}: {e}"))?;

        let notes_text = read_entry(
            &mut archive,
            &format!("ppt/notesSlides/notesSlide{number}.xml"),
        )
        .ok()
        .flatten()
        .and_then(|xml| extract_drawingml_text(&xml).ok());

        if !all_text.is_empty() {
            all_text.push_str("\n\n");
        }
        writeln!(&mut all_text, "--- Slide {number} ---").ok();
        all_text.push_str(&slide_text);
        if let Some(notes) = notes_text.filter(|n| !n.is_empty()) {
            all_text.push_str("\n\nSpeaker Notes:\n");
            all_text.push_str(&notes);
        }
    }

    Ok(all_text)
}

/// Read a zip entry to a string, `Ok(None)` if the entry does not exist.
fn read_entry(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
) -> Result<Option<String>, String> {
    let file = match archive.by_name(name) {
        Ok(file) => file,
        Err(ZipError::FileNotFound) => return Ok(None),
        Err(e) => return Err(format!("Failed to open {name}: {e}")),
    };
    let mut content = String::new();
    file.take(MAX_XML_ENTRY_BYTES)
        .read_to_string(&mut content)
        .map_err(|e| format!("Failed to read {name}: {e}"))?;
    if content.len() as u64 == MAX_XML_ENTRY_BYTES {
        return Err(format!("{name} exceeds the decompressed size limit"));
    }
    Ok(Some(content))
}

/// Extract text from DrawingML: `<a:t>` runs concatenated per paragraph, one line per `<a:p>`.
fn extract_drawingml_text(xml: &str) -> Result<String, String> {
    let mut reader = Reader::from_str(xml);

    let mut text = String::new();
    let mut in_text_run = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) if e.local_name().as_ref() == "t" => in_text_run = true,
            Ok(Event::Text(e)) if in_text_run => {
                let content = e.xml_content(XmlVersion::Implicit1_0);
                text.push_str(&content);
            }
            Ok(Event::GeneralRef(e)) if in_text_run => {
                if let Some(ch) = e.resolve_char_ref().map_err(|e| e.to_string())? {
                    text.push(ch);
                } else {
                    let name: &str = e.as_ref();
                    match resolve_predefined_entity(name) {
                        Some(resolved) => text.push_str(resolved),
                        None => {
                            text.push('&');
                            text.push_str(name);
                            text.push(';');
                        }
                    }
                }
            }
            Ok(Event::End(ref e)) => match e.local_name().as_ref() {
                "t" => in_text_run = false,
                "p" if !text.is_empty() && !text.ends_with('\n') => text.push('\n'),
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(e) => return Err(e.to_string()),
            _ => {}
        }
    }
    Ok(text.trim().to_owned())
}
