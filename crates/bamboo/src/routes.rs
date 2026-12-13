use crate::error::{BambooError, Result};
use crate::parsing::parse_date_from_filename;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(crate) const HOME_SLUG: &str = "index";
pub(crate) const NOT_FOUND_SLUG: &str = "404";
pub(crate) const POSTS_DIRECTORY: &str = "posts";
pub(crate) const SECTION_INDEX_STEM: &str = "_index";
pub(crate) const SECTION_INDEX_FILE: &str = "_index.md";
pub(crate) const COLLECTION_MARKER_FILE: &str = "_collection.toml";
pub(crate) const INDEX_FILE: &str = "index.html";
pub(crate) const NOT_FOUND_FILE: &str = "404.html";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SourceKind {
    Page,
    Post,
    CollectionItem { collection: String },
}

#[derive(Debug, Clone)]
pub(crate) struct Route {
    pub(crate) slug: String,
    pub(crate) url: String,
    pub(crate) output_path: PathBuf,
}

pub(crate) fn base_path(base_url: &str) -> &str {
    let without_scheme = base_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(base_url);
    match without_scheme.find('/') {
        Some(index) => without_scheme[index..].trim_end_matches('/'),
        None => "",
    }
}

pub(crate) fn content_key(relative: &Path) -> String {
    relative.to_string_lossy().replace('\\', "/")
}

fn file_stem(relative: &Path) -> String {
    relative
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn parent_key(relative: &Path) -> String {
    relative.parent().map(content_key).unwrap_or_default()
}

fn join_slug(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        name.to_string()
    } else {
        format!("{directory}/{name}")
    }
}

pub(crate) fn page_slug(relative_to_content: &Path) -> String {
    let directory = parent_key(relative_to_content);
    let stem = file_stem(relative_to_content);
    if stem == SECTION_INDEX_STEM || stem == HOME_SLUG {
        if directory.is_empty() {
            HOME_SLUG.to_string()
        } else {
            directory
        }
    } else {
        join_slug(&directory, &stem)
    }
}

pub(crate) fn title_fallback(relative: &Path) -> String {
    match file_stem(relative).as_str() {
        SECTION_INDEX_STEM => HOME_SLUG.to_string(),
        stem => stem.to_string(),
    }
}

pub(crate) fn post_slug_and_date(relative_to_content: &Path) -> (String, Option<String>) {
    let stem = file_stem(relative_to_content);
    match parse_date_from_filename(&stem) {
        Some((date, slug)) => (slug, Some(date)),
        None => (stem, None),
    }
}

pub(crate) fn collection_item_slug(relative_to_collection: &Path) -> String {
    join_slug(
        &parent_key(relative_to_collection),
        &file_stem(relative_to_collection),
    )
}

pub(crate) fn route(kind: &SourceKind, slug: String, permalink: Option<&str>) -> Route {
    if let Some(permalink) = permalink {
        let clean = permalink.trim_matches('/');
        let (url, output_path) = if clean.is_empty() {
            ("/".to_string(), PathBuf::from(INDEX_FILE))
        } else {
            (format!("/{clean}/"), PathBuf::from(clean).join(INDEX_FILE))
        };
        return Route {
            slug,
            url,
            output_path,
        };
    }

    let (url, output_path) = match kind {
        SourceKind::Page if slug == HOME_SLUG => ("/".to_string(), PathBuf::from(INDEX_FILE)),
        SourceKind::Page if slug == NOT_FOUND_SLUG => {
            (format!("/{NOT_FOUND_FILE}"), PathBuf::from(NOT_FOUND_FILE))
        }
        SourceKind::Page => (format!("/{slug}/"), PathBuf::from(&slug).join(INDEX_FILE)),
        SourceKind::Post => (
            format!("/{POSTS_DIRECTORY}/{slug}/"),
            PathBuf::from(POSTS_DIRECTORY).join(&slug).join(INDEX_FILE),
        ),
        SourceKind::CollectionItem { collection } => (
            format!("/{collection}/{slug}/"),
            PathBuf::from(collection).join(&slug).join(INDEX_FILE),
        ),
    };
    Route {
        slug,
        url,
        output_path,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LinkTarget {
    Url(String),
    Ambiguous,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ContentLinks {
    by_path: HashMap<String, String>,
    by_short_name: HashMap<String, LinkTarget>,
}

impl ContentLinks {
    pub(crate) fn insert(&mut self, relative_to_content: &Path, url: &str) {
        let key = content_key(relative_to_content);
        if let Some(without_extension) = key.strip_suffix(".md") {
            self.by_path
                .insert(without_extension.to_string(), url.to_string());
        }
        self.by_path.insert(key, url.to_string());

        if let Some(filename) = relative_to_content.file_name() {
            let filename = filename.to_string_lossy().to_string();
            let target = match self.by_short_name.get(&filename) {
                Some(LinkTarget::Url(existing)) if existing != url => LinkTarget::Ambiguous,
                Some(existing) => existing.clone(),
                None => LinkTarget::Url(url.to_string()),
            };
            self.by_short_name.insert(filename, target);
        }
    }

    pub(crate) fn resolve_path(&self, relative_to_content: &str) -> Result<&str> {
        let key = relative_to_content.replace('\\', "/");
        self.by_path
            .get(key.trim_start_matches('/'))
            .map(String::as_str)
            .ok_or_else(|| BambooError::BrokenReference {
                reference: relative_to_content.to_string(),
            })
    }

    pub(crate) fn resolve_reference(&self, reference: &str) -> Result<&str> {
        if let Ok(url) = self.resolve_path(reference) {
            return Ok(url);
        }
        match self.by_short_name.get(reference) {
            Some(LinkTarget::Url(url)) => Ok(url),
            Some(LinkTarget::Ambiguous) => Err(BambooError::AmbiguousReference {
                reference: reference.to_string(),
            }),
            None => Err(BambooError::BrokenReference {
                reference: reference.to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_base_path() {
        assert_eq!(base_path("https://example.com"), "");
        assert_eq!(base_path("https://example.com/"), "");
        assert_eq!(base_path("https://example.com/blog/"), "/blog");
        assert_eq!(base_path("http://localhost:3000/a/b"), "/a/b");
        assert_eq!(base_path(""), "");
    }

    #[test]
    fn test_page_slugs() {
        assert_eq!(page_slug(Path::new("_index.md")), "index");
        assert_eq!(page_slug(Path::new("about.md")), "about");
        assert_eq!(page_slug(Path::new("guides/_index.md")), "guides");
        assert_eq!(page_slug(Path::new("index.md")), "index");
        assert_eq!(page_slug(Path::new("guides/index.md")), "guides");
        assert_eq!(page_slug(Path::new("guides/intro.md")), "guides/intro");
    }

    #[test]
    fn test_post_slugs() {
        assert_eq!(
            post_slug_and_date(Path::new("posts/2024/2024-01-15-hello.md")),
            ("hello".to_string(), Some("2024-01-15".to_string()))
        );
        assert_eq!(
            post_slug_and_date(Path::new("posts/plain.md")),
            ("plain".to_string(), None)
        );
    }

    #[test]
    fn test_routes_for_each_kind() {
        let home = route(&SourceKind::Page, "index".to_string(), None);
        assert_eq!(home.url, "/");
        assert_eq!(home.output_path, PathBuf::from("index.html"));

        let not_found = route(&SourceKind::Page, "404".to_string(), None);
        assert_eq!(not_found.url, "/404.html");
        assert_eq!(not_found.output_path, PathBuf::from("404.html"));

        let post = route(&SourceKind::Post, "hello".to_string(), None);
        assert_eq!(post.url, "/posts/hello/");

        let item = route(
            &SourceKind::CollectionItem {
                collection: "docs".to_string(),
            },
            "setup/install".to_string(),
            None,
        );
        assert_eq!(item.url, "/docs/setup/install/");
        assert_eq!(
            item.output_path,
            PathBuf::from("docs/setup/install/index.html")
        );

        let moved = route(&SourceKind::Post, "hello".to_string(), Some("/blog/hi/"));
        assert_eq!(moved.url, "/blog/hi/");
        assert_eq!(moved.output_path, PathBuf::from("blog/hi/index.html"));
    }

    #[test]
    fn test_links_resolve_by_path_and_name() {
        let mut links = ContentLinks::default();
        links.insert(Path::new("about.md"), "/about-me/");
        links.insert(Path::new("docs/intro.md"), "/docs/intro/");
        links.insert(Path::new("book/intro.md"), "/book/intro/");

        assert_eq!(links.resolve_path("about.md").unwrap(), "/about-me/");
        assert_eq!(links.resolve_reference("about").unwrap(), "/about-me/");
        assert_eq!(links.resolve_reference("about.md").unwrap(), "/about-me/");
        assert_eq!(
            links.resolve_reference("docs/intro.md").unwrap(),
            "/docs/intro/"
        );
        assert!(matches!(
            links.resolve_reference("intro.md"),
            Err(BambooError::AmbiguousReference { .. })
        ));
        assert!(matches!(
            links.resolve_path("missing.md"),
            Err(BambooError::BrokenReference { .. })
        ));
    }
}
