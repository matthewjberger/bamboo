//! Tera filters registered by [`ThemeEngine`](crate::ThemeEngine) and the
//! shortcode processor. Tera 2 checks filter names when a template is added,
//! so [`register_filters`] runs before any template is added.

use crate::parsing::{reading_time, slugify, word_count};
use crate::search::strip_html_tags;
use crate::types::TocEntry;
use serde::Deserialize;
use tera::{Kwargs, State, Tera, TeraResult, Value};

pub(crate) fn register_filters(tera: &mut Tera) {
    tera.register_filter("default", default_filter);
    tera.register_filter("reading_time", reading_time_filter);
    tera.register_filter("word_count", word_count_filter);
    tera.register_filter("toc", toc_filter);
    tera.register_filter("slugify", slugify_filter);
    tera.register_filter("striptags", striptags_filter);
    tera.register_filter("date", tera_contrib::dates::date);
    tera.register_filter("urlencode", tera_contrib::urlencode::urlencode);
}

fn reading_time_filter(text: &str, _: Kwargs, _: &State) -> usize {
    reading_time(word_count(&strip_html_tags(text)))
}

fn word_count_filter(text: &str, _: Kwargs, _: &State) -> usize {
    word_count(&strip_html_tags(text))
}

fn slugify_filter(text: &str, _: Kwargs, _: &State) -> String {
    slugify(text)
}

fn default_filter(value: Value, kwargs: Kwargs, _: &State) -> TeraResult<Value> {
    let fallback = kwargs.must_get::<Value>("value")?;
    let missing = if kwargs.get::<bool>("boolean")?.unwrap_or(false) {
        !value.is_truthy()
    } else {
        value.is_undefined() || value.is_none()
    };
    Ok(if missing { fallback } else { value })
}

fn striptags_filter(text: &str, _: Kwargs, _: &State) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        output.push_str(&rest[..start]);
        let candidate = &rest[start..];
        let first_line = candidate.split('\n').next().unwrap_or(candidate);
        let comment_end = candidate
            .starts_with("<!--")
            .then(|| first_line[4..].find("-->").map(|end| end + 7))
            .flatten();
        match comment_end.or_else(|| candidate.find('>').map(|end| end + 1)) {
            Some(end) => rest = &candidate[end..],
            None => {
                output.push_str(candidate);
                return output;
            }
        }
    }
    output.push_str(rest);
    output
}

fn toc_filter(value: &Value, _: Kwargs, _: &State) -> TeraResult<String> {
    let entries = Vec::<TocEntry>::deserialize(value).map_err(|error| {
        tera::Error::message(format!("toc expects a list of headings: {error}"))
    })?;
    let mut html = String::from("<ul class=\"toc\">\n");
    for entry in entries {
        let indent = "  ".repeat(entry.level as usize);
        let escaped_title = crate::xml::escape(&entry.title);
        let escaped_id = crate::xml::escape(&entry.id);
        let level = entry.level;
        html.push_str(&format!(
            "{indent}<li class=\"toc-level-{level}\"><a href=\"#{escaped_id}\">{escaped_title}</a></li>\n"
        ));
    }
    html.push_str("</ul>");
    Ok(html)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(template: &str, context: &tera::Context) -> String {
        let mut tera = Tera::default();
        register_filters(&mut tera);
        tera.add_raw_template("test", template).unwrap();
        tera.render("test", context).unwrap()
    }

    #[test]
    fn test_text_filters() {
        let mut context = tera::Context::new();
        context.insert("html", "<p>Hello <b>big</b> world</p>");
        context.insert("title", "Hello, World!");
        assert_eq!(
            render(
                "{{ html | striptags }}|{{ html | word_count }}|{{ html | reading_time }}|{{ title | slugify }}",
                &context
            ),
            "Hello big world|3|1|hello-world"
        );
    }

    #[test]
    fn test_default_replaces_undefined_and_null() {
        let mut context = tera::Context::new();
        context.insert("empty", &Option::<String>::None);
        context.insert("blank", "");
        context.insert("map", &serde_json::json!({}));
        assert_eq!(
            render(
                "{{ missing | default(value='a') }}|{{ empty | default(value='b') }}|{{ blank | default(value='c') }}|{{ blank | default(value='d', boolean=true) }}|{{ map.field | default(value='e') }}",
                &context
            ),
            "a|b||d|e"
        );
    }

    #[test]
    fn test_striptags_matches_tera_one() {
        let mut context = tera::Context::new();
        context.insert(
            "html",
            "<p>Hi <!-- a > b --> there</p>\n<!-- a\nb --><br/> &amp; 1 < 2",
        );
        assert_eq!(
            render("{{ html | striptags | safe }}", &context),
            "Hi  there\n &amp; 1 < 2"
        );
    }

    #[test]
    fn test_date_and_urlencode_filters() {
        let mut context = tera::Context::new();
        context.insert("date", "2024-06-15T00:00:00Z");
        context.insert("query", "a b&c");
        assert_eq!(
            render(
                "{{ date | date(format=\"%B %d, %Y\") }}|{{ query | urlencode }}",
                &context
            ),
            "June 15, 2024|a%20b%26c"
        );
    }

    #[test]
    fn test_toc_filter() {
        let mut context = tera::Context::new();
        context.insert(
            "toc",
            &vec![TocEntry {
                level: 2,
                id: "intro".to_string(),
                title: "Intro & More".to_string(),
            }],
        );
        assert_eq!(
            render("{{ toc | toc | safe }}", &context),
            "<ul class=\"toc\">\n    <li class=\"toc-level-2\"><a href=\"#intro\">Intro &amp; More</a></li>\n</ul>"
        );
    }
}
