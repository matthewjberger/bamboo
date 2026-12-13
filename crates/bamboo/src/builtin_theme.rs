macro_rules! embedded_templates {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!("../themes/default/templates/", $name)))),*]
    };
}

pub(crate) const TEMPLATES: &[(&str, &str)] = embedded_templates![
    "base.html",
    "index.html",
    "page.html",
    "post.html",
    "collection.html",
    "collection_item.html",
    "slideshow.html",
    "docs.html",
    "portfolio.html",
    "landing.html",
    "changelog.html",
    "book.html",
    "archive.html",
    "categories_grouped.html",
    "tags_grouped.html",
    "tags.html",
    "tag.html",
    "categories.html",
    "category.html",
    "taxonomy.html",
    "taxonomy_term.html",
    "pagination.html",
    "404.html",
    "search.html",
    "partials/header.html",
    "partials/footer.html",
    "partials/nav.html",
    "partials/author_profile.html",
    "partials/post_breadcrumbs.html",
    "partials/post_header.html",
    "partials/post_hero_image.html",
    "partials/post_toc.html",
    "partials/post_share.html",
    "partials/post_related.html",
    "partials/post_prev_next.html",
    "partials/post_edit_link.html",
    "partials/page_edit_link.html",
];

pub(crate) const SHORTCODES: &[(&str, &str)] = embedded_templates![
    "shortcodes/youtube.html",
    "shortcodes/figure.html",
    "shortcodes/note.html",
    "shortcodes/details.html",
    "shortcodes/gist.html",
    "shortcodes/pdf.html",
];

pub(crate) const STYLESHEET: &str = include_str!("../themes/default/static/style.css");

pub(crate) fn partials() -> impl Iterator<Item = (&'static str, &'static str)> {
    TEMPLATES
        .iter()
        .copied()
        .filter(|(name, _)| name.starts_with("partials/"))
}
