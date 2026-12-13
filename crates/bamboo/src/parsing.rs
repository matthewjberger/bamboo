//! Markdown rendering with syntect-powered syntax highlighting, plus the
//! helper functions that back common content-processing needs: frontmatter
//! extraction, filename-date parsing, slugification, word count, reading
//! time, and excerpt generation.

use crate::error::{BambooError, Result};
use crate::routes::ContentLinks;
use crate::types::{Frontmatter, TocEntry};
use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use pulldown_cmark::{CodeBlockKind, CowStr, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use syntect::easy::HighlightLines;
use syntect::highlighting::{Color, Theme, ThemeSet};
use syntect::html::{IncludeBackground, append_highlighted_html_for_styled_line};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

/// Renders markdown to HTML with syntect-powered syntax highlighting for
/// fenced code blocks.
pub(crate) struct MarkdownRenderer {
    syntax_set: SyntaxSet,
    theme_set: ThemeSet,
    theme_name: String,
    base_url: String,
    links: Arc<ContentLinks>,
}

impl Default for MarkdownRenderer {
    fn default() -> Self {
        Self::new()
    }
}

/// Output of [`MarkdownRenderer::render`]: the rendered HTML plus the
/// heading-based table of contents extracted along the way.
pub(crate) struct RenderedMarkdown {
    /// Rendered HTML body.
    pub html: String,
    /// Headings encountered during rendering, in source order.
    pub toc: Vec<TocEntry>,
}

impl MarkdownRenderer {
    /// Creates a renderer using the default syntax theme
    /// (`base16-ocean.dark`).
    pub(crate) fn new() -> Self {
        Self {
            syntax_set: SyntaxSet::load_defaults_newlines(),
            theme_set: ThemeSet::load_defaults(),
            theme_name: "base16-ocean.dark".to_string(),
            base_url: String::new(),
            links: Arc::default(),
        }
    }

    /// Creates a renderer that uses the named syntect theme. Returns
    /// [`BambooError::ThemeNotFound`] if the theme isn't registered.
    pub(crate) fn with_theme(theme_name: &str) -> Result<Self> {
        let theme_set = ThemeSet::load_defaults();
        if !theme_set.themes.contains_key(theme_name) {
            return Err(BambooError::ThemeNotFound {
                name: format!("syntax theme '{}' not found", theme_name),
            });
        }
        Ok(Self {
            syntax_set: SyntaxSet::load_defaults_newlines(),
            theme_set,
            theme_name: theme_name.to_string(),
            base_url: String::new(),
            links: Arc::default(),
        })
    }

    /// Sets the site base URL that resolved `@/path/to/file.md` links are
    /// prefixed with.
    pub(crate) fn set_base_url(&mut self, base_url: &str) {
        self.base_url = base_url.trim_end_matches('/').to_string();
    }

    pub(crate) fn set_links(&mut self, links: Arc<ContentLinks>) {
        self.links = links;
    }

    /// Renders `content` as markdown and collects heading information for
    /// the table of contents. Returns [`BambooError::BrokenReference`] for an
    /// `@/path.md` link that names no content file in the build.
    pub(crate) fn render(&self, content: &str) -> Result<RenderedMarkdown> {
        let mut options = Options::empty();
        options.insert(Options::ENABLE_TABLES);
        options.insert(Options::ENABLE_FOOTNOTES);
        options.insert(Options::ENABLE_STRIKETHROUGH);
        options.insert(Options::ENABLE_TASKLISTS);
        options.insert(Options::ENABLE_HEADING_ATTRIBUTES);

        let theme = &self.theme_set.themes[&self.theme_name];
        let mut events: Vec<Event<'_>> = Vec::new();
        let mut toc = Vec::new();
        let mut used_heading_ids: HashSet<String> = HashSet::new();
        let mut heading: Option<PendingHeading<'_>> = None;
        let mut code_block: Option<PendingCodeBlock> = None;

        for event in Parser::new_ext(content, options) {
            let event = self.rewrite_internal_link(event)?;
            match event {
                Event::Start(Tag::Heading {
                    level,
                    id,
                    classes,
                    attrs,
                }) => {
                    heading = Some(PendingHeading {
                        level: heading_level_to_u32(level),
                        custom_id: id.map(|value| value.to_string()),
                        classes: classes.iter().map(|class| class.to_string()).collect(),
                        attributes: attrs
                            .iter()
                            .map(|(key, value)| {
                                (
                                    key.to_string(),
                                    value.as_ref().map(|value| value.to_string()),
                                )
                            })
                            .collect(),
                        plain_text: String::new(),
                        events: Vec::new(),
                    });
                }
                Event::End(TagEnd::Heading(..)) => {
                    if let Some(pending) = heading.take() {
                        let html = finish_heading(pending, &mut used_heading_ids, &mut toc);
                        events.push(Event::Html(CowStr::from(html)));
                    }
                }
                event if heading.is_some() => {
                    if let Some(pending) = heading.as_mut() {
                        if let Event::Text(text) | Event::Code(text) = &event {
                            pending.plain_text.push_str(text);
                        }
                        pending.events.push(event);
                    }
                }
                Event::Start(Tag::CodeBlock(kind)) => {
                    let language = match kind {
                        CodeBlockKind::Fenced(language) if !language.is_empty() => {
                            Some(language.to_string())
                        }
                        _ => None,
                    };
                    code_block = Some(PendingCodeBlock {
                        language,
                        content: String::new(),
                    });
                }
                Event::End(TagEnd::CodeBlock) => {
                    if let Some(block) = code_block.take() {
                        let html = render_code_block(
                            &block.content,
                            block.language.as_deref(),
                            &self.syntax_set,
                            theme,
                        )?;
                        events.push(Event::Html(CowStr::from(html)));
                    }
                }
                Event::Text(text) if code_block.is_some() => {
                    if let Some(block) = code_block.as_mut() {
                        block.content.push_str(&text);
                    }
                }
                other => events.push(other),
            }
        }

        let mut html = String::with_capacity(content.len() * 2);
        pulldown_cmark::html::push_html(&mut html, events.into_iter());

        Ok(RenderedMarkdown { html, toc })
    }

    fn rewrite_internal_link<'a>(&self, event: Event<'a>) -> Result<Event<'a>> {
        Ok(match event {
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                id,
            }) => Event::Start(Tag::Link {
                link_type,
                dest_url: self.resolve_internal_link(dest_url)?,
                title,
                id,
            }),
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                title,
                id,
            }) => Event::Start(Tag::Image {
                link_type,
                dest_url: self.resolve_internal_link(dest_url)?,
                title,
                id,
            }),
            other => other,
        })
    }

    fn resolve_internal_link<'a>(&self, dest_url: CowStr<'a>) -> Result<CowStr<'a>> {
        let Some(rest) = dest_url.strip_prefix("@/") else {
            return Ok(dest_url);
        };
        let (path_part, suffix) = match rest.find(['#', '?']) {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, ""),
        };
        if !path_part.ends_with(".md") {
            return Ok(dest_url);
        }
        let url = self.links.resolve_path(path_part)?;
        Ok(CowStr::from(format!("{}{url}{suffix}", self.base_url)))
    }
}

struct PendingHeading<'a> {
    level: u32,
    custom_id: Option<String>,
    classes: Vec<String>,
    attributes: Vec<(String, Option<String>)>,
    plain_text: String,
    events: Vec<Event<'a>>,
}

struct PendingCodeBlock {
    language: Option<String>,
    content: String,
}

fn finish_heading(
    pending: PendingHeading<'_>,
    used_heading_ids: &mut HashSet<String>,
    toc: &mut Vec<TocEntry>,
) -> String {
    let heading_id = match pending.custom_id {
        Some(custom_id) => custom_id,
        None => unique_heading_id(slugify(&pending.plain_text), used_heading_ids),
    };
    used_heading_ids.insert(heading_id.clone());

    let mut inner_html = String::new();
    pulldown_cmark::html::push_html(&mut inner_html, pending.events.into_iter());

    let mut extra_attributes = String::new();
    if !pending.classes.is_empty() {
        extra_attributes.push_str(&format!(
            " class=\"{}\"",
            escape_html(&pending.classes.join(" "))
        ));
    }
    for (key, value) in &pending.attributes {
        match value {
            Some(value) => extra_attributes.push_str(&format!(
                " {}=\"{}\"",
                escape_html(key),
                escape_html(value)
            )),
            None => extra_attributes.push_str(&format!(" {}", escape_html(key))),
        }
    }

    let escaped_id = escape_html(&heading_id);
    toc.push(TocEntry {
        level: pending.level,
        id: heading_id,
        title: pending.plain_text,
    });

    format!(
        "<h{level} id=\"{escaped_id}\"{extra_attributes}><a class=\"anchor\" href=\"#{escaped_id}\">#</a>{inner_html}</h{level}>\n",
        level = pending.level,
    )
}

fn unique_heading_id(base_id: String, used_heading_ids: &HashSet<String>) -> String {
    if !used_heading_ids.contains(&base_id) {
        return base_id;
    }
    let mut suffix = 1;
    loop {
        let candidate = format!("{}-{}", base_id, suffix);
        if !used_heading_ids.contains(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

const COPY_ICON: &str = "<svg class=\"bamboo-code-icon bamboo-code-icon-copy\" viewBox=\"0 0 20 20\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.6\" aria-hidden=\"true\"><rect x=\"7\" y=\"3\" width=\"10\" height=\"12\" rx=\"2\"/><path d=\"M5 7v8a2 2 0 0 0 2 2h6\"/></svg><svg class=\"bamboo-code-icon bamboo-code-icon-check\" viewBox=\"0 0 20 20\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\" aria-hidden=\"true\"><path d=\"M4 10l4 4 8-8\" stroke-linecap=\"round\" stroke-linejoin=\"round\"/></svg>";

const LINE_NUMBERS_ICON: &str = "<svg class=\"bamboo-code-icon\" viewBox=\"0 0 20 20\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.6\" aria-hidden=\"true\"><path d=\"M4 5h2M4 10h2M4 15h2\" stroke-linecap=\"round\"/><path d=\"M9 5h7M9 10h7M9 15h7\" stroke-linecap=\"round\"/></svg>";

fn render_code_block(
    content: &str,
    lang: Option<&str>,
    syntax_set: &SyntaxSet,
    theme: &Theme,
) -> Result<String> {
    let syntax = lang.and_then(|name| syntax_set.find_syntax_by_token(name));
    let inner = match syntax {
        Some(syntax) => highlight_lines(content, syntax, syntax_set, theme)?,
        None => wrap_plain_lines(content),
    };
    let background = theme.settings.background.unwrap_or(Color {
        r: 255,
        g: 255,
        b: 255,
        a: 255,
    });
    let foreground = theme.settings.foreground.unwrap_or(Color {
        r: 0,
        g: 0,
        b: 0,
        a: 255,
    });
    let pre_style = format!(
        "background-color:#{:02x}{:02x}{:02x};color:#{:02x}{:02x}{:02x};",
        background.r, background.g, background.b, foreground.r, foreground.g, foreground.b
    );
    let lang_attr = match lang {
        Some(name) => format!(" data-bamboo-lang=\"{}\"", escape_html(name)),
        None => String::new(),
    };
    let code_class = match lang {
        Some(name) => format!(" class=\"language-{}\"", escape_html(name)),
        None => String::new(),
    };
    Ok(format!(
        "<div class=\"bamboo-code-block\" data-bamboo-code{lang_attr}>\
<div class=\"bamboo-code-toolbar\">\
<button type=\"button\" class=\"bamboo-code-button\" data-bamboo-line-toggle aria-label=\"Toggle line numbers\" aria-pressed=\"false\" title=\"Toggle line numbers\">{LINE_NUMBERS_ICON}</button>\
<button type=\"button\" class=\"bamboo-code-button\" data-bamboo-copy aria-label=\"Copy code\" title=\"Copy code\">{COPY_ICON}</button>\
</div>\
<pre style=\"{pre_style}\"><code{code_class}>{inner}</code></pre>\
</div>"
    ))
}

fn highlight_lines(
    content: &str,
    syntax: &SyntaxReference,
    syntax_set: &SyntaxSet,
    theme: &Theme,
) -> Result<String> {
    let highlight_error = |error: syntect::Error| BambooError::SyntaxHighlight {
        language: syntax.name.clone(),
        message: error.to_string(),
    };
    let mut highlighter = HighlightLines::new(syntax, theme);
    let mut output = String::with_capacity(content.len() * 4);
    for line in LinesWithEndings::from(content) {
        output.push_str("<span class=\"bamboo-line\">");
        let regions = highlighter
            .highlight_line(line, syntax_set)
            .map_err(highlight_error)?;
        append_highlighted_html_for_styled_line(&regions[..], IncludeBackground::No, &mut output)
            .map_err(highlight_error)?;
        output.push_str("</span>");
    }
    Ok(output)
}

fn wrap_plain_lines(content: &str) -> String {
    if content.is_empty() {
        return String::new();
    }
    let mut output = String::with_capacity(content.len() + 32);
    for line in content.split_inclusive('\n') {
        output.push_str("<span class=\"bamboo-line\">");
        output.push_str(&escape_html(line));
        output.push_str("</span>");
    }
    output
}

fn heading_level_to_u32(level: HeadingLevel) -> u32 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// Converts arbitrary text into a URL-safe slug: lowercased, with
/// non-alphanumeric runs replaced by a single `-`.
pub(crate) fn slugify(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|character| {
            if character.is_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

fn escape_html(input: &str) -> String {
    crate::xml::escape(input)
}

/// Counts whitespace-separated words in `text`.
pub(crate) fn word_count(text: &str) -> usize {
    text.split_whitespace().count()
}

/// Estimated reading time in minutes at ~200 WPM. Rounds up to 1 minute for
/// any non-empty content so short posts don't show "0 min read".
pub(crate) fn reading_time(word_count: usize) -> usize {
    let minutes = word_count / 200;
    if minutes == 0 && word_count > 0 {
        1
    } else {
        minutes
    }
}

/// Derives a plain-text excerpt from the first paragraph of markdown
/// `content`, truncated to at most `max_chars` characters on a word
/// boundary. Returns `None` for empty input.
pub(crate) fn extract_excerpt(content: &str, max_chars: usize) -> Option<String> {
    if content.trim().is_empty() {
        return None;
    }

    let first_paragraph = content
        .split("\n\n")
        .next()
        .map(|paragraph| paragraph.trim())
        .filter(|paragraph| !paragraph.is_empty())?;

    let text = strip_markdown_syntax(first_paragraph);
    let text = text.trim();

    if text.chars().count() <= max_chars {
        Some(text.to_string())
    } else {
        let truncated: String = text.chars().take(max_chars).collect();
        let last_space = truncated.rfind(' ').unwrap_or(truncated.len());
        Some(format!("{}...", &truncated[..last_space]))
    }
}

/// Protects `$...$` and `$$...$$` math blocks from the markdown parser by
/// wrapping them in HTML placeholders that KaTeX can render client-side.
/// Math inside fenced or inline code is left untouched.
pub(crate) fn preprocess_math(content: &str) -> String {
    let mut output = String::with_capacity(content.len());
    let chars: Vec<char> = content.chars().collect();
    let length = chars.len();
    let mut position = 0;
    let mut in_code_fence = false;
    let mut fence_marker: Option<char> = None;
    let mut in_inline_code = false;

    while position < length {
        if !in_code_fence && !in_inline_code && chars[position] == '`' {
            if position + 2 < length && chars[position + 1] == '`' && chars[position + 2] == '`' {
                in_code_fence = true;
                fence_marker = Some('`');
                output.push(chars[position]);
                output.push(chars[position + 1]);
                output.push(chars[position + 2]);
                position += 3;
                while position < length && chars[position] != '\n' {
                    output.push(chars[position]);
                    position += 1;
                }
                continue;
            } else {
                in_inline_code = true;
                output.push(chars[position]);
                position += 1;
                continue;
            }
        }

        if !in_code_fence
            && position + 2 < length
            && chars[position] == '~'
            && chars[position + 1] == '~'
            && chars[position + 2] == '~'
        {
            in_code_fence = true;
            fence_marker = Some('~');
            output.push(chars[position]);
            output.push(chars[position + 1]);
            output.push(chars[position + 2]);
            position += 3;
            while position < length && chars[position] != '\n' {
                output.push(chars[position]);
                position += 1;
            }
            continue;
        }

        if in_code_fence {
            if chars[position] == '\n' {
                output.push(chars[position]);
                position += 1;
                if let Some(marker) = fence_marker
                    && position + 2 < length
                    && chars[position] == marker
                    && chars[position + 1] == marker
                    && chars[position + 2] == marker
                {
                    output.push(chars[position]);
                    output.push(chars[position + 1]);
                    output.push(chars[position + 2]);
                    position += 3;
                    in_code_fence = false;
                    fence_marker = None;
                }
                continue;
            }
            output.push(chars[position]);
            position += 1;
            continue;
        }

        if in_inline_code {
            output.push(chars[position]);
            if chars[position] == '`' {
                in_inline_code = false;
            }
            position += 1;
            continue;
        }

        if chars[position] == '$' && position + 1 < length && chars[position + 1] == '$' {
            position += 2;
            let start = position;
            while position + 1 < length && !(chars[position] == '$' && chars[position + 1] == '$') {
                position += 1;
            }
            if position + 1 < length {
                let math_content: String = chars[start..position].iter().collect();
                output.push_str("<div class=\"math-display\">$$");
                output.push_str(&math_content);
                output.push_str("$$</div>");
                position += 2;
            } else {
                output.push('$');
                output.push('$');
                let rest: String = chars[start..].iter().collect();
                output.push_str(&rest);
                position = length;
            }
            continue;
        }

        if chars[position] == '$' {
            let prev_char = if position > 0 {
                Some(chars[position - 1])
            } else {
                None
            };
            let next_char = if position + 1 < length {
                Some(chars[position + 1])
            } else {
                None
            };

            if next_char.is_some_and(|character| !character.is_whitespace() && character != '$') {
                let is_after_alphanumeric =
                    prev_char.is_some_and(|character| character.is_alphanumeric());
                if is_after_alphanumeric {
                    output.push(chars[position]);
                    position += 1;
                    continue;
                }

                position += 1;
                let start = position;
                while position < length && chars[position] != '$' && chars[position] != '\n' {
                    position += 1;
                }
                if position < length && chars[position] == '$' {
                    let math_content: String = chars[start..position].iter().collect();
                    if !math_content.is_empty() && !math_content.ends_with(char::is_whitespace) {
                        output.push_str("<span class=\"math-inline\">$");
                        output.push_str(&math_content);
                        output.push_str("$</span>");
                        position += 1;
                    } else {
                        output.push('$');
                        let content_str: String = chars[start..position].iter().collect();
                        output.push_str(&content_str);
                        output.push('$');
                        position += 1;
                    }
                } else {
                    output.push('$');
                    let rest: String = chars[start..position].iter().collect();
                    output.push_str(&rest);
                }
                continue;
            }
        }

        output.push(chars[position]);
        position += 1;
    }

    output
}

fn strip_markdown_syntax(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut previous_character: Option<char> = None;

    while let Some(&current) = chars.peek() {
        if current == '!' {
            chars.next();
            if chars.peek() == Some(&'[') {
                chars.next();
                while let Some(&character) = chars.peek() {
                    if character == ']' {
                        chars.next();
                        break;
                    }
                    output.push(character);
                    chars.next();
                }
                skip_paren_link(&mut chars);
                previous_character = Some(')');
                continue;
            }
            output.push('!');
            previous_character = Some('!');
            continue;
        }

        if current == '[' {
            chars.next();
            while let Some(&character) = chars.peek() {
                if character == ']' {
                    chars.next();
                    break;
                }
                output.push(character);
                chars.next();
            }
            skip_paren_link(&mut chars);
            previous_character = Some(')');
            continue;
        }

        if current == '#' && (previous_character.is_none() || previous_character == Some('\n')) {
            while chars.peek() == Some(&'#') {
                chars.next();
            }
            if chars.peek() == Some(&' ') {
                chars.next();
            }
            previous_character = Some('#');
            continue;
        }

        if current == '*' || current == '_' {
            let prev_is_alnum = previous_character
                .map(|character| character.is_alphanumeric())
                .unwrap_or(false);
            chars.next();
            let next_is_alnum = chars
                .peek()
                .map(|character| character.is_alphanumeric())
                .unwrap_or(false);
            if prev_is_alnum && next_is_alnum {
                output.push(current);
            }
            previous_character = Some(current);
            continue;
        }

        if current == '`' {
            chars.next();
            previous_character = Some('`');
            continue;
        }

        output.push(current);
        previous_character = Some(current);
        chars.next();
    }

    output
}

fn skip_paren_link(chars: &mut std::iter::Peekable<std::str::Chars>) {
    if chars.peek() == Some(&'(') {
        chars.next();
        let mut paren_depth = 1;
        while let Some(&character) = chars.peek() {
            if character == '(' {
                paren_depth += 1;
            } else if character == ')' {
                paren_depth -= 1;
            }
            chars.next();
            if paren_depth == 0 {
                break;
            }
        }
    }
}

/// Splits a content file into its TOML (`+++`) or YAML (`---`) frontmatter
/// block and the remaining body. Returns an empty [`Frontmatter`] plus the
/// full content if no frontmatter is present.
pub(crate) fn extract_frontmatter(content: &str, path: &Path) -> Result<(Frontmatter, String)> {
    let content = content.replace("\r\n", "\n");
    let content = content.trim_start();

    if content.starts_with("+++") {
        parse_toml_frontmatter(content, path)
    } else if content.starts_with("---") {
        parse_yaml_frontmatter(content, path)
    } else {
        Ok((Frontmatter::default(), content.to_string()))
    }
}

fn parse_toml_frontmatter(content: &str, path: &Path) -> Result<(Frontmatter, String)> {
    let rest = &content[3..];

    let end_index =
        find_closing_delimiter(rest, "+++").ok_or_else(|| BambooError::InvalidFrontmatter {
            path: path.to_path_buf(),
        })?;

    let frontmatter_str = &rest[..end_index];
    let mut raw: BTreeMap<String, Value> =
        toml::from_str(frontmatter_str).map_err(|error| BambooError::TomlParse {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    raw.values_mut().for_each(normalize_toml_datetimes);

    let body = &rest[end_index + 3..];
    Ok((Frontmatter { raw }, body.trim().to_string()))
}

const TOML_DATETIME_KEY: &str = "$__toml_private_datetime";

pub(crate) fn normalize_toml_datetimes(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if map.len() == 1
                && let Some(Value::String(text)) = map.get(TOML_DATETIME_KEY)
            {
                let text = text.clone();
                *value = Value::String(text);
                return;
            }
            map.values_mut().for_each(normalize_toml_datetimes);
        }
        Value::Array(items) => items.iter_mut().for_each(normalize_toml_datetimes),
        _ => {}
    }
}

pub(crate) fn parse_content_date(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    if let Ok(datetime) = DateTime::parse_from_rfc3339(text) {
        return Some(datetime.with_timezone(&Utc));
    }
    for format in ["%Y-%m-%d %H:%M:%S%.f%:z", "%Y-%m-%d %H:%M:%S%.f%z"] {
        if let Ok(datetime) = DateTime::parse_from_str(text, format) {
            return Some(datetime.with_timezone(&Utc));
        }
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, format) {
            return Some(Utc.from_utc_datetime(&naive));
        }
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .map(|date| Utc.from_utc_datetime(&date.and_time(NaiveTime::MIN)))
}

fn parse_yaml_frontmatter(content: &str, path: &Path) -> Result<(Frontmatter, String)> {
    let rest = &content[3..];

    let end_index =
        find_closing_delimiter(rest, "---").ok_or_else(|| BambooError::InvalidFrontmatter {
            path: path.to_path_buf(),
        })?;

    let frontmatter_str = &rest[..end_index];
    let body = &rest[end_index + 3..];

    let raw: BTreeMap<String, Value> = parse_yaml(frontmatter_str, path)?;

    Ok((Frontmatter { raw }, body.trim().to_string()))
}

pub(crate) fn parse_yaml<T: serde::de::DeserializeOwned>(content: &str, path: &Path) -> Result<T> {
    let options = serde_saphyr::options! {
        strict_booleans: true,
        leading_zero_numbers_as_strings: true,
        allow_numeric_underscores: false,
        with_snippet: false,
    };
    serde_saphyr::from_str_with_options(content, options).map_err(|error| BambooError::YamlParse {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}

fn find_closing_delimiter(content: &str, delimiter: &str) -> Option<usize> {
    let mut search_start = 0;
    while let Some(newline_position) = content[search_start..].find('\n') {
        let line_start = search_start;
        search_start += newline_position + 1;
        let line = &content[line_start..line_start + newline_position];
        if line.trim_end() == delimiter {
            return Some(line_start);
        }
    }
    if content[search_start..].trim_end() == delimiter {
        return Some(search_start);
    }
    None
}

/// Parses a `YYYY-MM-DD-slug` filename prefix, returning `(date, slug)`
/// strings. Returns `None` if the filename doesn't match the pattern.
pub(crate) fn parse_date_from_filename(filename: &str) -> Option<(String, String)> {
    let name = filename.strip_suffix(".md").unwrap_or(filename);

    let date_part = name.get(..10)?;
    let parts: Vec<&str> = date_part.split('-').collect();

    if parts.len() < 3 {
        return None;
    }

    if parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
        return None;
    }

    if NaiveDate::parse_from_str(date_part, "%Y-%m-%d").is_err() {
        return None;
    }

    let slug = if let Some(rest) = name.get(11..) {
        if name.as_bytes().get(10) == Some(&b'-') {
            rest.to_string()
        } else {
            name.to_string()
        }
    } else {
        name.to_string()
    };

    Some((date_part.to_string(), slug))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn render(input: &str) -> RenderedMarkdown {
        MarkdownRenderer::new().render(input).unwrap()
    }

    fn renderer_with_links(base_url: &str) -> MarkdownRenderer {
        let mut links = ContentLinks::default();
        links.insert(
            Path::new("posts/2026-05-22-breakout-as-plain-data-power-ups.md"),
            "/posts/breakout-as-plain-data-power-ups/",
        );
        links.insert(
            Path::new("posts/2023/2023-04-01-old-post.md"),
            "/posts/old-post/",
        );
        links.insert(Path::new("about.md"), "/about-me/");
        links.insert(
            Path::new("guides/2026-01-01-intro.md"),
            "/guides/2026-01-01-intro/",
        );
        let mut renderer = MarkdownRenderer::new();
        renderer.set_base_url(base_url);
        renderer.set_links(Arc::new(links));
        renderer
    }

    fn render_with_links(input: &str, base_url: &str) -> RenderedMarkdown {
        renderer_with_links(base_url).render(input).unwrap()
    }

    #[test]
    fn test_internal_post_link_resolves_with_base_url() {
        let input = "see [part 2](@/posts/2026-05-22-breakout-as-plain-data-power-ups.md) for more";
        let output = render_with_links(input, "https://matthewberger.dev/articles");
        assert!(output.html.contains(
            "href=\"https://matthewberger.dev/articles/posts/breakout-as-plain-data-power-ups/\""
        ));
        assert!(!output.html.contains("@/"));
    }

    #[test]
    fn test_internal_link_preserves_fragment() {
        let input = "[anchor](@/posts/2023/2023-04-01-old-post.md#storage)";
        let output = render_with_links(input, "https://example.com");
        assert!(
            output
                .html
                .contains("href=\"https://example.com/posts/old-post/#storage\"")
        );
    }

    #[test]
    fn test_internal_link_uses_the_url_from_the_link_table() {
        let input = "[about](@/about.md) and [nested](@/guides/2026-01-01-intro.md)";
        let output = render_with_links(input, "https://example.com");
        assert!(
            output
                .html
                .contains("href=\"https://example.com/about-me/\"")
        );
        assert!(
            output
                .html
                .contains("href=\"https://example.com/guides/2026-01-01-intro/\"")
        );
    }

    #[test]
    fn test_internal_link_to_missing_file_is_an_error() {
        let result = renderer_with_links("https://example.com").render("[gone](@/gone.md)");
        assert!(matches!(result, Err(BambooError::BrokenReference { .. })));
    }

    #[test]
    fn test_external_and_non_markdown_links_unchanged() {
        let input = "[gh](https://github.com/x) and [css](/style.css) and [rel](../other/)";
        let output = render_with_links(input, "https://example.com");
        assert!(output.html.contains("href=\"https://github.com/x\""));
        assert!(output.html.contains("href=\"/style.css\""));
        assert!(output.html.contains("href=\"../other/\""));
    }

    #[test]
    fn test_parse_markdown() {
        let input = "# Hello\n\nThis is **bold**.";
        let output = render(input);
        assert!(output.html.contains("<h1"));
        assert!(output.html.contains("Hello"));
        assert!(output.html.contains("<strong>bold</strong>"));
    }

    #[test]
    fn test_parse_markdown_with_code() {
        let input = "```rust\nfn main() {}\n```";
        let output = render(input);
        assert!(output.html.contains("fn"));
        assert!(output.html.contains("main"));
    }

    #[test]
    fn test_heading_anchors() {
        let input = "## My Heading";
        let output = render(input);
        assert!(output.html.contains("id=\"my-heading\""));
        assert!(output.html.contains("href=\"#my-heading\""));
    }

    #[test]
    fn test_table_body_cells_are_td_with_alignment() {
        let input = "| Left | Right |\n|:-----|------:|\n| a | b |";
        let output = render(input);
        assert!(
            output
                .html
                .contains("<th style=\"text-align: left\">Left</th>")
        );
        assert!(
            output
                .html
                .contains("<td style=\"text-align: left\">a</td>")
        );
        assert!(
            output
                .html
                .contains("<td style=\"text-align: right\">b</td>")
        );
        assert!(
            !output
                .html
                .contains("<th style=\"text-align: left\">a</th>")
        );
    }

    #[test]
    fn test_image_alt_text_in_attribute() {
        let input = "![A red cat](/cat.png \"Title\")";
        let output = render(input);
        assert!(
            output
                .html
                .contains("<img src=\"/cat.png\" alt=\"A red cat\" title=\"Title\" />")
        );
    }

    #[test]
    fn test_footnotes_numbered_in_order() {
        let input = "One[^a] and two[^b].\n\n[^a]: First.\n[^b]: Second.";
        let output = render(input);
        assert!(output.html.contains("<a href=\"#a\">1</a>"));
        assert!(output.html.contains("<a href=\"#b\">2</a>"));
        assert!(
            output
                .html
                .contains("<sup class=\"footnote-definition-label\">2</sup>")
        );
    }

    #[test]
    fn test_custom_heading_id_and_classes() {
        let input = "## Custom {#my-id .wide}";
        let output = render(input);
        assert!(output.html.contains("<h2 id=\"my-id\" class=\"wide\">"));
        assert!(output.html.contains("href=\"#my-id\""));
        assert_eq!(output.toc[0].id, "my-id");
        assert_eq!(output.toc[0].title, "Custom");
    }

    #[test]
    fn test_duplicate_heading_ids_get_suffix() {
        let output = render("## Same\n\n## Same");
        assert!(output.html.contains("id=\"same\""));
        assert!(output.html.contains("id=\"same-1\""));
    }

    #[test]
    fn test_toc_generation() {
        let input = "# Title\n## Section One\n### Subsection\n## Section Two";
        let output = render(input);
        assert_eq!(output.toc.len(), 4);
        assert_eq!(output.toc[0].level, 1);
        assert_eq!(output.toc[0].title, "Title");
        assert_eq!(output.toc[1].level, 2);
        assert_eq!(output.toc[1].title, "Section One");
        assert_eq!(output.toc[2].level, 3);
        assert_eq!(output.toc[3].level, 2);
    }

    #[test]
    fn test_code_block_emits_toolbar_and_line_wrappers() {
        let input = "```rust\nfn main() {}\nlet x = 1;\n```";
        let output = render(input);
        assert!(output.html.contains("data-bamboo-code"));
        assert!(output.html.contains("data-bamboo-copy"));
        assert!(output.html.contains("data-bamboo-line-toggle"));
        assert!(output.html.contains("data-bamboo-lang=\"rust\""));
        let line_wrappers = output.html.matches("class=\"bamboo-line\"").count();
        assert_eq!(line_wrappers, 2);
    }

    #[test]
    fn test_code_block_unknown_language_still_wraps_lines() {
        let input = "```unknownlang\nalpha\nbeta\n```";
        let output = render(input);
        assert!(output.html.contains("data-bamboo-code"));
        assert!(output.html.contains("data-bamboo-lang=\"unknownlang\""));
        let line_wrappers = output.html.matches("class=\"bamboo-line\"").count();
        assert_eq!(line_wrappers, 2);
        assert!(output.html.contains("alpha"));
        assert!(output.html.contains("beta"));
    }

    #[test]
    fn test_code_block_no_language_still_wraps_lines() {
        let input = "```\nplain text\nsecond line\n```";
        let output = render(input);
        assert!(output.html.contains("data-bamboo-code"));
        assert!(!output.html.contains("data-bamboo-lang"));
        let line_wrappers = output.html.matches("class=\"bamboo-line\"").count();
        assert_eq!(line_wrappers, 2);
    }

    #[test]
    fn test_word_count_and_reading_time() {
        let text = "one two three four five";
        assert_eq!(word_count(text), 5);
        assert_eq!(reading_time(5), 1);
        assert_eq!(reading_time(400), 2);
        assert_eq!(reading_time(0), 0);
    }

    #[test]
    fn test_slugify() {
        assert_eq!(slugify("Hello World"), "hello-world");
        assert_eq!(slugify("  Multiple   Spaces  "), "multiple-spaces");
        assert_eq!(slugify("Special!@#Characters"), "special-characters");
    }

    #[test]
    fn test_parse_date_from_filename() {
        assert_eq!(
            parse_date_from_filename("2024-01-15-hello-world.md"),
            Some(("2024-01-15".to_string(), "hello-world".to_string()))
        );
        assert_eq!(parse_date_from_filename("about.md"), None);
    }

    #[test]
    fn test_extract_excerpt() {
        let content = "This is the first paragraph.\n\nThis is the second.";
        let excerpt = extract_excerpt(content, 100);
        assert_eq!(excerpt, Some("This is the first paragraph.".to_string()));
    }

    #[test]
    fn test_extract_excerpt_truncation() {
        let content = "This is a very long paragraph that should be truncated at some point.";
        let excerpt = extract_excerpt(content, 30);
        assert!(excerpt.unwrap().ends_with("..."));
    }

    #[test]
    fn test_extract_excerpt_strips_links() {
        let content = "Check out [my site](https://example.com) for more.\n\nSecond paragraph.";
        let excerpt = extract_excerpt(content, 200);
        assert_eq!(excerpt, Some("Check out my site for more.".to_string()));
    }

    #[test]
    fn test_extract_excerpt_strips_images() {
        let content = "Here is ![alt text](https://example.com/img.png) inline.\n\nSecond.";
        let excerpt = extract_excerpt(content, 200);
        assert_eq!(excerpt, Some("Here is alt text inline.".to_string()));
    }

    #[test]
    fn test_yaml_frontmatter_with_dashes_in_content() {
        let content = "---\ntitle: Test\n---\n\nContent with --- dashes";
        let path = PathBuf::from("test.md");
        let (fm, body) = extract_frontmatter(content, &path).unwrap();
        assert_eq!(
            fm.raw.get("title"),
            Some(&Value::String("Test".to_string()))
        );
        assert!(body.contains("---"));
    }

    #[test]
    fn test_yaml_uses_core_schema_scalars() {
        let content =
            "---\nflag: yes\nswitch: on\nmode: 0755\nbig: 1_000\nhex: 0xFF\nreal: true\n---\nBody";
        let (frontmatter, _) = extract_frontmatter(content, Path::new("test.md")).unwrap();
        assert_eq!(frontmatter.raw["flag"], Value::String("yes".to_string()));
        assert_eq!(frontmatter.raw["switch"], Value::String("on".to_string()));
        assert_eq!(frontmatter.raw["mode"], Value::String("0755".to_string()));
        assert_eq!(frontmatter.raw["big"], Value::String("1_000".to_string()));
        assert_eq!(frontmatter.raw["hex"], serde_json::json!(255));
        assert_eq!(frontmatter.raw["real"], Value::Bool(true));
    }

    #[test]
    fn test_yaml_duplicate_key_is_an_error() {
        let content = "---\ntitle: One\ntitle: Two\n---\nBody";
        assert!(matches!(
            extract_frontmatter(content, Path::new("test.md")),
            Err(BambooError::YamlParse { .. })
        ));
    }

    #[test]
    fn test_toml_frontmatter() {
        let content = "+++\ntitle = \"Test\"\n+++\n\nBody content";
        let path = PathBuf::from("test.md");
        let (fm, body) = extract_frontmatter(content, &path).unwrap();
        assert_eq!(
            fm.raw.get("title"),
            Some(&Value::String("Test".to_string()))
        );
        assert_eq!(body, "Body content");
    }

    #[test]
    fn test_preprocess_math_inline() {
        let input = "The formula $E = mc^2$ is famous.";
        let output = preprocess_math(input);
        assert_eq!(
            output,
            "The formula <span class=\"math-inline\">$E = mc^2$</span> is famous."
        );
    }

    #[test]
    fn test_preprocess_math_display() {
        let input = "Here is a formula:\n\n$$\nx = \\frac{-b \\pm \\sqrt{b^2 - 4ac}}{2a}\n$$\n\nThat was it.";
        let output = preprocess_math(input);
        assert!(output.contains("<div class=\"math-display\">$$"));
        assert!(output.contains("$$</div>"));
        assert!(output.contains("That was it."));
    }

    #[test]
    fn test_preprocess_math_inline_display_on_one_line() {
        let input = "Display: $$x^2 + y^2 = z^2$$";
        let output = preprocess_math(input);
        assert!(output.contains("<div class=\"math-display\">$$x^2 + y^2 = z^2$$</div>"));
    }

    #[test]
    fn test_preprocess_math_skips_code_fence() {
        let input = "```\n$x^2$\n```\n\nOutside $y^2$ here.";
        let output = preprocess_math(input);
        assert!(output.contains("$x^2$"));
        assert!(!output.contains("<span class=\"math-inline\">$x^2$</span>"));
        assert!(output.contains("<span class=\"math-inline\">$y^2$</span>"));
    }

    #[test]
    fn test_preprocess_math_skips_inline_code() {
        let input = "Use `$variable` in shell. Also $a + b$ math.";
        let output = preprocess_math(input);
        assert!(output.contains("`$variable`"));
        assert!(output.contains("<span class=\"math-inline\">$a + b$</span>"));
    }

    #[test]
    fn test_preprocess_math_no_math() {
        let input = "No math here, just text.";
        let output = preprocess_math(input);
        assert_eq!(output, input);
    }

    #[test]
    fn test_preprocess_math_dollar_after_alphanumeric() {
        let input = "This costs 5$ and 10$ total.";
        let output = preprocess_math(input);
        assert_eq!(output, input);
    }

    #[test]
    fn test_preprocess_math_backtick_followed_by_tildes() {
        let input = "`~~something~~`";
        let output = preprocess_math(input);
        assert_eq!(output, input);
    }

    #[test]
    fn test_toml_frontmatter_malformed_returns_error() {
        let content = "+++\ntitle = \n+++\n\nBody content";
        let path = PathBuf::from("test.md");
        let result = extract_frontmatter(content, &path);
        assert!(result.is_err());
    }
}
