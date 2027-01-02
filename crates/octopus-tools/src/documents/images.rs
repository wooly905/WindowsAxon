use super::{ImageRef, with_pdf};
use crate::{ToolSettings, error};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use pdfium_render::prelude::*;
use std::{
    fs::File,
    io::{Cursor, Read},
};
use zip::ZipArchive;

const MAX_EDGE: u32 = 1568;
const MAX_PIXELS: i64 = 25_000_000;
const MAX_SOURCE: u64 = 24 * 1024 * 1024;

pub(super) fn pdf_pictures<'a>(
    objects: impl Iterator<Item = PdfPageObject<'a>>,
    prefix: &mut Vec<usize>,
    output: &mut Vec<(Vec<usize>, Option<PdfQuadPoints>)>,
) {
    for (index, object) in objects.enumerate() {
        prefix.push(index);
        if object.as_image_object().is_some() {
            output.push((prefix.clone(), object.bounds().ok()));
        } else if prefix.len() < 32
            && let Some(form) = object.as_x_object_form_object()
        {
            pdf_pictures(form.iter(), prefix, output);
        }
        prefix.pop();
    }
}

fn pdf_image<'a>(
    mut objects: impl Iterator<Item = PdfPageObject<'a>>,
    path: &[usize],
    document: &PdfDocument<'_>,
) -> Result<DynamicImage, String> {
    let (index, remaining) = path.split_first().ok_or("Missing PDF image location.")?;
    let object = objects.nth(*index).ok_or("PDF image was not found.")?;
    if !remaining.is_empty() {
        let form = object
            .as_x_object_form_object()
            .ok_or("PDF form was not found.")?;
        return pdf_image(form.iter(), remaining, document);
    }
    let image = object.as_image_object().ok_or("PDF image was not found.")?;
    let width = image.width().map_err(error)?;
    let height = image.height().map_err(error)?;
    if width <= 0 || height <= 0 || i64::from(width) * i64::from(height) > MAX_PIXELS {
        return Err("PDF image exceeds the pixel limit.".into());
    }
    image.get_processed_image(document).map_err(error)
}

type PageImages = (Vec<Vec<u8>>, usize, Option<usize>);

pub(super) fn read(
    source: File,
    extension: &str,
    settings: &ToolSettings,
    pictures: &[&ImageRef],
    start: usize,
) -> Result<PageImages, String> {
    if start > pictures.len() {
        return Ok((Vec::new(), 0, None));
    }
    if extension == "pdf" {
        with_pdf(source, settings.pdfium_library.as_deref(), |document| {
            Ok(read_page(pictures, start, |reference| {
                let ImageRef::Pdf(page, path) = reference else {
                    return Err("Expected a PDF image.".into());
                };
                let page = document.pages().get(*page).map_err(error)?;
                pdf_image(page.objects().iter(), path, document)
            }))
        })
    } else {
        let mut archive = ZipArchive::new(source).map_err(error)?;
        Ok(read_page(pictures, start, |reference| {
            let ImageRef::Office(path) = reference else {
                return Err("Expected an Office image.".into());
            };
            if std::path::Path::new(path).extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("emf") || ext.eq_ignore_ascii_case("wmf")
            }) {
                return Err("This Office image format is not supported.".into());
            }
            let file = archive.by_name(path).map_err(error)?;
            if file.size() > MAX_SOURCE {
                return Err("Office image exceeds the size limit.".into());
            }
            let mut bytes = Vec::new();
            file.take(MAX_SOURCE + 1)
                .read_to_end(&mut bytes)
                .map_err(error)?;
            if bytes.len() as u64 > MAX_SOURCE {
                return Err("Office image exceeds the size limit.".into());
            }
            decode(&bytes)
        }))
    }
}

fn decode(bytes: &[u8]) -> Result<DynamicImage, String> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(error)?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(error)?;
    let (width, height) = decoder.dimensions();
    if i64::from(width) * i64::from(height) > MAX_PIXELS {
        return Err("Office image exceeds the pixel limit.".into());
    }
    decoder.set_limits(limits).map_err(error)?;
    let orientation = decoder.orientation().map_err(error)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(error)?;
    image.apply_orientation(orientation);
    Ok(image)
}

fn read_page(
    pictures: &[&ImageRef],
    start: usize,
    mut open: impl FnMut(&ImageRef) -> Result<DynamicImage, String>,
) -> PageImages {
    let mut images = Vec::new();
    let mut skipped = 0;
    let mut index = start - 1;
    while index < pictures.len() && images.len() < 5 {
        let result = open(pictures[index]).and_then(|image| {
            let image = if image.width().max(image.height()) > MAX_EDGE {
                image.resize(MAX_EDGE, MAX_EDGE, image::imageops::FilterType::Triangle)
            } else {
                image
            };
            let mut png = Cursor::new(Vec::new());
            image
                .to_rgba8()
                .write_to(&mut png, ImageFormat::Png)
                .map_err(error)?;
            Ok(png.into_inner())
        });
        match result {
            Ok(png) => images.push(png),
            Err(_) => skipped += 1,
        }
        index += 1;
    }
    (
        images,
        skipped,
        (index < pictures.len()).then_some(index + 1),
    )
}
