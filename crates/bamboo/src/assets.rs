//! Asset processing on the in-memory [`SiteOutput`]: Sass/SCSS compilation,
//! CSS/JS/HTML minification, and content-hash fingerprinting of stylesheets
//! and scripts.

use std::collections::HashMap;
use std::path::PathBuf;

use oxc_allocator::Allocator;
use oxc_codegen::{Codegen, CodegenOptions};
use oxc_minifier::{CompressOptions, MangleOptions, Minifier, MinifierOptions};
use oxc_parser::Parser;
use oxc_span::SourceType;
use rayon::prelude::*;
use sha2::{Digest, Sha256};

use crate::error::{BambooError, Result};
use crate::output::{OutputFile, SiteOutput, has_extension};

pub(crate) struct AssetConfig {
    pub(crate) minify: bool,
    pub(crate) fingerprint: bool,
    pub(crate) base_url: String,
    pub(crate) sass_load_paths: Vec<PathBuf>,
}

pub(crate) fn process_assets(output: &mut SiteOutput, config: &AssetConfig) -> Result<()> {
    compile_sass_files(output, &config.sass_load_paths)?;

    if config.minify {
        output.transform_text(&["css"], |path, source| minify_css(path, source).map(Some))?;
        output.transform_text(&["js"], |path, source| {
            minify_javascript(path, source).map(Some)
        })?;
    }

    if config.fingerprint {
        let path_mapping = fingerprint_assets(output)?;
        update_references(output, &path_mapping, &config.base_url)?;
    }

    if config.minify {
        let mut minify_config = minify_html::Cfg::new();
        minify_config.minify_css = true;
        minify_config.minify_js = true;
        minify_config.keep_closing_tags = true;
        output.transform_text(&["html"], |_, html| {
            let minified = minify_html::minify(html.as_bytes(), &minify_config);
            Ok(Some(String::from_utf8_lossy(&minified).into_owned()))
        })?;
    }

    Ok(())
}

fn short_hash(content: &[u8]) -> String {
    let digest = Sha256::digest(content);
    digest[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn fingerprint_assets(output: &mut SiteOutput) -> Result<HashMap<String, String>> {
    output.load_files(&["css", "js"])?;
    let renames: Vec<(String, String)> = output
        .files()
        .filter_map(|(path, file)| match file {
            OutputFile::Bytes(bytes) if has_extension(path, &["css", "js"]) => {
                Some((path.clone(), short_hash(bytes)))
            }
            _ => None,
        })
        .map(|(path, hash)| {
            let (stem_path, extension) = path.rsplit_once('.').unwrap_or((path.as_str(), ""));
            let fingerprinted = format!("{stem_path}.{hash}.{extension}");
            (path, fingerprinted)
        })
        .collect();

    let mut path_mapping = HashMap::new();
    for (original, fingerprinted) in renames {
        if let Some(file) = output.remove(&original) {
            output.insert(fingerprinted.clone(), file);
            path_mapping.insert(original, fingerprinted);
        }
    }
    Ok(path_mapping)
}

fn html_escape_url(url: &str) -> String {
    url.replace('/', "&#x2F;")
}

fn update_references(
    output: &mut SiteOutput,
    path_mapping: &HashMap<String, String>,
    base_url: &str,
) -> Result<()> {
    if path_mapping.is_empty() {
        return Ok(());
    }

    let base_url = base_url.trim_end_matches('/');
    let escaped_base_url = html_escape_url(base_url);

    let mut sorted_mappings: Vec<(&String, &String)> = path_mapping.iter().collect();
    sorted_mappings.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(b.0)));

    output.transform_text(&["html", "xml"], |_, content| {
        let mut updated = content.to_string();
        for (original_path, fingerprinted_path) in &sorted_mappings {
            for delimiter in ['"', '\''] {
                for prefix in [
                    format!("{escaped_base_url}/"),
                    format!("{base_url}/"),
                    "/".to_string(),
                    String::new(),
                ] {
                    let search = format!("={delimiter}{prefix}{original_path}{delimiter}");
                    let replacement =
                        format!("={delimiter}{prefix}{fingerprinted_path}{delimiter}");
                    updated = updated.replace(&search, &replacement);
                }
            }
        }
        Ok((updated != content).then_some(updated))
    })
}

fn minify_css(path: &str, source: &str) -> Result<String> {
    use lightningcss::stylesheet::{MinifyOptions, ParserOptions, PrinterOptions, StyleSheet};
    let minify_error = |message: String| BambooError::Minify {
        path: path.to_string(),
        message,
    };
    let mut stylesheet = StyleSheet::parse(source, ParserOptions::default())
        .map_err(|error| minify_error(error.to_string()))?;
    stylesheet
        .minify(MinifyOptions::default())
        .map_err(|error| minify_error(error.to_string()))?;
    let result = stylesheet
        .to_css(PrinterOptions {
            minify: true,
            ..Default::default()
        })
        .map_err(|error| minify_error(error.to_string()))?;
    Ok(result.code)
}

fn minify_javascript(path: &str, source: &str) -> Result<String> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::default()).parse();
    if let Some(error) = parsed.errors.first() {
        return Err(BambooError::Minify {
            path: path.to_string(),
            message: error.to_string(),
        });
    }
    let mut program = parsed.program;
    Minifier::new(MinifierOptions {
        mangle: Some(MangleOptions::default()),
        compress: Some(CompressOptions::safest()),
    })
    .minify(&allocator, &mut program);
    Ok(Codegen::new()
        .with_options(CodegenOptions {
            minify: true,
            ..CodegenOptions::default()
        })
        .build(&program)
        .code)
}

fn compile_sass_files(output: &mut SiteOutput, load_paths: &[PathBuf]) -> Result<()> {
    let sass_paths = output.paths_with_extensions(&["scss", "sass"]);
    if sass_paths.is_empty() {
        return Ok(());
    }

    let sources: Vec<(String, OutputFile)> = sass_paths
        .iter()
        .filter_map(|path| output.get(path).map(|file| (path.clone(), file.clone())))
        .collect();

    let compiled: Vec<(String, String)> = sources
        .par_iter()
        .filter(|(path, _)| {
            !path
                .rsplit('/')
                .next()
                .is_some_and(|file_name| file_name.starts_with('_'))
        })
        .map(|(path, file)| {
            let mut options = grass::Options::default();
            for load_path in load_paths {
                options = options.load_path(load_path);
            }
            if path.ends_with(".sass") {
                options = options.input_syntax(grass::InputSyntax::Sass);
            }
            let result = match file {
                OutputFile::Copy(source) => grass::from_path(source, &options),
                OutputFile::Bytes(bytes) => {
                    grass::from_string(String::from_utf8_lossy(bytes).into_owned(), &options)
                }
                OutputFile::Image(_) => return Ok(None),
            };
            let css = result.map_err(|error| BambooError::SassCompile {
                path: match file {
                    OutputFile::Copy(source) => source.clone(),
                    _ => PathBuf::from(path),
                },
                message: error.to_string(),
            })?;
            let (stem_path, _) = path.rsplit_once('.').unwrap_or((path.as_str(), ""));
            Ok(Some((format!("{stem_path}.css"), css)))
        })
        .filter_map(Result::transpose)
        .collect::<Result<Vec<_>>>()?;

    for path in &sass_paths {
        output.remove(path);
    }
    for (path, css) in compiled {
        output.insert_text(path, css);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(minify: bool, fingerprint: bool) -> AssetConfig {
        AssetConfig {
            minify,
            fingerprint,
            base_url: "https://example.com".to_string(),
            sass_load_paths: Vec::new(),
        }
    }

    #[test]
    fn test_fingerprint_renames_and_rewrites_references() {
        let mut output = SiteOutput::default();
        output.insert_text("style.css", "body{}".to_string());
        output.insert_text(
            "index.html",
            r#"<link rel="stylesheet" href="/style.css"><link href="https://example.com/style.css">"#
                .to_string(),
        );

        process_assets(&mut output, &config(false, true)).unwrap();

        assert!(!output.contains("style.css"));
        let fingerprinted = output
            .paths()
            .find(|path| path.starts_with("style.") && path.ends_with(".css"))
            .unwrap()
            .to_string();
        assert_eq!(fingerprinted.len(), "style.12345678.css".len());
        let html = output.text("index.html").unwrap();
        assert!(html.contains(&format!("href=\"/{fingerprinted}\"")));
        assert!(html.contains(&format!("href=\"https://example.com/{fingerprinted}\"")));
    }

    #[test]
    fn test_minification() {
        let mut output = SiteOutput::default();
        output.insert_text(
            "test.css",
            "body {\n  color: red;\n  margin: 0;\n}\n".to_string(),
        );
        output.insert_text(
            "test.js",
            "function hello() {\n  var greeting = 1;\n  return greeting;\n}\nhello();\n"
                .to_string(),
        );
        output.insert_text(
            "index.html",
            "<!DOCTYPE html>\n<html>\n  <body>\n    <p>Hello</p>\n  </body>\n</html>".to_string(),
        );

        process_assets(&mut output, &config(true, false)).unwrap();

        let css = output.text("test.css").unwrap();
        assert!(!css.contains('\n') && css.contains("color"));
        assert!(!output.text("test.js").unwrap().contains("greeting"));
        let html = output.text("index.html").unwrap();
        assert!(html.starts_with("<!doctype html>") || html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("Hello") && !html.contains("\n    "));
    }

    #[test]
    fn test_javascript_minification_is_deterministic() {
        let source = "const first = 'dark'; const second = 'ready'; const third = 'theme'; window.result = [first, second, third, first, second, third];";
        let expected = minify_javascript("a.js", source).unwrap();
        for _ in 0..20 {
            assert_eq!(minify_javascript("a.js", source).unwrap(), expected);
        }
    }

    #[test]
    fn test_invalid_javascript_is_an_error() {
        assert!(matches!(
            minify_javascript("broken.js", "function ("),
            Err(BambooError::Minify { .. })
        ));
    }

    #[test]
    fn test_sass_compiles_and_partials_are_removed() {
        let mut output = SiteOutput::default();
        output.insert_text(
            "css/main.scss",
            "$color: red;\nbody { color: $color; }".to_string(),
        );
        output.insert_text("css/_partial.scss", "$unused: 1;".to_string());

        process_assets(&mut output, &config(false, false)).unwrap();

        assert!(output.text("css/main.css").unwrap().contains("color: red"));
        assert!(!output.contains("css/main.scss"));
        assert!(!output.contains("css/_partial.scss"));
    }
}
