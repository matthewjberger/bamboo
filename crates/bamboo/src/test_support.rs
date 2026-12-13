use crate::types::{
    Content, Page, Post, Site, SiteConfig, default_posts_per_page, default_syntax_theme,
    default_taxonomies,
};
use chrono::{DateTime, NaiveDate, NaiveTime, TimeZone, Utc};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub(crate) fn site() -> Site {
    Site {
        config: SiteConfig {
            title: "Test".to_string(),
            base_url: "https://example.com".to_string(),
            description: None,
            author: None,
            language: None,
            posts_per_page: default_posts_per_page(),
            minify: false,
            fingerprint: false,
            syntax_theme: default_syntax_theme(),
            images: None,
            taxonomies: default_taxonomies(),
            math: false,
            favicon: None,
            link_check_ignore: Vec::new(),
            extra: BTreeMap::new(),
        },
        home: None,
        pages: Vec::new(),
        posts: Vec::new(),
        collections: BTreeMap::new(),
        data: BTreeMap::new(),
        assets: Vec::new(),
    }
}

pub(crate) fn date(year: i32, month: u32, day: u32) -> DateTime<Utc> {
    Utc.from_utc_datetime(
        &NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_time(NaiveTime::MIN),
    )
}

pub(crate) fn content(slug: &str, url: &str) -> Content {
    Content {
        slug: slug.to_string(),
        title: slug.to_string(),
        path: PathBuf::from(format!("{}index.html", url.trim_start_matches('/'))),
        url: url.to_string(),
        ..Content::default()
    }
}

pub(crate) fn page(slug: &str, url: &str) -> Page {
    Page {
        content: content(slug, url),
        draft: false,
        redirect_from: Vec::new(),
    }
}

pub(crate) fn post(slug: &str, tags: &[&str], categories: &[&str]) -> Post {
    let tags: Vec<String> = tags.iter().map(|tag| tag.to_string()).collect();
    let categories: Vec<String> = categories
        .iter()
        .map(|category| category.to_string())
        .collect();
    let mut taxonomies_map = BTreeMap::new();
    if !tags.is_empty() {
        taxonomies_map.insert("tags".to_string(), tags.clone());
    }
    if !categories.is_empty() {
        taxonomies_map.insert("categories".to_string(), categories.clone());
    }
    Post {
        content: content(slug, &format!("/posts/{slug}/")),
        date: date(2024, 1, 1),
        draft: false,
        tags,
        categories,
        taxonomies_map,
        redirect_from: Vec::new(),
    }
}
