use super::{ImageRef, LINE_END, Section, chunk_with_header};
use crate::error;
use quick_xml::{Reader, events::Event};
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::Read,
};
use zip::ZipArchive;

#[derive(Default)]
struct Element {
    name: String,
    attrs: HashMap<String, String>,
    text: String,
    children: Vec<Element>,
}

impl Element {
    fn attr(&self, key: &str) -> &str {
        self.attrs.get(key).map(String::as_str).unwrap_or_default()
    }

    fn children<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Self> {
        self.children.iter().filter(move |item| item.name == name)
    }

    fn child(&self, name: &str) -> Option<&Self> {
        self.children.iter().find(|item| item.name == name)
    }

    fn walk(&self, visit: &mut impl FnMut(&Self)) {
        visit(self);
        for child in &self.children {
            child.walk(visit);
        }
    }

    fn text_runs(&self) -> String {
        let mut text = String::new();
        self.walk(&mut |element| match element.name.as_str() {
            "t" => text.push_str(&element.text),
            "tab" => text.push('\t'),
            "br" | "cr" => text.push_str(LINE_END),
            _ => {}
        });
        text
    }

    fn markers(
        &self,
        valid: &HashMap<String, String>,
        images: &mut Vec<ImageRef>,
        inline: bool,
        output: &mut String,
    ) {
        let mut description = None;
        self.walk(&mut |element| {
            if description.is_none() && matches!(element.name.as_str(), "docPr" | "cNvPr") {
                description = Some(element.attr("descr").to_owned());
            }
        });
        self.walk(&mut |element| {
            if element.name != "blip" {
                return;
            }
            let Some(path) = valid.get(element.attr("embed")) else {
                return;
            };
            images.push(ImageRef::Office(path.clone()));
            let index = images.len();
            if let Some(description) = description
                .as_ref()
                .filter(|description| !description.trim().is_empty())
            {
                output.push_str(&format!("[image {index}: {description}]"));
            } else {
                output.push_str(&format!("[image {index}]"));
            }
            if !inline {
                output.push_str(LINE_END);
            }
        });
    }

    fn append_word(
        &self,
        valid: &HashMap<String, String>,
        images: &mut Vec<ImageRef>,
        text: &mut String,
    ) {
        match self.name.as_str() {
            "drawing" => self.markers(valid, images, true, text),
            "t" => text.push_str(&self.text),
            "tab" => text.push('\t'),
            "br" | "cr" => text.push_str(LINE_END),
            _ => {
                for child in &self.children {
                    child.append_word(valid, images, text);
                }
            }
        }
    }
}

struct Package {
    archive: ZipArchive<File>,
    remaining: u64,
}

impl Package {
    fn part(&mut self, name: &str) -> Result<Element, String> {
        self.optional_part(name)?
            .ok_or_else(|| format!("Missing Office part: {name}."))
    }

    fn optional_part(&mut self, name: &str) -> Result<Option<Element>, String> {
        let part = match self.archive.by_name(name) {
            Ok(part) => part,
            Err(zip::result::ZipError::FileNotFound) => return Ok(None),
            Err(failure) => return Err(error(failure)),
        };
        let limit = self.remaining.min(16 * 1024 * 1024);
        if part.size() > limit {
            return Err("Office document exceeds the XML size limit.".into());
        }
        let mut bytes = Vec::new();
        part.take(limit + 1)
            .read_to_end(&mut bytes)
            .map_err(error)?;
        if bytes.len() as u64 > limit {
            return Err("Office document exceeds the XML size limit.".into());
        }
        self.remaining -= bytes.len() as u64;
        parse_xml(&bytes).map(Some)
    }

    fn relationships(&mut self, part: &str) -> Result<Vec<(String, String, String)>, String> {
        let (directory, file) = part.rsplit_once('/').unwrap_or(("", part));
        let prefix = if directory.is_empty() { "" } else { "/" };
        let Some(root) = self.optional_part(&format!("{directory}{prefix}_rels/{file}.rels"))?
        else {
            return Ok(Vec::new());
        };
        root.children("Relationship")
            .filter(|link| link.attr("TargetMode") != "External")
            .map(|link| {
                Ok((
                    link.attr("Id").into(),
                    link.attr("Type").into(),
                    resolve(directory, link.attr("Target"))?,
                ))
            })
            .collect()
    }

    fn images(&mut self, links: &[(String, String, String)]) -> HashMap<String, String> {
        links
            .iter()
            .filter(|(_, kind, part)| {
                kind.ends_with("/image") && self.archive.index_for_name(part).is_some()
            })
            .map(|(id, _, part)| (id.clone(), part.clone()))
            .collect()
    }
}

fn resolve(directory: &str, target: &str) -> Result<String, String> {
    let mut parts: Vec<&str> = if target.starts_with('/') || directory.is_empty() {
        Vec::new()
    } else {
        directory.split('/').collect()
    };
    for part in target.trim_start_matches('/').split('/') {
        match part {
            "" | "." => {}
            ".." if parts.pop().is_none() => {
                return Err("Office relationship escapes the archive.".into());
            }
            ".." => {}
            part => parts.push(part),
        }
    }
    Ok(parts.join("/"))
}

fn parse_xml(bytes: &[u8]) -> Result<Element, String> {
    let mut reader = Reader::from_reader(bytes);
    reader.config_mut().expand_empty_elements = true;
    let mut stack = vec![Element::default()];
    loop {
        match reader.read_event().map_err(error)? {
            Event::Start(tag) => {
                if stack.len() == 129 {
                    return Err("Office XML exceeds the nesting limit.".into());
                }
                let mut item = Element {
                    name: reader
                        .decoder()
                        .decode(tag.local_name().as_ref())
                        .map_err(error)?
                        .into(),
                    ..Element::default()
                };
                for attr in tag.attributes() {
                    let attr = attr.map_err(error)?;
                    let key = reader
                        .decoder()
                        .decode(attr.key.local_name().as_ref())
                        .map_err(error)?
                        .into_owned();
                    let value = attr
                        .decode_and_unescape_value(reader.decoder())
                        .map_err(error)?
                        .into_owned();
                    if !item.attrs.contains_key(&key) || attr.key.as_ref().contains(&b':') {
                        item.attrs.insert(key, value);
                    }
                }
                stack.push(item);
            }
            Event::End(_) => {
                let item = stack.pop().ok_or("Invalid Office XML.")?;
                stack
                    .last_mut()
                    .ok_or("Invalid Office XML.")?
                    .children
                    .push(item);
            }
            Event::Text(text) => stack
                .last_mut()
                .unwrap()
                .text
                .push_str(&text.xml_content().map_err(error)?),
            Event::CData(text) => stack
                .last_mut()
                .unwrap()
                .text
                .push_str(&text.decode().map_err(error)?),
            Event::GeneralRef(entity) => {
                let decoded = entity.decode().map_err(error)?;
                let ch = match decoded.as_ref() {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "apos" => '\'',
                    "quot" => '"',
                    _ => entity
                        .resolve_char_ref()
                        .map_err(error)?
                        .ok_or("Unsupported Office XML entity.")?,
                };
                stack.last_mut().unwrap().text.push(ch);
            }
            Event::DocType(_) => {
                return Err("DTD declarations are not supported in Office XML.".into());
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if stack.len() != 1 || stack[0].children.len() != 1 {
        return Err("Invalid Office XML.".into());
    }
    Ok(stack.pop().unwrap().children.pop().unwrap())
}

pub(super) fn parse(file: File, extension: &str) -> Result<Vec<Section>, String> {
    let mut package = Package {
        archive: ZipArchive::new(file).map_err(error)?,
        remaining: 128 * 1024 * 1024,
    };
    match extension {
        "docx" => word(&mut package),
        "pptx" => presentation(&mut package),
        "xlsx" => workbook(&mut package),
        _ => unreachable!(),
    }
}

fn word(package: &mut Package) -> Result<Vec<Section>, String> {
    const MAIN: &str = "word/document.xml";
    let root = package.part(MAIN)?;
    let links = package.relationships(MAIN)?;
    let valid = package.images(&links);
    let body = root.child("body").ok_or("Missing Word document body.")?;
    let mut sections = Vec::new();
    let mut heading = "Document".to_owned();
    let mut text = String::new();
    let mut images = Vec::new();
    for item in &body.children {
        match item.name.as_str() {
            "p" => {
                let style = item
                    .child("pPr")
                    .and_then(|p| p.child("pStyle"))
                    .map(|p| p.attr("val"))
                    .unwrap_or_default();
                if ["Heading1", "Heading2", "Heading3"]
                    .iter()
                    .any(|name| style.eq_ignore_ascii_case(name))
                {
                    if !text.is_empty() {
                        sections.push(Section::new(
                            heading,
                            std::mem::take(&mut text),
                            std::mem::take(&mut images),
                        ));
                    }
                    heading = item.text_runs();
                }
                item.append_word(&valid, &mut images, &mut text);
                text.push_str(LINE_END);
            }
            "tbl" => {
                for row in item.children("tr") {
                    for (index, cell) in row.children("tc").enumerate() {
                        if index != 0 {
                            text.push('\t');
                        }
                        cell.append_word(&valid, &mut images, &mut text);
                    }
                    text.push_str(LINE_END);
                }
            }
            _ => {}
        }
    }
    for (kind, label) in [
        ("/header", "Header"),
        ("/footer", "Footer"),
        ("/footnotes", "Footnotes"),
    ] {
        for (_, _, part) in links.iter().filter(|(_, name, _)| name.ends_with(kind)) {
            let item = package.part(part)?;
            text.push_str(&format!("{label}: {}{LINE_END}", item.text_runs()));
        }
    }
    if !text.is_empty() || sections.is_empty() {
        sections.push(Section::new(heading, text, images));
    }
    Ok(sections)
}

fn presentation(package: &mut Package) -> Result<Vec<Section>, String> {
    const MAIN: &str = "ppt/presentation.xml";
    let root = package.part(MAIN)?;
    let links = package.relationships(MAIN)?;
    let slides = root.child("sldIdLst").ok_or("Missing slide list.")?;
    let mut sections = Vec::new();
    for item in slides.children("sldId") {
        let (_, _, part) = links
            .iter()
            .find(|(id, kind, _)| kind.ends_with("/slide") && id == item.attr("id"))
            .ok_or("Missing slide relationship.")?;
        let slide = package.part(part)?;
        let slide_links = package.relationships(part)?;
        let valid = package.images(&slide_links);
        let mut text = String::new();
        let mut images = Vec::new();
        let mut title = None;
        let mut first_shape = None;
        if let Some(tree) = slide.child("cSld").and_then(|data| data.child("spTree")) {
            tree.walk(&mut |shape| {
                if shape.name == "sp" {
                    let heading = shape
                        .child("txBody")
                        .map(Element::text_runs)
                        .unwrap_or_default();
                    first_shape.get_or_insert_with(|| heading.clone());
                    if shape
                        .child("nvSpPr")
                        .and_then(|n| n.child("nvPr"))
                        .and_then(|n| n.child("ph"))
                        .is_some_and(|n| matches!(n.attr("type"), "title" | "ctrTitle"))
                    {
                        title.get_or_insert(heading);
                    }
                }
                if matches!(shape.name.as_str(), "sp" | "graphicFrame" | "pic") {
                    shape.walk(&mut |paragraph| {
                        if paragraph.name == "p" {
                            text.push_str(&paragraph.text_runs());
                            text.push_str(LINE_END);
                        }
                    });
                    shape.markers(&valid, &mut images, false, &mut text);
                }
            });
        }
        if let Some((_, _, notes)) = slide_links
            .iter()
            .find(|(_, kind, _)| kind.ends_with("/notesSlide"))
        {
            text.push_str(&format!(
                "Notes: {}{LINE_END}",
                package.part(notes)?.text_runs()
            ));
        }
        let heading = title
            .or(first_shape)
            .filter(|heading| !heading.trim().is_empty())
            .unwrap_or_else(|| format!("Slide {}", sections.len() + 1));
        sections.push(Section::new(heading, text, images));
    }
    Ok(sections)
}

fn workbook(package: &mut Package) -> Result<Vec<Section>, String> {
    const MAIN: &str = "xl/workbook.xml";
    let root = package.part(MAIN)?;
    let links = package.relationships(MAIN)?;
    let shared: Vec<_> = match links
        .iter()
        .find(|(_, kind, _)| kind.ends_with("/sharedStrings"))
    {
        Some((_, _, part)) => package
            .part(part)?
            .children("si")
            .map(Element::text_runs)
            .collect(),
        None => Vec::new(),
    };
    let formats: Vec<_> = match links.iter().find(|(_, kind, _)| kind.ends_with("/styles")) {
        Some((_, _, part)) => package
            .part(part)?
            .child("cellXfs")
            .into_iter()
            .flat_map(|element| element.children("xf"))
            .map(|format| format.attr("numFmtId").parse::<u32>().unwrap_or_default())
            .collect(),
        None => Vec::new(),
    };
    let date1904 = root
        .child("workbookPr")
        .is_some_and(|props| matches!(props.attr("date1904"), "1" | "true"));
    let sheets = root.child("sheets").ok_or("Missing workbook sheets.")?;
    let mut sections = Vec::new();
    for item in sheets.children("sheet") {
        let Some((_, _, part)) = links
            .iter()
            .find(|(id, kind, _)| kind.ends_with("/worksheet") && id == item.attr("id"))
        else {
            continue;
        };
        let sheet = package.part(part)?;
        let mut anchors = BTreeMap::<u32, Vec<_>>::new();
        for (_, kind, drawing) in package.relationships(part)? {
            if !kind.ends_with("/drawing") {
                continue;
            }
            let drawing_links = package.relationships(&drawing)?;
            let valid = std::sync::Arc::new(package.images(&drawing_links));
            for anchor in package.part(&drawing)?.children {
                let index = anchor
                    .child("from")
                    .and_then(|from| from.child("row"))
                    .and_then(|row| row.text.parse::<u32>().ok())
                    .and_then(|row| row.checked_add(1))
                    .unwrap_or(u32::MAX);
                anchors
                    .entry(index)
                    .or_default()
                    .push((anchor, valid.clone()));
            }
        }
        let mut rows = Vec::new();
        let mut images = Vec::new();
        let mut last_row = 0u32;
        let mut expanded = 0;
        for row in sheet
            .child("sheetData")
            .into_iter()
            .flat_map(|data| data.children("row"))
        {
            let index = row
                .attr("r")
                .parse::<u32>()
                .unwrap_or_else(|_| last_row.saturating_add(1));
            last_row = index;
            while anchors
                .first_key_value()
                .is_some_and(|(&key, _)| key < index)
            {
                let mut text = String::new();
                for (anchor, valid) in anchors.pop_first().unwrap().1 {
                    anchor.markers(&valid, &mut images, true, &mut text);
                }
                if !text.is_empty() {
                    rows.push(text);
                }
            }
            let mut cells = Vec::new();
            for cell in row.children("c") {
                let column = cell
                    .attr("r")
                    .bytes()
                    .take_while(u8::is_ascii_uppercase)
                    .try_fold(0usize, |index, ch| {
                        index
                            .checked_mul(26)?
                            .checked_add(usize::from(ch - b'A' + 1))
                            .filter(|n| *n <= 16_384)
                    })
                    .ok_or("Invalid workbook column.")?;
                if let Some(column) = column.checked_sub(1)
                    && column > cells.len()
                {
                    cells.resize(column, String::new());
                }
                let raw = cell
                    .child("v")
                    .map(|value| value.text.as_str())
                    .unwrap_or_default();
                let value = match cell.attr("t") {
                    "s" => raw
                        .parse::<usize>()
                        .ok()
                        .and_then(|index| shared.get(index))
                        .cloned()
                        .unwrap_or_else(|| raw.into()),
                    "inlineStr" => cell.text_runs(),
                    _ => cell
                        .attr("s")
                        .parse::<usize>()
                        .ok()
                        .and_then(|index| formats.get(index))
                        .filter(|format| (14..=22).contains(*format))
                        .and_then(|_| excel_date(raw, date1904))
                        .unwrap_or_else(|| raw.into()),
                };
                cells.push(value);
            }
            let mut row = cells.join("\t");
            if let Some(pictures) = anchors.remove(&index) {
                for (anchor, valid) in pictures {
                    row.push('\t');
                    anchor.markers(&valid, &mut images, true, &mut row);
                }
            }
            expanded += row.len() + 1;
            if expanded > 32 * 1024 * 1024 {
                return Err("Worksheet exceeds the text size limit.".into());
            }
            rows.push(row);
        }
        let name = item.attr("name");
        let header = rows.first().cloned().unwrap_or_default();
        let heading = if header.trim().is_empty() {
            name.into()
        } else {
            format!("{name}: {header}")
        };
        for (_, pictures) in anchors {
            for (anchor, valid) in pictures {
                let mut text = String::new();
                anchor.markers(&valid, &mut images, false, &mut text);
                if !text.is_empty() {
                    rows.push(text.trim_end_matches(['\r', '\n']).into());
                }
            }
        }
        let text = rows.join("\n");
        sections.push(Section {
            heading,
            length: super::units(&text),
            chunks: chunk_with_header(&text, &header),
            images,
        });
    }
    Ok(sections)
}

fn excel_date(value: &str, date1904: bool) -> Option<String> {
    let date = value.parse::<f64>().ok()?;
    let offset = if date1904 {
        1462.0
    } else if date < 60.0 {
        1.0
    } else {
        0.0
    };
    let date = date + offset;
    if !(-657_435.0..2_958_466.0).contains(&date) {
        return None;
    }
    let date = if date < 0.0 {
        date.trunc() - date.fract()
    } else {
        date
    };
    let seconds = (date * 86_400.0 * 1000.0).round() as i64;
    let base = jiff::civil::date(1899, 12, 30).at(0, 0, 0, 0);
    base.checked_add(jiff::SignedDuration::from_millis(seconds))
        .ok()
        .map(|date| date.strftime("%Y-%m-%dT%H:%M:%S").to_string())
}
