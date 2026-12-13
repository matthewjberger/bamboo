//! Site assembly: loads `bamboo.toml`, walks the content directory, parses
//! frontmatter, computes the URL of every content file, expands shortcodes,
//! and produces an in-memory [`Site`] tree ready to hand to the
//! [`theme`](crate::theme) renderer.

use crate::error::{BambooError, IoContext, Result};
use crate::fields::{ContentWarning, KnownFields};
use crate::parsing::{
    MarkdownRenderer, extract_excerpt, extract_frontmatter, parse_content_date, preprocess_math,
    reading_time, word_count,
};
use crate::routes::{
    COLLECTION_MARKER_FILE, ContentLinks, HOME_SLUG, POSTS_DIRECTORY, Route, SECTION_INDEX_FILE,
    SourceKind, collection_item_slug, page_slug, post_slug_and_date, route, title_fallback,
};
use crate::search::strip_html_tags;
use crate::shortcodes::ShortcodeProcessor;
use crate::site_data::{collect_assets, load_data};
use crate::types::{
    Collection, CollectionItem, Content, Frontmatter, Page, Post, Site, SiteConfig,
};
use chrono::{DateTime, Utc};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use walkdir::WalkDir;

const EXCERPT_LENGTH: usize = 200;

struct SourcePath {
    path: PathBuf,
    relative: PathBuf,
    kind: SourceKind,
}

enum ContentKind {
    Page,
    Post { date: DateTime<Utc> },
    CollectionItem { collection: String },
}

struct Source {
    path: PathBuf,
    relative: PathBuf,
    kind: ContentKind,
    frontmatter: Frontmatter,
    raw_content: String,
    fields: KnownFields,
    route: Route,
    title: String,
}

#[derive(Default)]
struct LoadedContent {
    home: Option<Page>,
    pages: Vec<Page>,
    posts: Vec<Post>,
    collections: BTreeMap<String, Collection>,
}

/// Builder for loading a bamboo site from disk. Reads `bamboo.toml`, walks
/// the content tree, parses frontmatter, expands shortcodes, and assembles
/// the in-memory [`Site`] that [`ThemeEngine`](crate::ThemeEngine) renders.
///
/// # Example
///
/// ```no_run
/// use bamboo_ssg::SiteBuilder;
///
/// let site = SiteBuilder::new("./my-site")
///     .base_url("https://example.com")
///     .include_drafts(false)
///     .build()?;
/// # Ok::<_, bamboo_ssg::BambooError>(())
/// ```
pub struct SiteBuilder {
    input_dir: PathBuf,
    include_drafts: bool,
    base_url_override: Option<String>,
    shortcode_processor: Option<ShortcodeProcessor>,
    renderer: Option<MarkdownRenderer>,
    math_enabled: bool,
    theme_templates_dir: Option<PathBuf>,
    warnings: Vec<ContentWarning>,
}

impl SiteBuilder {
    /// Creates a builder rooted at `input_dir` (the directory containing
    /// `bamboo.toml`).
    ///
    /// ```no_run
    /// use bamboo_ssg::SiteBuilder;
    /// let builder = SiteBuilder::new("./my-site");
    /// ```
    pub fn new(input_dir: impl AsRef<Path>) -> Self {
        Self {
            input_dir: input_dir.as_ref().to_path_buf(),
            include_drafts: false,
            base_url_override: None,
            shortcode_processor: None,
            renderer: None,
            math_enabled: false,
            theme_templates_dir: None,
            warnings: Vec::new(),
        }
    }

    /// If `true`, content marked `draft = true` is kept in the build output.
    /// Defaults to `false`.
    pub fn include_drafts(mut self, include: bool) -> Self {
        self.include_drafts = include;
        self
    }

    /// Overrides `bamboo.toml`'s `base_url`. Useful for building the same
    /// site at multiple deployment URLs (e.g. preview vs production).
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url_override = Some(url.into());
        self
    }

    /// Sets the directories to scan for custom shortcode templates, in
    /// place of the default. A template in a later directory replaces a
    /// template with the same name in an earlier one, and every directory
    /// replaces the built-in shortcodes. Without this call, the builder
    /// scans the site's own `templates/shortcodes/`.
    pub fn shortcode_dirs(mut self, dirs: &[PathBuf]) -> Result<Self> {
        self.shortcode_processor = Some(ShortcodeProcessor::new(dirs)?);
        Ok(self)
    }

    /// Points at a theme's `templates/` directory so shortcode `partials/`
    /// from the theme are available during shortcode expansion.
    pub fn theme_templates_dir(self, dir: impl AsRef<Path>) -> Self {
        Self {
            theme_templates_dir: Some(dir.as_ref().to_path_buf()),
            ..self
        }
    }

    /// Problems found in content files by the last [`SiteBuilder::build`]
    /// that do not stop the build, sorted by path.
    pub fn warnings(&self) -> &[ContentWarning] {
        &self.warnings
    }

    /// Loads the site and returns a fully-populated [`Site`]. Consumes no
    /// fields so the same builder can be reused for incremental rebuilds.
    pub fn build(&mut self) -> Result<Site> {
        self.warnings.clear();
        let mut config = self.load_config()?;

        if let Some(ref url) = self.base_url_override {
            config.base_url = url.trim_end_matches('/').to_string();
        }

        let mut renderer = MarkdownRenderer::with_theme(&config.syntax_theme)?;
        renderer.set_base_url(&config.base_url);
        self.math_enabled = config.math;

        if self.shortcode_processor.is_none() {
            let mut dirs = Vec::new();
            let site_shortcodes = self.input_dir.join("templates").join("shortcodes");
            if site_shortcodes.is_dir() {
                dirs.push(site_shortcodes);
            }
            self.shortcode_processor = Some(ShortcodeProcessor::new(&dirs)?);
        }

        let content_dir = self.input_dir.join("content");
        let sources = self.read_sources(&content_dir, &config)?;
        let links = Arc::new(build_links(&sources)?);
        renderer.set_links(Arc::clone(&links));
        self.renderer = Some(renderer);

        if let Some(ref mut processor) = self.shortcode_processor {
            processor.register_builtin_default_partials()?;
            if let Some(ref theme_templates) = self.theme_templates_dir {
                processor.register_partials_from_directory(theme_templates)?;
            }
            let site_templates = self.input_dir.join("templates");
            if site_templates.is_dir() {
                processor.register_partials_from_directory(&site_templates)?;
            }
            processor.set_links(links);
            processor.set_base_url(&config.base_url);
        }

        let mut loaded = self.render_sources(sources)?;
        let data = load_data(&self.input_dir)?;
        let assets = collect_assets(&self.input_dir)?;

        loaded.pages.sort_by(|a, b| {
            a.content
                .weight
                .cmp(&b.content.weight)
                .then_with(|| a.content.slug.cmp(&b.content.slug))
        });
        for collection in loaded.collections.values_mut() {
            collection.items.sort_by(|a, b| {
                a.content
                    .weight
                    .cmp(&b.content.weight)
                    .then_with(|| a.content.slug.cmp(&b.content.slug))
            });
        }
        loaded
            .posts
            .sort_by_key(|post| std::cmp::Reverse(post.date));

        Ok(Site {
            config,
            home: loaded.home,
            pages: loaded.pages,
            posts: loaded.posts,
            collections: loaded.collections,
            data,
            assets,
        })
    }

    fn load_config(&self) -> Result<SiteConfig> {
        let config_path = self.input_dir.join("bamboo.toml");

        if !config_path.exists() {
            return Err(BambooError::ConfigNotFound { path: config_path });
        }

        let content =
            fs::read_to_string(&config_path).io_context("reading config", &config_path)?;
        let mut config: SiteConfig =
            toml::from_str(&content).map_err(|error| BambooError::TomlParse {
                path: config_path.clone(),
                message: error.to_string(),
            })?;

        config.base_url = config.base_url.trim_end_matches('/').to_string();

        Ok(config)
    }

    fn read_sources(&mut self, content_dir: &Path, config: &SiteConfig) -> Result<Vec<Source>> {
        if !content_dir.exists() {
            return Ok(Vec::new());
        }

        let source_paths = discover_sources(content_dir)?;
        let no_taxonomies: Vec<String> = Vec::new();
        let post_taxonomies: Vec<String> = config.taxonomies.keys().cloned().collect();

        let read: Vec<(Source, Vec<ContentWarning>)> = source_paths
            .into_par_iter()
            .map(|source_path| {
                let taxonomy_names = match source_path.kind {
                    SourceKind::Post => &post_taxonomies,
                    _ => &no_taxonomies,
                };
                read_source(source_path, taxonomy_names)
            })
            .collect::<Result<Vec<_>>>()?;

        let mut sources = Vec::with_capacity(read.len());
        for (source, warnings) in read {
            self.warnings.extend(warnings);
            if source.fields.draft && !self.include_drafts {
                continue;
            }
            sources.push(source);
        }
        self.warnings.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(sources)
    }

    fn render_sources(&self, sources: Vec<Source>) -> Result<LoadedContent> {
        let rendered: Vec<(Content, Source)> = sources
            .into_par_iter()
            .map(|mut source| {
                let content = self.build_content(&mut source)?;
                Ok((content, source))
            })
            .collect::<Result<Vec<_>>>()?;

        let mut loaded = LoadedContent::default();
        for (content, source) in rendered {
            let Source { fields, kind, .. } = source;
            match kind {
                ContentKind::Page => {
                    let page = Page {
                        content,
                        draft: fields.draft,
                        redirect_from: fields.redirect_from,
                    };
                    if page.content.slug == HOME_SLUG {
                        loaded.home = Some(page);
                    } else {
                        loaded.pages.push(page);
                    }
                }
                ContentKind::Post { date } => {
                    let taxonomies_map = fields.taxonomies;
                    let tags = taxonomies_map.get("tags").cloned().unwrap_or_default();
                    let categories = taxonomies_map
                        .get("categories")
                        .cloned()
                        .unwrap_or_default();
                    loaded.posts.push(Post {
                        content,
                        date,
                        draft: fields.draft,
                        tags,
                        categories,
                        taxonomies_map,
                        redirect_from: fields.redirect_from,
                    });
                }
                ContentKind::CollectionItem { collection } => {
                    loaded
                        .collections
                        .entry(collection.clone())
                        .or_insert_with(|| Collection {
                            name: collection,
                            items: Vec::new(),
                        })
                        .items
                        .push(CollectionItem { content });
                }
            }
        }
        Ok(loaded)
    }

    fn build_content(&self, source: &mut Source) -> Result<Content> {
        let processed = self.process_shortcodes(&source.raw_content)?;
        let markdown = if self.math_enabled || source.fields.math {
            preprocess_math(&processed)
        } else {
            processed
        };
        let rendered = self
            .renderer
            .as_ref()
            .expect("renderer must be initialized before rendering markdown")
            .render(&markdown)?;

        let excerpt = source
            .fields
            .excerpt
            .clone()
            .or_else(|| extract_excerpt(&source.raw_content, EXCERPT_LENGTH));
        let words = word_count(&strip_html_tags(&rendered.html));
        Ok(Content {
            slug: source.route.slug.clone(),
            title: std::mem::take(&mut source.title),
            html: rendered.html,
            frontmatter: std::mem::take(&mut source.frontmatter),
            path: source.route.output_path.clone(),
            template: source.fields.template.clone(),
            weight: source.fields.weight,
            word_count: words,
            reading_time: reading_time(words),
            toc: rendered.toc,
            url: source.route.url.clone(),
            excerpt,
        })
    }

    fn process_shortcodes(&self, content: &str) -> Result<String> {
        if let Some(ref processor) = self.shortcode_processor
            && let Some(ref renderer) = self.renderer
        {
            processor.process(content, renderer)
        } else {
            Ok(content.to_string())
        }
    }
}

fn read_source(
    source_path: SourcePath,
    taxonomy_names: &[String],
) -> Result<(Source, Vec<ContentWarning>)> {
    let SourcePath {
        path,
        relative,
        kind,
    } = source_path;
    let file_content = fs::read_to_string(&path).io_context("reading content", &path)?;
    let (frontmatter, raw_content) = extract_frontmatter(&file_content, &path)?;
    let (fields, warnings) = KnownFields::read(&frontmatter, &path, taxonomy_names)?;

    let (slug, content_kind) = match &kind {
        SourceKind::Page => (page_slug(&relative), ContentKind::Page),
        SourceKind::Post => {
            let (slug, filename_date) = post_slug_and_date(&relative);
            let Some(date_text) = filename_date.or_else(|| fields.date.clone()) else {
                return Err(BambooError::MissingField {
                    field: "date".to_string(),
                    path,
                });
            };
            let date = parse_content_date(&date_text)
                .ok_or_else(|| BambooError::InvalidDate { path: path.clone() })?;
            (slug, ContentKind::Post { date })
        }
        SourceKind::CollectionItem { collection } => {
            let within_collection = relative.strip_prefix(collection).unwrap_or(&relative);
            (
                collection_item_slug(within_collection),
                ContentKind::CollectionItem {
                    collection: collection.clone(),
                },
            )
        }
    };

    let title = fields.title.clone().unwrap_or_else(|| match kind {
        SourceKind::Post => slug.clone(),
        _ => title_fallback(&relative),
    });
    let route = route(&kind, slug, fields.permalink.as_deref());

    Ok((
        Source {
            path,
            relative,
            kind: content_kind,
            frontmatter,
            raw_content,
            fields,
            route,
            title,
        },
        warnings,
    ))
}

fn build_links(sources: &[Source]) -> Result<ContentLinks> {
    let mut links = ContentLinks::default();
    let mut claimed_urls: HashMap<&str, &Path> = HashMap::new();
    for source in sources {
        if let Some(existing_path) = claimed_urls.insert(&source.route.url, &source.path) {
            return Err(BambooError::DuplicateUrl {
                url: source.route.url.clone(),
                path: source.path.clone(),
                existing_path: existing_path.to_path_buf(),
            });
        }
        links.insert(&source.relative, &source.route.url);
    }
    Ok(links)
}

fn discover_sources(content_dir: &Path) -> Result<Vec<SourcePath>> {
    let posts_dir = content_dir.join(POSTS_DIRECTORY);
    let collection_names = collection_names(content_dir)?;

    let mut skip_dirs = vec![posts_dir.clone()];
    skip_dirs.extend(collection_names.iter().map(|name| content_dir.join(name)));

    let mut sources: Vec<SourcePath> = markdown_files(content_dir, content_dir, &skip_dirs, true)?
        .into_iter()
        .map(|(path, relative)| SourcePath {
            path,
            relative,
            kind: SourceKind::Page,
        })
        .collect();

    if posts_dir.is_dir() {
        sources.extend(
            markdown_files(&posts_dir, content_dir, &[], false)?
                .into_iter()
                .map(|(path, relative)| SourcePath {
                    path,
                    relative,
                    kind: SourceKind::Post,
                }),
        );
    }

    for name in collection_names {
        let files = markdown_files(&content_dir.join(&name), content_dir, &[], false)?;
        sources.extend(files.into_iter().map(|(path, relative)| SourcePath {
            path,
            relative,
            kind: SourceKind::CollectionItem {
                collection: name.clone(),
            },
        }));
    }

    Ok(sources)
}

fn collection_names(content_dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in WalkDir::new(content_dir).min_depth(1).max_depth(1) {
        let entry = entry.map_err(|error| BambooError::WalkDir {
            path: content_dir.to_path_buf(),
            message: error.to_string(),
        })?;
        let path = entry.path();
        if !path.is_dir() || !path.join(COLLECTION_MARKER_FILE).exists() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name != POSTS_DIRECTORY {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

fn markdown_files(
    root: &Path,
    relative_to: &Path,
    skip_dirs: &[PathBuf],
    keep_section_index: bool,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    let mut entries = Vec::new();
    let walker = WalkDir::new(root)
        .min_depth(1)
        .into_iter()
        .filter_entry(|entry| {
            !(entry.file_type().is_dir() && skip_dirs.iter().any(|skip| skip == entry.path()))
        });
    for entry in walker {
        let entry = entry.map_err(|error| BambooError::WalkDir {
            path: root.to_path_buf(),
            message: error.to_string(),
        })?;
        let path = entry.path();
        if !entry.file_type().is_file()
            || path.extension().is_none_or(|extension| extension != "md")
        {
            continue;
        }
        let filename = entry.file_name().to_string_lossy();
        if filename.starts_with('_') && !(keep_section_index && filename == SECTION_INDEX_FILE) {
            continue;
        }
        let relative = path
            .strip_prefix(relative_to)
            .map_err(|_| BambooError::InvalidPath {
                path: path.to_path_buf(),
            })?
            .to_path_buf();
        entries.push((path.to_path_buf(), relative));
    }
    entries.sort();
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn create_test_site() -> TempDir {
        let dir = TempDir::new().unwrap();

        fs::write(
            dir.path().join("bamboo.toml"),
            r#"
title = "Test Site"
base_url = "https://example.com"
description = "A test site"
"#,
        )
        .unwrap();

        fs::create_dir_all(dir.path().join("content/posts")).unwrap();

        fs::write(
            dir.path().join("content/_index.md"),
            r#"+++
title = "Home"
+++

Welcome!"#,
        )
        .unwrap();

        fs::write(
            dir.path().join("content/about.md"),
            r#"+++
title = "About"
weight = 10
+++

About page"#,
        )
        .unwrap();

        fs::write(
            dir.path().join("content/contact.md"),
            r#"+++
title = "Contact"
weight = 5
+++

Contact page"#,
        )
        .unwrap();

        fs::write(
            dir.path().join("content/posts/2024-01-15-hello.md"),
            r#"+++
title = "Hello World"
tags = ["test"]
+++

First paragraph for excerpt.

Second paragraph."#,
        )
        .unwrap();

        dir
    }

    #[test]
    fn test_build_site() {
        let dir = create_test_site();
        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        assert_eq!(site.config.title, "Test Site");
        assert!(site.home.is_some());
        assert_eq!(site.pages.len(), 2);
        assert_eq!(site.posts.len(), 1);
    }

    #[test]
    fn test_page_sorting_by_weight() {
        let dir = create_test_site();
        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        assert_eq!(site.pages[0].content.slug, "contact");
        assert_eq!(site.pages[1].content.slug, "about");
    }

    #[test]
    fn test_post_excerpt() {
        let dir = create_test_site();
        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        let post = &site.posts[0];
        assert!(post.content.excerpt.is_some());
        assert!(
            post.content
                .excerpt
                .as_ref()
                .unwrap()
                .contains("First paragraph")
        );
    }

    #[test]
    fn test_base_url_override() {
        let dir = create_test_site();
        let mut builder = SiteBuilder::new(dir.path()).base_url("https://custom.com");
        let site = builder.build().unwrap();

        assert_eq!(site.config.base_url, "https://custom.com");
    }

    #[test]
    fn test_nested_data() {
        let dir = create_test_site();

        fs::create_dir_all(dir.path().join("data/nav")).unwrap();
        fs::write(
            dir.path().join("data/nav/main.toml"),
            r#"
[[items]]
name = "Home"
url = "/"
"#,
        )
        .unwrap();

        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        assert!(site.data.contains_key("nav"));
        let nav = site.data.get("nav").unwrap();
        assert!(nav.get("main").is_some());
    }

    #[test]
    fn test_draft_pages_excluded_by_default() {
        let dir = create_test_site();
        fs::write(
            dir.path().join("content/secret.md"),
            "+++\ntitle = \"Secret\"\ndraft = true\n+++\n\nSecret page",
        )
        .unwrap();

        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        assert!(site.pages.iter().all(|page| page.content.slug != "secret"));
    }

    #[test]
    fn test_draft_pages_included_when_requested() {
        let dir = create_test_site();
        fs::write(
            dir.path().join("content/secret.md"),
            "+++\ntitle = \"Secret\"\ndraft = true\n+++\n\nSecret page",
        )
        .unwrap();

        let mut builder = SiteBuilder::new(dir.path()).include_drafts(true);
        let site = builder.build().unwrap();

        assert!(site.pages.iter().any(|page| page.content.slug == "secret"));
    }

    #[test]
    fn test_draft_posts_excluded_by_default() {
        let dir = create_test_site();
        fs::write(
            dir.path().join("content/posts/2024-02-01-draft.md"),
            "+++\ntitle = \"Draft\"\ndraft = true\n+++\n\nDraft post",
        )
        .unwrap();

        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        assert_eq!(site.posts.len(), 1);
    }

    #[test]
    fn test_draft_posts_included_when_requested() {
        let dir = create_test_site();
        fs::write(
            dir.path().join("content/posts/2024-02-01-draft.md"),
            "+++\ntitle = \"Draft\"\ndraft = true\n+++\n\nDraft post",
        )
        .unwrap();

        let mut builder = SiteBuilder::new(dir.path()).include_drafts(true);
        let site = builder.build().unwrap();

        assert_eq!(site.posts.len(), 2);
    }

    #[test]
    fn test_collections() {
        let dir = create_test_site();
        fs::create_dir_all(dir.path().join("content/docs")).unwrap();
        fs::write(
            dir.path().join("content/docs/_collection.toml"),
            "name = \"docs\"",
        )
        .unwrap();
        fs::write(
            dir.path().join("content/docs/intro.md"),
            "+++\ntitle = \"Introduction\"\n+++\n\nGetting started",
        )
        .unwrap();
        fs::write(
            dir.path().join("content/docs/advanced.md"),
            "+++\ntitle = \"Advanced\"\nweight = 10\n+++\n\nAdvanced topics",
        )
        .unwrap();

        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        assert!(site.collections.contains_key("docs"));
        let docs = &site.collections["docs"];
        assert_eq!(docs.items.len(), 2);
    }

    #[test]
    fn test_duplicate_page_urls_error() {
        let dir = create_test_site();
        fs::create_dir_all(dir.path().join("content/about")).unwrap();
        fs::write(
            dir.path().join("content/about/_index.md"),
            "+++\ntitle = \"About Duplicate\"\n+++\n\nDuplicate",
        )
        .unwrap();

        let mut builder = SiteBuilder::new(dir.path());
        let result = builder.build();
        assert!(matches!(
            result,
            Err(BambooError::DuplicateUrl { ref url, .. }) if url == "/about/"
        ));
    }

    #[test]
    fn test_nested_posts_are_loaded() {
        let dir = create_test_site();
        fs::create_dir_all(dir.path().join("content/posts/2024")).unwrap();
        fs::write(
            dir.path().join("content/posts/2024/2024-06-01-nested.md"),
            "+++\ntitle = \"Nested\"\n+++\n\nNested post",
        )
        .unwrap();
        fs::write(
            dir.path().join("content/posts/2024/_index.md"),
            "+++\ntitle = \"Year\"\n+++\n\nSection",
        )
        .unwrap();

        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        assert_eq!(site.posts.len(), 2);
        let nested = &site.posts[0];
        assert_eq!(nested.content.slug, "nested");
        assert_eq!(nested.content.url, "/posts/nested/");
        assert!(
            site.pages
                .iter()
                .all(|page| page.content.slug != "posts/2024")
        );
    }

    #[test]
    fn test_duplicate_post_urls_error() {
        let dir = create_test_site();
        fs::create_dir_all(dir.path().join("content/posts/archive")).unwrap();
        fs::write(
            dir.path().join("content/posts/archive/2023-01-01-hello.md"),
            "+++\ntitle = \"Old Hello\"\n+++\n\nOld",
        )
        .unwrap();

        let mut builder = SiteBuilder::new(dir.path());
        let result = builder.build();
        assert!(matches!(
            result,
            Err(BambooError::DuplicateUrl { ref url, .. }) if url == "/posts/hello/"
        ));
    }

    #[test]
    fn test_yaml_frontmatter() {
        let dir = create_test_site();
        fs::write(
            dir.path().join("content/yaml-page.md"),
            "---\ntitle: YAML Page\nweight: 1\n---\n\nYAML frontmatter content",
        )
        .unwrap();

        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        assert!(
            site.pages
                .iter()
                .any(|page| page.content.title == "YAML Page")
        );
    }

    #[test]
    fn test_post_sorting_by_date() {
        let dir = create_test_site();
        fs::write(
            dir.path().join("content/posts/2024-03-01-newer.md"),
            "+++\ntitle = \"Newer\"\n+++\n\nNewer post",
        )
        .unwrap();

        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        assert_eq!(site.posts[0].content.slug, "newer");
        assert_eq!(site.posts[1].content.slug, "hello");
    }

    fn post_date_after_build(frontmatter_date_line: &str) -> Result<Site> {
        let dir = create_test_site();
        fs::write(
            dir.path().join("content/posts/undated.md"),
            format!("+++\ntitle = \"Undated\"\n{frontmatter_date_line}\n+++\n\nBody"),
        )
        .unwrap();
        let mut builder = SiteBuilder::new(dir.path());
        builder.build()
    }

    fn undated_post(site: &Site) -> &Post {
        site.posts
            .iter()
            .find(|post| post.content.slug == "undated")
            .unwrap()
    }

    #[test]
    fn test_post_unquoted_toml_date() {
        let site = post_date_after_build("date = 2024-05-01").unwrap();
        let post = undated_post(&site);
        assert_eq!(post.date.to_rfc3339(), "2024-05-01T00:00:00+00:00");
        assert_eq!(
            post.content.frontmatter.get_string("date").as_deref(),
            Some("2024-05-01")
        );
    }

    #[test]
    fn test_post_toml_datetime_with_offset() {
        let site = post_date_after_build("date = 2024-05-01T10:30:00+02:00").unwrap();
        assert_eq!(
            undated_post(&site).date.to_rfc3339(),
            "2024-05-01T08:30:00+00:00"
        );
    }

    #[test]
    fn test_post_quoted_datetime_string() {
        let site = post_date_after_build("date = \"2024-05-01 10:30:00\"").unwrap();
        assert_eq!(
            undated_post(&site).date.to_rfc3339(),
            "2024-05-01T10:30:00+00:00"
        );
    }

    #[test]
    fn test_post_invalid_date_reports_invalid_date() {
        let result = post_date_after_build("date = \"May first\"");
        assert!(matches!(result, Err(BambooError::InvalidDate { .. })));
    }

    #[test]
    fn test_post_missing_date_reports_missing_field() {
        let result = post_date_after_build("");
        assert!(matches!(result, Err(BambooError::MissingField { .. })));
    }

    #[test]
    fn test_word_count_and_reading_time() {
        let dir = create_test_site();
        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        let post = &site.posts[0];
        assert!(post.content.word_count > 0);
        assert!(post.content.reading_time > 0);
    }

    #[test]
    fn test_content_url_generation() {
        let dir = create_test_site();
        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        let about = site
            .pages
            .iter()
            .find(|page| page.content.slug == "about")
            .unwrap();
        assert_eq!(about.content.url, "/about/");

        let post = &site.posts[0];
        assert_eq!(post.content.url, "/posts/hello/");

        let home = site.home.as_ref().unwrap();
        assert_eq!(home.content.url, "/");
    }

    #[test]
    fn test_base_url_trailing_slash_trimmed() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("bamboo.toml"),
            "title = \"Test\"\nbase_url = \"https://example.com/\"\n",
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("content/posts")).unwrap();

        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        assert_eq!(site.config.base_url, "https://example.com");
    }

    #[test]
    fn test_static_assets_collected() {
        let dir = create_test_site();
        fs::create_dir_all(dir.path().join("static/css")).unwrap();
        fs::write(dir.path().join("static/css/style.css"), "body {}").unwrap();
        fs::write(dir.path().join("static/favicon.ico"), "icon").unwrap();

        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        assert_eq!(site.assets.len(), 2);
    }

    #[test]
    fn test_nested_collections() {
        let dir = create_test_site();
        fs::create_dir_all(dir.path().join("content/docs/getting-started")).unwrap();
        fs::write(
            dir.path().join("content/docs/_collection.toml"),
            "name = \"docs\"",
        )
        .unwrap();
        fs::write(
            dir.path().join("content/docs/intro.md"),
            "+++\ntitle = \"Introduction\"\n+++\n\nIntro",
        )
        .unwrap();
        fs::write(
            dir.path().join("content/docs/getting-started/install.md"),
            "+++\ntitle = \"Installation\"\n+++\n\nInstall guide",
        )
        .unwrap();

        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        let docs = &site.collections["docs"];
        assert_eq!(docs.items.len(), 2);

        let nested_item = docs
            .items
            .iter()
            .find(|item| item.content.slug == "getting-started/install")
            .expect("nested collection item should exist");
        assert_eq!(nested_item.content.url, "/docs/getting-started/install/");
        assert_eq!(nested_item.content.title, "Installation");
    }

    #[test]
    fn test_custom_permalink_page() {
        let dir = create_test_site();
        fs::write(
            dir.path().join("content/about.md"),
            "+++\ntitle = \"About\"\npermalink = \"/about-me/\"\n+++\n\nAbout page",
        )
        .unwrap();

        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        let about = site
            .pages
            .iter()
            .find(|page| page.content.slug == "about")
            .unwrap();
        assert_eq!(about.content.url, "/about-me/");
        assert_eq!(
            about.content.path,
            PathBuf::from("about-me").join("index.html")
        );
    }

    #[test]
    fn test_custom_permalink_post() {
        let dir = create_test_site();
        fs::write(
            dir.path().join("content/posts/2024-01-15-hello.md"),
            "+++\ntitle = \"Hello\"\npermalink = \"/blog/hello-world/\"\n+++\n\nHello!",
        )
        .unwrap();

        let mut builder = SiteBuilder::new(dir.path());
        let site = builder.build().unwrap();

        let post = &site.posts[0];
        assert_eq!(post.content.url, "/blog/hello-world/");
        assert_eq!(
            post.content.path,
            PathBuf::from("blog/hello-world").join("index.html")
        );
    }

    fn build_with_page(name: &str, body: &str) -> Result<Site> {
        let dir = create_test_site();
        fs::write(dir.path().join("content").join(name), body).unwrap();
        SiteBuilder::new(dir.path()).build()
    }

    fn page_html<'a>(site: &'a Site, slug: &str) -> &'a str {
        &site
            .pages
            .iter()
            .find(|page| page.content.slug == slug)
            .unwrap()
            .content
            .html
    }

    #[test]
    fn test_links_use_the_permalink_of_the_target() {
        let dir = create_test_site();
        fs::write(
            dir.path().join("content/about.md"),
            "+++\ntitle = \"About\"\npermalink = \"/about-me/\"\n+++\n\nAbout page",
        )
        .unwrap();
        fs::write(
            dir.path().join("content/posts/2024-01-15-hello.md"),
            "+++\ntitle = \"Hello\"\npermalink = \"/blog/hello/\"\n+++\n\nHello!",
        )
        .unwrap();
        fs::write(
            dir.path().join("content/links.md"),
            "[a](@/about.md) [b]({{< ref \"about\" >}}) [c]({{< ref \"2024-01-15-hello.md\" >}}) [d](@/posts/2024-01-15-hello.md#top)",
        )
        .unwrap();

        let site = SiteBuilder::new(dir.path()).build().unwrap();
        let html = page_html(&site, "links");
        assert!(html.contains("href=\"https://example.com/about-me/\""));
        assert!(html.contains("href=\"/about-me/\""));
        assert!(html.contains("href=\"/blog/hello/\""));
        assert!(html.contains("href=\"https://example.com/blog/hello/#top\""));
    }

    #[test]
    fn test_links_to_collection_items_and_section_index() {
        let dir = create_test_site();
        fs::create_dir_all(dir.path().join("content/docs/setup")).unwrap();
        fs::create_dir_all(dir.path().join("content/guides")).unwrap();
        fs::write(dir.path().join("content/docs/_collection.toml"), "").unwrap();
        fs::write(dir.path().join("content/docs/setup/install.md"), "Install").unwrap();
        fs::write(dir.path().join("content/guides/_index.md"), "Guides").unwrap();
        fs::write(
            dir.path().join("content/links.md"),
            "[a](@/docs/setup/install.md) [b](@/guides/_index.md) [c](@/_index.md)",
        )
        .unwrap();

        let site = SiteBuilder::new(dir.path()).build().unwrap();
        let html = page_html(&site, "links");
        assert!(html.contains("href=\"https://example.com/docs/setup/install/\""));
        assert!(html.contains("href=\"https://example.com/guides/\""));
        assert!(html.contains("href=\"https://example.com/\""));
    }

    #[test]
    fn test_link_to_missing_file_is_an_error() {
        let result = build_with_page("links.md", "[gone](@/gone.md)");
        assert!(matches!(
            result,
            Err(BambooError::BrokenReference { ref reference }) if reference == "gone.md"
        ));
    }

    #[test]
    fn test_link_to_excluded_draft_is_an_error() {
        let dir = create_test_site();
        fs::write(
            dir.path().join("content/secret.md"),
            "+++\ndraft = true\n+++\n\nSecret",
        )
        .unwrap();
        fs::write(dir.path().join("content/links.md"), "[s](@/secret.md)").unwrap();

        let result = SiteBuilder::new(dir.path()).build();
        assert!(matches!(result, Err(BambooError::BrokenReference { .. })));
        let site = SiteBuilder::new(dir.path())
            .include_drafts(true)
            .build()
            .unwrap();
        assert!(page_html(&site, "links").contains("href=\"https://example.com/secret/\""));
    }

    #[test]
    fn test_permalink_that_takes_another_url_is_an_error() {
        let result = build_with_page(
            "moved.md",
            "+++\npermalink = \"/posts/hello/\"\n+++\n\nMoved",
        );
        assert!(matches!(
            result,
            Err(BambooError::DuplicateUrl { ref url, .. }) if url == "/posts/hello/"
        ));
    }

    #[test]
    fn test_not_found_page_route() {
        let site = build_with_page("404.md", "+++\ntitle = \"Missing\"\n+++\n\nGone").unwrap();
        let page = site
            .pages
            .iter()
            .find(|page| page.content.slug == "404")
            .unwrap();
        assert_eq!(page.content.url, "/404.html");
        assert_eq!(page.content.path, PathBuf::from("404.html"));
    }

    #[test]
    fn test_frontmatter_type_errors_stop_the_build() {
        let result = build_with_page("typed.md", "+++\ndraft = \"yes\"\n+++\n\nBody");
        assert!(matches!(
            result,
            Err(BambooError::InvalidField { ref field, .. }) if field == "draft"
        ));
        let result = build_with_page("typed.md", "+++\nweight = 1.5\n+++\n\nBody");
        assert!(matches!(
            result,
            Err(BambooError::InvalidField { ref field, .. }) if field == "weight"
        ));
    }

    #[test]
    fn test_near_miss_frontmatter_fields_are_warnings() {
        let dir = create_test_site();
        fs::write(
            dir.path().join("content/posts/2024-02-01-typo.md"),
            "+++\ntitle = \"Typo\"\ntag = [\"x\"]\npermlink = \"/x/\"\n+++\n\nBody",
        )
        .unwrap();
        let mut builder = SiteBuilder::new(dir.path());
        builder.build().unwrap();
        let messages: Vec<String> = builder
            .warnings()
            .iter()
            .map(|warning| warning.message.clone())
            .collect();
        assert_eq!(messages.len(), 2);
        assert!(
            messages
                .iter()
                .any(|message| message.contains("did you mean 'permalink'"))
        );
        assert!(
            messages
                .iter()
                .any(|message| message.contains("did you mean 'tags'"))
        );
    }
}
