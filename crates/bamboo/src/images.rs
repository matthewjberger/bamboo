//! Responsive images: plans resized variants of every image in the output,
//! adds them to the [`SiteOutput`](crate::SiteOutput) as entries that are
//! encoded only when they are written, and wraps matching `<img>` tags in a
//! `<picture>` element with a `srcset` for each format.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ImageEncoder, ImageFormat};
use rayon::prelude::*;

use crate::error::{BambooError, Result};
use crate::output::{OutputFile, SiteOutput, has_extension};
use crate::routes::base_path;

/// `[images]` table from `bamboo.toml`: drives the responsive-image
/// generation pipeline.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ImageConfig {
    /// Target widths to resize each source image to (px). A width that is
    /// not smaller than the source image is skipped for that image.
    #[serde(default = "default_widths")]
    pub widths: Vec<u32>,
    /// JPEG/WebP quality (1–100). Defaults to 80.
    #[serde(default = "default_quality")]
    pub quality: u8,
    /// Output formats to emit per source image (e.g. `["webp", "jpg"]`).
    #[serde(default = "default_formats")]
    pub formats: Vec<String>,
}

fn default_widths() -> Vec<u32> {
    vec![320, 640, 1024, 1920]
}

fn default_quality() -> u8 {
    80
}

fn default_formats() -> Vec<String> {
    vec!["webp".to_string(), "jpg".to_string()]
}

impl Default for ImageConfig {
    fn default() -> Self {
        Self {
            widths: default_widths(),
            quality: default_quality(),
            formats: default_formats(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ImageVariant {
    pub(crate) source: PathBuf,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) format: String,
    pub(crate) quality: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PlannedVariant {
    file_name: String,
    width: u32,
    format: String,
}

#[derive(Debug, Default)]
pub(crate) struct ImageManifest {
    variants: HashMap<String, Vec<PlannedVariant>>,
}

const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp"];

fn validate_config(config: &ImageConfig) -> Result<()> {
    if !(1..=100).contains(&config.quality) {
        return Err(BambooError::ImageProcessing {
            message: format!(
                "images.quality must be from 1 to 100, not {}",
                config.quality
            ),
        });
    }
    for format in &config.formats {
        if format != "webp" && ImageFormat::from_extension(format).is_none() {
            return Err(BambooError::ImageProcessing {
                message: format!("images.formats has the unsupported format '{format}'"),
            });
        }
    }
    Ok(())
}

pub(crate) fn add_image_variants(
    output: &mut SiteOutput,
    config: &ImageConfig,
) -> Result<ImageManifest> {
    validate_config(config)?;

    let sources: Vec<(String, PathBuf)> = output
        .files()
        .filter_map(|(path, file)| match file {
            OutputFile::Copy(source) if has_extension(path, IMAGE_EXTENSIONS) => {
                Some((path.clone(), source.clone()))
            }
            _ => None,
        })
        .collect();

    let dimensions: Vec<(String, PathBuf, u32, u32)> = sources
        .into_par_iter()
        .map(|(path, source)| {
            let (width, height) =
                image::image_dimensions(&source).map_err(|error| BambooError::ImageProcessing {
                    message: format!("failed to read {}: {}", source.display(), error),
                })?;
            Ok((path, source, width, height))
        })
        .collect::<Result<Vec<_>>>()?;

    let mut manifest = ImageManifest::default();
    for (path, source, original_width, original_height) in dimensions {
        let (directory, stem) = split_path(&path);
        let mut planned = Vec::new();
        for &width in &config.widths {
            if width == 0 || width >= original_width {
                continue;
            }
            let height = ((original_height as f64 * width as f64 / original_width as f64).round()
                as u32)
                .max(1);
            for format in &config.formats {
                let file_name = format!("{stem}-{width}w.{format}");
                let variant_path = format!("{directory}{file_name}");
                if output.contains(&variant_path) {
                    continue;
                }
                output.insert(
                    variant_path,
                    OutputFile::Image(ImageVariant {
                        source: source.clone(),
                        width,
                        height,
                        format: format.clone(),
                        quality: config.quality,
                    }),
                );
                planned.push(PlannedVariant {
                    file_name,
                    width,
                    format: normalized_format(format).to_string(),
                });
            }
        }
        if !planned.is_empty() {
            manifest.variants.insert(path, planned);
        }
    }
    Ok(manifest)
}

fn split_path(path: &str) -> (&str, &str) {
    let (directory, file_name) = match path.rfind('/') {
        Some(index) => (&path[..=index], &path[index + 1..]),
        None => ("", path),
    };
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(file_name);
    (directory, stem)
}

fn normalized_format(format: &str) -> &str {
    if format == "jpeg" { "jpg" } else { format }
}

pub(crate) fn encode_variant(variant: &ImageVariant) -> Result<Vec<u8>> {
    let processing_error = |error: &dyn std::fmt::Display| BambooError::ImageProcessing {
        message: format!(
            "failed to make the {}w {} variant of {}: {}",
            variant.width,
            variant.format,
            variant.source.display(),
            error
        ),
    };
    let source_image = image::open(&variant.source).map_err(|error| processing_error(&error))?;
    let resized = source_image.resize_exact(variant.width, variant.height, FilterType::Lanczos3);

    match variant.format.as_str() {
        "webp" => {
            let rgba_image = resized.to_rgba8();
            let encoder =
                webp::Encoder::from_rgba(rgba_image.as_raw(), resized.width(), resized.height());
            Ok(encoder.encode(variant.quality as f32).to_vec())
        }
        "jpg" | "jpeg" => {
            let mut encoded = Vec::new();
            let rgb_image = resized.to_rgb8();
            JpegEncoder::new_with_quality(&mut encoded, variant.quality)
                .write_image(
                    rgb_image.as_raw(),
                    resized.width(),
                    resized.height(),
                    image::ExtendedColorType::Rgb8,
                )
                .map_err(|error| processing_error(&error))?;
            Ok(encoded)
        }
        other => {
            let format = ImageFormat::from_extension(other)
                .ok_or_else(|| processing_error(&"unsupported format"))?;
            let mut encoded = Cursor::new(Vec::new());
            resized
                .write_to(&mut encoded, format)
                .map_err(|error| processing_error(&error))?;
            Ok(encoded.into_inner())
        }
    }
}

fn format_to_mime(format: &str) -> &'static str {
    match format {
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "avif" => "image/avif",
        _ => "application/octet-stream",
    }
}

pub(crate) fn apply_srcset(
    output: &mut SiteOutput,
    manifest: &ImageManifest,
    base_url: &str,
) -> Result<()> {
    if manifest.variants.is_empty() {
        return Ok(());
    }
    let base_url = base_url.trim_end_matches('/');
    output.transform_text(&["html"], |path, html| {
        let updated = replace_img_tags_with_srcset(html, path, manifest, base_url);
        Ok((updated != html).then_some(updated))
    })
}

fn resolve_image_path(src: &str, html_path: &str, base_url: &str) -> Option<String> {
    let src = src.split(['?', '#']).next().unwrap_or(src);
    if !base_url.is_empty()
        && let Some(rest) = src.strip_prefix(base_url)
        && let Some(rest) = rest.strip_prefix('/')
    {
        return Some(rest.to_string());
    }
    if src.starts_with("//") || src.contains("://") || src.starts_with("data:") {
        return None;
    }
    let base_path = base_path(base_url);
    if let Some(rest) = src.strip_prefix('/') {
        if base_path.is_empty() {
            return Some(rest.to_string());
        }
        return src
            .strip_prefix(base_path)
            .and_then(|rest| rest.strip_prefix('/'))
            .map(String::from);
    }

    let (directory, _) = html_path.rsplit_once('/').unwrap_or(("", html_path));
    let mut segments: Vec<&str> = directory
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    for part in src.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            other => segments.push(other),
        }
    }
    Some(segments.join("/"))
}

fn picture_markup(img_tag: &str, src: &str, variants: &[PlannedVariant]) -> String {
    let src_directory = match src.rfind('/') {
        Some(index) => &src[..=index],
        None => "",
    };
    let mut formats: Vec<&str> = Vec::new();
    for variant in variants {
        if !formats.contains(&variant.format.as_str()) {
            formats.push(&variant.format);
        }
    }

    let mut markup = String::from("<picture>");
    for format in formats {
        let srcset: Vec<String> = variants
            .iter()
            .filter(|variant| variant.format == format)
            .map(|variant| {
                format!(
                    "{} {}w",
                    crate::xml::escape(&format!("{src_directory}{}", variant.file_name)),
                    variant.width
                )
            })
            .collect();
        markup.push_str(&format!(
            "<source type=\"{}\" srcset=\"{}\">",
            format_to_mime(format),
            srcset.join(", ")
        ));
    }
    markup.push_str(img_tag);
    markup.push_str("</picture>");
    markup
}

fn replace_img_tags_with_srcset(
    html: &str,
    html_path: &str,
    manifest: &ImageManifest,
    base_url: &str,
) -> String {
    let mut output = String::with_capacity(html.len());
    let mut remaining = html;

    while let Some(img_start) = find_img_tag_start(remaining) {
        output.push_str(&remaining[..img_start]);
        remaining = &remaining[img_start..];

        let Some(tag_end) = find_tag_end(remaining) else {
            break;
        };
        let tag_length = tag_end + 1;
        let img_tag = &remaining[..tag_length];

        let variants = extract_src_attribute(img_tag).and_then(|src| {
            let key = resolve_image_path(&src, html_path, base_url)?;
            manifest.variants.get(&key).map(|variants| (src, variants))
        });
        match variants {
            Some((src, variants)) => output.push_str(&picture_markup(img_tag, &src, variants)),
            None => output.push_str(img_tag),
        }
        remaining = &remaining[tag_length..];
    }

    output.push_str(remaining);
    output
}

fn find_img_tag_start(html: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let length = bytes.len();
    if length < 4 {
        return None;
    }
    let mut position = 0;
    while position + 3 < length {
        if bytes[position] == b'<'
            && bytes[position + 1].eq_ignore_ascii_case(&b'i')
            && bytes[position + 2].eq_ignore_ascii_case(&b'm')
            && bytes[position + 3].eq_ignore_ascii_case(&b'g')
        {
            let after_tag = position + 4;
            if after_tag >= length {
                return Some(position);
            }
            let next_char = bytes[after_tag];
            if next_char == b' '
                || next_char == b'\t'
                || next_char == b'\n'
                || next_char == b'\r'
                || next_char == b'/'
                || next_char == b'>'
            {
                return Some(position);
            }
        }
        position += 1;
    }
    None
}

fn find_tag_end(html: &str) -> Option<usize> {
    let mut position = 0;
    let bytes = html.as_bytes();
    let length = bytes.len();

    while position < length {
        match bytes[position] {
            b'"' => {
                position += 1;
                while position < length && bytes[position] != b'"' {
                    position += 1;
                }
                if position < length {
                    position += 1;
                }
            }
            b'\'' => {
                position += 1;
                while position < length && bytes[position] != b'\'' {
                    position += 1;
                }
                if position < length {
                    position += 1;
                }
            }
            b'>' => return Some(position),
            _ => position += 1,
        }
    }

    None
}

fn find_standalone_src(tag: &str, pattern: &str) -> Option<usize> {
    let mut search_from = 0;
    while let Some(position) = tag[search_from..].find(pattern) {
        let absolute = search_from + position;
        if absolute == 0
            || !tag.as_bytes()[absolute - 1].is_ascii_alphanumeric()
                && tag.as_bytes()[absolute - 1] != b'-'
                && tag.as_bytes()[absolute - 1] != b'_'
        {
            return Some(absolute);
        }
        search_from = absolute + 1;
    }
    None
}

fn extract_src_attribute(tag: &str) -> Option<String> {
    let lower_tag = tag.to_ascii_lowercase();
    if let Some(src_position) = find_standalone_src(&lower_tag, "src=\"") {
        let value_start = src_position + 5;
        let rest = &tag[value_start..];
        let value_end = rest.find('"')?;
        return Some(crate::xml::unescape(&rest[..value_end]));
    }
    if let Some(src_position) = find_standalone_src(&lower_tag, "src='") {
        let value_start = src_position + 5;
        let rest = &tag[value_start..];
        let value_end = rest.find('\'')?;
        return Some(crate::xml::unescape(&rest[..value_end]));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest_for(path: &str) -> ImageManifest {
        let mut manifest = ImageManifest::default();
        manifest.variants.insert(
            path.to_string(),
            vec![
                PlannedVariant {
                    file_name: "photo-320w.webp".to_string(),
                    width: 320,
                    format: "webp".to_string(),
                },
                PlannedVariant {
                    file_name: "photo-320w.jpg".to_string(),
                    width: 320,
                    format: "jpg".to_string(),
                },
            ],
        );
        manifest
    }

    #[test]
    fn test_replace_img_tags_keeps_the_src_form() {
        let manifest = manifest_for("images/photo.jpg");
        let html = r#"<p><img src="/images/photo.jpg" alt="A"></p>"#;
        let result = replace_img_tags_with_srcset(html, "index.html", &manifest, "");
        assert!(result.starts_with(
            "<p><picture><source type=\"image/webp\" srcset=\"/images/photo-320w.webp 320w\">"
        ));
        assert!(
            result.contains("<source type=\"image/jpeg\" srcset=\"/images/photo-320w.jpg 320w\">")
        );
        assert!(result.ends_with(r#"<img src="/images/photo.jpg" alt="A"></picture></p>"#));
    }

    #[test]
    fn test_replace_img_tags_with_base_url_and_relative_src() {
        let manifest = manifest_for("images/photo.jpg");
        let absolute = r#"<img src="https://example.com/blog/images/photo.jpg">"#;
        let result = replace_img_tags_with_srcset(
            absolute,
            "index.html",
            &manifest,
            "https://example.com/blog",
        );
        assert!(result.contains("srcset=\"https://example.com/blog/images/photo-320w.webp 320w\""));

        let rooted = r#"<img src="/blog/images/photo.jpg">"#;
        let result = replace_img_tags_with_srcset(
            rooted,
            "index.html",
            &manifest,
            "https://example.com/blog",
        );
        assert!(result.contains("srcset=\"/blog/images/photo-320w.webp 320w\""));

        let relative = r#"<img src="../../images/photo.jpg">"#;
        let result = replace_img_tags_with_srcset(relative, "posts/a/index.html", &manifest, "");
        assert!(result.contains("srcset=\"../../images/photo-320w.webp 320w\""));
    }

    #[test]
    fn test_unknown_images_are_unchanged() {
        let manifest = manifest_for("images/photo.jpg");
        let html = r#"<img src="/other.jpg"><img src="https://cdn.example.org/images/photo.jpg">"#;
        assert_eq!(
            replace_img_tags_with_srcset(html, "index.html", &manifest, "https://example.com"),
            html
        );
    }

    #[test]
    fn test_add_image_variants_plans_smaller_widths() {
        let dir = tempfile::TempDir::new().unwrap();
        let source = dir.path().join("photo.png");
        image::RgbImage::new(800, 400).save(&source).unwrap();

        let mut output = SiteOutput::default();
        output.insert("images/photo.png", OutputFile::Copy(source));
        let config = ImageConfig {
            widths: vec![320, 640, 1024],
            quality: 80,
            formats: vec!["webp".to_string(), "jpg".to_string()],
        };
        let manifest = add_image_variants(&mut output, &config).unwrap();

        assert_eq!(manifest.variants["images/photo.png"].len(), 4);
        assert!(output.contains("images/photo-320w.webp"));
        assert!(output.contains("images/photo-640w.jpg"));
        assert!(!output.contains("images/photo-1024w.jpg"));
        let Some(OutputFile::Image(variant)) = output.get("images/photo-320w.jpg") else {
            panic!("expected an image variant");
        };
        assert_eq!((variant.width, variant.height), (320, 160));
        let encoded = encode_variant(variant).unwrap();
        assert_eq!(image::load_from_memory(&encoded).unwrap().width(), 320);
    }

    #[test]
    fn test_invalid_config_is_an_error() {
        let mut output = SiteOutput::default();
        let quality = ImageConfig {
            quality: 0,
            ..ImageConfig::default()
        };
        assert!(add_image_variants(&mut output, &quality).is_err());
        let format = ImageConfig {
            formats: vec!["heic2".to_string()],
            ..ImageConfig::default()
        };
        assert!(add_image_variants(&mut output, &format).is_err());
    }

    #[test]
    fn test_extract_src_attribute_double_quotes() {
        assert_eq!(
            extract_src_attribute(r#"<img src="test.jpg">"#),
            Some("test.jpg".to_string())
        );
    }

    #[test]
    fn test_extract_src_attribute_single_quotes() {
        assert_eq!(
            extract_src_attribute("<img src='test.jpg'>"),
            Some("test.jpg".to_string())
        );
    }

    #[test]
    fn test_extract_src_attribute_no_src() {
        assert_eq!(extract_src_attribute("<img alt=\"test\">"), None);
    }

    #[test]
    fn test_extract_src_does_not_match_data_src() {
        assert_eq!(extract_src_attribute(r#"<img data-src="lazy.jpg">"#), None);
    }
}
