//! Client-side search index generation. Produces a `search-index.json` file
//! that the Fuse.js-based search page in the default theme consumes.

use std::path::Path;

use serde::Serialize;

use crate::error::Result;
use crate::routes::NOT_FOUND_SLUG;
use crate::types::Site;

/// One entry in the generated `search-index.json`. Consumed by the Fuse.js
/// search page in the default theme.
#[derive(Serialize)]
pub struct SearchEntry {
    /// Page or post title.
    pub title: String,
    /// Resolved URL (prefixed with the site base URL).
    pub url: String,
    /// Tags, for faceted filtering.
    pub tags: Vec<String>,
    /// ISO-8601 date string (empty for pages without a date).
    pub date: String,
    /// Short plain-text excerpt.
    pub excerpt: String,
    /// Plain-text body used for full-text matching.
    pub content: String,
}

fn decode_numeric_entities(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut remaining = input;

    while let Some(ampersand_position) = remaining.find("&#") {
        result.push_str(&remaining[..ampersand_position]);
        remaining = &remaining[ampersand_position..];

        if let Some(semicolon_position) = remaining[..remaining.len().min(12)].find(';') {
            let entity = &remaining[2..semicolon_position];
            let codepoint = if entity.starts_with('x') || entity.starts_with('X') {
                u32::from_str_radix(&entity[1..], 16).ok()
            } else {
                entity.parse::<u32>().ok()
            };

            if let Some(codepoint) = codepoint.and_then(char::from_u32) {
                result.push(codepoint);
                remaining = &remaining[semicolon_position + 1..];
                continue;
            }
        }

        result.push_str("&#");
        remaining = &remaining[2..];
    }

    result.push_str(remaining);
    result
}

/// Strips HTML tags from `html` and decodes numeric character references,
/// producing the plain text used in search-index entries.
pub fn strip_html_tags(html: &str) -> String {
    let mut output = String::with_capacity(html.len());
    let mut inside_tag = false;
    let mut skip_content = false;
    let mut tag_name_buffer = String::new();
    let mut collecting_tag_name = false;
    let mut is_closing_tag = false;

    for character in html.chars() {
        match character {
            '<' => {
                inside_tag = true;
                collecting_tag_name = true;
                is_closing_tag = false;
                tag_name_buffer.clear();
            }
            '>' => {
                inside_tag = false;
                collecting_tag_name = false;
                let tag_lower = tag_name_buffer.to_lowercase();
                if !is_closing_tag && (tag_lower == "script" || tag_lower == "style") {
                    skip_content = true;
                } else if is_closing_tag && (tag_lower == "script" || tag_lower == "style") {
                    skip_content = false;
                }
            }
            '/' if inside_tag && tag_name_buffer.is_empty() => {
                is_closing_tag = true;
            }
            ' ' | '\t' | '\n' | '\r' if inside_tag => {
                collecting_tag_name = false;
            }
            _ if inside_tag && collecting_tag_name => {
                tag_name_buffer.push(character);
            }
            _ if !inside_tag && !skip_content => output.push(character),
            _ => {}
        }
    }

    let named_decoded = output
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");

    let decoded = decode_numeric_entities(&named_decoded);

    let mut result = String::with_capacity(decoded.len());
    let mut previous_was_whitespace = false;

    for character in decoded.chars() {
        if character.is_whitespace() {
            if !previous_was_whitespace {
                result.push(' ');
            }
            previous_was_whitespace = true;
        } else {
            result.push(character);
            previous_was_whitespace = false;
        }
    }

    result.trim().to_string()
}

const MAX_SEARCH_CONTENT_CHARS: usize = 5000;

fn truncate_content(content: &str, max_chars: usize) -> String {
    if content.chars().count() <= max_chars {
        return content.to_string();
    }
    content.chars().take(max_chars).collect()
}

/// Writes `search-index.json` into `output_dir`, containing one
/// [`SearchEntry`] per page and post.
pub fn generate_search_index(site: &Site, output_dir: &Path) -> Result<()> {
    let base_url = site.config.base_url.trim_end_matches('/');
    let mut entries: Vec<SearchEntry> = Vec::new();

    if let Some(ref home) = site.home {
        entries.push(SearchEntry {
            title: home.content.title.clone(),
            url: format!("{base_url}{}", home.content.url),
            tags: Vec::new(),
            date: String::new(),
            excerpt: String::new(),
            content: truncate_content(
                &strip_html_tags(&home.content.html),
                MAX_SEARCH_CONTENT_CHARS,
            ),
        });
    }

    for post in &site.posts {
        entries.push(SearchEntry {
            title: post.content.title.clone(),
            url: format!("{base_url}{}", post.content.url),
            tags: post.tags.clone(),
            date: post.date.format("%Y-%m-%d").to_string(),
            excerpt: post.content.excerpt.clone().unwrap_or_default(),
            content: truncate_content(
                &strip_html_tags(&post.content.html),
                MAX_SEARCH_CONTENT_CHARS,
            ),
        });
    }

    for page in &site.pages {
        if page.content.slug == NOT_FOUND_SLUG {
            continue;
        }
        entries.push(SearchEntry {
            title: page.content.title.clone(),
            url: format!("{base_url}{}", page.content.url),
            tags: Vec::new(),
            date: String::new(),
            excerpt: String::new(),
            content: truncate_content(
                &strip_html_tags(&page.content.html),
                MAX_SEARCH_CONTENT_CHARS,
            ),
        });
    }

    let mut collection_names: Vec<&String> = site.collections.keys().collect();
    collection_names.sort();
    for collection in collection_names
        .into_iter()
        .map(|name| &site.collections[name])
    {
        for item in &collection.items {
            entries.push(SearchEntry {
                title: item.content.title.clone(),
                url: format!("{base_url}{}", item.content.url),
                tags: Vec::new(),
                date: String::new(),
                excerpt: String::new(),
                content: truncate_content(
                    &strip_html_tags(&item.content.html),
                    MAX_SEARCH_CONTENT_CHARS,
                ),
            });
        }
    }

    let json = serde_json::to_string_pretty(&entries).map_err(std::io::Error::other)?;
    std::fs::write(output_dir.join("search-index.json"), json)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_html_tags_basic() {
        assert_eq!(strip_html_tags("<p>hello</p>"), "hello");
        assert_eq!(strip_html_tags("<b>bold</b> text"), "bold text");
    }

    #[test]
    fn test_strip_html_tags_script_and_style() {
        assert_eq!(
            strip_html_tags("<p>before</p><script>alert('x')</script><p>after</p>"),
            "beforeafter"
        );
        assert_eq!(
            strip_html_tags("<style>.foo { color: red; }</style><p>visible</p>"),
            "visible"
        );
    }

    #[test]
    fn test_strip_html_tags_entities() {
        assert_eq!(strip_html_tags("&lt;tag&gt;"), "<tag>");
        assert_eq!(strip_html_tags("&amp;"), "&");
        assert_eq!(strip_html_tags("&quot;quoted&quot;"), "\"quoted\"");
    }

    #[test]
    fn test_strip_html_tags_numeric_entities() {
        assert_eq!(strip_html_tags("&#65;"), "A");
        assert_eq!(strip_html_tags("&#x41;"), "A");
    }

    #[test]
    fn test_strip_html_tags_whitespace_normalization() {
        assert_eq!(strip_html_tags("hello   world"), "hello world");
        assert_eq!(strip_html_tags("  leading  trailing  "), "leading trailing");
    }

    #[test]
    fn test_truncate_content_short() {
        assert_eq!(truncate_content("hello", 10), "hello");
    }

    #[test]
    fn test_truncate_content_long() {
        let result = truncate_content("hello world", 5);
        assert_eq!(result, "hello");
    }

    #[test]
    fn test_generate_search_index() {
        use crate::types::*;
        use std::collections::HashMap;

        let site = Site {
            config: SiteConfig {
                title: "Test".to_string(),
                base_url: "https://example.com".to_string(),
                description: None,
                author: None,
                language: None,
                posts_per_page: 10,
                minify: false,
                fingerprint: false,
                images: None,
                syntax_theme: crate::types::default_syntax_theme(),
                taxonomies: crate::types::default_taxonomies(),
                math: false,
                favicon: None,
                link_check_ignore: Vec::new(),
                extra: HashMap::new(),
            },
            home: None,
            pages: vec![],
            posts: vec![],
            collections: HashMap::new(),
            data: HashMap::new(),
            assets: vec![],
        };

        let output_dir = tempfile::TempDir::new().unwrap();
        generate_search_index(&site, output_dir.path()).unwrap();

        let index_path = output_dir.path().join("search-index.json");
        assert!(index_path.exists());
        let content = std::fs::read_to_string(&index_path).unwrap();
        let entries: Vec<serde_json::Value> = serde_json::from_str(&content).unwrap();
        assert!(entries.is_empty());

        let mut site = site;
        site.config.base_url = "https://example.com/blog".to_string();
        site.pages.push(Page {
            content: Content {
                slug: "about".to_string(),
                title: "About".to_string(),
                url: "/about-me/".to_string(),
                ..Content::default()
            },
            draft: false,
            redirect_from: Vec::new(),
        });
        generate_search_index(&site, output_dir.path()).unwrap();
        let content = std::fs::read_to_string(&index_path).unwrap();
        let entries: Vec<serde_json::Value> = serde_json::from_str(&content).unwrap();
        assert_eq!(entries[0]["url"], "https://example.com/blog/about-me/");
    }
}
