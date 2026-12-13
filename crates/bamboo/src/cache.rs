//! Incremental build cache: content hashing and change classification so
//! `bamboo serve` can rebuild only what actually changed between edits.

use crate::error::Result;
use crate::types::{Content, Site};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const CACHE_DIR_NAME: &str = ".bamboo-cache";
const CACHE_FILE_NAME: &str = "build-state.json";
const THEME_KEY_PREFIX: &str = "theme/";

/// Persisted snapshot of a prior build, used to detect which files changed
/// between runs. Serialized to `.bamboo-cache/build-state.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildState {
    /// SHA-256 hash of every tracked content/data/static/template file,
    /// keyed by its project-relative path. Files of an external theme are
    /// keyed as `theme/<path inside the theme>`.
    pub content_hashes: HashMap<String, String>,
    /// SHA-256 hash of the metadata of every page, post and collection item
    /// (every field except the rendered body and its table of contents),
    /// keyed by kind and output path. Other pages read this metadata (for
    /// navigation, listings, and previous/next links), so a change to it
    /// needs a full render.
    #[serde(default)]
    pub content_signatures: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ChangeClassification {
    Full,
    Targeted { changed_files: Vec<PathBuf> },
}

/// One unit of render work that the theme engine can perform. Produced by
/// [`resolve_targets`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RenderTarget {
    /// Re-render the page with the given slug.
    Page(String),
    /// Re-render the post with the given slug.
    Post(String),
    /// Re-render every item in the named collection.
    Collection(String),
    /// Re-render paginated index pages.
    Pagination,
    /// Re-render every taxonomy index and term page.
    AllTaxonomies,
    /// Regenerate RSS and Atom feeds.
    Feeds,
    /// Regenerate the sitemap.
    Sitemap,
    /// Regenerate the client-side search index.
    SearchIndex,
    /// Perform a full rebuild.
    All,
}

/// Loads the persisted [`BuildState`] from `project_dir/.bamboo-cache/`.
/// Returns `None` if the file is missing or malformed.
pub fn load_cache(project_dir: &Path) -> Option<BuildState> {
    let cache_path = project_dir.join(CACHE_DIR_NAME).join(CACHE_FILE_NAME);
    let content = fs::read_to_string(cache_path).ok()?;
    serde_json::from_str(&content).ok()
}

/// Writes `state` to `project_dir/.bamboo-cache/build-state.json`, creating
/// the cache directory if needed.
pub fn save_cache(project_dir: &Path, state: &BuildState) -> Result<()> {
    let cache_dir = project_dir.join(CACHE_DIR_NAME);
    fs::create_dir_all(&cache_dir)?;
    let cache_path = cache_dir.join(CACHE_FILE_NAME);
    let content = serde_json::to_string_pretty(state)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    fs::write(cache_path, content)?;
    Ok(())
}

/// Walks `input_dir`'s `content/`, `data/`, `static/`, and `templates/`
/// subdirectories and returns a SHA-256 hash of every file found, keyed by
/// project-relative path. If `theme_dir` is given, every file under it is
/// hashed too, keyed as `theme/<path inside the theme>`.
pub fn compute_content_hashes(
    input_dir: &Path,
    theme_dir: Option<&Path>,
) -> Result<HashMap<String, String>> {
    let mut hashes = HashMap::new();

    let dirs_to_hash = ["content", "data", "static", "templates"];
    for dir_name in &dirs_to_hash {
        let dir = input_dir.join(dir_name);
        if dir.exists() {
            hash_directory(&dir, input_dir, "", &mut hashes)?;
        }
    }

    if let Some(theme_dir) = theme_dir
        && theme_dir.is_dir()
    {
        hash_directory(theme_dir, theme_dir, THEME_KEY_PREFIX, &mut hashes)?;
    }

    let config_path = input_dir.join("bamboo.toml");
    if config_path.exists() {
        let hash = hash_file(&config_path)?;
        let relative = config_path
            .strip_prefix(input_dir)
            .unwrap_or(&config_path)
            .to_string_lossy()
            .replace('\\', "/");
        hashes.insert(relative, hash);
    }

    Ok(hashes)
}

fn hash_file(path: &Path) -> Result<String> {
    let content = fs::read(path)?;
    let mut hasher = Sha256::new();
    hasher.update(&content);
    let result = hasher.finalize();
    Ok(format!("{:x}", result))
}

fn hash_directory(
    directory: &Path,
    base_dir: &Path,
    key_prefix: &str,
    hashes: &mut HashMap<String, String>,
) -> Result<()> {
    for entry in WalkDir::new(directory) {
        let entry = entry.map_err(|error| crate::error::BambooError::WalkDir {
            path: directory.to_path_buf(),
            message: error.to_string(),
        })?;

        if !entry.file_type().is_file() {
            continue;
        }

        let path = entry.path();
        let hash = hash_file(path)?;
        let relative = path
            .strip_prefix(base_dir)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        hashes.insert(format!("{key_prefix}{relative}"), hash);
    }

    Ok(())
}

/// Returns a SHA-256 hash of the metadata of every page, post and
/// collection item in `site`, for [`BuildState::content_signatures`].
pub fn compute_content_signatures(site: &Site) -> Result<HashMap<String, String>> {
    let mut signatures = HashMap::new();
    if let Some(home) = &site.home {
        signatures.insert(
            signature_key("home", &home.content),
            metadata_signature(home)?,
        );
    }
    for page in &site.pages {
        signatures.insert(
            signature_key("page", &page.content),
            metadata_signature(page)?,
        );
    }
    for post in &site.posts {
        signatures.insert(
            signature_key("post", &post.content),
            metadata_signature(post)?,
        );
    }
    for (name, collection) in &site.collections {
        for item in &collection.items {
            signatures.insert(
                signature_key(&format!("collection:{name}"), &item.content),
                metadata_signature(item)?,
            );
        }
    }
    Ok(signatures)
}

fn signature_key(kind: &str, content: &Content) -> String {
    format!(
        "{kind}:{}",
        content.path.to_string_lossy().replace('\\', "/")
    )
}

fn metadata_signature(item: &impl Serialize) -> Result<String> {
    let mut value =
        serde_json::to_value(item).map_err(|error| std::io::Error::other(error.to_string()))?;
    if let serde_json::Value::Object(map) = &mut value {
        map.remove("content");
        map.remove("toc");
    }
    let mut hasher = Sha256::new();
    hasher.update(value.to_string().as_bytes());
    Ok(format!("{:x}", hasher.finalize()))
}

/// Decides what to render after a change, by comparing the `previous` build
/// state with the `current` one for the freshly loaded `site`.
///
/// Returns an empty set when nothing changed, a set holding only
/// [`RenderTarget::All`] when a full render is needed, and otherwise the
/// targets to render. A full render is needed when the config, a template,
/// the theme, a data file or a static file changed, when a file was deleted,
/// when the metadata of any content changed (see
/// [`BuildState::content_signatures`]), or when the site minifies,
/// fingerprints or processes images, because those steps run over the whole
/// output.
pub fn resolve_targets(
    previous: &BuildState,
    current: &BuildState,
    site: &Site,
) -> HashSet<RenderTarget> {
    let classification = classify_changes(&previous.content_hashes, &current.content_hashes);
    let collection_names: HashSet<&str> = site.collections.keys().map(String::as_str).collect();
    let targets = expand_targets(&classification, &collection_names);

    if targets.is_empty() || targets.contains(&RenderTarget::All) {
        return targets;
    }

    let metadata_changed = previous.content_signatures != current.content_signatures;
    let whole_output_processing =
        site.config.minify || site.config.fingerprint || site.config.images.is_some();

    if metadata_changed || whole_output_processing {
        return HashSet::from([RenderTarget::All]);
    }

    targets
}

fn classify_changes(
    old_hashes: &HashMap<String, String>,
    new_hashes: &HashMap<String, String>,
) -> ChangeClassification {
    let mut changed_files = Vec::new();

    for (path, new_hash) in new_hashes {
        match old_hashes.get(path) {
            Some(old_hash) if old_hash == new_hash => {}
            _ => {
                changed_files.push(PathBuf::from(path));
            }
        }
    }

    let has_deletions = old_hashes.keys().any(|path| !new_hashes.contains_key(path));

    if changed_files.is_empty() && !has_deletions {
        return ChangeClassification::Targeted {
            changed_files: vec![],
        };
    }

    let has_config_change = changed_files
        .iter()
        .any(|path| path.to_string_lossy() == "bamboo.toml");

    let has_template_change = changed_files.iter().any(|path| {
        let path = path.to_string_lossy();
        path.starts_with("templates/") || path.starts_with(THEME_KEY_PREFIX)
    });

    if has_config_change || has_template_change || has_deletions {
        return ChangeClassification::Full;
    }

    ChangeClassification::Targeted { changed_files }
}

fn expand_targets(
    classification: &ChangeClassification,
    collection_names: &HashSet<&str>,
) -> HashSet<RenderTarget> {
    match classification {
        ChangeClassification::Full => {
            let mut targets = HashSet::new();
            targets.insert(RenderTarget::All);
            targets
        }
        ChangeClassification::Targeted { changed_files } => {
            let mut targets = HashSet::new();

            if changed_files.is_empty() {
                return targets;
            }

            for path in changed_files {
                let path_str = path.to_string_lossy().replace('\\', "/");

                if path_str.starts_with("content/posts/") {
                    let filename = path
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let slug = extract_post_slug(&filename);
                    targets.insert(RenderTarget::Post(slug));
                    targets.insert(RenderTarget::Pagination);
                    targets.insert(RenderTarget::Feeds);
                    targets.insert(RenderTarget::Sitemap);
                    targets.insert(RenderTarget::SearchIndex);
                    targets.insert(RenderTarget::AllTaxonomies);
                    targets.insert(RenderTarget::Page("index".to_string()));
                } else if let Some(relative) = path_str.strip_prefix("content/") {
                    let first_component = relative.split('/').next().unwrap_or(relative);
                    if relative.contains('/') && collection_names.contains(first_component) {
                        targets.insert(RenderTarget::Collection(first_component.to_string()));
                    } else {
                        targets.insert(RenderTarget::Page(page_slug_from_relative_path(relative)));
                    }
                    targets.insert(RenderTarget::Sitemap);
                    targets.insert(RenderTarget::SearchIndex);
                } else if path_str.starts_with("static/") || path_str.starts_with("data/") {
                    targets.insert(RenderTarget::All);
                }
            }

            targets
        }
    }
}

fn page_slug_from_relative_path(relative: &str) -> String {
    let without_extension = relative.strip_suffix(".md").unwrap_or(relative);
    match without_extension.rsplit_once('/') {
        Some((directory, "_index")) => directory.to_string(),
        Some(_) => without_extension.to_string(),
        None if without_extension == "_index" => "index".to_string(),
        None => without_extension.to_string(),
    }
}

fn extract_post_slug(filename: &str) -> String {
    let without_extension = filename.strip_suffix(".md").unwrap_or(filename);

    if let Some((_date_part, slug)) = crate::parsing::parse_date_from_filename(without_extension) {
        slug
    } else {
        without_extension.to_string()
    }
}

/// Returns `true` if `target` (or [`RenderTarget::All`]) is present in
/// `targets`.
pub fn should_render(targets: &HashSet<RenderTarget>, target: &RenderTarget) -> bool {
    if targets.contains(&RenderTarget::All) {
        return true;
    }
    targets.contains(target)
}

/// Returns `true` if any [`RenderTarget::Post`] (or `All`) is in `targets`.
pub fn should_render_any_post(targets: &HashSet<RenderTarget>) -> bool {
    if targets.contains(&RenderTarget::All) {
        return true;
    }
    targets
        .iter()
        .any(|target| matches!(target, RenderTarget::Post(_)))
}

/// Returns `true` if any [`RenderTarget::Page`] (or `All`) is in `targets`.
pub fn should_render_any_page(targets: &HashSet<RenderTarget>) -> bool {
    if targets.contains(&RenderTarget::All) {
        return true;
    }
    targets
        .iter()
        .any(|target| matches!(target, RenderTarget::Page(_)))
}

/// Returns `true` if any [`RenderTarget::Collection`] (or `All`) is in
/// `targets`.
pub fn should_render_any_collection(targets: &HashSet<RenderTarget>) -> bool {
    if targets.contains(&RenderTarget::All) {
        return true;
    }
    targets
        .iter()
        .any(|target| matches!(target, RenderTarget::Collection(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_save_and_load_cache() {
        let dir = TempDir::new().unwrap();
        let state = BuildState {
            content_hashes: HashMap::from([
                ("content/about.md".to_string(), "abc123".to_string()),
                ("bamboo.toml".to_string(), "def456".to_string()),
            ]),
            content_signatures: HashMap::from([(
                "page:about/index.html".to_string(),
                "fed789".to_string(),
            )]),
        };

        save_cache(dir.path(), &state).unwrap();
        let loaded = load_cache(dir.path()).unwrap();

        assert_eq!(loaded.content_hashes.len(), 2);
        assert_eq!(
            loaded.content_hashes.get("content/about.md").unwrap(),
            "abc123"
        );
        assert_eq!(loaded.content_signatures.len(), 1);
    }

    #[test]
    fn test_load_cache_without_signatures() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(CACHE_DIR_NAME)).unwrap();
        fs::write(
            dir.path().join(CACHE_DIR_NAME).join(CACHE_FILE_NAME),
            "{\"content_hashes\":{\"bamboo.toml\":\"abc\"}}",
        )
        .unwrap();

        let loaded = load_cache(dir.path()).unwrap();
        assert_eq!(loaded.content_hashes.len(), 1);
        assert!(loaded.content_signatures.is_empty());
    }

    #[test]
    fn test_load_cache_nonexistent() {
        let dir = TempDir::new().unwrap();
        assert!(load_cache(dir.path()).is_none());
    }

    #[test]
    fn test_compute_content_hashes() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("content")).unwrap();
        fs::write(dir.path().join("bamboo.toml"), "title = \"Test\"").unwrap();
        fs::write(dir.path().join("content/about.md"), "about page").unwrap();

        let hashes = compute_content_hashes(dir.path(), None).unwrap();

        assert!(hashes.contains_key("bamboo.toml"));
        assert!(hashes.contains_key("content/about.md"));
        assert_eq!(hashes.len(), 2);
    }

    #[test]
    fn test_compute_content_hashes_includes_theme() {
        let dir = TempDir::new().unwrap();
        let theme = TempDir::new().unwrap();
        fs::write(dir.path().join("bamboo.toml"), "title = \"Test\"").unwrap();
        fs::create_dir_all(theme.path().join("templates")).unwrap();
        fs::write(theme.path().join("templates/base.html"), "<html>").unwrap();

        let hashes = compute_content_hashes(dir.path(), Some(theme.path())).unwrap();

        assert!(hashes.contains_key("theme/templates/base.html"));
        assert_eq!(hashes.len(), 2);
    }

    #[test]
    fn test_compute_content_hashes_deterministic() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("bamboo.toml"), "title = \"Test\"").unwrap();

        let first_hashes = compute_content_hashes(dir.path(), None).unwrap();
        let second_hashes = compute_content_hashes(dir.path(), None).unwrap();

        assert_eq!(
            first_hashes.get("bamboo.toml"),
            second_hashes.get("bamboo.toml")
        );
    }

    #[test]
    fn test_classify_changes_no_changes() {
        let hashes = HashMap::from([("file.md".to_string(), "abc".to_string())]);
        let classification = classify_changes(&hashes, &hashes);

        assert_eq!(
            classification,
            ChangeClassification::Targeted {
                changed_files: vec![]
            }
        );
    }

    #[test]
    fn test_classify_changes_content_change() {
        let old = HashMap::from([("content/about.md".to_string(), "abc".to_string())]);
        let new = HashMap::from([("content/about.md".to_string(), "def".to_string())]);

        let classification = classify_changes(&old, &new);

        match classification {
            ChangeClassification::Targeted { changed_files } => {
                assert_eq!(changed_files.len(), 1);
                assert_eq!(changed_files[0], PathBuf::from("content/about.md"));
            }
            ChangeClassification::Full => panic!("expected Targeted"),
        }
    }

    #[test]
    fn test_classify_changes_config_change() {
        let old = HashMap::from([("bamboo.toml".to_string(), "abc".to_string())]);
        let new = HashMap::from([("bamboo.toml".to_string(), "def".to_string())]);

        let classification = classify_changes(&old, &new);
        assert_eq!(classification, ChangeClassification::Full);
    }

    #[test]
    fn test_classify_changes_template_change() {
        let old = HashMap::from([("templates/base.html".to_string(), "abc".to_string())]);
        let new = HashMap::from([("templates/base.html".to_string(), "def".to_string())]);

        let classification = classify_changes(&old, &new);
        assert_eq!(classification, ChangeClassification::Full);
    }

    #[test]
    fn test_classify_changes_theme_change() {
        let old = HashMap::from([("theme/templates/base.html".to_string(), "abc".to_string())]);
        let new = HashMap::from([("theme/templates/base.html".to_string(), "def".to_string())]);

        let classification = classify_changes(&old, &new);
        assert_eq!(classification, ChangeClassification::Full);
    }

    #[test]
    fn test_classify_changes_new_file() {
        let old = HashMap::new();
        let new = HashMap::from([("content/new.md".to_string(), "abc".to_string())]);

        let classification = classify_changes(&old, &new);
        match classification {
            ChangeClassification::Targeted { changed_files } => {
                assert_eq!(changed_files.len(), 1);
            }
            ChangeClassification::Full => panic!("expected Targeted"),
        }
    }

    #[test]
    fn test_classify_changes_deleted_file() {
        let old = HashMap::from([("content/old.md".to_string(), "abc".to_string())]);
        let new = HashMap::new();

        let classification = classify_changes(&old, &new);
        assert_eq!(classification, ChangeClassification::Full);
    }

    fn targets_for(changed_files: &[&str], collection_names: &[&str]) -> HashSet<RenderTarget> {
        let classification = ChangeClassification::Targeted {
            changed_files: changed_files.iter().map(PathBuf::from).collect(),
        };
        let collection_names: HashSet<&str> = collection_names.iter().copied().collect();
        expand_targets(&classification, &collection_names)
    }

    #[test]
    fn test_expand_targets_full() {
        let targets = expand_targets(&ChangeClassification::Full, &HashSet::new());
        assert!(targets.contains(&RenderTarget::All));
    }

    #[test]
    fn test_expand_targets_empty() {
        assert!(targets_for(&[], &[]).is_empty());
    }

    #[test]
    fn test_expand_targets_post_change() {
        let targets = targets_for(&["content/posts/2024-01-15-hello.md"], &[]);

        assert!(targets.contains(&RenderTarget::Post("hello".to_string())));
        assert!(targets.contains(&RenderTarget::Pagination));
        assert!(targets.contains(&RenderTarget::Feeds));
        assert!(targets.contains(&RenderTarget::Sitemap));
        assert!(targets.contains(&RenderTarget::SearchIndex));
        assert!(targets.contains(&RenderTarget::AllTaxonomies));
        assert!(targets.contains(&RenderTarget::Page("index".to_string())));
    }

    #[test]
    fn test_expand_targets_page_change() {
        let targets = targets_for(&["content/about.md"], &[]);

        assert!(targets.contains(&RenderTarget::Page("about".to_string())));
        assert!(targets.contains(&RenderTarget::Sitemap));
        assert!(targets.contains(&RenderTarget::SearchIndex));
        assert!(!targets.contains(&RenderTarget::Pagination));
    }

    #[test]
    fn test_expand_targets_collection_change() {
        let targets = targets_for(&["content/docs/intro.md"], &["docs"]);

        assert!(targets.contains(&RenderTarget::Collection("docs".to_string())));
        assert!(targets.contains(&RenderTarget::Sitemap));
        assert!(targets.contains(&RenderTarget::SearchIndex));
        assert!(!targets.contains(&RenderTarget::Pagination));
    }

    #[test]
    fn test_expand_targets_nested_page_change() {
        let targets = targets_for(&["content/guides/getting-started.md"], &["docs"]);

        assert!(targets.contains(&RenderTarget::Page("guides/getting-started".to_string())));
        assert!(!targets.contains(&RenderTarget::Collection("guides".to_string())));
    }

    #[test]
    fn test_expand_targets_nested_section_index_change() {
        let targets = targets_for(&["content/guides/_index.md"], &[]);
        assert!(targets.contains(&RenderTarget::Page("guides".to_string())));
    }

    #[test]
    fn test_expand_targets_home_change() {
        let targets = targets_for(&["content/_index.md"], &[]);
        assert!(targets.contains(&RenderTarget::Page("index".to_string())));
    }

    #[test]
    fn test_expand_targets_static_change() {
        let targets = targets_for(&["static/style.css"], &[]);
        assert!(targets.contains(&RenderTarget::All));
    }

    fn write_resolve_site(directory: &Path, config_extra: &str, about_title: &str, body: &str) {
        fs::write(
            directory.join("bamboo.toml"),
            format!("title = \"Test\"\nbase_url = \"https://example.com\"\n{config_extra}"),
        )
        .unwrap();
        fs::create_dir_all(directory.join("content")).unwrap();
        fs::write(
            directory.join("content/about.md"),
            format!("+++\ntitle = \"{about_title}\"\n+++\n\n{body}"),
        )
        .unwrap();
    }

    fn build_state_for(directory: &Path) -> (BuildState, Site) {
        let site = crate::site::SiteBuilder::new(directory).build().unwrap();
        let state = BuildState {
            content_hashes: compute_content_hashes(directory, None).unwrap(),
            content_signatures: compute_content_signatures(&site).unwrap(),
        };
        (state, site)
    }

    #[test]
    fn test_resolve_targets_body_change_is_targeted() {
        let dir = TempDir::new().unwrap();
        write_resolve_site(dir.path(), "", "About", "Intro.\n\nfirst words here");
        let (previous, _) = build_state_for(dir.path());
        write_resolve_site(dir.path(), "", "About", "Intro.\n\nother words here");
        let (current, site) = build_state_for(dir.path());

        let targets = resolve_targets(&previous, &current, &site);

        assert!(targets.contains(&RenderTarget::Page("about".to_string())));
        assert!(!targets.contains(&RenderTarget::All));
    }

    #[test]
    fn test_resolve_targets_title_change_is_full() {
        let dir = TempDir::new().unwrap();
        write_resolve_site(dir.path(), "", "About", "Intro.\n\nfirst words here");
        let (previous, _) = build_state_for(dir.path());
        write_resolve_site(dir.path(), "", "About Us", "Intro.\n\nfirst words here");
        let (current, site) = build_state_for(dir.path());

        let targets = resolve_targets(&previous, &current, &site);
        assert_eq!(targets, HashSet::from([RenderTarget::All]));
    }

    #[test]
    fn test_resolve_targets_new_page_is_full() {
        let dir = TempDir::new().unwrap();
        write_resolve_site(dir.path(), "", "About", "Intro.\n\nfirst words here");
        let (previous, _) = build_state_for(dir.path());
        fs::write(
            dir.path().join("content/contact.md"),
            "+++\ntitle = \"Contact\"\n+++\n\nContact",
        )
        .unwrap();
        let (current, site) = build_state_for(dir.path());

        let targets = resolve_targets(&previous, &current, &site);
        assert_eq!(targets, HashSet::from([RenderTarget::All]));
    }

    #[test]
    fn test_resolve_targets_fingerprint_is_full() {
        let dir = TempDir::new().unwrap();
        write_resolve_site(
            dir.path(),
            "fingerprint = true",
            "About",
            "Intro.\n\nfirst words here",
        );
        let (previous, _) = build_state_for(dir.path());
        write_resolve_site(
            dir.path(),
            "fingerprint = true",
            "About",
            "Intro.\n\nother words here",
        );
        let (current, site) = build_state_for(dir.path());

        let targets = resolve_targets(&previous, &current, &site);
        assert_eq!(targets, HashSet::from([RenderTarget::All]));
    }

    #[test]
    fn test_resolve_targets_no_change_is_empty() {
        let dir = TempDir::new().unwrap();
        write_resolve_site(dir.path(), "", "About", "Intro.\n\nfirst words here");
        let (previous, _) = build_state_for(dir.path());
        let (current, site) = build_state_for(dir.path());

        assert!(resolve_targets(&previous, &current, &site).is_empty());
    }

    #[test]
    fn test_should_render_with_all() {
        let mut targets = HashSet::new();
        targets.insert(RenderTarget::All);

        assert!(should_render(
            &targets,
            &RenderTarget::Page("about".to_string())
        ));
        assert!(should_render(
            &targets,
            &RenderTarget::Post("hello".to_string())
        ));
        assert!(should_render(&targets, &RenderTarget::Pagination));
    }

    #[test]
    fn test_should_render_specific() {
        let mut targets = HashSet::new();
        targets.insert(RenderTarget::Page("about".to_string()));

        assert!(should_render(
            &targets,
            &RenderTarget::Page("about".to_string())
        ));
        assert!(!should_render(
            &targets,
            &RenderTarget::Page("contact".to_string())
        ));
        assert!(!should_render(
            &targets,
            &RenderTarget::Post("hello".to_string())
        ));
    }

    #[test]
    fn test_extract_post_slug_with_date() {
        assert_eq!(extract_post_slug("2024-01-15-hello.md"), "hello");
    }

    #[test]
    fn test_extract_post_slug_without_date() {
        assert_eq!(extract_post_slug("my-post.md"), "my-post");
    }

    #[test]
    fn test_should_render_any_post() {
        let mut targets = HashSet::new();
        targets.insert(RenderTarget::Post("hello".to_string()));
        targets.insert(RenderTarget::Pagination);

        assert!(should_render_any_post(&targets));
        assert!(!should_render_any_page(&targets));
    }

    #[test]
    fn test_should_render_any_page() {
        let mut targets = HashSet::new();
        targets.insert(RenderTarget::Page("about".to_string()));

        assert!(should_render_any_page(&targets));
        assert!(!should_render_any_post(&targets));
    }
}
