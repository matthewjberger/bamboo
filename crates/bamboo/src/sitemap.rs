//! `sitemap.xml` generation covering every page, post, taxonomy index,
//! and pagination slice in a built [`Site`].

use crate::parsing::slugify;
use crate::routes::NOT_FOUND_SLUG;
use crate::types::Site;
use crate::xml::escape;

/// Builds `sitemap.xml`, listing every page, post,
/// taxonomy index, and paginated slice in the site.
pub(crate) fn generate_sitemap(site: &Site) -> String {
    let base_url = site.config.base_url.trim_end_matches('/');
    let escaped_base_url = escape(base_url);

    let mut urls = String::new();

    urls.push_str(&format!(
        "  <url>\n    <loc>{}/</loc>\n  </url>\n",
        escaped_base_url
    ));

    for page in &site.pages {
        if page.content.slug == NOT_FOUND_SLUG {
            continue;
        }
        urls.push_str(&format!(
            "  <url>\n    <loc>{}{}</loc>\n  </url>\n",
            escaped_base_url,
            escape(&page.content.url)
        ));
    }

    for post in &site.posts {
        let lastmod = post.date.format("%Y-%m-%d").to_string();
        urls.push_str(&format!(
            "  <url>\n    <loc>{}{}</loc>\n    <lastmod>{}</lastmod>\n  </url>\n",
            escaped_base_url,
            escape(&post.content.url),
            lastmod
        ));
    }

    let posts_per_page = site.config.posts_per_page;
    if posts_per_page > 0 && !site.posts.is_empty() {
        let total_pages = site.posts.len().div_ceil(posts_per_page);
        for page_number in 2..=total_pages {
            urls.push_str(&format!(
                "  <url>\n    <loc>{}/page/{}/</loc>\n  </url>\n",
                escaped_base_url, page_number
            ));
        }
    }

    let mut sorted_collections: Vec<(&String, &crate::types::Collection)> =
        site.collections.iter().collect();
    sorted_collections.sort_by_key(|(name, _)| name.as_str());
    for (name, collection) in sorted_collections {
        urls.push_str(&format!(
            "  <url>\n    <loc>{}/{}/</loc>\n  </url>\n",
            escaped_base_url,
            escape(name)
        ));

        if posts_per_page > 0 && !collection.items.is_empty() {
            let total_collection_pages = collection.items.len().div_ceil(posts_per_page);
            for page_number in 2..=total_collection_pages {
                urls.push_str(&format!(
                    "  <url>\n    <loc>{}/{}/page/{}/</loc>\n  </url>\n",
                    escaped_base_url,
                    escape(name),
                    page_number
                ));
            }
        }

        for item in &collection.items {
            urls.push_str(&format!(
                "  <url>\n    <loc>{}{}</loc>\n  </url>\n",
                escaped_base_url,
                escape(&item.content.url)
            ));
        }
    }

    let mut sorted_taxonomy_names: Vec<&String> = site.config.taxonomies.keys().collect();
    sorted_taxonomy_names.sort();

    for taxonomy_name in sorted_taxonomy_names {
        use std::collections::HashMap as TaxonomyCountMap;
        let mut term_counts: TaxonomyCountMap<String, usize> = TaxonomyCountMap::new();
        for post in &site.posts {
            if let Some(terms) = post.taxonomies_map.get(taxonomy_name) {
                for term in terms {
                    let slug = slugify(term);
                    *term_counts.entry(slug).or_default() += 1;
                }
            }
        }
        if !term_counts.is_empty() {
            urls.push_str(&format!(
                "  <url>\n    <loc>{}/{}/</loc>\n  </url>\n",
                escaped_base_url,
                escape(taxonomy_name)
            ));
            let mut sorted_terms: Vec<(&String, &usize)> = term_counts.iter().collect();
            sorted_terms.sort_by_key(|(slug, _)| slug.as_str());
            for (slug, count) in sorted_terms {
                urls.push_str(&format!(
                    "  <url>\n    <loc>{}/{}/{}/</loc>\n  </url>\n",
                    escaped_base_url,
                    escape(taxonomy_name),
                    escape(slug)
                ));
                if posts_per_page > 0 {
                    let total_pages = count.div_ceil(posts_per_page);
                    for page_number in 2..=total_pages {
                        urls.push_str(&format!(
                            "  <url>\n    <loc>{}/{}/{}/page/{}/</loc>\n  </url>\n",
                            escaped_base_url,
                            escape(taxonomy_name),
                            escape(slug),
                            page_number
                        ));
                    }
                }
            }
        }
    }

    let sitemap = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
{}
</urlset>
"#,
        urls
    );

    sitemap
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{content, page, post, site};
    use crate::types::{Collection, CollectionItem};

    fn docs_collection(count: usize) -> Collection {
        Collection {
            name: "docs".to_string(),
            items: (0..count)
                .map(|index| CollectionItem {
                    content: content(&format!("item-{index}"), &format!("/docs/item-{index}/")),
                })
                .collect(),
        }
    }

    #[test]
    fn test_sitemap_basic_urls() {
        let mut site = site();
        site.pages.push(page("about", "/about/"));
        let content = generate_sitemap(&site);
        assert!(content.contains("https://example.com/"));
        assert!(content.contains("https://example.com/about/"));
    }

    #[test]
    fn test_sitemap_excludes_404() {
        let mut site = site();
        site.pages.push(page("404", "/404/"));
        let content = generate_sitemap(&site);
        assert!(!content.contains("/404/"));
    }

    #[test]
    fn test_sitemap_tags_and_categories() {
        let mut site = site();
        site.posts.push(post("hello", &["rust"], &["tech"]));
        let content = generate_sitemap(&site);
        assert!(content.contains("/tags/"));
        assert!(content.contains("/tags/rust/"));
        assert!(content.contains("/categories/"));
        assert!(content.contains("/categories/tech/"));
    }

    #[test]
    fn test_sitemap_pagination() {
        let mut site = site();
        site.config.posts_per_page = 1;
        site.posts.push(post("a", &[], &[]));
        site.posts.push(post("b", &[], &[]));
        let content = generate_sitemap(&site);
        assert!(content.contains("/page/2/"));
    }

    #[test]
    fn test_sitemap_collections() {
        let mut site = site();
        site.collections
            .insert("docs".to_string(), docs_collection(1));
        let content = generate_sitemap(&site);
        assert!(content.contains("/docs/"));
        assert!(content.contains("/docs/item-0/"));
    }

    #[test]
    fn test_sitemap_collection_pagination() {
        let mut site = site();
        site.config.posts_per_page = 1;
        site.collections
            .insert("docs".to_string(), docs_collection(3));
        let content = generate_sitemap(&site);
        assert!(content.contains("/docs/"));
        assert!(content.contains("/docs/page/2/"));
        assert!(content.contains("/docs/page/3/"));
        assert!(content.contains("/docs/item-0/"));
    }
}
