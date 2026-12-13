//! The [`ThemeEngine`] that renders a [`Site`] into a [`SiteOutput`]
//! using Tera templates from the built-in default theme (embedded via
//! `include_str!`) or a user-supplied theme directory.

use crate::assets::{AssetConfig, process_assets};
use crate::builtin_theme;
use crate::error::{BambooError, IoContext, Result};
use crate::feeds;
use crate::images;
use crate::output::{OutputFile, SiteOutput, path_key};
use crate::redirects;
use crate::search;
use crate::sitemap;
use crate::taxonomy::render_all_taxonomies;
use crate::theme_filters::register_custom_filters;
use crate::theme_render::{
    base_context, render_collections, render_not_found, render_pages, render_post_listing,
    render_posts, render_search,
};
use crate::types::Site;
use std::fs;
use std::path::{Path, PathBuf};
use tera::Tera;
use walkdir::WalkDir;

/// Renders a loaded [`Site`] into a [`SiteOutput`] using Tera templates from a
/// theme.
///
/// # Example
///
/// ```no_run
/// use bamboo_ssg::{OutputWriter, SiteBuilder, ThemeEngine};
/// let site = SiteBuilder::new("./my-site").build()?;
/// let engine = ThemeEngine::new_with_overrides("default", std::path::Path::new("./my-site"))?;
/// let output = engine.render_site(&site)?;
/// OutputWriter::new().write(&output, std::path::Path::new("./dist"))?;
/// # Ok::<_, bamboo_ssg::BambooError>(())
/// ```
pub struct ThemeEngine {
    tera: Tera,
    theme_static_dir: Option<PathBuf>,
    override_static_dir: Option<PathBuf>,
    is_builtin_default: bool,
}

impl ThemeEngine {
    /// Loads a theme by name. If `theme` is a directory path that exists on
    /// disk, it is used directly; the literal value `"default"` loads the
    /// built-in theme that ships compiled into the crate.
    pub(crate) fn new(theme: &str) -> Result<Self> {
        let theme_path = Path::new(theme);

        if theme_path.exists() && theme_path.is_dir() {
            Self::from_directory(theme_path)
        } else if theme == "default" {
            Self::builtin_default()
        } else {
            Err(BambooError::ThemeNotFound {
                name: theme.to_string(),
            })
        }
    }

    /// Loads a theme and the site-level template and static-file overrides
    /// from `override_dir`, the site directory. If `theme` is a directory
    /// that exists, it is used. The value `"default"` loads the built-in
    /// theme. Templates in `override_dir/templates` replace theme templates
    /// of the same name.
    pub fn new_with_overrides(theme: &str, override_dir: &Path) -> Result<Self> {
        let mut engine = Self::new(theme)?;
        engine.apply_overrides(override_dir)?;
        Ok(engine)
    }

    fn apply_overrides(&mut self, override_dir: &Path) -> Result<()> {
        let static_dir = override_dir.join("static");
        if static_dir.is_dir() {
            self.override_static_dir = Some(static_dir);
        }

        let templates_dir = override_dir.join("templates");
        if !templates_dir.is_dir() {
            return Ok(());
        }

        let mut templates = Vec::new();
        for entry in WalkDir::new(&templates_dir).min_depth(1) {
            let entry = entry.map_err(|error| BambooError::WalkDir {
                path: templates_dir.clone(),
                message: error.to_string(),
            })?;
            let path = entry.path();
            if !entry.file_type().is_file()
                || path.extension().is_none_or(|extension| extension != "html")
            {
                continue;
            }
            let relative =
                path.strip_prefix(&templates_dir)
                    .map_err(|_| BambooError::InvalidPath {
                        path: path.to_path_buf(),
                    })?;
            let content = fs::read_to_string(path).io_context("reading template", path)?;
            templates.push((path_key(relative), content));
        }
        self.tera.add_raw_templates(
            templates
                .iter()
                .map(|(name, content)| (name.as_str(), content.as_str())),
        )?;
        Ok(())
    }

    fn builtin_default() -> Result<Self> {
        let mut tera = Tera::default();
        tera.add_raw_templates(builtin_theme::TEMPLATES.iter().copied())?;

        register_custom_filters(&mut tera);

        Ok(Self {
            tera,
            theme_static_dir: None,
            override_static_dir: None,
            is_builtin_default: true,
        })
    }

    fn from_directory(theme_dir: &Path) -> Result<Self> {
        let templates_dir = theme_dir.join("templates");
        let static_dir = theme_dir.join("static");

        let escaped_templates =
            escape_glob_path(&templates_dir.to_string_lossy().replace('\\', "/"));
        let pattern_str = format!("{escaped_templates}/**/*.html");

        let mut tera = Tera::new(&pattern_str)?;
        register_custom_filters(&mut tera);

        let theme_static_dir = if static_dir.exists() {
            Some(static_dir)
        } else {
            None
        };

        Ok(Self {
            tera,
            theme_static_dir,
            override_static_dir: None,
            is_builtin_default: false,
        })
    }

    /// Renders the whole site into a [`SiteOutput`]: every page, post,
    /// collection, taxonomy page, feed, the sitemap, the search index,
    /// redirects, static files, responsive image variants and processed
    /// assets. Nothing is written to disk. Use an
    /// [`OutputWriter`](crate::OutputWriter) to write the result.
    pub fn render_site(&self, site: &Site) -> Result<SiteOutput> {
        let base = base_context(site);
        let tera = &self.tera;

        let (listing, (pages, posts)) = rayon::join(
            || render_post_listing(tera, site, &base),
            || {
                rayon::join(
                    || render_pages(tera, site, &base),
                    || render_posts(tera, site, &base),
                )
            },
        );
        let (collections, taxonomies) = rayon::join(
            || render_collections(tera, site, &base),
            || render_all_taxonomies(tera, site, &base),
        );

        let mut output = SiteOutput::default();
        if self.is_builtin_default {
            output.insert_text("style.css", builtin_theme::STYLESHEET.to_string());
        }
        for (path, html) in listing?
            .into_iter()
            .chain(pages?)
            .chain(posts?)
            .chain(collections?)
            .chain(taxonomies?)
            .chain([
                render_not_found(tera, site, &base)?,
                render_search(tera, &base)?,
            ])
        {
            output.insert_text(path, html);
        }

        for static_dir in [&self.theme_static_dir, &self.override_static_dir]
            .into_iter()
            .flatten()
        {
            add_static_dir(&mut output, static_dir)?;
        }
        for asset in &site.assets {
            output.insert(
                path_key(&asset.dest),
                OutputFile::Copy(asset.source.clone()),
            );
        }

        output.insert_text("rss.xml", feeds::generate_rss(site));
        output.insert_text("atom.xml", feeds::generate_atom(site));
        let mut collection_names: Vec<&String> = site.collections.keys().collect();
        collection_names.sort();
        for name in collection_names {
            let collection = &site.collections[name];
            output.insert_text(
                format!("{name}/rss.xml"),
                feeds::generate_collection_rss(site, name, collection),
            );
            output.insert_text(
                format!("{name}/atom.xml"),
                feeds::generate_collection_atom(site, name, collection),
            );
        }
        output.insert_text("sitemap.xml", sitemap::generate_sitemap(site));
        output.insert_text("search-index.json", search::generate_search_index(site)?);
        redirects::add_redirects(site, &mut output)?;

        if let Some(ref image_config) = site.config.images {
            let manifest = images::add_image_variants(&mut output, image_config)?;
            images::apply_srcset(&mut output, &manifest, &site.config.base_url)?;
        }

        let asset_config = AssetConfig {
            minify: site.config.minify,
            fingerprint: site.config.fingerprint,
            base_url: site.config.base_url.clone(),
            sass_load_paths: [&self.theme_static_dir, &self.override_static_dir]
                .into_iter()
                .flatten()
                .cloned()
                .collect(),
        };
        process_assets(&mut output, &asset_config)?;

        Ok(output)
    }
}

fn add_static_dir(output: &mut SiteOutput, static_dir: &Path) -> Result<()> {
    for entry in WalkDir::new(static_dir).min_depth(1) {
        let entry = entry.map_err(|error| BambooError::WalkDir {
            path: static_dir.to_path_buf(),
            message: error.to_string(),
        })?;
        if !entry.file_type().is_file() {
            continue;
        }
        let relative =
            entry
                .path()
                .strip_prefix(static_dir)
                .map_err(|_| BambooError::InvalidPath {
                    path: entry.path().to_path_buf(),
                })?;
        output.insert(
            path_key(relative),
            OutputFile::Copy(entry.path().to_path_buf()),
        );
    }
    Ok(())
}

fn escape_glob_path(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for character in path.chars() {
        match character {
            '[' | ']' | '{' | '}' | '*' | '?' => {
                escaped.push('[');
                escaped.push(character);
                escaped.push(']');
            }
            _ => escaped.push(character),
        }
    }
    escaped
}

fn is_filesystem_root(path: &Path) -> bool {
    if path.parent().is_none() {
        return true;
    }
    if path.parent() == Some(Path::new("")) {
        return true;
    }
    let path_str = path.to_string_lossy();
    let stripped = path_str.trim_start_matches("\\\\?\\");
    if stripped.len() <= 3 && stripped.ends_with('\\') && stripped.chars().nth(1) == Some(':') {
        return true;
    }
    if stripped.starts_with("\\\\") || stripped.starts_with("UNC\\") {
        let without_prefix = if let Some(rest) = stripped.strip_prefix("UNC\\") {
            rest
        } else if let Some(rest) = stripped.strip_prefix("\\\\") {
            rest
        } else {
            stripped
        };
        let slash_count = without_prefix.matches('\\').count();
        if slash_count <= 1 {
            return true;
        }
    }
    false
}

fn is_direct_child_of_root(path: &Path) -> bool {
    if let Some(parent) = path.parent() {
        is_filesystem_root(parent)
    } else {
        true
    }
}

/// Removes every file and subdirectory under `output_dir`, preserving the
/// directory itself. Safe to call on a non-existent path.
pub fn clean_output_dir(output_dir: &Path) -> Result<()> {
    if output_dir.exists() {
        let canonical = output_dir
            .canonicalize()
            .map_err(|_| BambooError::InvalidPath {
                path: output_dir.to_path_buf(),
            })?;
        if is_filesystem_root(&canonical) {
            return Err(BambooError::InvalidPath {
                path: output_dir.to_path_buf(),
            });
        }
        if is_direct_child_of_root(&canonical) {
            return Err(BambooError::InvalidPath {
                path: output_dir.to_path_buf(),
            });
        }
        if let Some(home) = dirs_home()
            && canonical == home.canonicalize().unwrap_or(home)
        {
            return Err(BambooError::InvalidPath {
                path: output_dir.to_path_buf(),
            });
        }
        if canonical.join("bamboo.toml").exists() {
            return Err(BambooError::InvalidPath {
                path: output_dir.to_path_buf(),
            });
        }
        if let Ok(current_dir) = std::env::current_dir()
            && let Ok(canonical_current) = current_dir.canonicalize()
            && canonical == canonical_current
        {
            return Err(BambooError::InvalidPath {
                path: output_dir.to_path_buf(),
            });
        }
        fs::remove_dir_all(output_dir)?;
    }
    Ok(())
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_escape_glob_path_no_special() {
        assert_eq!(
            escape_glob_path("/home/user/templates"),
            "/home/user/templates"
        );
    }

    #[test]
    fn test_escape_glob_path_with_brackets() {
        assert_eq!(escape_glob_path("path/[test]"), "path/[[]test[]]");
    }

    #[test]
    fn test_escape_glob_path_with_braces() {
        assert_eq!(escape_glob_path("path/{test}"), "path/[{]test[}]");
    }

    #[test]
    fn test_escape_glob_path_with_wildcards() {
        assert_eq!(escape_glob_path("path/*.html"), "path/[*].html");
    }

    #[test]
    fn test_is_filesystem_root_unix_root() {
        assert!(is_filesystem_root(Path::new("/")));
    }

    #[test]
    fn test_is_filesystem_root_normal_path() {
        assert!(!is_filesystem_root(Path::new("/home/user/project")));
    }

    #[test]
    fn test_is_direct_child_of_root() {
        assert!(!is_direct_child_of_root(Path::new("/home/user/project")));
    }

    #[test]
    fn test_clean_output_dir_nonexistent() {
        let result = clean_output_dir(Path::new("/nonexistent/path/that/does/not/exist"));
        assert!(result.is_ok());
    }

    #[test]
    fn test_clean_output_dir_removes_directory() {
        let dir = tempfile::TempDir::new().unwrap();
        let output = dir.path().join("output");
        fs::create_dir_all(&output).unwrap();
        fs::write(output.join("test.html"), "test").unwrap();

        clean_output_dir(&output).unwrap();
        assert!(!output.exists());
    }

    #[test]
    fn test_clean_output_dir_rejects_project_root() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::write(dir.path().join("bamboo.toml"), "title = \"Test\"").unwrap();

        let result = clean_output_dir(dir.path());
        assert!(result.is_err());
    }

    #[test]
    fn test_builtin_default_theme() {
        let engine = ThemeEngine::new("default").unwrap();
        assert!(engine.is_builtin_default);
    }

    #[test]
    fn test_nonexistent_theme_error() {
        let result = ThemeEngine::new("nonexistent-theme-12345");
        assert!(result.is_err());
    }

    #[test]
    fn test_render_site_basic() {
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
        let engine = ThemeEngine::new("default").unwrap();
        crate::output::OutputWriter::new()
            .write(&engine.render_site(&site).unwrap(), output_dir.path())
            .unwrap();

        assert!(output_dir.path().join("index.html").exists());
        assert!(output_dir.path().join("404.html").exists());
        assert!(output_dir.path().join("style.css").exists());
        assert!(output_dir.path().join("rss.xml").exists());
        assert!(output_dir.path().join("atom.xml").exists());
        assert!(output_dir.path().join("sitemap.xml").exists());
        assert!(output_dir.path().join("search-index.json").exists());
    }

    #[test]
    fn test_render_site_with_posts() {
        use crate::types::*;
        use chrono::{NaiveDate, NaiveTime, TimeZone, Utc};
        use std::collections::HashMap;

        let date = Utc.from_utc_datetime(
            &NaiveDate::from_ymd_opt(2024, 1, 1)
                .unwrap()
                .and_time(NaiveTime::MIN),
        );

        let site = Site {
            config: SiteConfig {
                title: "Test Blog".to_string(),
                base_url: "https://example.com".to_string(),
                description: Some("A test blog".to_string()),
                author: Some("Author".to_string()),
                language: Some("en".to_string()),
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
            pages: vec![Page {
                content: Content {
                    slug: "about".to_string(),
                    title: "About".to_string(),
                    html: "<p>About page</p>".to_string(),
                    frontmatter: Frontmatter::default(),
                    path: PathBuf::from("about/index.html"),
                    template: None,
                    weight: 0,
                    word_count: 2,
                    reading_time: 1,
                    toc: vec![],
                    url: "/about/".to_string(),
                    excerpt: None,
                },
                draft: false,
                redirect_from: vec![],
            }],
            posts: vec![Post {
                content: Content {
                    slug: "hello".to_string(),
                    title: "Hello".to_string(),
                    html: "<p>Hello world</p>".to_string(),
                    frontmatter: Frontmatter::default(),
                    path: PathBuf::from("posts/hello/index.html"),
                    template: None,
                    weight: 0,
                    word_count: 2,
                    reading_time: 1,
                    toc: vec![],
                    url: "/posts/hello/".to_string(),
                    excerpt: Some("Hello world".to_string()),
                },
                date,
                draft: false,
                tags: vec!["test".to_string()],
                categories: vec!["general".to_string()],
                taxonomies_map: HashMap::from([
                    ("tags".to_string(), vec!["test".to_string()]),
                    ("categories".to_string(), vec!["general".to_string()]),
                ]),
                redirect_from: vec![],
            }],
            collections: HashMap::new(),
            data: HashMap::new(),
            assets: vec![],
        };

        let output_dir = tempfile::TempDir::new().unwrap();
        let engine = ThemeEngine::new("default").unwrap();
        crate::output::OutputWriter::new()
            .write(&engine.render_site(&site).unwrap(), output_dir.path())
            .unwrap();

        assert!(output_dir.path().join("about/index.html").exists());
        assert!(output_dir.path().join("posts/hello/index.html").exists());
        assert!(output_dir.path().join("tags/index.html").exists());
        assert!(output_dir.path().join("tags/test/index.html").exists());
        assert!(output_dir.path().join("categories/index.html").exists());
        assert!(
            output_dir
                .path()
                .join("categories/general/index.html")
                .exists()
        );
        assert!(output_dir.path().join("search/index.html").exists());
    }

    #[test]
    fn test_render_pagination() {
        use crate::types::*;
        use chrono::{NaiveDate, NaiveTime, TimeZone, Utc};
        use std::collections::HashMap;

        let date = Utc.from_utc_datetime(
            &NaiveDate::from_ymd_opt(2024, 1, 1)
                .unwrap()
                .and_time(NaiveTime::MIN),
        );

        let mut posts = Vec::new();
        for index in 0..3 {
            posts.push(Post {
                content: Content {
                    slug: format!("post-{}", index),
                    title: format!("Post {}", index),
                    html: format!("<p>Post {}</p>", index),
                    frontmatter: Frontmatter::default(),
                    path: PathBuf::from(format!("posts/post-{}/index.html", index)),
                    template: None,
                    weight: 0,
                    word_count: 2,
                    reading_time: 1,
                    toc: vec![],
                    url: format!("/posts/post-{}/", index),
                    excerpt: None,
                },
                date,
                draft: false,
                tags: vec![],
                categories: vec![],
                taxonomies_map: HashMap::new(),
                redirect_from: vec![],
            });
        }

        let site = Site {
            config: SiteConfig {
                title: "Test".to_string(),
                base_url: "https://example.com".to_string(),
                description: None,
                author: None,
                language: None,
                posts_per_page: 1,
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
            posts,
            collections: HashMap::new(),
            data: HashMap::new(),
            assets: vec![],
        };

        let output_dir = tempfile::TempDir::new().unwrap();
        let engine = ThemeEngine::new("default").unwrap();
        crate::output::OutputWriter::new()
            .write(&engine.render_site(&site).unwrap(), output_dir.path())
            .unwrap();

        assert!(output_dir.path().join("page/2/index.html").exists());
        assert!(output_dir.path().join("page/3/index.html").exists());
    }

    #[test]
    fn test_render_collection_pagination() {
        use crate::types::*;
        use std::collections::HashMap;

        let items: Vec<CollectionItem> = (0..3)
            .map(|index| CollectionItem {
                content: Content {
                    slug: format!("item-{}", index),
                    title: format!("Item {}", index),
                    html: format!("<p>Item {}</p>", index),
                    frontmatter: Frontmatter::default(),
                    path: PathBuf::from(format!("docs/item-{}/index.html", index)),
                    template: None,
                    weight: 0,
                    word_count: 2,
                    reading_time: 1,
                    toc: vec![],
                    url: format!("/docs/item-{}/", index),
                    excerpt: None,
                },
            })
            .collect();

        let mut collections = HashMap::new();
        collections.insert(
            "docs".to_string(),
            Collection {
                name: "docs".to_string(),
                items,
            },
        );

        let site = Site {
            config: SiteConfig {
                title: "Test".to_string(),
                base_url: "https://example.com".to_string(),
                description: None,
                author: None,
                language: None,
                posts_per_page: 1,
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
            collections,
            data: HashMap::new(),
            assets: vec![],
        };

        let output_dir = tempfile::TempDir::new().unwrap();
        let engine = ThemeEngine::new("default").unwrap();
        crate::output::OutputWriter::new()
            .write(&engine.render_site(&site).unwrap(), output_dir.path())
            .unwrap();

        assert!(output_dir.path().join("docs/index.html").exists());
        assert!(output_dir.path().join("docs/page/2/index.html").exists());
        assert!(output_dir.path().join("docs/page/3/index.html").exists());
        assert!(output_dir.path().join("docs/item-0/index.html").exists());
        assert!(output_dir.path().join("docs/item-1/index.html").exists());
        assert!(output_dir.path().join("docs/item-2/index.html").exists());
        assert!(output_dir.path().join("docs/rss.xml").exists());
        assert!(output_dir.path().join("docs/atom.xml").exists());
    }
}
