//! The rendered site as an in-memory tree of output files, and the
//! [`OutputWriter`] that puts it on disk. Every build step after template
//! rendering (Sass, minification, fingerprinting, responsive images, link
//! checks) works on this tree, so the output directory is written once, at
//! the end, and only files that changed are written again.

use crate::error::{BambooError, IoContext, Result};
use crate::images::{ImageVariant, encode_variant};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone)]
pub(crate) enum OutputFile {
    Bytes(Vec<u8>),
    Copy(PathBuf),
    Image(ImageVariant),
}

/// Every file of a rendered site, keyed by its path relative to the output
/// directory with `/` separators (e.g. `posts/hello/index.html`). Made by
/// [`ThemeEngine::render_site`](crate::ThemeEngine::render_site) and written
/// by [`OutputWriter::write`].
#[derive(Debug, Clone, Default)]
pub struct SiteOutput {
    files: BTreeMap<String, OutputFile>,
}

impl SiteOutput {
    /// Number of files.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// `true` when the output has no files.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// `true` when the output has a file at `path`.
    pub fn contains(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    /// The paths of all files, sorted.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    /// The content of a file that the build generated or changed, as text.
    /// Returns `None` for a missing file, a file copied without change from
    /// a static directory, an image variant, or bytes that are not UTF-8.
    pub fn text(&self, path: &str) -> Option<&str> {
        match self.files.get(path)? {
            OutputFile::Bytes(bytes) => std::str::from_utf8(bytes).ok(),
            OutputFile::Copy(_) | OutputFile::Image(_) => None,
        }
    }

    pub(crate) fn insert(&mut self, path: impl Into<String>, file: OutputFile) {
        self.files.insert(path.into(), file);
    }

    pub(crate) fn insert_text(&mut self, path: impl Into<String>, text: String) {
        self.insert(path, OutputFile::Bytes(text.into_bytes()));
    }

    pub(crate) fn remove(&mut self, path: &str) -> Option<OutputFile> {
        self.files.remove(path)
    }

    pub(crate) fn get(&self, path: &str) -> Option<&OutputFile> {
        self.files.get(path)
    }

    pub(crate) fn files(&self) -> impl Iterator<Item = (&String, &OutputFile)> {
        self.files.iter()
    }

    pub(crate) fn paths_with_extensions(&self, extensions: &[&str]) -> Vec<String> {
        self.files
            .keys()
            .filter(|path| has_extension(path, extensions))
            .cloned()
            .collect()
    }

    pub(crate) fn read_bytes(&self, path: &str) -> Result<Vec<u8>> {
        match self.files.get(path) {
            Some(OutputFile::Bytes(bytes)) => Ok(bytes.clone()),
            Some(OutputFile::Copy(source)) => {
                fs::read(source).io_context("reading static file", source)
            }
            Some(OutputFile::Image(_)) | None => Err(BambooError::InvalidPath {
                path: PathBuf::from(path),
            }),
        }
    }

    pub(crate) fn load_files(&mut self, extensions: &[&str]) -> Result<()> {
        let loaded: Vec<(String, Vec<u8>)> = self
            .files
            .par_iter()
            .filter_map(|(path, file)| match file {
                OutputFile::Copy(source) if has_extension(path, extensions) => Some(
                    fs::read(source)
                        .io_context("reading static file", source)
                        .map(|bytes| (path.clone(), bytes)),
                ),
                _ => None,
            })
            .collect::<Result<Vec<_>>>()?;
        for (path, bytes) in loaded {
            self.files.insert(path, OutputFile::Bytes(bytes));
        }
        Ok(())
    }

    pub(crate) fn transform_text(
        &mut self,
        extensions: &[&str],
        transform: impl Fn(&str, &str) -> Result<Option<String>> + Sync,
    ) -> Result<()> {
        self.load_files(extensions)?;
        let changed: Vec<(String, String)> = self
            .files
            .par_iter()
            .filter_map(|(path, file)| match file {
                OutputFile::Bytes(bytes) if has_extension(path, extensions) => {
                    let text = String::from_utf8_lossy(bytes);
                    transform(path, &text)
                        .map(|result| result.map(|updated| (path.clone(), updated)))
                        .transpose()
                }
                _ => None,
            })
            .collect::<Result<Vec<_>>>()?;
        for (path, text) in changed {
            self.insert_text(path, text);
        }
        Ok(())
    }
}

pub(crate) fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

pub(crate) fn has_extension(path: &str, extensions: &[&str]) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extensions
                .iter()
                .any(|wanted| extension.eq_ignore_ascii_case(wanted))
        })
}

/// What one [`OutputWriter::write`] call did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriteSummary {
    /// Files written because they are new or changed.
    pub written: usize,
    /// Files left as they were because they did not change.
    pub unchanged: usize,
    /// Files deleted because the previous write made them and the new
    /// output does not have them.
    pub deleted: usize,
}

/// Writes a [`SiteOutput`] to disk and remembers what it wrote. A later
/// write with the same writer skips files that did not change and deletes
/// files that the earlier write made but the new output does not have. It
/// never deletes a file that it did not write. Image variants are encoded
/// only when they are written.
#[derive(Debug, Default)]
pub struct OutputWriter {
    signatures: HashMap<String, [u8; 32]>,
}

impl OutputWriter {
    /// Creates a writer with no memory of earlier writes.
    pub fn new() -> Self {
        Self::default()
    }

    /// Writes `output` into `output_dir`.
    pub fn write(&mut self, output: &SiteOutput, output_dir: &Path) -> Result<WriteSummary> {
        fs::create_dir_all(output_dir).io_context("creating output directory", output_dir)?;

        let mut summary = WriteSummary::default();
        let stale: Vec<String> = self
            .signatures
            .keys()
            .filter(|path| !output.contains(path))
            .cloned()
            .collect();
        for path in stale {
            self.signatures.remove(&path);
            let destination = output_dir.join(&path);
            match fs::remove_file(&destination) {
                Ok(()) => summary.deleted += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(BambooError::IoPath {
                        operation: "deleting stale file",
                        path: destination,
                        source: error,
                    });
                }
            }
            remove_empty_parents(&destination, output_dir)?;
        }

        let signed: Vec<(&String, &OutputFile, [u8; 32])> = output
            .files()
            .collect::<Vec<_>>()
            .into_par_iter()
            .map(|(path, file)| signature(file).map(|signature| (path, file, signature)))
            .collect::<Result<Vec<_>>>()?;

        let pending: Vec<(&String, &OutputFile, [u8; 32])> = signed
            .into_iter()
            .filter(|(path, _, signature)| {
                self.signatures.get(*path) != Some(signature) || !output_dir.join(path).is_file()
            })
            .collect();
        summary.unchanged = output.len() - pending.len();
        summary.written = pending.len();

        pending
            .par_iter()
            .try_for_each(|(path, file, _)| write_file(output_dir, path, file))?;

        for (path, _, signature) in pending {
            self.signatures.insert(path.clone(), signature);
        }
        Ok(summary)
    }
}

fn signature(file: &OutputFile) -> Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    match file {
        OutputFile::Bytes(bytes) => {
            hasher.update(b"bytes");
            hasher.update(bytes);
        }
        OutputFile::Copy(source) => {
            hasher.update(b"copy");
            hash_source_file(&mut hasher, source)?;
        }
        OutputFile::Image(variant) => {
            hasher.update(b"image");
            hash_source_file(&mut hasher, &variant.source)?;
            hasher.update(variant.width.to_le_bytes());
            hasher.update(variant.height.to_le_bytes());
            hasher.update(variant.format.as_bytes());
            hasher.update([variant.quality]);
        }
    }
    Ok(hasher.finalize().into())
}

fn hash_source_file(hasher: &mut Sha256, source: &Path) -> Result<()> {
    let metadata = fs::metadata(source).io_context("reading metadata of", source)?;
    let modified = metadata
        .modified()
        .io_context("reading modification time of", source)?
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    hasher.update(source.to_string_lossy().as_bytes());
    hasher.update(metadata.len().to_le_bytes());
    hasher.update(modified.to_le_bytes());
    Ok(())
}

fn write_file(output_dir: &Path, path: &str, file: &OutputFile) -> Result<()> {
    let destination = output_dir.join(path);
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).io_context("creating directory", parent)?;
    }
    match file {
        OutputFile::Bytes(bytes) => {
            fs::write(&destination, bytes).io_context("writing", &destination)
        }
        OutputFile::Copy(source) => fs::copy(source, &destination)
            .map(|_| ())
            .io_context("copying to", &destination),
        OutputFile::Image(variant) => {
            let encoded = encode_variant(variant)?;
            fs::write(&destination, encoded).io_context("writing", &destination)
        }
    }
}

fn remove_empty_parents(file: &Path, output_dir: &Path) -> Result<()> {
    let mut directory = file.parent();
    while let Some(current) = directory {
        if current == output_dir || !current.starts_with(output_dir) {
            break;
        }
        let is_empty = match fs::read_dir(current) {
            Ok(mut entries) => entries.next().is_none(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(BambooError::IoPath {
                    operation: "reading directory",
                    path: current.to_path_buf(),
                    source: error,
                });
            }
        };
        if !is_empty {
            break;
        }
        fs::remove_dir(current).io_context("deleting empty directory", current)?;
        directory = current.parent();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_output(files: &[(&str, &str)]) -> SiteOutput {
        let mut output = SiteOutput::default();
        for (path, text) in files {
            output.insert_text(*path, text.to_string());
        }
        output
    }

    #[test]
    fn test_writes_only_changed_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut writer = OutputWriter::new();

        let first = text_output(&[("index.html", "home"), ("about/index.html", "about")]);
        let summary = writer.write(&first, dir.path()).unwrap();
        assert_eq!(summary.written, 2);

        let second = text_output(&[("index.html", "home"), ("about/index.html", "changed")]);
        let summary = writer.write(&second, dir.path()).unwrap();
        assert_eq!(
            summary,
            WriteSummary {
                written: 1,
                unchanged: 1,
                deleted: 0
            }
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("about/index.html")).unwrap(),
            "changed"
        );
    }

    #[test]
    fn test_deletes_only_files_it_wrote() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::write(dir.path().join("CNAME"), "example.com").unwrap();
        let mut writer = OutputWriter::new();

        writer
            .write(
                &text_output(&[("index.html", "home"), ("old/deep/index.html", "old")]),
                dir.path(),
            )
            .unwrap();
        let summary = writer
            .write(&text_output(&[("index.html", "home")]), dir.path())
            .unwrap();

        assert_eq!(summary.deleted, 1);
        assert!(!dir.path().join("old").exists());
        assert!(dir.path().join("CNAME").exists());
    }

    #[test]
    fn test_rewrites_a_file_deleted_from_disk() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut writer = OutputWriter::new();
        let output = text_output(&[("index.html", "home")]);
        writer.write(&output, dir.path()).unwrap();
        fs::remove_file(dir.path().join("index.html")).unwrap();

        let summary = writer.write(&output, dir.path()).unwrap();
        assert_eq!(summary.written, 1);
        assert!(dir.path().join("index.html").exists());
    }

    #[test]
    fn test_copy_follows_source_changes() {
        let dir = tempfile::TempDir::new().unwrap();
        let source = dir.path().join("source.txt");
        let output_dir = dir.path().join("out");
        fs::write(&source, "one").unwrap();
        let mut output = SiteOutput::default();
        output.insert("file.txt", OutputFile::Copy(source.clone()));

        let mut writer = OutputWriter::new();
        writer.write(&output, &output_dir).unwrap();
        assert_eq!(writer.write(&output, &output_dir).unwrap().unchanged, 1);

        fs::write(&source, "three").unwrap();
        assert_eq!(writer.write(&output, &output_dir).unwrap().written, 1);
        assert_eq!(
            fs::read_to_string(output_dir.join("file.txt")).unwrap(),
            "three"
        );
    }
}
