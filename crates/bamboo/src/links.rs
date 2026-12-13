//! Internal link validation on the in-memory [`SiteOutput`]: reports
//! references in HTML files that resolve to no file of the output.

use crate::error::Result;
use crate::output::{OutputFile, SiteOutput, has_extension};
use crate::routes::base_path;
use std::collections::HashSet;
use std::path::PathBuf;

/// A single broken-link finding from [`validate_internal_links`].
pub struct LinkWarning {
    /// Output path of the HTML file containing the offending link.
    pub source: PathBuf,
    /// The `href` value that couldn't be resolved, without the base URL.
    pub href: String,
}

impl std::fmt::Display for LinkWarning {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let source_display = self.source.to_string_lossy().replace('\\', "/");
        write!(
            formatter,
            "broken link '{}' in {}",
            self.href, source_display
        )
    }
}

/// Checks every HTML file of `output` and returns the internal references
/// that resolve to no file of the output. External links (another host, or
/// a path outside the path of `base_url`), special schemes and
/// fragment-only links (`#anchor`) are skipped.
///
/// `ignore_prefixes` lists path prefixes (e.g. `"/other-project"`) that the
/// validator should treat as external even when they appear to share the
/// configured `base_url`. Useful when the site shares a domain with
/// sibling deployments.
pub fn validate_internal_links(
    output: &SiteOutput,
    base_url: &str,
    ignore_prefixes: &[String],
) -> Result<Vec<LinkWarning>> {
    let mut warnings = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let base_url_trimmed = base_url.trim_end_matches('/');

    for (path, file) in output.files() {
        if !has_extension(path, &["html"]) || matches!(file, OutputFile::Image(_)) {
            continue;
        }
        let bytes = output.read_bytes(path)?;
        let content = String::from_utf8_lossy(&bytes);

        for href in extract_hrefs(&content) {
            let Some(normalized) = normalize_href(&href, base_url_trimmed) else {
                continue;
            };

            let clean = normalized.split(['#', '?']).next().unwrap_or(normalized);
            if clean.is_empty() || is_ignored(clean, ignore_prefixes) {
                continue;
            }

            if !seen.insert((path.clone(), clean.to_string())) {
                continue;
            }

            if !link_resolves(output, clean) {
                warnings.push(LinkWarning {
                    source: PathBuf::from(path),
                    href: clean.to_string(),
                });
            }
        }
    }

    warnings.sort_by(|a, b| a.source.cmp(&b.source).then_with(|| a.href.cmp(&b.href)));

    Ok(warnings)
}

fn is_ignored(path: &str, ignore_prefixes: &[String]) -> bool {
    ignore_prefixes.iter().any(|prefix| {
        let trimmed = prefix.trim_end_matches('/');
        if trimmed.is_empty() {
            return false;
        }
        path == trimmed
            || path.starts_with(&format!("{trimmed}/"))
            || path.starts_with(&format!("{trimmed}#"))
    })
}

fn strip_site_prefix<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(prefix)?;
    if rest.is_empty() {
        Some("/")
    } else if rest.starts_with(['/', '#', '?']) {
        Some(rest)
    } else {
        None
    }
}

fn normalize_href<'a>(href: &'a str, base_url: &str) -> Option<&'a str> {
    if href.is_empty() || href.starts_with('#') || href.starts_with("//") {
        return None;
    }
    if href.starts_with("mailto:")
        || href.starts_with("tel:")
        || href.starts_with("javascript:")
        || href.starts_with("data:")
    {
        return None;
    }
    if !base_url.is_empty()
        && let Some(path) = strip_site_prefix(href, base_url)
    {
        return Some(path);
    }
    if href.starts_with("http://") || href.starts_with("https://") {
        return None;
    }
    if href.starts_with('/') {
        let base_path = base_path(base_url);
        if base_path.is_empty() {
            return Some(href);
        }
        return strip_site_prefix(href, base_path);
    }
    None
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Some(high) = (bytes[index + 1] as char).to_digit(16)
            && let Some(low) = (bytes[index + 2] as char).to_digit(16)
        {
            decoded.push((high * 16 + low) as u8);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn link_resolves(output: &SiteOutput, href: &str) -> bool {
    let decoded = percent_decode(href);
    let clean = decoded.trim_start_matches('/');

    if clean.is_empty() {
        return output.contains("index.html");
    }
    if output.contains(clean) {
        return true;
    }
    let trimmed = clean.trim_end_matches('/');
    output.contains(&format!("{trimmed}/index.html"))
}

fn extract_hrefs(html: &str) -> Vec<String> {
    let mut hrefs = Vec::new();
    let bytes = html.as_bytes();
    let length = bytes.len();
    let mut position = 0;

    while position < length {
        if let Some(offset) = find_subsequence(&bytes[position..], b"href=") {
            position += offset + 5;
            if position >= length {
                break;
            }
            let quote = bytes[position];
            if quote != b'"' && quote != b'\'' {
                continue;
            }
            position += 1;
            let start = position;
            while position < length && bytes[position] != quote {
                position += 1;
            }
            if position < length {
                let href = String::from_utf8_lossy(&bytes[start..position]).to_string();
                hrefs.push(href);
                position += 1;
            }
        } else {
            break;
        }
    }

    hrefs
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_hrefs_double_quotes() {
        let html = r#"<a href="/about/">About</a>"#;
        let hrefs = extract_hrefs(html);
        assert_eq!(hrefs, vec!["/about/"]);
    }

    #[test]
    fn test_extract_hrefs_single_quotes() {
        let html = "<a href='/about/'>About</a>";
        let hrefs = extract_hrefs(html);
        assert_eq!(hrefs, vec!["/about/"]);
    }

    #[test]
    fn test_extract_hrefs_multiple() {
        let html = r#"<a href="/a/">A</a><a href="/b/">B</a>"#;
        let hrefs = extract_hrefs(html);
        assert_eq!(hrefs, vec!["/a/", "/b/"]);
    }

    #[test]
    fn test_extract_hrefs_with_external() {
        let html = r#"<a href="https://example.com">Ext</a><a href="/local/">Local</a>"#;
        let hrefs = extract_hrefs(html);
        assert_eq!(hrefs, vec!["https://example.com", "/local/"]);
    }

    #[test]
    fn test_normalize_href_bare_path() {
        assert_eq!(
            normalize_href("/about/", "https://example.com"),
            Some("/about/")
        );
    }

    #[test]
    fn test_normalize_href_with_base_url() {
        assert_eq!(
            normalize_href("https://example.com/about/", "https://example.com"),
            Some("/about/")
        );
    }

    #[test]
    fn test_normalize_href_base_url_root() {
        assert_eq!(
            normalize_href("https://example.com", "https://example.com"),
            Some("/")
        );
        assert_eq!(
            normalize_href("https://example.com/", "https://example.com"),
            Some("/")
        );
    }

    #[test]
    fn test_normalize_href_external() {
        assert_eq!(
            normalize_href("https://other.com/path", "https://example.com"),
            None
        );
    }

    #[test]
    fn test_normalize_href_skips_special_schemes() {
        assert_eq!(normalize_href("mailto:user@example.com", ""), None);
        assert_eq!(normalize_href("tel:+1234567890", ""), None);
        assert_eq!(normalize_href("javascript:void(0)", ""), None);
        assert_eq!(normalize_href("data:text/html,hi", ""), None);
    }

    #[test]
    fn test_normalize_href_anchor_only() {
        assert_eq!(normalize_href("#section", ""), None);
    }

    #[test]
    fn test_normalize_href_empty() {
        assert_eq!(normalize_href("", ""), None);
    }

    #[test]
    fn test_normalize_href_protocol_relative() {
        assert_eq!(normalize_href("//cdn.example.com/js/app.js", ""), None);
    }

    #[test]
    fn test_normalize_href_base_url_with_fragment() {
        assert_eq!(
            normalize_href("https://example.com/about/#team", "https://example.com"),
            Some("/about/#team")
        );
    }

    fn output(files: &[(&str, &str)]) -> SiteOutput {
        let mut output = SiteOutput::default();
        for (path, text) in files {
            output.insert_text(*path, text.to_string());
        }
        output
    }

    fn warnings(files: &[(&str, &str)], base_url: &str, ignore: &[String]) -> Vec<String> {
        validate_internal_links(&output(files), base_url, ignore)
            .unwrap()
            .into_iter()
            .map(|warning| warning.href)
            .collect()
    }

    #[test]
    fn test_link_resolution() {
        let site = output(&[
            ("index.html", ""),
            ("about/index.html", ""),
            ("style.css", ""),
            ("files/my report.pdf", ""),
        ]);
        assert!(link_resolves(&site, "/"));
        assert!(link_resolves(&site, "/about/"));
        assert!(link_resolves(&site, "/about"));
        assert!(link_resolves(&site, "/style.css"));
        assert!(link_resolves(&site, "/files/my%20report.pdf"));
        assert!(!link_resolves(&site, "/nonexistent/"));
    }

    #[test]
    fn test_validate_finds_broken_and_skips_valid() {
        let files = [
            (
                "index.html",
                r##"<a href="/about/">A</a><a href="/missing/">B</a><a href="/missing/">C</a><a href="/about/#team">D</a><a href="/about/?tab=1">E</a><a href="#top">F</a><a href="https://other.com">G</a>"##,
            ),
            ("about/index.html", ""),
        ];
        assert_eq!(
            warnings(&files, "https://example.com", &[]),
            vec!["/missing/"]
        );
    }

    #[test]
    fn test_validate_checks_base_url_prefixed_links() {
        let files = [
            (
                "index.html",
                r#"<a href="https://example.com/missing/">A</a><a href="https://example.com/about/">B</a>"#,
            ),
            ("about/index.html", ""),
        ];
        assert_eq!(
            warnings(&files, "https://example.com", &[]),
            vec!["/missing/"]
        );
    }

    #[test]
    fn test_validate_with_base_url_path() {
        let files = [
            (
                "index.html",
                r#"<a href="/blog/about/">A</a><a href="https://example.com/blog/missing/">B</a><a href="/other-site/">C</a><a href="/blog">D</a>"#,
            ),
            ("about/index.html", ""),
        ];
        assert_eq!(
            warnings(&files, "https://example.com/blog", &[]),
            vec!["/missing/"]
        );
    }

    #[test]
    fn test_validate_respects_ignore_prefixes() {
        let files = [(
            "index.html",
            r#"<a href="https://example.com/sibling/">S</a><a href="https://example.com/sibling/page">D</a><a href="/broken/">B</a>"#,
        )];
        let ignore = vec!["/sibling".to_string()];
        assert_eq!(
            warnings(&files, "https://example.com", &ignore),
            vec!["/broken/"]
        );
    }

    #[test]
    fn test_is_ignored_variants() {
        let ignore = vec!["/nightshade".to_string(), "/book/".to_string()];
        assert!(is_ignored("/nightshade", &ignore));
        assert!(is_ignored("/nightshade/", &ignore));
        assert!(is_ignored("/nightshade/demo", &ignore));
        assert!(is_ignored("/book", &ignore));
        assert!(is_ignored("/book/ch1/", &ignore));
        assert!(!is_ignored("/nightshade-book", &ignore));
        assert!(!is_ignored("/other", &ignore));
    }
}
