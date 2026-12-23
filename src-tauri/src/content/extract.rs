//! Plain-text extraction from documents, bounded in size and never trusted to behave.

use std::fs::File;
use std::io::{BufReader, Cursor, Read};
use std::path::Path;

use calamine::{open_workbook_auto_from_rs, Data, Reader as _, Sheets};
use quick_xml::events::Event;
use quick_xml::Reader;
use serde::{Deserialize, Serialize};

/// PDFs and spreadsheets larger than this are not read: their readers need the whole file in
/// memory. The others read just the parts with text, however many pictures come with them.
const MAX_WHOLE_FILE_BYTES: u64 = 40 * 1024 * 1024;
/// At most this many characters of text are kept per document.
pub const MAX_TEXT_CHARS: usize = 200_000;

#[derive(Debug, Serialize, Deserialize)]
pub enum Extracted {
    Text(String),
    /// Format we don't read (e.g. legacy binary .doc) or file too large.
    Unsupported,
    /// The file can't be opened right now, or reading it would download it from the cloud.
    Unreachable,
}

/// True for formats whose text Paperlight can read (the rest are found by name only).
pub fn reads_text(ext: &str) -> bool {
    matches!(
        ext,
        "pdf"
            | "docx"
            | "docm"
            | "dotx"
            | "pptx"
            | "pptm"
            | "ppsx"
            | "odt"
            | "odp"
            | "xlsx"
            | "xlsm"
            | "xlsb"
            | "xls"
            | "ods"
            | "csv"
            | "rtf"
            | "txt"
            | "md"
    )
}

pub fn extract(path: &Path, ext: &str) -> Result<Extracted, String> {
    if !reads_text(ext) {
        return Ok(Extracted::Unsupported);
    }
    let Ok(metadata) = std::fs::metadata(path) else {
        return Ok(Extracted::Unreachable);
    };
    let whole = matches!(ext, "pdf" | "xlsx" | "xlsm" | "xlsb" | "xls" | "ods");
    if whole && metadata.len() > MAX_WHOLE_FILE_BYTES {
        return Ok(Extracted::Unsupported);
    }
    if is_cloud_only(&metadata) || File::open(path).is_err() {
        return Ok(Extracted::Unreachable);
    }
    let mut text = Collector::default();
    match ext {
        "pdf" => pdf(path, &mut text)?,
        "docx" | "docm" | "dotx" => zip_xml(path, &mut text, |n| n == "word/document.xml")?,
        "pptx" | "pptm" | "ppsx" => zip_xml(path, &mut text, |n| {
            n.starts_with("ppt/slides/slide") && n.ends_with(".xml")
        })?,
        "odt" | "odp" => zip_xml(path, &mut text, |n| n == "content.xml")?,
        "xlsx" | "xlsm" | "xlsb" | "xls" | "ods" => spreadsheet(path, &mut text)?,
        "csv" | "txt" | "md" => plain(path, &mut text)?,
        "rtf" => rtf(path, &mut text)?,
        _ => return Ok(Extracted::Unsupported),
    }
    Ok(Extracted::Text(text.finish()))
}

/// True for a file that OneDrive and the like list on disk but keep online: reading it makes
/// Windows download it, which nobody asked for.
#[cfg(windows)]
pub fn is_cloud_only(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_OPEN: u32 = 0x4_0000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
    metadata.file_attributes() & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0
}

#[cfg(not(windows))]
pub fn is_cloud_only(_: &std::fs::Metadata) -> bool {
    false
}

/// Accumulates text with collapsed whitespace, stopping at [`MAX_TEXT_CHARS`].
#[derive(Default)]
struct Collector {
    out: String,
    chars: usize,
    pending_space: bool,
}

impl Collector {
    fn full(&self) -> bool {
        self.chars >= MAX_TEXT_CHARS
    }

    fn push(&mut self, s: &str) {
        for c in s.chars() {
            if self.full() {
                return;
            }
            if c.is_whitespace() || c.is_control() {
                self.pending_space = !self.out.is_empty();
                continue;
            }
            if self.pending_space {
                if self.chars + 2 > MAX_TEXT_CHARS {
                    self.chars = MAX_TEXT_CHARS; // no room for a space and a character
                    return;
                }
                self.out.push(' ');
                self.chars += 1;
                self.pending_space = false;
            }
            self.out.push(c);
            self.chars += 1;
        }
    }

    fn space(&mut self) {
        self.pending_space = !self.out.is_empty();
    }

    fn finish(self) -> String {
        self.out
    }
}

fn pdf(path: &Path, text: &mut Collector) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let pages = pdf_extract::extract_text_from_mem_by_pages(&bytes).map_err(|e| e.to_string())?;
    for page in pages {
        text.push(&page);
        text.space();
        if text.full() {
            break;
        }
    }
    Ok(())
}

/// Reads the XML parts of an Office Open XML / OpenDocument zip that hold the body text.
fn zip_xml(path: &Path, text: &mut Collector, wanted: impl Fn(&str) -> bool) -> Result<(), String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(BufReader::new(file)).map_err(|e| e.to_string())?;
    let mut names: Vec<String> = zip
        .file_names()
        // An entry whose name can't be decoded is not one of the parts we read.
        .filter_map(Result::ok)
        .filter(|n| wanted(n))
        .map(|n| n.into_owned())
        .collect();
    // slide2.xml before slide10.xml
    names.sort_by_key(|n| {
        let digits: String = n.chars().filter(char::is_ascii_digit).collect();
        (digits.parse::<u32>().unwrap_or(0), n.clone())
    });
    for name in names {
        if text.full() {
            break;
        }
        let mut entry = zip.by_name(&name).map_err(|e| e.to_string())?;
        // Guard against zip bombs: never inflate more than 16 MB of XML per part.
        let mut xml = Vec::new();
        (&mut entry)
            .take(16 * 1024 * 1024)
            .read_to_end(&mut xml)
            .map_err(|e| e.to_string())?;
        xml_text(&xml, text)?;
    }
    Ok(())
}

/// Collects character data, adding a space at the end of paragraphs, rows and breaks.
fn xml_text(xml: &[u8], text: &mut Collector) -> Result<(), String> {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    loop {
        if text.full() {
            return Ok(());
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Text(t)) => text.push(&t.into_inner()),
            Ok(Event::CData(t)) => text.push(&t.into_inner()),
            Ok(Event::GeneralRef(r)) => {
                let c = match r.resolve_char_ref() {
                    Ok(Some(c)) => Some(c),
                    _ => match r.into_inner().as_ref() {
                        "amp" => Some('&'),
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "quot" => Some('"'),
                        "apos" => Some('\''),
                        _ => None,
                    },
                };
                if let Some(c) = c {
                    text.push(c.encode_utf8(&mut [0; 4]));
                }
            }
            Ok(Event::End(e)) => {
                if matches!(e.local_name().as_ref(), "p" | "h" | "tr" | "tc" | "br") {
                    text.space();
                }
            }
            Ok(Event::Empty(e)) => {
                if matches!(e.local_name().as_ref(), "br" | "tab" | "s" | "line-break") {
                    text.space();
                }
            }
            Ok(Event::Eof) => return Ok(()),
            Ok(_) => {}
            Err(e) => return Err(e.to_string()),
        }
        buf.clear();
    }
}

/// A zip-based spreadsheet is not read when its parts would unpack to more than this in total.
const MAX_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;

/// What a zip says all its entries unpack to, or `None` if `bytes` is not a zip.
fn zip_unpacked_size(bytes: &[u8]) -> Option<u64> {
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).ok()?;
    let mut total = 0u64;
    for i in 0..zip.len() {
        if let Ok(entry) = zip.by_index_raw(i) {
            total = total.saturating_add(entry.size());
        }
    }
    Some(total)
}

fn spreadsheet(path: &Path, text: &mut Collector) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    // xlsx, xlsm, xlsb and ods are zips, and the reader below loads whole sheets into memory.
    // A small file built to unpack to gigabytes (a "zip bomb") would exhaust it, which ends
    // the process and can't be caught, so such a file is refused before it is opened.
    if zip_unpacked_size(&bytes).is_some_and(|size| size > MAX_UNPACKED_BYTES) {
        return Err("this spreadsheet unpacks to more than Paperlight reads".into());
    }
    let mut book = open_workbook_auto_from_rs(Cursor::new(bytes)).map_err(|e| e.to_string())?;
    for name in book.sheet_names() {
        if text.full() {
            break;
        }
        text.push(&name);
        text.space();
        // The common formats are read cell by cell. A whole sheet at once would take memory for
        // every empty cell up to the last one, and that may be a stray one far away.
        macro_rules! cell_by_cell {
            ($book:expr) => {
                if let Ok(mut cells) = $book.worksheet_cells_reader(&name) {
                    while let (false, Ok(Some(cell))) = (text.full(), cells.next_cell()) {
                        push_cell(&Data::from(cell.get_value().clone()), text);
                    }
                }
            };
        }
        match &mut book {
            Sheets::Xlsx(book) => cell_by_cell!(book),
            Sheets::Xlsb(book) => cell_by_cell!(book),
            _ => {
                if let Ok(range) = book.worksheet_range(&name) {
                    for cell in range.rows().flatten() {
                        if text.full() {
                            break;
                        }
                        push_cell(cell, text);
                    }
                }
            }
        }
    }
    Ok(())
}

fn push_cell(cell: &Data, text: &mut Collector) {
    let value = cell.to_string();
    if !value.is_empty() {
        text.push(&value);
        text.space();
    }
}

fn plain(path: &Path, text: &mut Collector) -> Result<(), String> {
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(|e| e.to_string())?
        .take((MAX_TEXT_CHARS * 4) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    text.push(&decode(&bytes));
    Ok(())
}

/// Plain text in whatever encoding it was saved: UTF-8, UTF-16 with its byte-order mark
/// (Notepad, Excel's "Unicode Text"), or else the Windows encoding older programs use.
fn decode(bytes: &[u8]) -> String {
    let utf16 = |bytes: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|b| unit(*b)).collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => return utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => return utf16(rest, u16::from_be_bytes),
        _ => {}
    }
    // A damaged byte, or a last character cut in two by the size limit, doesn't make a file any
    // less UTF-8: other encodings hardly ever form a valid UTF-8 character by accident.
    let (mut valid, mut invalid) = (0, 0);
    for chunk in bytes.utf8_chunks() {
        valid += chunk.valid().chars().filter(|c| !c.is_ascii()).count();
        invalid += usize::from(!chunk.invalid().is_empty());
    }
    if invalid == 0 || valid > invalid {
        bytes.utf8_chunks().map(|chunk| chunk.valid()).collect()
    } else {
        bytes.iter().map(|b| cp1252(*b)).collect()
    }
}

/// A character of Windows-1252: Latin-1, but with quotes, dashes and the like at 0x80–0x9F.
fn cp1252(byte: u8) -> char {
    const FROM_80: [char; 32] = [
        '€', ' ', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', ' ', 'Ž', ' ', ' ', '‘',
        '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', ' ', 'ž', 'Ÿ',
    ];
    match byte {
        0x80..=0x9F => FROM_80[usize::from(byte - 0x80)],
        _ => char::from(byte),
    }
}

/// Turns collected UTF-16 units into text; a character may take two of them.
fn flush_units(units: &mut Vec<u16>, text: &mut String) {
    if !units.is_empty() {
        text.push_str(&String::from_utf16_lossy(units));
        units.clear();
    }
}

/// Minimal RTF reader: drops control words and destination groups, keeps visible text.
fn rtf(path: &Path, text: &mut Collector) -> Result<(), String> {
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(|e| e.to_string())?
        .take(8 * 1024 * 1024)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let mut depth_skip: Option<usize> = None; // group depth at which an ignored destination began
    let mut depth = 0usize;
    let mut i = 0;
    let mut plain = String::new();
    // \uN is a UTF-16 unit, followed by `fallback` characters for readers that don't know it.
    let mut units: Vec<u16> = Vec::new();
    let mut fallback = 1usize;
    let mut outer_fallbacks: Vec<usize> = Vec::new(); // \ucN holds until its group ends
    let mut to_skip = 0usize;
    while i < bytes.len() && !text.full() {
        match bytes[i] {
            b'{' => {
                depth += 1;
                outer_fallbacks.push(fallback);
                to_skip = 0;
                if bytes.get(i + 1..i + 3) == Some(b"\\*") && depth_skip.is_none() {
                    depth_skip = Some(depth);
                }
                i += 1;
            }
            b'}' => {
                if depth_skip == Some(depth) {
                    depth_skip = None;
                }
                depth = depth.saturating_sub(1);
                fallback = outer_fallbacks.pop().unwrap_or(1);
                to_skip = 0;
                i += 1;
            }
            b'\\' => {
                i += 1;
                match bytes.get(i) {
                    Some(b'\'') => {
                        // \'hh — a cp1252 byte
                        let hex = bytes
                            .get(i + 1..i + 3)
                            .and_then(|h| std::str::from_utf8(h).ok());
                        if let Some(b) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                            if to_skip > 0 {
                                to_skip -= 1;
                            } else if depth_skip.is_none() {
                                flush_units(&mut units, &mut plain);
                                plain.push(cp1252(b));
                            }
                        }
                        i += 3;
                    }
                    Some(c) if c.is_ascii_alphabetic() => {
                        let start = i;
                        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                            i += 1;
                        }
                        let word = &bytes[start..i];
                        let number = i;
                        if bytes.get(i) == Some(&b'-') {
                            i += 1;
                        }
                        while i < bytes.len() && bytes[i].is_ascii_digit() {
                            i += 1;
                        }
                        let number = std::str::from_utf8(&bytes[number..i])
                            .ok()
                            .and_then(|n| n.parse::<i32>().ok());
                        match (word, number) {
                            (b"u", Some(unit)) => {
                                if depth_skip.is_none() {
                                    units.push(unit as u16); // written as a signed number
                                }
                                to_skip = fallback;
                            }
                            (b"uc", Some(n)) => fallback = usize::try_from(n).unwrap_or(1),
                            _ => {}
                        }
                        if i < bytes.len() && bytes[i] == b' ' {
                            i += 1;
                        }
                        if matches!(
                            word,
                            b"fonttbl" | b"colortbl" | b"stylesheet" | b"info" | b"pict"
                        ) && depth_skip.is_none()
                        {
                            depth_skip = Some(depth);
                        }
                        if matches!(word, b"par" | b"line" | b"tab" | b"cell" | b"row") {
                            flush_units(&mut units, &mut plain);
                            plain.push(' ');
                        }
                    }
                    Some(&c) => {
                        if to_skip > 0 {
                            to_skip -= 1;
                        } else if depth_skip.is_none() && matches!(c, b'\\' | b'{' | b'}') {
                            flush_units(&mut units, &mut plain);
                            plain.push(c as char);
                        }
                        i += 1;
                    }
                    None => break,
                }
            }
            b'\r' | b'\n' => i += 1,
            c => {
                if to_skip > 0 {
                    to_skip -= 1;
                } else if depth_skip.is_none() {
                    flush_units(&mut units, &mut plain);
                    plain.push(cp1252(c));
                }
                i += 1;
            }
        }
        if plain.len() > 4096 {
            text.push(&plain);
            plain.clear();
        }
    }
    flush_units(&mut units, &mut plain);
    text.push(&plain);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_zip(path: &Path, parts: &[(&str, &str)]) {
        let file = File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        for (name, body) in parts {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    fn text_of(path: &Path, ext: &str) -> String {
        match extract(path, ext).unwrap() {
            Extracted::Text(t) => t,
            other => panic!("no text: {other:?}"),
        }
    }

    #[test]
    fn reads_docx_paragraphs_and_entities() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.docx");
        write_zip(
            &p,
            &[(
                "word/document.xml",
                r#"<w:document xmlns:w="w"><w:body><w:p><w:r><w:t>Quarterly</w:t></w:r><w:r><w:t xml:space="preserve"> report</w:t></w:r></w:p><w:p><w:r><w:t>R&amp;D budget</w:t></w:r></w:p></w:body></w:document>"#,
            )],
        );
        assert_eq!(text_of(&p, "docx"), "Quarterly report R&D budget");
    }

    #[test]
    fn reads_pptx_slides_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.pptx");
        let slide = |t: &str| {
            format!(
                r#"<p:sld xmlns:a="a" xmlns:p="p"><a:p><a:r><a:t>{t}</a:t></a:r></a:p></p:sld>"#
            )
        };
        write_zip(
            &p,
            &[
                ("ppt/slides/slide10.xml", &slide("ten")),
                ("ppt/slides/slide2.xml", &slide("two")),
                ("ppt/slideLayouts/slideLayout1.xml", &slide("layout")),
            ],
        );
        assert_eq!(text_of(&p, "pptx"), "two ten");
    }

    #[test]
    fn reads_rtf_text_only() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.rtf");
        std::fs::write(
            &p,
            r"{\rtf1\ansi{\fonttbl{\f0 Arial;}}{\*\generator Word;}\f0 Hello \b world\b0\par Caf\'e9}",
        )
        .unwrap();
        assert_eq!(text_of(&p, "rtf"), "Hello world Café");
    }

    #[test]
    fn reads_rtf_in_other_scripts() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.rtf");
        for (body, expected) in [
            (
                r"{\rtf1\uc1 \u1055?\u1088?\u1080? \'93quoted\'94 \u-10179?\u-8704?!}",
                "При “quoted” \u{1F600}!",
            ),
            (r"{\rtf1 2019\u8211-2020}", "2019–2020"),
            (r"{\rtf1 {\uc2\u20013\'d6\'d0}\u233?x}", "中éx"),
            (r"{\rtf1 {\u8220}text\u233\{s}", "“textés"),
        ] {
            std::fs::write(&p, body).unwrap();
            assert_eq!(text_of(&p, "rtf"), expected);
        }
    }

    #[test]
    fn reads_plain_text_in_any_common_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.csv");
        let mut le = vec![0xFF, 0xFE];
        le.extend("Café total".encode_utf16().flat_map(u16::to_le_bytes));
        let mut be = vec![0xFE, 0xFF];
        be.extend("Café total".encode_utf16().flat_map(u16::to_be_bytes));
        for bytes in [le, be, "Café total".into(), b"Caf\xE9 total".to_vec()] {
            std::fs::write(&p, bytes).unwrap();
            assert_eq!(text_of(&p, "csv"), "Café total");
        }
        assert_eq!(decode(b"price: 5 \x80"), "price: 5 €");
        assert_eq!(decode(b"at the Caf\xE9"), "at the Café");
        // One damaged byte, and a last character cut in two.
        assert_eq!(decode(b"\xC3\xA9t\xC3\xA9 \xA0\xC3\xA0 \xC3"), "été à ");
    }

    #[test]
    fn a_stray_cell_far_away_costs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.xlsx");
        let rel = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
        let main = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
        write_zip(
            &p,
            &[
                (
                    "_rels/.rels",
                    &format!(
                        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{rel}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
                    ),
                ),
                (
                    "xl/workbook.xml",
                    &format!(
                        r#"<workbook xmlns="{main}" xmlns:r="{rel}"><sheets><sheet name="Budget" sheetId="1" r:id="rId1"/></sheets></workbook>"#
                    ),
                ),
                (
                    "xl/_rels/workbook.xml.rels",
                    &format!(
                        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{rel}/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#
                    ),
                ),
                (
                    "xl/worksheets/sheet1.xml",
                    &format!(
                        r#"<worksheet xmlns="{main}"><sheetData><row r="1"><c r="A1"><v>42.5</v></c></row><row r="1048576"><c r="XFD1048576" t="inlineStr"><is><t>stray</t></is></c></row></sheetData></worksheet>"#
                    ),
                ),
            ],
        );
        assert_eq!(text_of(&p, "xlsx"), "Budget 42.5 stray");
    }

    #[test]
    fn pictures_do_not_keep_a_presentation_from_being_read() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.pptx");
        let mut zip = zip::ZipWriter::new(File::create(&p).unwrap());
        let stored = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file("ppt/media/image1.png", stored).unwrap();
        let picture = vec![0; MAX_WHOLE_FILE_BYTES as usize + 1];
        zip.write_all(&picture).unwrap();
        zip.start_file("ppt/slides/slide1.xml", stored).unwrap();
        zip.write_all(b"<p><t>Roadmap</t></p>").unwrap();
        zip.finish().unwrap();
        assert_eq!(text_of(&p, "pptx"), "Roadmap");
    }

    #[test]
    fn caps_text_and_skips_legacy_formats() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("big.csv");
        std::fs::write(&p, "word ".repeat(60_000)).unwrap();
        let capped = text_of(&p, "csv").chars().count();
        assert!(capped <= MAX_TEXT_CHARS && capped > MAX_TEXT_CHARS - 10);
        let legacy = dir.path().join("old.doc");
        std::fs::write(&legacy, b"\xD0\xCF\x11\xE0").unwrap();
        assert!(matches!(
            extract(&legacy, "doc").unwrap(),
            Extracted::Unsupported
        ));
    }

    #[test]
    fn sees_how_large_a_zip_unpacks() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sheet.xlsx");
        // Three megabytes of the same letter shrink to a few kilobytes on disk.
        write_zip(&p, &[("xl/worksheets/sheet1.xml", &"a".repeat(3_000_000))]);
        let bytes = std::fs::read(&p).unwrap();
        assert!(bytes.len() < 100_000);
        assert_eq!(zip_unpacked_size(&bytes), Some(3_000_000));
        assert_eq!(zip_unpacked_size(b"not a zip"), None);
    }

    #[test]
    fn broken_files_are_errors_not_panics() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("broken.docx");
        std::fs::write(&p, b"not a zip").unwrap();
        assert!(extract(&p, "docx").is_err());
        let pdf = dir.path().join("broken.pdf");
        std::fs::write(&pdf, b"%PDF-1.4 garbage").unwrap();
        assert!(extract(&pdf, "pdf").is_err());
    }
}
