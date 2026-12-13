//! Generates HTML redirect stubs for every `redirect_from` entry declared
//! in frontmatter, so old URLs continue to resolve after a content move.

use crate::error::{BambooError, Result};
use crate::output::SiteOutput;
use crate::routes::INDEX_FILE;
use crate::types::Site;
use std::path::Path;

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

fn has_reserved_component(path_str: &str) -> bool {
    for component in path_str.split('/') {
        let name = component.split('.').next().unwrap_or(component);
        if WINDOWS_RESERVED_NAMES.contains(&name.to_lowercase().as_str()) {
            return true;
        }
    }
    false
}

fn is_safe_redirect_path(clean_path: &str) -> bool {
    if clean_path.is_empty() {
        return false;
    }
    if clean_path.contains("..") {
        return false;
    }
    if clean_path.contains(':') {
        return false;
    }
    let path = Path::new(clean_path);
    if path.is_absolute() {
        return false;
    }
    if clean_path.starts_with('\\') {
        return false;
    }
    if has_reserved_component(clean_path) {
        return false;
    }
    if clean_path.bytes().any(|byte| byte < 0x20) {
        return false;
    }
    true
}

fn build_redirect_html(target_url: &str) -> String {
    let escaped_url = crate::xml::escape(target_url);
    format!(
        r#"<!DOCTYPE html>
<html>
<head>
<meta charset="UTF-8">
<meta http-equiv="refresh" content="0; url={url}">
<link rel="canonical" href="{url}">
<title>Redirecting...</title>
</head>
<body>
<p>Redirecting to <a href="{url}">{url}</a></p>
</body>
</html>
"#,
        url = escaped_url
    )
}

/// Adds an HTML redirect stub to `output` for every `redirect_from` entry
/// of the home page, the pages and the posts. A `redirect_from` path that
/// is not a safe relative path, or that another output file already uses,
/// is an error.
pub(crate) fn add_redirects(site: &Site, output: &mut SiteOutput) -> Result<()> {
    let base_url = site.config.base_url.trim_end_matches('/');

    let pages = site
        .home
        .iter()
        .chain(&site.pages)
        .map(|page| (&page.content.url, &page.redirect_from));
    let posts = site
        .posts
        .iter()
        .map(|post| (&post.content.url, &post.redirect_from));

    for (url, redirect_from) in pages.chain(posts) {
        let target_url = format!("{base_url}{url}");
        for redirect_path in redirect_from {
            let clean_path = redirect_path.trim_matches('/');
            if !is_safe_redirect_path(clean_path) {
                return Err(BambooError::InvalidRedirect {
                    redirect: redirect_path.clone(),
                    target: url.clone(),
                    reason: "it is not a safe relative path",
                });
            }
            let output_path = format!("{clean_path}/{INDEX_FILE}");
            if output.contains(&output_path) {
                return Err(BambooError::InvalidRedirect {
                    redirect: redirect_path.clone(),
                    target: url.clone(),
                    reason: "another output file already has that path",
                });
            }
            output.insert_text(output_path, build_redirect_html(&target_url));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{page, post, site};

    #[test]
    fn test_post_redirects() {
        let mut site = site();
        let mut new_post = post("new-post", &[], &[]);
        new_post.redirect_from = vec!["/old-post/".to_string()];
        site.posts.push(new_post);

        let mut output = SiteOutput::default();
        add_redirects(&site, &mut output).unwrap();

        let content = output.text("old-post/index.html").unwrap();
        assert!(content.contains("https://example.com/posts/new-post/"));
        assert!(content.contains("meta http-equiv=\"refresh\""));
    }

    #[test]
    fn test_page_redirects() {
        let mut site = site();
        let mut new_page = page("new-page", "/new-page/");
        new_page.redirect_from = vec!["/old-page/".to_string()];
        site.pages.push(new_page);

        let mut output = SiteOutput::default();
        add_redirects(&site, &mut output).unwrap();

        assert!(output.contains("old-page/index.html"));
    }

    #[test]
    fn test_redirect_targets_the_permalink() {
        let mut site = site();
        let mut about = page("about", "/about-me/");
        about.redirect_from = vec!["/old-about/".to_string()];
        site.pages.push(about);

        let mut output = SiteOutput::default();
        add_redirects(&site, &mut output).unwrap();

        let content = output.text("old-about/index.html").unwrap();
        assert!(content.contains("https://example.com/about-me/"));
    }

    #[test]
    fn test_unsafe_path_rejection() {
        assert!(!is_safe_redirect_path("../etc/passwd"));
        assert!(!is_safe_redirect_path("foo:bar"));
        assert!(!is_safe_redirect_path(""));
        assert!(!is_safe_redirect_path("nul"));
        assert!(!is_safe_redirect_path("con/test"));
    }

    #[test]
    fn test_safe_paths() {
        assert!(is_safe_redirect_path("old-post"));
        assert!(is_safe_redirect_path("blog/old-post"));
    }

    #[test]
    fn test_redirect_to_an_existing_output_path_is_an_error() {
        let mut site = site();
        let mut existing = post("post", &[], &[]);
        existing.redirect_from = vec!["/existing/".to_string()];
        site.posts.push(existing);

        let mut output = SiteOutput::default();
        output.insert_text("existing/index.html", "original".to_string());
        assert!(matches!(
            add_redirects(&site, &mut output),
            Err(BambooError::InvalidRedirect { .. })
        ));
        assert_eq!(output.text("existing/index.html"), Some("original"));

        site.posts[0].redirect_from = vec!["../outside/".to_string()];
        assert!(matches!(
            add_redirects(&site, &mut SiteOutput::default()),
            Err(BambooError::InvalidRedirect { .. })
        ));
    }
}
