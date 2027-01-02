use crate::{
    SENSITIVE, ToolResult, ToolSet, ToolSettings, error,
    files::{PathArg, safe_open},
};
use octopus_core::agent::ToolOutput;
use pdfium_render::prelude::*;
use schemars::JsonSchema;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, Metadata},
    path::{Path, PathBuf},
    sync::Mutex,
};

mod images;
mod office;

pub(crate) const LINE_END: &str = if cfg!(windows) { "\r\n" } else { "\n" };

#[derive(Deserialize, JsonSchema)]
struct SearchArgs {
    path: std::path::PathBuf,
    query: String,
    #[serde(default = "five")]
    top: i32,
}
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ReadArgs {
    path: std::path::PathBuf,
    #[serde(default = "one")]
    section: usize,
    #[serde(default = "one")]
    count: usize,
    #[serde(default = "one")]
    start_chunk: usize,
    #[serde(default)]
    include_images: bool,
    #[serde(default = "one")]
    start_image: usize,
}

const fn one() -> usize {
    1
}
const fn five() -> i32 {
    5
}

pub(crate) fn register(set: &mut ToolSet, settings: ToolSettings) {
    let outline_settings = settings.clone();
    set.sync(
        "fs_read_document_outline",
        "List document sections, headings, lengths, and image counts.",
        SENSITIVE,
        move |args: PathArg| outline(&args.path, &outline_settings),
    );
    let search_settings = settings.clone();
    set.sync(
        "fs_search_document",
        "Search a document for relevant text by section.",
        SENSITIVE,
        move |args: SearchArgs| search(args, &search_settings),
    );
    set.sync_output(
        "fs_read_document",
        "Read numbered sections and text chunks. Use includeImages to attach up to five images and startImage to continue.",
        SENSITIVE,
        move |args: ReadArgs| read(args, &settings),
    );
}

pub(super) struct Section {
    heading: String,
    chunks: Vec<String>,
    length: usize,
    images: Vec<ImageRef>,
}

enum ImageRef {
    Office(String),
    Pdf(PdfPageIndex, Vec<usize>),
}

impl Section {
    fn new(heading: impl Into<String>, text: String, images: Vec<ImageRef>) -> Self {
        let length = text.encode_utf16().count();
        let chunks = chunk(&text);
        Self {
            heading: heading.into(),
            chunks,
            length,
            images,
        }
    }
}

struct Document {
    extension: String,
    source: File,
    metadata: Metadata,
    sections: Vec<Section>,
}

impl Document {
    fn verify_source(&self) -> Result<(), String> {
        let current = self.source.metadata().map_err(error)?;
        if self.metadata.len() != current.len()
            || self.metadata.modified().map_err(error)? != current.modified().map_err(error)?
        {
            return Err("The document changed while it was read.".into());
        }
        Ok(())
    }
}

fn load(path: &Path, settings: &ToolSettings) -> Result<Document, String> {
    let (path, file) = safe_open(path)?;
    let extension = path
        .extension()
        .and_then(|part| part.to_str())
        .unwrap_or_default()
        .to_lowercase();
    let metadata = file.metadata().map_err(error)?;
    if metadata.len() > 128 * 1024 * 1024 {
        return Err("Document exceeds 128 MB.".into());
    }
    let source = file.try_clone().map_err(error)?;
    let sections = match extension.as_str() {
        "pdf" => with_pdf(file, settings.pdfium_library.as_deref(), pdf_sections)?,
        "docx" | "pptx" | "xlsx" => office::parse(file, &extension)?,
        _ => return Err("Expected a PDF, DOCX, PPTX, or XLSX document.".into()),
    };
    let document = Document {
        extension,
        source,
        metadata,
        sections,
    };
    document.verify_source()?;
    Ok(document)
}

fn with_pdf<T>(
    file: File,
    library: Option<&Path>,
    run: impl FnOnce(&PdfDocument<'_>) -> Result<T, String>,
) -> Result<T, String> {
    static PDFIUM: Mutex<Option<(PathBuf, Pdfium)>> = Mutex::new(None);
    let default;
    let library = if let Some(library) = library {
        library
    } else {
        default = std::env::current_exe()
            .map_err(error)?
            .with_file_name(Pdfium::pdfium_platform_library_name());
        &default
    };
    if !library.is_absolute() {
        return Err("Configure an absolute PDFium library path.".into());
    }
    let library = library
        .canonicalize()
        .map_err(|failure| format!("Could not load PDFium: {failure}"))?;
    let mut loaded = PDFIUM.lock().map_err(error)?;
    if loaded.is_none() {
        let bindings = Pdfium::bind_to_library(&library)
            .map_err(|failure| format!("Could not load PDFium: {failure}"))?;
        *loaded = Some((library.clone(), Pdfium::new(bindings)));
    }
    let (loaded_path, pdf) = loaded.as_ref().unwrap();
    if *loaded_path != library {
        return Err("PDFium is already loaded from a different library path.".into());
    }
    let document = pdf.load_pdf_from_reader(file, None).map_err(error)?;
    if !matches!(
        document.permissions().security_handler_revision(),
        Ok(PdfSecurityHandlerRevision::Unprotected)
    ) {
        return Err("Password-protected documents are not supported.".into());
    }
    run(&document)
}

fn pdf_sections(document: &PdfDocument<'_>) -> Result<Vec<Section>, String> {
    let mut bookmarks: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for bookmark in document.bookmarks().iter() {
        let (Some(title), Some(destination)) = (bookmark.title(), bookmark.destination()) else {
            continue;
        };
        if let Ok(index) = destination.page_index()
            && index < document.pages().len()
        {
            let top = match destination.view_settings() {
                Ok(
                    PdfDestinationViewSettings::SpecificCoordinatesAndZoom(_, top, _)
                    | PdfDestinationViewSettings::FitPageHorizontallyToWindow(top)
                    | PdfDestinationViewSettings::FitBoundsHorizontallyToWindow(top),
                ) => top,
                Ok(PdfDestinationViewSettings::FitPageToRectangle(rect)) => Some(rect.top()),
                _ => None,
            };
            bookmarks.entry(index).or_default().push((title, top));
        }
    }
    let mut sections = Vec::new();
    let mut heading = "Document".into();
    let mut text = String::new();
    let mut images = Vec::new();
    let mut has_bookmark = false;
    for (index, page) in document.pages().iter().enumerate() {
        if bookmarks.is_empty() {
            heading = format!("Section {}", index + 1);
        }
        let page_text = page.text().map_err(error)?;
        let mut content = page_text
            .all()
            .replace("\r\n", "\n")
            .replace('\n', LINE_END);
        if content.trim().is_empty() {
            content = "(no text layer; scanned image?)".into();
        }
        let titles = bookmarks
            .get(&(index as PdfPageIndex))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut pictures = Vec::new();
        images::pdf_pictures(page.objects().iter(), &mut Vec::new(), &mut pictures);
        let mut positions = Vec::new();
        if !pictures.is_empty() || titles.iter().any(|(_, top)| top.is_some()) {
            let mut offset = 0;
            for character in page_text.chars().iter() {
                let Some(ch) = character.unicode_char() else {
                    continue;
                };
                let Some(position) = content[offset..].find(ch) else {
                    continue;
                };
                let start = offset + position;
                offset = start + ch.len_utf8();
                if !ch.is_whitespace()
                    && let Ok(rect) = character.tight_bounds()
                {
                    positions.push((start, offset, rect.top(), rect.bottom()));
                }
            }
        }
        let mut markers: Vec<_> = titles
            .iter()
            .map(|(title, target)| {
                let position = target.map_or(0, |target| {
                    positions
                        .iter()
                        .find(|(_, _, top, _)| *top <= target)
                        .map_or(content.len(), |(start, _, _, _)| *start)
                });
                (position, Ok(title))
            })
            .collect();
        markers.extend(pictures.into_iter().map(|(location, bounds)| {
            let position = bounds
                .and_then(|rect| {
                    positions
                        .iter()
                        .min_by(|left, right| {
                            (left.3.value - rect.top().value)
                                .abs()
                                .total_cmp(&(right.3.value - rect.top().value).abs())
                        })
                        .map(
                            |(start, end, _, bottom)| {
                                if *bottom >= rect.top() { *end } else { *start }
                            },
                        )
                })
                .unwrap_or(content.len());
            (position, Err(location))
        }));
        markers.sort_by_key(|(position, heading)| (*position, heading.is_err()));
        let mut cursor = 0;
        for (position, title) in markers {
            text.push_str(&content[cursor..position]);
            cursor = position;
            if let Ok(title) = title {
                if !text.is_empty() || has_bookmark {
                    sections.push(Section::new(
                        heading,
                        std::mem::take(&mut text),
                        std::mem::take(&mut images),
                    ));
                }
                heading = title.clone();
                has_bookmark = true;
            } else if let Err(location) = title {
                images.push(ImageRef::Pdf(index as PdfPageIndex, location));
                text.push_str(&format!("{LINE_END}[image {}]{LINE_END}", images.len()));
            }
        }
        text.push_str(&content[cursor..]);
        text.push_str(LINE_END);
        if bookmarks.is_empty() {
            sections.push(Section::new(
                std::mem::take(&mut heading),
                std::mem::take(&mut text),
                std::mem::take(&mut images),
            ));
        }
    }
    if !text.is_empty() {
        sections.push(Section::new(heading, text, images));
    }
    Ok(sections)
}

fn outline(path: &Path, settings: &ToolSettings) -> ToolResult {
    let Document {
        extension,
        sections,
        ..
    } = load(path, settings)?;
    let mut output = format!(
        "Type: .{extension}; sections: {}; characters: {}\n",
        sections.len(),
        sections.iter().map(|section| section.length).sum::<usize>()
    );
    let mut shown = 0;
    for (index, section) in sections.iter().take(200).enumerate() {
        let line = format!(
            "{}: {} ({} characters, {} images)\n",
            index + 1,
            heading(section),
            section.length,
            section.images.len()
        );
        if units(&output) + units(&line) > 5800 {
            break;
        }
        output.push_str(&line);
        shown += 1;
    }
    if shown < sections.len() {
        output.push_str(&format!("{} more sections.\n", sections.len() - shown));
    }
    Ok(output)
}

fn search(args: SearchArgs, settings: &ToolSettings) -> ToolResult {
    let sections = load(&args.path, settings)?.sections;
    let chunks: Vec<_> = sections
        .iter()
        .enumerate()
        .flat_map(|(index, section)| {
            section
                .chunks
                .iter()
                .enumerate()
                .map(move |(chunk, text)| (index, chunk, text))
        })
        .collect();
    let query: BTreeSet<_> = tokenize(&args.query).into_iter().collect();
    if chunks.is_empty() || query.is_empty() {
        return Ok("No matches. Try different keywords or read the outline.".into());
    }
    let documents: Vec<_> = chunks
        .iter()
        .map(|(_, _, text)| {
            let mut freq = BTreeMap::new();
            let tokens = tokenize(text);
            let count = tokens.len();
            for term in tokens {
                *freq.entry(term).or_insert(0) += 1;
            }
            (freq, count)
        })
        .collect();
    let average =
        documents.iter().map(|(_, length)| *length).sum::<usize>() as f64 / chunks.len() as f64;
    if average == 0.0 {
        return Ok("No matches. Try different keywords or read the outline.".into());
    }
    let terms: Vec<_> = query
        .iter()
        .map(|term| {
            let df = documents
                .iter()
                .filter(|(freq, _)| freq.contains_key(term))
                .count() as f64;
            (
                term,
                (1.0 + (chunks.len() as f64 - df + 0.5) / (df + 0.5)).ln(),
            )
        })
        .collect();
    let mut results: Vec<_> = documents
        .iter()
        .enumerate()
        .filter_map(|(index, (freq, length))| {
            let score: f64 = terms
                .iter()
                .map(|(term, idf)| {
                    let count = *freq.get(*term).unwrap_or(&0) as f64;
                    idf * count * 2.2 / (count + 1.2 * (0.25 + 0.75 * *length as f64 / average))
                })
                .sum();
            (score > 0.0).then_some((index, score))
        })
        .collect();
    if results.is_empty() {
        return Ok("No matches. Try different keywords or read the outline.".into());
    }
    results.sort_by(|left, right| right.1.total_cmp(&left.1).then(left.0.cmp(&right.0)));
    let mut output = String::new();
    for (index, score) in results.into_iter().take(args.top.clamp(1, 10) as usize) {
        let (section, chunk, text) = chunks[index];
        let entry = format!(
            "Section {}: {}; chunk {}; score {score:.3}\n{text}\n",
            section + 1,
            heading(&sections[section]),
            chunk + 1
        );
        if units(&output) + units(&entry) > 5900 {
            output.push_str("More results omitted; narrow the search.\n");
            break;
        }
        output.push_str(&entry);
    }
    Ok(output)
}

fn read(args: ReadArgs, settings: &ToolSettings) -> Result<ToolOutput, String> {
    let document = load(&args.path, settings)?;
    let sections = &document.sections;
    if !(1..=sections.len()).contains(&args.section)
        || args.count == 0
        || args.start_chunk == 0
        || args.start_image == 0
    {
        return Err("Invalid section, count, startChunk or startImage.".into());
    }
    if args.start_chunk > sections[args.section - 1].chunks.len() {
        return Err("Invalid startChunk.".into());
    }
    let budget = settings.context_window.saturating_sub(6000) / 2;
    if budget < 1200 {
        return Err("Context window is too small to read document chunks.".into());
    }
    let mut output = String::new();
    let mut pictures = Vec::new();
    let mut next = None;
    'sections: for (index, section) in sections
        .iter()
        .enumerate()
        .skip(args.section - 1)
        .take(args.count)
    {
        let from = if index == args.section - 1 {
            args.start_chunk - 1
        } else {
            0
        };
        let header = format!("--- section {}: {} ---\n", index + 1, heading(section));
        let remaining = section.chunks[from..].concat();
        if !output.is_empty() && tokens(&output) + tokens(&format!("{header}{remaining}")) > budget
        {
            next = Some((index + 1, from + 1));
            break;
        }
        output.push_str(&header);
        if args.include_images {
            pictures.extend(&section.images);
        }
        for (index_chunk, chunk) in section.chunks.iter().enumerate().skip(from) {
            if index_chunk > from && tokens(&output) + tokens(chunk) > budget {
                next = Some((index + 1, index_chunk + 1));
                break 'sections;
            }
            output.push_str(chunk);
        }
    }
    if let Some((section, chunk)) = next {
        output.push_str(&format!("\nnext section={section}, startChunk={chunk}\n"));
    }
    if !args.include_images {
        return Ok(output.into());
    }
    let (png_images, skipped, next) = images::read(
        document.source.try_clone().map_err(error)?,
        &document.extension,
        settings,
        &pictures,
        args.start_image,
    )?;
    document.verify_source()?;
    output.push_str(&format!(
        "\nImages: {} attached, {skipped} skipped",
        png_images.len()
    ));
    if let Some(next) = next {
        output.push_str(&format!("; next startImage={next}"));
    }
    Ok(ToolOutput {
        text: output,
        png_images,
    })
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}
fn heading(section: &Section) -> String {
    section.heading.chars().take(160).collect()
}
fn tokens(text: &str) -> usize {
    let wide = text
        .chars()
        .filter(|character| matches!(character, '\u{2e80}'..='\u{9fff}' | '\u{ac00}'..='\u{d7af}'))
        .count();
    wide + (units(text) - wide).div_ceil(4)
}

fn chunk(text: &str) -> Vec<String> {
    chunk_with_header(text, "")
}

fn chunk_with_header(mut text: &str, header: &str) -> Vec<String> {
    let mut chunks = Vec::new();
    let prefix = if units(header) > 250 {
        format!("{}…\n", truncate(header, 250))
    } else if header.is_empty() {
        String::new()
    } else {
        format!("{header}\n")
    };
    while !text.is_empty() {
        let header = if chunks.is_empty() { "" } else { &prefix };
        let limit = 1000 - units(header);
        let mut total = 0;
        let mut split = text.len();
        for (index, character) in text.char_indices() {
            total += character.len_utf16();
            if total > limit {
                split = index;
                break;
            }
        }
        if split < text.len()
            && let Some(line) = text[..split].rfind('\n')
            && units(&text[..line]) >= limit / 2
        {
            split = line + 1;
        }
        chunks.push(format!("{header}{}", &text[..split]));
        text = &text[split..];
    }
    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

fn truncate(text: &str, limit: usize) -> &str {
    let mut length = 0;
    for (index, ch) in text.char_indices() {
        length += ch.len_utf16();
        if length > limit {
            return &text[..index];
        }
    }
    text
}

fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut word = Vec::new();
    let mut cjk = false;
    let finish = |word: &mut Vec<char>, tokens: &mut Vec<String>, cjk: bool| {
        if cjk && word.len() > 1 {
            tokens.extend(word.windows(2).map(|pair| pair.iter().collect()));
        } else if !word.is_empty() {
            tokens.push(word.iter().collect());
        }
        word.clear();
    };
    for character in text.chars().flat_map(char::to_lowercase) {
        let ideograph = matches!(character as u32, 0x3400..=0x4dbf | 0x4e00..=0x9fff
            | 0x3040..=0x30ff | 0xac00..=0xd7af | 0x1100..=0x11ff);
        if !character.is_alphanumeric() && !ideograph {
            finish(&mut word, &mut tokens, cjk);
        } else {
            if cjk != ideograph {
                finish(&mut word, &mut tokens, cjk);
            }
            cjk = ideograph;
            word.push(character);
        }
    }
    finish(&mut word, &mut tokens, cjk);
    tokens
}
