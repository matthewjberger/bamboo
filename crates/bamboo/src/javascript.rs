//! JavaScript minification with oxc, for script files and for inline
//! `<script>` elements in HTML.

use oxc_allocator::Allocator;
use oxc_codegen::{Codegen, CodegenOptions};
use oxc_minifier::{CompressOptions, MangleOptions, Minifier, MinifierOptions};
use oxc_parser::Parser;
use oxc_span::SourceType;

use crate::error::{BambooError, Result};

const JAVASCRIPT_MIME_TYPES: &[&str] = &[
    "application/ecmascript",
    "application/javascript",
    "application/x-ecmascript",
    "application/x-javascript",
    "text/ecmascript",
    "text/javascript",
    "text/javascript1.0",
    "text/javascript1.1",
    "text/javascript1.2",
    "text/javascript1.3",
    "text/javascript1.4",
    "text/javascript1.5",
    "text/jscript",
    "text/livescript",
    "text/x-ecmascript",
    "text/x-javascript",
];

const SCRIPT_OPEN: &str = "<script";
const SCRIPT_CLOSE: &str = "</script";

pub(crate) fn minify_file(path: &str, source: &str) -> Result<String> {
    let source_type = if path.ends_with(".mjs") {
        SourceType::mjs()
    } else {
        SourceType::unambiguous()
    };
    minify(path, source, source_type)
}

pub(crate) fn minify_inline_scripts(path: &str, html: &str) -> Result<Option<String>> {
    let lowercase = html.to_ascii_lowercase();
    let mut output = String::with_capacity(html.len());
    let mut copied_until = 0;
    let mut cursor = 0;

    while let Some(offset) = lowercase[cursor..].find('<') {
        let tag_start = cursor + offset;
        let rest = &lowercase[tag_start..];
        if rest.starts_with("<!--") {
            cursor = rest
                .find("-->")
                .map_or(html.len(), |end| tag_start + end + 3);
            continue;
        }
        if !is_tag_named(rest, SCRIPT_OPEN) {
            cursor = tag_start + 1;
            continue;
        }
        let attributes_start = tag_start + SCRIPT_OPEN.len();
        let Some(tag_end) = find_tag_end(html, attributes_start) else {
            break;
        };
        let content_start = tag_end + 1;
        let Some(content_end) = find_script_close(&lowercase, content_start) else {
            break;
        };
        cursor = content_end;

        let attributes = &html[attributes_start..tag_end];
        let Some(source_type) = inline_source_type(attribute_value(attributes, "type")) else {
            continue;
        };
        let source = html[content_start..content_end].trim();
        if source.is_empty() {
            continue;
        }
        let minified = minify(path, source, source_type)?;
        if minified.len() >= source.len() {
            continue;
        }
        output.push_str(&html[copied_until..content_start]);
        output.push_str(&minified);
        copied_until = content_end;
    }

    if copied_until == 0 {
        return Ok(None);
    }
    output.push_str(&html[copied_until..]);
    Ok(Some(output))
}

fn minify(path: &str, source: &str, source_type: SourceType) -> Result<String> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if let Some(error) = parsed.diagnostics.first() {
        return Err(BambooError::Minify {
            path: path.to_string(),
            message: error.to_string(),
        });
    }
    let mut program = parsed.program;
    Minifier::new(MinifierOptions {
        mangle: Some(MangleOptions::default()),
        mangle_properties: None,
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

fn is_tag_named(lowercase_rest: &str, name: &str) -> bool {
    lowercase_rest.starts_with(name)
        && lowercase_rest[name.len()..]
            .chars()
            .next()
            .is_some_and(|character| {
                character.is_ascii_whitespace() || character == '>' || character == '/'
            })
}

fn find_tag_end(html: &str, from: usize) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (offset, character) in html[from..].char_indices() {
        match quote {
            Some(open) if character == open => quote = None,
            Some(_) => {}
            None if character == '"' || character == '\'' => quote = Some(character),
            None if character == '>' => return Some(from + offset),
            None => {}
        }
    }
    None
}

fn find_script_close(lowercase: &str, from: usize) -> Option<usize> {
    let mut search_from = from;
    while let Some(offset) = lowercase[search_from..].find(SCRIPT_CLOSE) {
        let position = search_from + offset;
        if is_tag_named(&lowercase[position..], SCRIPT_CLOSE) {
            return Some(position);
        }
        search_from = position + SCRIPT_CLOSE.len();
    }
    None
}

fn attribute_value<'a>(attributes: &'a str, wanted: &str) -> Option<&'a str> {
    let mut rest = attributes;
    loop {
        rest = rest.trim_start_matches(|character: char| {
            character.is_ascii_whitespace() || character == '/'
        });
        if rest.is_empty() {
            return None;
        }
        let name_end = rest
            .find(|character: char| {
                character.is_ascii_whitespace() || character == '=' || character == '/'
            })
            .unwrap_or(rest.len());
        let name = &rest[..name_end];
        rest = rest[name_end..].trim_start();
        let mut value = "";
        if let Some(after_equals) = rest.strip_prefix('=') {
            let after_equals = after_equals.trim_start();
            let (parsed, remaining) = match after_equals.chars().next() {
                Some(quote @ ('"' | '\'')) => {
                    let inner = &after_equals[1..];
                    let end = inner.find(quote).unwrap_or(inner.len());
                    (&inner[..end], &inner[(end + 1).min(inner.len())..])
                }
                _ => {
                    let end = after_equals
                        .find(|character: char| character.is_ascii_whitespace())
                        .unwrap_or(after_equals.len());
                    (&after_equals[..end], &after_equals[end..])
                }
            };
            value = parsed;
            rest = remaining;
        }
        if name.eq_ignore_ascii_case(wanted) {
            return Some(value);
        }
    }
}

fn inline_source_type(type_attribute: Option<&str>) -> Option<SourceType> {
    let Some(value) = type_attribute else {
        return Some(SourceType::script());
    };
    let value = value.trim().to_ascii_lowercase();
    if value.is_empty() || JAVASCRIPT_MIME_TYPES.contains(&value.as_str()) {
        Some(SourceType::script())
    } else if value == "module" {
        Some(SourceType::mjs())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_file_minification_is_deterministic() {
        let source = "const first = 'dark'; const second = 'ready'; const third = 'theme'; window.result = [first, second, third, first, second, third];";
        let expected = minify_file("a.js", source).unwrap();
        for _ in 0..20 {
            assert_eq!(minify_file("a.js", source).unwrap(), expected);
        }
    }

    #[test]
    fn test_invalid_javascript_is_an_error() {
        assert!(matches!(
            minify_file("broken.js", "function ("),
            Err(BambooError::Minify { .. })
        ));
    }

    #[test]
    fn test_classic_script_keeps_top_level_names() {
        let source =
            "function toggleTheme() { var current = 1; return current; }\nvar sharedValue = 2;";
        let minified = minify_file("a.js", source).unwrap();
        assert!(minified.contains("toggleTheme"));
        assert!(minified.contains("sharedValue"));
        assert!(!minified.contains("current"));
    }

    #[test]
    fn test_file_with_exports_is_a_module() {
        let source =
            "import { helper } from './helper.js';\nexport function run() { return helper(); }";
        let minified = minify_file("a.js", source).unwrap();
        assert!(minified.contains("export"));
    }

    #[test]
    fn test_inline_scripts_are_minified_by_type() {
        let html = concat!(
            "<p>a</p><script>\n  function toggleTheme() {\n    var current = 1;\n    return current;\n  }\n</script>",
            "<script type=\"application/ld+json\">\n  { \"name\": \"value\" }\n</script>",
            "<script type=module>\n  import { helper } from \"/helper.js\";\n  helper();\n</script>",
            "<!-- <script>broken (</script> -->",
            "<script src=\"/app.js\"></script>"
        );
        let result = minify_inline_scripts("index.html", html).unwrap().unwrap();
        assert!(result.contains("function toggleTheme(){"));
        assert!(!result.contains("current"));
        assert!(result.contains(
            "<script type=\"application/ld+json\">\n  { \"name\": \"value\" }\n</script>"
        ));
        assert!(
            result.contains(
                "<script type=module>import{helper}from\"/helper.js\";helper();</script>"
            )
        );
        assert!(result.contains("<!-- <script>broken (</script> -->"));
        assert!(result.contains("<script src=\"/app.js\"></script>"));
    }

    #[test]
    fn test_inline_script_error_names_the_page() {
        let result = minify_inline_scripts("posts/a/index.html", "<script>function (</script>");
        assert!(matches!(
            result,
            Err(BambooError::Minify { path, .. }) if path == "posts/a/index.html"
        ));
    }

    #[test]
    fn test_html_without_scripts_is_unchanged() {
        assert_eq!(
            minify_inline_scripts("index.html", "<p>no scripts</p>").unwrap(),
            None
        );
    }

    #[test]
    fn test_attribute_value() {
        assert_eq!(
            attribute_value(" defer type='module' src=x.js", "type"),
            Some("module")
        );
        assert_eq!(
            attribute_value(" TYPE=text/javascript", "type"),
            Some("text/javascript")
        );
        assert_eq!(attribute_value(" async", "type"), None);
        assert_eq!(
            attribute_value(" data-type=\"x\" type=\"\"", "type"),
            Some("")
        );
    }
}
