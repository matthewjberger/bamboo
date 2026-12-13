//! Bamboo is a fast static site generator written in Rust.
//!
//! This crate is the library that powers the `bamboo` CLI. Most users will
//! prefer the CLI (`cargo install bamboo-cli`), but the library is useful when
//! you want to embed site generation into your own tool, generate output in
//! multiple passes, or compose custom post-processing around the render step.
//!
//! See the [project README](https://github.com/matthewjberger/bamboo) for the
//! authoring-side documentation — content directory layout, frontmatter fields,
//! shortcodes, and the Tera template context.
//!
//! # Entry points
//!
//! - [`SiteBuilder`] reads a site directory (`bamboo.toml`, `content/`, `data/`,
//!   `static/`, `templates/`) and produces an in-memory [`Site`] tree.
//! - [`ThemeEngine`] renders a [`Site`] into a [`SiteOutput`], the whole
//!   output tree in memory, using Tera templates from the built-in default
//!   theme or a custom theme.
//! - [`OutputWriter`] writes a [`SiteOutput`] to a directory. A writer that
//!   is kept between builds writes only the files that changed.
//!
//! # Example
//!
//! ```no_run
//! use bamboo_ssg::{OutputWriter, SiteBuilder, ThemeEngine};
//!
//! let site = SiteBuilder::new("./my-site")
//!     .base_url("https://example.com")
//!     .include_drafts(false)
//!     .build()?;
//!
//! let theme = ThemeEngine::new_with_overrides("default", std::path::Path::new("./my-site"))?;
//! let output = theme.render_site(&site)?;
//! OutputWriter::new().write(&output, std::path::Path::new("./dist"))?;
//! # Ok::<_, bamboo_ssg::BambooError>(())
//! ```

#![warn(missing_docs)]

mod assets;
mod builtin_theme;
mod error;
mod feeds;
mod fields;
mod images;
mod javascript;
mod links;
mod output;
mod parsing;
mod redirects;
mod routes;
mod search;
mod shortcodes;
mod site;
mod site_data;
mod sitemap;
mod taxonomy;
#[cfg(test)]
mod test_support;
mod theme;
mod theme_filters;
mod theme_render;
mod types;
mod xml;

pub use error::{BambooError, Result};
pub use fields::ContentWarning;
pub use images::ImageConfig;
pub use links::{LinkWarning, validate_internal_links};
pub use output::{OutputWriter, SiteOutput, WriteSummary};
pub use site::SiteBuilder;
pub use theme::{ThemeEngine, clean_output_dir};
pub use types::{
    Asset, Collection, CollectionItem, Content, Frontmatter, Page, Post, Site, SiteConfig,
    TaxonomyDefinition, TocEntry,
};
