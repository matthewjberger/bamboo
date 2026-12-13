//! Template rendering for [`ThemeEngine::render_site`](crate::ThemeEngine::render_site).
//! The `site` variable is serialized one time into a base context. Each
//! rayon worker clones the base context one time, and each render adds its
//! own variables with a [`ScopedContext`] that removes them again after the
//! render.

use crate::error::Result;
use crate::output::path_key;
use crate::routes::{INDEX_FILE, NOT_FOUND_FILE, NOT_FOUND_SLUG};
use crate::types::{Collection, CollectionItem, Page, Post, Site, SiteConfig};
use rayon::prelude::*;
use serde::Serialize;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::BTreeMap;
use tera::{Context, Tera};

pub(crate) const INDEX_TEMPLATE: &str = "index.html";
pub(crate) const PAGE_TEMPLATE: &str = "page.html";
pub(crate) const POST_TEMPLATE: &str = "post.html";
pub(crate) const PAGINATION_TEMPLATE: &str = "pagination.html";
pub(crate) const NOT_FOUND_TEMPLATE: &str = "404.html";
pub(crate) const SEARCH_TEMPLATE: &str = "search.html";
pub(crate) const COLLECTION_TEMPLATE: &str = "collection.html";
pub(crate) const COLLECTION_ITEM_TEMPLATE: &str = "collection_item.html";

const RELATED_POSTS_LIMIT: usize = 3;

pub(crate) type RenderedFile = (String, String);

#[derive(Debug, Clone, Serialize)]
struct SiteMetadata<'a> {
    config: &'a SiteConfig,
    pages: &'a [Page],
    posts: &'a [Post],
    data: &'a BTreeMap<String, Value>,
    collections: &'a BTreeMap<String, Collection>,
}

pub(crate) fn base_context(site: &Site) -> Context {
    let mut context = Context::new();
    context.insert(
        "site",
        &SiteMetadata {
            config: &site.config,
            pages: &site.pages,
            posts: &site.posts,
            data: &site.data,
            collections: &site.collections,
        },
    );
    context
}

pub(crate) struct ScopedContext {
    context: Context,
    saved: Vec<(Cow<'static, str>, Option<tera::Value>)>,
}

impl ScopedContext {
    pub(crate) fn new(context: Context) -> Self {
        Self {
            context,
            saved: Vec::new(),
        }
    }

    pub(crate) fn insert<T: Serialize + ?Sized>(
        &mut self,
        key: impl Into<Cow<'static, str>>,
        value: &T,
    ) {
        let key = key.into();
        let previous = self.context.get(&key).cloned();
        self.context.insert(key.clone(), value);
        self.saved.push((key, previous));
    }

    pub(crate) fn render(&mut self, tera: &Tera, template: &str) -> Result<String> {
        let result = tera.render(template, &self.context);
        while let Some((key, previous)) = self.saved.pop() {
            match previous {
                Some(value) => self.context.insert_value(key, value),
                None => {
                    self.context.remove(&key);
                }
            }
        }
        Ok(result?)
    }
}

pub(crate) fn pagination_path(prefix: &str, page_number: usize) -> String {
    if page_number == 1 {
        format!("{prefix}{INDEX_FILE}")
    } else {
        format!("{prefix}page/{page_number}/{INDEX_FILE}")
    }
}

pub(crate) fn pagination_url(base_url: &str, prefix: &str, page_number: usize) -> String {
    if page_number == 1 {
        format!("{base_url}/{prefix}")
    } else {
        format!("{base_url}/{prefix}page/{page_number}/")
    }
}

pub(crate) fn insert_pagination(
    scoped: &mut ScopedContext,
    base_url: &str,
    prefix: &str,
    page_number: usize,
    total_pages: usize,
) {
    scoped.insert("current_page", &page_number);
    scoped.insert(
        "current_page_url",
        &pagination_url(base_url, prefix, page_number),
    );
    scoped.insert("total_pages", &total_pages);
    if page_number > 1 {
        scoped.insert(
            "prev_page_url",
            &pagination_url(base_url, prefix, page_number - 1),
        );
    }
    if page_number < total_pages {
        scoped.insert(
            "next_page_url",
            &pagination_url(base_url, prefix, page_number + 1),
        );
    }
}

fn related_posts<'a>(site: &'a Site, post: &Post, limit: usize) -> Vec<&'a Post> {
    if post.tags.is_empty() && post.categories.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(usize, &Post)> = site
        .posts
        .iter()
        .filter(|candidate| candidate.content.slug != post.content.slug)
        .map(|candidate| {
            let shared_tags = candidate
                .tags
                .iter()
                .filter(|tag| post.tags.contains(tag))
                .count();
            let shared_categories = candidate
                .categories
                .iter()
                .filter(|category| post.categories.contains(category))
                .count();
            (shared_tags + shared_categories, candidate)
        })
        .filter(|(score, _)| *score > 0)
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.date.cmp(&a.1.date)));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, candidate)| candidate)
        .collect()
}

fn math_enabled(site: &Site, frontmatter: &crate::types::Frontmatter) -> bool {
    site.config.math || frontmatter.get_bool("math").unwrap_or(false)
}

pub(crate) fn render_post_listing(
    tera: &Tera,
    site: &Site,
    base: &Context,
) -> Result<Vec<RenderedFile>> {
    let posts_per_page = site.config.posts_per_page;
    let total_pages = if posts_per_page > 0 && !site.posts.is_empty() {
        site.posts.len().div_ceil(posts_per_page)
    } else {
        1
    };
    let base_url = site.config.base_url.trim_end_matches('/');

    (1..=total_pages)
        .into_par_iter()
        .map_init(
            || ScopedContext::new(base.clone()),
            |scoped, page_number| {
                let page_posts: &[Post] = if posts_per_page == 0 {
                    &site.posts
                } else {
                    let start = (page_number - 1) * posts_per_page;
                    let end = (start + posts_per_page).min(site.posts.len());
                    &site.posts[start.min(end)..end]
                };
                scoped.insert("posts", page_posts);
                insert_pagination(scoped, base_url, "", page_number, total_pages);

                let template_name = if page_number == 1 {
                    match &site.home {
                        Some(home) => {
                            scoped.insert("home", home);
                            scoped.insert("page", home);
                            home.content.template.as_deref().unwrap_or(INDEX_TEMPLATE)
                        }
                        None => INDEX_TEMPLATE,
                    }
                } else {
                    PAGINATION_TEMPLATE
                };
                let rendered = scoped.render(tera, template_name)?;
                Ok((pagination_path("", page_number), rendered))
            },
        )
        .collect()
}

pub(crate) fn render_pages(tera: &Tera, site: &Site, base: &Context) -> Result<Vec<RenderedFile>> {
    site.pages
        .par_iter()
        .filter(|page| page.content.slug != NOT_FOUND_SLUG)
        .map_init(
            || ScopedContext::new(base.clone()),
            |scoped, page| {
                scoped.insert("page", page);
                scoped.insert("math", &math_enabled(site, &page.content.frontmatter));
                let template_name = page.content.template.as_deref().unwrap_or(PAGE_TEMPLATE);
                let rendered = scoped.render(tera, template_name)?;
                Ok((path_key(&page.content.path), rendered))
            },
        )
        .collect()
}

pub(crate) fn render_posts(tera: &Tera, site: &Site, base: &Context) -> Result<Vec<RenderedFile>> {
    site.posts
        .par_iter()
        .enumerate()
        .map_init(
            || ScopedContext::new(base.clone()),
            |scoped, (index, post)| {
                scoped.insert("post", post);
                scoped.insert("math", &math_enabled(site, &post.content.frontmatter));
                if let Some(previous) = site.posts.get(index + 1) {
                    scoped.insert("prev_post", previous);
                }
                if let Some(next) = index.checked_sub(1).and_then(|next| site.posts.get(next)) {
                    scoped.insert("next_post", next);
                }
                scoped.insert(
                    "related_posts",
                    &related_posts(site, post, RELATED_POSTS_LIMIT),
                );
                let template_name = post.content.template.as_deref().unwrap_or(POST_TEMPLATE);
                let rendered = scoped.render(tera, template_name)?;
                Ok((path_key(&post.content.path), rendered))
            },
        )
        .collect()
}

pub(crate) fn render_not_found(tera: &Tera, site: &Site, base: &Context) -> Result<RenderedFile> {
    let mut scoped = ScopedContext::new(base.clone());
    if let Some(page) = site
        .pages
        .iter()
        .find(|page| page.content.slug == NOT_FOUND_SLUG)
    {
        scoped.insert("page", page);
        scoped.insert("math", &math_enabled(site, &page.content.frontmatter));
    }
    let rendered = scoped.render(tera, NOT_FOUND_TEMPLATE)?;
    Ok((NOT_FOUND_FILE.to_string(), rendered))
}

pub(crate) fn render_search(tera: &Tera, site: &Site, base: &Context) -> Result<RenderedFile> {
    let mut scoped = ScopedContext::new(base.clone());
    let base_url = site.config.base_url.trim_end_matches('/');
    scoped.insert("current_page_url", &format!("{base_url}/search/"));
    let rendered = scoped.render(tera, SEARCH_TEMPLATE)?;
    Ok((format!("search/{INDEX_FILE}"), rendered))
}

pub(crate) fn render_collections(
    tera: &Tera,
    site: &Site,
    base: &Context,
) -> Result<Vec<RenderedFile>> {
    let mut names: Vec<&String> = site.collections.keys().collect();
    names.sort();
    let mut rendered = Vec::new();
    for name in names {
        let collection = &site.collections[name];
        let mut collection_base = base.clone();
        collection_base.insert("collection", collection);
        collection_base.insert("collection_name", name);
        rendered.extend(render_collection_listing(
            tera,
            site,
            &collection_base,
            name,
            collection,
        )?);
        rendered.extend(render_collection_items(
            tera,
            site,
            &collection_base,
            collection,
        )?);
    }
    Ok(rendered)
}

fn render_collection_listing(
    tera: &Tera,
    site: &Site,
    collection_base: &Context,
    name: &str,
    collection: &Collection,
) -> Result<Vec<RenderedFile>> {
    let items_per_page = match site.config.posts_per_page {
        0 => collection.items.len().max(1),
        configured => configured,
    };
    let total_pages = collection.items.len().div_ceil(items_per_page).max(1);
    let base_url = site.config.base_url.trim_end_matches('/');
    let prefix = format!("{name}/");

    (1..=total_pages)
        .into_par_iter()
        .map_init(
            || ScopedContext::new(collection_base.clone()),
            |scoped, page_number| {
                let start = (page_number - 1) * items_per_page;
                let end = (start + items_per_page).min(collection.items.len());
                let page_items: &[CollectionItem] = &collection.items[start.min(end)..end];
                scoped.insert("items", page_items);
                insert_pagination(scoped, base_url, &prefix, page_number, total_pages);
                let rendered = scoped.render(tera, COLLECTION_TEMPLATE)?;
                Ok((pagination_path(&prefix, page_number), rendered))
            },
        )
        .collect()
}

fn render_collection_items(
    tera: &Tera,
    site: &Site,
    collection_base: &Context,
    collection: &Collection,
) -> Result<Vec<RenderedFile>> {
    let has_item_template = tera
        .get_template_names()
        .any(|name| name == COLLECTION_ITEM_TEMPLATE);

    collection
        .items
        .par_iter()
        .map_init(
            || ScopedContext::new(collection_base.clone()),
            |scoped, item| {
                scoped.insert("item", item);
                scoped.insert("math", &math_enabled(site, &item.content.frontmatter));
                let template_name = match item.content.template.as_deref() {
                    Some(template) => template,
                    None if has_item_template => COLLECTION_ITEM_TEMPLATE,
                    None => {
                        scoped.insert("page", item);
                        PAGE_TEMPLATE
                    }
                };
                let rendered = scoped.render(tera, template_name)?;
                Ok((path_key(&item.content.path), rendered))
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scoped_context_restores_the_base() {
        let mut tera = Tera::default();
        tera.add_raw_template("show", "{{ site }}-{{ value | default(value=\"none\") }}")
            .unwrap();
        let mut base = Context::new();
        base.insert("site", "base");
        let mut scoped = ScopedContext::new(base);

        scoped.insert("value", "first");
        scoped.insert("site", "shadow");
        assert_eq!(scoped.render(&tera, "show").unwrap(), "shadow-first");
        assert_eq!(scoped.render(&tera, "show").unwrap(), "base-none");
    }

    #[test]
    fn test_pagination_paths_and_urls() {
        assert_eq!(pagination_path("", 1), "index.html");
        assert_eq!(pagination_path("", 3), "page/3/index.html");
        assert_eq!(pagination_path("docs/", 2), "docs/page/2/index.html");
        assert_eq!(
            pagination_url("https://example.com", "", 1),
            "https://example.com/"
        );
        assert_eq!(
            pagination_url("https://example.com", "docs/", 2),
            "https://example.com/docs/page/2/"
        );
    }
}
