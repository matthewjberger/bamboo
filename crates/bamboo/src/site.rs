//! Site assembly: loads `bamboo.toml`, walks the content directory, parses
//! frontmatter, expands shortcodes, and produces an in-memory [`Site`] tree
//! ready to hand to the [`theme`](crate::theme) renderer.

use crate::error::{BambooError, IoContext, Result};
use crate::parsing::{
    MarkdownRenderer, RenderedMarkdown, extract_excerpt, extract_frontmatter, parse_content_date,
    parse_date_from_filename, preprocess_math, reading_time, word_count,
};
use crate::search::strip_html_tags;
use crate::shortcodes::ShortcodeProcessor;
use crate::site_data::{collect_assets, load_data};
use crate::site_refs::build_ref_registry;
use crate::types::{
    Collection, CollectionItem, Content, Frontmatter, Page, Post, Site, SiteConfig,
    TaxonomyDefinition,
};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const EXCERPT_LENGTH: usize = 200;

struct SourceFile {
    frontmatter: Frontmatter,
    raw_content: String,
    rendered: RenderedMarkdown,
}

struct ContentInput {
    slug: String,
    title: String,
    source: SourceFile,
    output_path: PathBuf,
    url: String,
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

    /// Registers additional directories to scan for custom shortcode
    /// templates. The site's own `templates/shortcodes/` and the theme's
    /// shortcodes are still loaded automatically.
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

    /// Loads the site and returns a fully-populated [`Site`]. Consumes no
    /// fields so the same builder can be reused for incremental rebuilds.
    pub fn build(&mut self) -> Result<Site> {
        let mut config = self.load_config()?;

        if let Some(ref url) = self.base_url_override {
            config.base_url = url.trim_end_matches('/').to_string();
        }

        let mut renderer = MarkdownRenderer::with_theme(&config.syntax_theme)?;
        renderer.set_base_url(&config.base_url);
        self.renderer = Some(renderer);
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
        let reserved_dirs = if content_dir.exists() {
            self.find_reserved_dirs(&content_dir)?
        } else {
            Vec::new()
        };
        let ref_registry = build_ref_registry(&self.input_dir, &reserved_dirs)?;
        if let Some(ref mut processor) = self.shortcode_processor {
            processor.register_builtin_default_partials()?;
            if let Some(ref theme_templates) = self.theme_templates_dir {
                processor.register_partials_from_directory(theme_templates)?;
            }
            let site_templates = self.input_dir.join("templates");
            if site_templates.is_dir() {
                processor.register_partials_from_directory(&site_templates)?;
            }
            processor.set_ref_registry(ref_registry);
            processor.set_base_url(&config.base_url);
        }

        let (home, mut pages) = self.load_pages(&content_dir, &reserved_dirs)?;
        let posts = self.load_posts(&content_dir, &config.taxonomies)?;
        let mut collections = self.load_collections(&reserved_dirs)?;
        let data = load_data(&self.input_dir)?;
        let assets = collect_assets(&self.input_dir)?;

        pages.sort_by(|a, b| {
            a.content
                .weight
                .cmp(&b.content.weight)
                .then_with(|| a.content.slug.cmp(&b.content.slug))
        });

        for collection in collections.values_mut() {
            collection.items.sort_by(|a, b| {
                a.content
                    .weight
                    .cmp(&b.content.weight)
                    .then_with(|| a.content.slug.cmp(&b.content.slug))
            });
        }

        Ok(Site {
            config,
            home,
            pages,
            posts,
            collections,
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

    fn load_pages(
        &self,
        content_dir: &Path,
        reserved_dirs: &[PathBuf],
    ) -> Result<(Option<Page>, Vec<Page>)> {
        let mut home = None;

        if !content_dir.exists() {
            return Ok((home, Vec::new()));
        }

        let file_entries = markdown_files(content_dir, reserved_dirs, true);

        let parsed_pages: Vec<(Page, PathBuf, PathBuf)> = file_entries
            .into_par_iter()
            .map(|(path, relative)| {
                let page = self.parse_page(&path, &relative)?;
                Ok((page, path, relative))
            })
            .collect::<Result<Vec<_>>>()?;

        let mut pages = Vec::new();
        let mut seen_slugs: HashMap<String, PathBuf> = HashMap::new();

        for (page, path, relative) in parsed_pages {
            if page.draft && !self.include_drafts {
                continue;
            }

            if page.content.slug == "index"
                && relative
                    .parent()
                    .map(|parent| parent == Path::new(""))
                    .unwrap_or(true)
            {
                home = Some(page);
            } else {
                claim_slug(&mut seen_slugs, &page.content.slug, path)?;
                pages.push(page);
            }
        }

        Ok((home, pages))
    }

    fn find_reserved_dirs(&self, content_dir: &Path) -> Result<Vec<PathBuf>> {
        let mut reserved = vec![content_dir.join("posts")];

        for entry in WalkDir::new(content_dir)
            .min_depth(1)
            .max_depth(1)
            .into_iter()
        {
            let entry = entry.map_err(|error| BambooError::WalkDir {
                path: content_dir.to_path_buf(),
                message: error.to_string(),
            })?;
            let path = entry.path();
            if path.is_dir() && path.join("_collection.toml").exists() {
                reserved.push(path.to_path_buf());
            }
        }

        Ok(reserved)
    }

    fn read_source(&self, path: &Path, description: &'static str) -> Result<SourceFile> {
        let file_content = fs::read_to_string(path).io_context(description, path)?;
        let (frontmatter, raw_content) = extract_frontmatter(&file_content, path)?;
        let processed_content = self.process_shortcodes(&raw_content)?;
        let math_processed = if self.should_enable_math(&frontmatter) {
            preprocess_math(&processed_content)
        } else {
            processed_content
        };
        let rendered = self
            .renderer
            .as_ref()
            .expect("renderer must be initialized before rendering markdown")
            .render(&math_processed);
        Ok(SourceFile {
            frontmatter,
            raw_content,
            rendered,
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

    fn should_enable_math(&self, frontmatter: &Frontmatter) -> bool {
        self.math_enabled || frontmatter.get_bool("math").unwrap_or(false)
    }

    fn apply_permalink(frontmatter: &Frontmatter, url: &mut String, output_path: &mut PathBuf) {
        if let Some(permalink) = frontmatter.get_string("permalink") {
            let clean = permalink.trim_matches('/');
            if clean.is_empty() {
                *url = "/".to_string();
                *output_path = PathBuf::from("index.html");
            } else {
                *url = format!("/{}/", clean);
                *output_path = PathBuf::from(clean).join("index.html");
            }
        }
    }

    fn build_content(input: ContentInput) -> Content {
        let SourceFile {
            frontmatter,
            raw_content,
            rendered,
        } = input.source;
        let mut url = input.url;
        let mut output_path = input.output_path;
        Self::apply_permalink(&frontmatter, &mut url, &mut output_path);

        let excerpt = frontmatter
            .get_string("excerpt")
            .or_else(|| extract_excerpt(&raw_content, EXCERPT_LENGTH));
        let plain_text = strip_html_tags(&rendered.html);
        let words = word_count(&plain_text);
        let template = frontmatter.get_string("template");
        let weight = frontmatter.get_i64("weight").unwrap_or(0) as i32;
        Content {
            slug: input.slug,
            title: input.title,
            html: rendered.html,
            frontmatter,
            path: output_path,
            template,
            weight,
            word_count: words,
            reading_time: reading_time(words),
            toc: rendered.toc,
            url,
            excerpt,
        }
    }

    fn parse_page(&self, path: &Path, relative: &Path) -> Result<Page> {
        let source = self.read_source(path, "reading page")?;

        let file_slug = match file_stem(path).as_str() {
            "_index" => "index".to_string(),
            stem => stem.to_string(),
        };
        let relative_dir = relative.parent().unwrap_or(Path::new(""));
        let slug = if relative_dir == Path::new("") {
            file_slug.clone()
        } else {
            let dir_part = relative_dir.to_string_lossy().replace('\\', "/");
            if file_slug == "index" {
                dir_part
            } else {
                format!("{}/{}", dir_part, file_slug)
            }
        };

        let title = source
            .frontmatter
            .get_string("title")
            .unwrap_or_else(|| file_slug.clone());
        let draft = source.frontmatter.get_bool("draft").unwrap_or(false);
        let redirect_from = source
            .frontmatter
            .get_array("redirect_from")
            .unwrap_or_default();

        let (output_path, url) = if slug == "index" {
            (PathBuf::from("index.html"), "/".to_string())
        } else {
            (
                PathBuf::from(&slug).join("index.html"),
                format!("/{}/", slug),
            )
        };

        let content = Self::build_content(ContentInput {
            slug,
            title,
            source,
            output_path,
            url,
        });

        Ok(Page {
            content,
            draft,
            redirect_from,
        })
    }

    fn load_posts(
        &self,
        content_dir: &Path,
        taxonomy_definitions: &HashMap<String, TaxonomyDefinition>,
    ) -> Result<Vec<Post>> {
        let posts_dir = content_dir.join("posts");

        if !posts_dir.exists() {
            return Ok(Vec::new());
        }

        let file_entries = markdown_files(&posts_dir, &[], false);

        let parsed_posts: Vec<(Post, PathBuf)> = file_entries
            .into_par_iter()
            .map(|(path, _)| {
                let post = self.parse_post(&path, taxonomy_definitions)?;
                Ok((post, path))
            })
            .collect::<Result<Vec<_>>>()?;

        let mut posts = Vec::new();
        let mut seen_slugs: HashMap<String, PathBuf> = HashMap::new();
        for (post, path) in parsed_posts {
            if post.draft && !self.include_drafts {
                continue;
            }
            claim_slug(&mut seen_slugs, &post.content.slug, path)?;
            posts.push(post);
        }

        posts.sort_by_key(|post| std::cmp::Reverse(post.date));

        Ok(posts)
    }

    fn parse_post(
        &self,
        path: &Path,
        taxonomy_definitions: &HashMap<String, TaxonomyDefinition>,
    ) -> Result<Post> {
        let source = self.read_source(path, "reading post")?;
        let frontmatter = &source.frontmatter;
        let stem = file_stem(path);

        let (date_text, slug) = if let Some((date, slug)) = parse_date_from_filename(&stem) {
            (date, slug)
        } else {
            if !frontmatter.raw.contains_key("date") {
                return Err(BambooError::MissingField {
                    field: "date".to_string(),
                    path: path.to_path_buf(),
                });
            }
            let date_text =
                frontmatter
                    .get_string("date")
                    .ok_or_else(|| BambooError::InvalidDate {
                        path: path.to_path_buf(),
                    })?;
            (date_text, stem.clone())
        };

        let date = parse_content_date(&date_text).ok_or_else(|| BambooError::InvalidDate {
            path: path.to_path_buf(),
        })?;

        let title = frontmatter
            .get_string("title")
            .unwrap_or_else(|| slug.clone());
        let draft = frontmatter.get_bool("draft").unwrap_or(false);
        let redirect_from = frontmatter.get_array("redirect_from").unwrap_or_default();

        let mut taxonomies_map: HashMap<String, Vec<String>> = HashMap::new();
        for taxonomy_name in taxonomy_definitions.keys() {
            if let Some(terms) = frontmatter.get_array(taxonomy_name) {
                taxonomies_map.insert(taxonomy_name.clone(), terms);
            }
        }

        let tags = taxonomies_map.get("tags").cloned().unwrap_or_default();
        let categories = taxonomies_map
            .get("categories")
            .cloned()
            .unwrap_or_default();

        let output_path = PathBuf::from("posts").join(&slug).join("index.html");
        let url = format!("/posts/{}/", slug);

        let content = Self::build_content(ContentInput {
            slug,
            title,
            source,
            output_path,
            url,
        });

        Ok(Post {
            content,
            date,
            draft,
            tags,
            categories,
            taxonomies_map,
            redirect_from,
        })
    }

    fn load_collections(&self, reserved_dirs: &[PathBuf]) -> Result<HashMap<String, Collection>> {
        let mut collections = HashMap::new();

        for directory in reserved_dirs {
            if !directory.join("_collection.toml").exists() {
                continue;
            }
            let Some(name) = directory.file_name().map(|name| name.to_string_lossy()) else {
                continue;
            };
            if name == "posts" {
                continue;
            }
            let collection = self.load_collection(directory, &name)?;
            collections.insert(name.to_string(), collection);
        }

        Ok(collections)
    }

    fn load_collection(&self, dir: &Path, name: &str) -> Result<Collection> {
        let items: Vec<CollectionItem> = markdown_files(dir, &[], false)
            .into_par_iter()
            .map(|(path, relative)| self.parse_collection_item(&path, name, &relative))
            .collect::<Result<Vec<_>>>()?;

        Ok(Collection {
            name: name.to_string(),
            items,
        })
    }

    fn parse_collection_item(
        &self,
        path: &Path,
        collection_name: &str,
        relative: &Path,
    ) -> Result<CollectionItem> {
        let source = self.read_source(path, "reading collection item")?;

        let file_slug = file_stem(path);
        let relative_dir = relative.parent().unwrap_or(Path::new(""));
        let slug = if relative_dir == Path::new("") {
            file_slug.clone()
        } else {
            let dir_part = relative_dir.to_string_lossy().replace('\\', "/");
            format!("{}/{}", dir_part, file_slug)
        };

        let title = source
            .frontmatter
            .get_string("title")
            .unwrap_or_else(|| file_slug.clone());

        let output_path = PathBuf::from(collection_name)
            .join(&slug)
            .join("index.html");
        let url = format!("/{}/{}/", collection_name, slug);

        let content = Self::build_content(ContentInput {
            slug,
            title,
            source,
            output_path,
            url,
        });

        Ok(CollectionItem { content })
    }
}

fn markdown_files(
    root: &Path,
    skip_dirs: &[PathBuf],
    keep_section_index: bool,
) -> Vec<(PathBuf, PathBuf)> {
    let mut entries: Vec<(PathBuf, PathBuf)> = WalkDir::new(root)
        .min_depth(1)
        .into_iter()
        .filter_entry(|entry| {
            !(entry.file_type().is_dir() && skip_dirs.iter().any(|skip| skip == entry.path()))
        })
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            if !entry.file_type().is_file() || path.extension()? != "md" {
                return None;
            }
            let filename = path.file_name()?.to_string_lossy();
            if filename.starts_with('_') && !(keep_section_index && filename == "_index.md") {
                return None;
            }
            let relative = path.strip_prefix(root).ok()?.to_path_buf();
            Some((path.to_path_buf(), relative))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn claim_slug(seen_slugs: &mut HashMap<String, PathBuf>, slug: &str, path: PathBuf) -> Result<()> {
    if let Some(existing_path) = seen_slugs.get(slug) {
        return Err(BambooError::DuplicatePage {
            slug: slug.to_string(),
            path,
            existing_path: existing_path.clone(),
        });
    }
    seen_slugs.insert(slug.to_string(), path);
    Ok(())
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
    fn test_duplicate_page_slugs_error() {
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
            Err(BambooError::DuplicatePage { ref slug, .. }) if slug == "about"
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
    fn test_duplicate_post_slugs_error() {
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
            Err(BambooError::DuplicatePage { ref slug, .. }) if slug == "hello"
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

    #[test]
    fn test_ref_registry_resolves_permalinks() {
        let dir = create_test_site();
        fs::write(
            dir.path().join("content/about.md"),
            "+++\ntitle = \"About\"\npermalink = \"/about-me/\"\n+++\n\nAbout page",
        )
        .unwrap();

        let builder = SiteBuilder::new(dir.path());
        let content_dir = dir.path().join("content");
        let reserved = builder.find_reserved_dirs(&content_dir).unwrap();
        let registry = build_ref_registry(dir.path(), &reserved).unwrap();

        assert_eq!(registry.get("about.md").unwrap(), "/about-me/");
        assert_eq!(registry.get("about").unwrap(), "/about-me/");
    }

    #[test]
    fn test_ref_registry_resolves_post_permalinks() {
        let dir = create_test_site();
        fs::write(
            dir.path().join("content/posts/2024-01-15-hello.md"),
            "+++\ntitle = \"Hello\"\npermalink = \"/blog/hello/\"\n+++\n\nHello!",
        )
        .unwrap();

        let builder = SiteBuilder::new(dir.path());
        let content_dir = dir.path().join("content");
        let reserved = builder.find_reserved_dirs(&content_dir).unwrap();
        let registry = build_ref_registry(dir.path(), &reserved).unwrap();

        assert_eq!(registry.get("2024-01-15-hello.md").unwrap(), "/blog/hello/");
    }
}
