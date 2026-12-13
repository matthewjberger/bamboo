//! Taxonomy pages: one index page per taxonomy (e.g. `/tags/`) and one
//! paginated listing per term (e.g. `/tags/rust/`).

use crate::error::Result;
use crate::parsing::slugify;
use crate::routes::INDEX_FILE;
use crate::theme_render::{RenderedFile, ScopedContext, insert_pagination, pagination_path};
use crate::types::{Post, Site, TaxonomyDefinition};
use rayon::prelude::*;
use serde::Serialize;
use std::collections::BTreeMap;
use tera::{Context, Tera};

const TAXONOMY_TEMPLATE: &str = "taxonomy.html";
const TAXONOMY_TERM_TEMPLATE: &str = "taxonomy_term.html";

#[derive(Debug, Clone, Serialize)]
struct TaxonomyInfo {
    name: String,
    slug: String,
    count: usize,
}

struct TaxonomyTemplates {
    index_template: String,
    term_template: String,
    name_context_key: String,
    slug_context_key: String,
}

fn templates_for(
    taxonomy_name: &str,
    definition: &TaxonomyDefinition,
    tera: &Tera,
) -> TaxonomyTemplates {
    let singular = definition
        .singular
        .clone()
        .unwrap_or_else(|| match taxonomy_name {
            "categories" => "category".to_string(),
            other => other.trim_end_matches('s').to_string(),
        });
    let (default_index, default_term) = match taxonomy_name {
        "tags" => ("tags.html", "tag.html"),
        "categories" => ("categories.html", "category.html"),
        _ => (TAXONOMY_TEMPLATE, TAXONOMY_TERM_TEMPLATE),
    };
    let existing = |name: &str, fallback: &str| {
        if tera.get_template_names().any(|template| template == name) {
            name.to_string()
        } else {
            fallback.to_string()
        }
    };
    TaxonomyTemplates {
        index_template: existing(
            definition
                .index_template
                .as_deref()
                .unwrap_or(default_index),
            TAXONOMY_TEMPLATE,
        ),
        term_template: existing(
            definition.term_template.as_deref().unwrap_or(default_term),
            TAXONOMY_TERM_TEMPLATE,
        ),
        name_context_key: format!("{singular}_name"),
        slug_context_key: format!("{singular}_slug"),
    }
}

struct Term<'a> {
    name: String,
    posts: Vec<&'a Post>,
}

pub(crate) fn render_all_taxonomies(
    tera: &Tera,
    site: &Site,
    base: &Context,
) -> Result<Vec<RenderedFile>> {
    let mut names: Vec<&String> = site.config.taxonomies.keys().collect();
    names.sort();
    let mut rendered = Vec::new();
    for taxonomy_name in names {
        let templates = templates_for(taxonomy_name, &site.config.taxonomies[taxonomy_name], tera);
        rendered.extend(render_taxonomy(
            tera,
            site,
            base,
            taxonomy_name,
            &templates,
        )?);
    }
    Ok(rendered)
}

fn render_taxonomy(
    tera: &Tera,
    site: &Site,
    base: &Context,
    taxonomy_name: &str,
    templates: &TaxonomyTemplates,
) -> Result<Vec<RenderedFile>> {
    let mut terms: BTreeMap<String, Term> = BTreeMap::new();
    for post in &site.posts {
        for term in post.taxonomies_map.get(taxonomy_name).into_iter().flatten() {
            terms
                .entry(slugify(term))
                .or_insert_with(|| Term {
                    name: term.clone(),
                    posts: Vec::new(),
                })
                .posts
                .push(post);
        }
    }
    if terms.is_empty() {
        return Ok(Vec::new());
    }

    let mut taxonomy_items: Vec<TaxonomyInfo> = terms
        .iter()
        .map(|(slug, term)| TaxonomyInfo {
            name: term.name.clone(),
            slug: slug.clone(),
            count: term.posts.len(),
        })
        .collect();
    taxonomy_items.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.slug.cmp(&b.slug)));

    let base_url = site.config.base_url.trim_end_matches('/');
    let mut scoped = ScopedContext::new(base.clone());
    scoped.insert(taxonomy_name.to_string(), &taxonomy_items);
    scoped.insert("current_page_url", &format!("{base_url}/{taxonomy_name}/"));
    scoped.insert("taxonomy_items", &taxonomy_items);
    scoped.insert("taxonomy_name", taxonomy_name);
    let mut rendered = vec![(
        format!("{taxonomy_name}/{INDEX_FILE}"),
        scoped.render(tera, &templates.index_template)?,
    )];

    let posts_per_page = site.config.posts_per_page;
    let pages: Vec<(&String, &Term, usize, usize)> = terms
        .iter()
        .flat_map(|(slug, term)| {
            let per_page = if posts_per_page == 0 {
                term.posts.len().max(1)
            } else {
                posts_per_page
            };
            let total_pages = term.posts.len().div_ceil(per_page);
            (1..=total_pages).map(move |page_number| (slug, term, page_number, per_page))
        })
        .collect();

    let term_pages: Vec<RenderedFile> = pages
        .into_par_iter()
        .map_init(
            || ScopedContext::new(base.clone()),
            |scoped, (slug, term, page_number, per_page)| {
                let total_pages = term.posts.len().div_ceil(per_page);
                let start = (page_number - 1) * per_page;
                let end = (start + per_page).min(term.posts.len());
                let prefix = format!("{taxonomy_name}/{slug}/");
                scoped.insert(templates.name_context_key.clone(), &term.name);
                scoped.insert(templates.slug_context_key.clone(), slug);
                scoped.insert("term_name", &term.name);
                scoped.insert("term_slug", slug);
                scoped.insert("taxonomy_name", taxonomy_name);
                scoped.insert("posts", &term.posts[start..end]);
                insert_pagination(scoped, base_url, &prefix, page_number, total_pages);
                let html = scoped.render(tera, &templates.term_template)?;
                Ok((pagination_path(&prefix, page_number), html))
            },
        )
        .collect::<Result<Vec<_>>>()?;
    rendered.extend(term_pages);
    Ok(rendered)
}
