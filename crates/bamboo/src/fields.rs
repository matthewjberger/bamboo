use crate::error::{BambooError, Result};
use crate::types::Frontmatter;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

const KNOWN_FIELDS: &[&str] = &[
    "title",
    "date",
    "draft",
    "weight",
    "permalink",
    "template",
    "excerpt",
    "redirect_from",
    "math",
];

/// A problem in a content file that does not stop the build, such as a
/// frontmatter field whose name is close to a field bamboo reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentWarning {
    /// Path of the content file.
    pub path: PathBuf,
    /// What is wrong.
    pub message: String,
}

impl fmt::Display for ContentWarning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}: {}",
            self.path.to_string_lossy().replace('\\', "/"),
            self.message
        )
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct KnownFields {
    pub(crate) title: Option<String>,
    pub(crate) date: Option<String>,
    pub(crate) draft: bool,
    pub(crate) weight: i32,
    pub(crate) permalink: Option<String>,
    pub(crate) template: Option<String>,
    pub(crate) excerpt: Option<String>,
    pub(crate) redirect_from: Vec<String>,
    pub(crate) math: bool,
    pub(crate) taxonomies: BTreeMap<String, Vec<String>>,
}

impl KnownFields {
    pub(crate) fn read<'a>(
        frontmatter: &Frontmatter,
        path: &Path,
        taxonomy_names: impl IntoIterator<Item = &'a String>,
    ) -> Result<(Self, Vec<ContentWarning>)> {
        let reader = FieldReader { frontmatter, path };
        let taxonomy_names: Vec<&String> = taxonomy_names.into_iter().collect();

        let mut taxonomies = BTreeMap::new();
        for name in &taxonomy_names {
            if let Some(terms) = reader.string_list(name)? {
                taxonomies.insert((*name).clone(), terms);
            }
        }

        let weight = match reader.integer("weight")? {
            Some(weight) => i32::try_from(weight)
                .map_err(|_| reader.invalid("weight", "a whole number that fits in 32 bits"))?,
            None => 0,
        };

        let fields = Self {
            title: reader.string("title")?,
            date: reader.string("date")?,
            draft: reader.boolean("draft")?.unwrap_or(false),
            weight,
            permalink: reader.string("permalink")?,
            template: reader.string("template")?,
            excerpt: reader.string("excerpt")?,
            redirect_from: reader.string_list("redirect_from")?.unwrap_or_default(),
            math: reader.boolean("math")?.unwrap_or(false),
            taxonomies,
        };

        let warnings = near_miss_warnings(frontmatter, path, &taxonomy_names);
        Ok((fields, warnings))
    }
}

struct FieldReader<'a> {
    frontmatter: &'a Frontmatter,
    path: &'a Path,
}

impl FieldReader<'_> {
    fn invalid(&self, field: &str, expected: &str) -> BambooError {
        BambooError::InvalidField {
            field: field.to_string(),
            expected: expected.to_string(),
            path: self.path.to_path_buf(),
        }
    }

    fn string(&self, field: &str) -> Result<Option<String>> {
        match self.frontmatter.raw.get(field) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(self.invalid(field, "a string")),
        }
    }

    fn boolean(&self, field: &str) -> Result<Option<bool>> {
        match self.frontmatter.raw.get(field) {
            None => Ok(None),
            Some(Value::Bool(value)) => Ok(Some(*value)),
            Some(_) => Err(self.invalid(field, "true or false")),
        }
    }

    fn integer(&self, field: &str) -> Result<Option<i64>> {
        match self.frontmatter.raw.get(field) {
            None => Ok(None),
            Some(value) => value
                .as_i64()
                .map(Some)
                .ok_or_else(|| self.invalid(field, "a whole number")),
        }
    }

    fn string_list(&self, field: &str) -> Result<Option<Vec<String>>> {
        match self.frontmatter.raw.get(field) {
            None => Ok(None),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(String::from)
                        .ok_or_else(|| self.invalid(field, "a list of strings"))
                })
                .collect::<Result<Vec<_>>>()
                .map(Some),
            Some(_) => Err(self.invalid(field, "a list of strings")),
        }
    }
}

fn near_miss_warnings(
    frontmatter: &Frontmatter,
    path: &Path,
    taxonomy_names: &[&String],
) -> Vec<ContentWarning> {
    let known: Vec<&str> = KNOWN_FIELDS
        .iter()
        .copied()
        .chain(taxonomy_names.iter().map(|name| name.as_str()))
        .collect();

    let mut keys: Vec<&String> = frontmatter.raw.keys().collect();
    keys.sort();

    keys.into_iter()
        .filter(|key| !known.contains(&key.as_str()))
        .filter_map(|key| {
            known
                .iter()
                .filter(|candidate| is_near_miss(key, candidate))
                .min_by_key(|candidate| edit_distance(key, candidate))
                .map(|candidate| ContentWarning {
                    path: path.to_path_buf(),
                    message: format!(
                        "frontmatter field '{key}' is not read by bamboo; did you mean '{candidate}'?"
                    ),
                })
        })
        .collect()
}

fn is_near_miss(key: &str, candidate: &str) -> bool {
    let allowed = if candidate.chars().count() >= 6 { 2 } else { 1 };
    edit_distance(&key.to_lowercase(), candidate) <= allowed
}

fn edit_distance(first: &str, second: &str) -> usize {
    let second_characters: Vec<char> = second.chars().collect();
    let mut previous_row: Vec<usize> = (0..=second_characters.len()).collect();
    for (first_index, first_character) in first.chars().enumerate() {
        let mut current_row = vec![first_index + 1];
        for (second_index, second_character) in second_characters.iter().enumerate() {
            let substitution_cost = usize::from(first_character != *second_character);
            let value = (previous_row[second_index] + substitution_cost)
                .min(previous_row[second_index + 1] + 1)
                .min(current_row[second_index] + 1);
            current_row.push(value);
        }
        previous_row = current_row;
    }
    previous_row[second_characters.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frontmatter(value: Value) -> Frontmatter {
        let Value::Object(map) = value else {
            panic!("expected an object");
        };
        Frontmatter {
            raw: map.into_iter().collect(),
        }
    }

    fn read(value: Value) -> Result<(KnownFields, Vec<ContentWarning>)> {
        let taxonomy_names = ["tags".to_string(), "categories".to_string()];
        KnownFields::read(&frontmatter(value), Path::new("page.md"), &taxonomy_names)
    }

    #[test]
    fn test_reads_known_fields() {
        let (fields, warnings) = read(json!({
            "title": "Hello",
            "draft": true,
            "weight": 3,
            "redirect_from": ["/old/"],
            "tags": ["rust"],
            "image": "/hero.png"
        }))
        .unwrap();
        assert_eq!(fields.title.as_deref(), Some("Hello"));
        assert!(fields.draft);
        assert_eq!(fields.weight, 3);
        assert_eq!(fields.redirect_from, vec!["/old/".to_string()]);
        assert_eq!(fields.taxonomies["tags"], vec!["rust".to_string()]);
        assert!(warnings.is_empty());
    }

    #[test]
    fn test_wrong_types_are_errors() {
        for value in [
            json!({"draft": "true"}),
            json!({"weight": "3"}),
            json!({"title": 5}),
            json!({"tags": "rust"}),
            json!({"tags": ["rust", 3]}),
            json!({"weight": 10_000_000_000_i64}),
        ] {
            assert!(matches!(read(value), Err(BambooError::InvalidField { .. })));
        }
    }

    #[test]
    fn test_near_miss_names_warn() {
        let (_, warnings) = read(json!({"draf": true, "permlink": "/x/", "Title": "A"})).unwrap();
        let messages: Vec<&str> = warnings
            .iter()
            .map(|warning| warning.message.as_str())
            .collect();
        assert_eq!(messages.len(), 3);
        assert!(messages[0].contains("'Title'") && messages[0].contains("'title'"));
        assert!(messages[1].contains("'draf'") && messages[1].contains("'draft'"));
        assert!(messages[2].contains("'permlink'") && messages[2].contains("'permalink'"));
    }

    #[test]
    fn test_unrelated_custom_fields_do_not_warn() {
        let (_, warnings) =
            read(json!({"image": "/a.png", "author": "Me", "summary": "x"})).unwrap();
        assert!(warnings.is_empty());
    }

    #[test]
    fn test_edit_distance() {
        assert_eq!(edit_distance("draft", "draft"), 0);
        assert_eq!(edit_distance("draf", "draft"), 1);
        assert_eq!(edit_distance("permlink", "permalink"), 1);
        assert_eq!(edit_distance("image", "title"), 4);
    }
}
