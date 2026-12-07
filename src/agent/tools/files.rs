//! Text file tools. Mutations validate first and replace files atomically.
use super::{Tool, ToolContext, ToolResult};
use crate::agent::file_io::atomic_write_checked;
use crate::i18n::{self, Key, Lang};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::future::Future;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::pin::Pin;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

const MAX_READ_BYTES: usize = 32 * 1024;
const MAX_READ_LINES: usize = 2000;
// Shared by foreground and background agents; an edit's read/validate/write is one operation.
static MUTATIONS: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq)]
struct Revision {
    modified: std::time::SystemTime,
    length: u64,
    sha256: [u8; 32],
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl Revision {
    fn read(path: &std::path::Path) -> std::io::Result<Self> {
        if !std::fs::metadata(path)?.is_file() {
            return Err(std::io::Error::other("expected a regular file"));
        }
        let mut file = std::fs::File::open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(std::io::Error::other("expected a regular file"));
        }
        let mut hash = crate::agent::digest::Sha256::default();
        std::io::copy(&mut file, &mut hash)?;
        Self::from_metadata(meta, hash.finish())
    }

    fn from_metadata(meta: std::fs::Metadata, sha256: [u8; 32]) -> std::io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            modified: meta.modified()?,
            length: meta.len(),
            sha256,
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

#[derive(Default)]
pub struct FileVersions(Mutex<std::collections::HashMap<PathBuf, Revision>>);

impl FileVersions {
    fn publish(&self, path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
        let expected = self.0.lock().get(path).cloned();
        let replace = path.try_exists().map_err(|e| e.to_string())?;
        let check = || {
            let current = match Revision::read(path) {
                Ok(revision) => Some(revision),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            if current != expected {
                return Err(std::io::Error::other(
                    "file is new to this session or has changed; read the file again before writing",
                ));
            }
            Ok(())
        };
        check().map_err(|e| e.to_string())?;
        atomic_write_checked(path, bytes, replace, check).map_err(|e| e.to_string())?;
        // Use our own bytes, so an external change immediately after publication
        // cannot silently become a revision the agent has read.
        let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
        let revision = std::fs::metadata(path).and_then(|meta| {
            Revision::from_metadata(meta, digest.as_ref().try_into().expect("SHA-256 length"))
        });
        let mut seen = self.0.lock();
        if seen.get(path) == expected.as_ref() {
            match revision {
                Ok(stamp) => {
                    seen.insert(path.to_owned(), stamp);
                }
                Err(_) => {
                    seen.remove(path);
                }
            }
        }
        Ok(())
    }
}
pub struct Read;
pub struct Edit;
pub struct Write;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    offset: Option<NonZeroUsize>,
    limit: Option<NonZeroUsize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    edits: Vec<Replacement>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Replacement {
    #[serde(rename = "oldText")]
    old_text: String,
    #[serde(rename = "newText")]
    new_text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
}

pub(super) fn resolve_path(path: &str) -> Result<PathBuf, String> {
    if path.trim().is_empty() {
        return Err("path must not be empty".into());
    }
    let path = if path == "~" || path.starts_with("~/") {
        dirs::home_dir()
            .ok_or("home directory is unavailable")?
            .join(path.strip_prefix("~/").unwrap_or(""))
    } else {
        PathBuf::from(path)
    };
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(path))
    }
}

async fn read_file(args: ReadArgs) -> Result<String, String> {
    let path = resolve_path(&args.path)?;
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|e| e.to_string())?;
    if !metadata.is_file() {
        return Err("read supports regular text files only".into());
    }
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(file);
    let start = args.offset.map_or(1, NonZeroUsize::get);
    let limit = args
        .limit
        .map_or(MAX_READ_LINES, NonZeroUsize::get)
        .min(MAX_READ_LINES);
    let mut line = Vec::new();
    let mut output = String::new();
    let mut number = 0;
    let mut count = 0;
    loop {
        line.clear();
        let n = (&mut reader)
            .take((MAX_READ_BYTES + 1) as u64)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|e| e.to_string())?;
        if n == 0 {
            if number == 0 && start == 1 {
                return Ok(format!("{}: empty file", path.display()));
            }
            if start > number {
                return Err(format!(
                    "offset {start} is beyond end of file ({number} lines)"
                ));
            }
            return Ok(format!(
                "{}\n[Lines {start}-{number}; end of file]\n{output}",
                path.display()
            ));
        }
        number += 1;
        if number < start {
            // Discard skipped lines in bounded chunks, including very long lines.
            while !line.ends_with(b"\n") {
                line.clear();
                if (&mut reader)
                    .take((MAX_READ_BYTES + 1) as u64)
                    .read_until(b'\n', &mut line)
                    .await
                    .map_err(|e| e.to_string())?
                    == 0
                {
                    break;
                }
            }
            continue;
        }
        if n > MAX_READ_BYTES {
            if count > 0 {
                break;
            }
            return Err(format!(
                "line {number} exceeds {MAX_READ_BYTES} bytes; use bash for a bounded extraction"
            ));
        }
        if output.len() + n > MAX_READ_BYTES || count == limit {
            break;
        }
        let text = std::str::from_utf8(&line)
            .map_err(|_| "read supports UTF-8 text only; this file contains invalid UTF-8")?;
        output.push_str(text);
        count += 1;
    }
    Ok(format!(
        "{}\n[Lines {start}-{}; more content: call read with offset={number}]\n{output}",
        path.display(),
        number - 1
    ))
}

async fn read_versioned(versions: &FileVersions, args: ReadArgs) -> Result<String, String> {
    let requested = resolve_path(&args.path)?;
    let path = match tokio::fs::canonicalize(&requested).await {
        Ok(path) => path,
        Err(error) => {
            if error.kind() == std::io::ErrorKind::NotFound
                && let Some(path) = super::catalog::resolved_target(&requested)
            {
                // This read observed the deletion. A later write may create the
                // file again, but cannot overwrite a concurrent recreation.
                versions.0.lock().remove(&path);
            }
            return Err(error.to_string());
        }
    };
    let stamp = async || -> Result<Revision, String> {
        let file = path.clone();
        tokio::task::spawn_blocking(move || Revision::read(&file))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    };
    let before = stamp().await?;
    let text = read_file(ReadArgs {
        path: path.to_str().ok_or("invalid UTF-8 path")?.to_owned(),
        ..args
    })
    .await?;
    if stamp().await? != before {
        return Err("file changed during read; read it again".into());
    }
    versions.0.lock().insert(path, before);
    Ok(text)
}

fn apply_edits(original: &str, edits: &[Replacement]) -> Result<String, String> {
    if edits.is_empty() {
        return Err("edits must contain at least one replacement".into());
    }
    let mut ranges = Vec::new();
    for (index, edit) in edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(format!("edits[{index}].oldText must not be empty"));
        }
        let Some(start) = original.find(&edit.old_text) else {
            return Err(format!(
                "edits[{index}].oldText was not found; read the file again"
            ));
        };
        if original.rfind(&edit.old_text) != Some(start) {
            return Err(format!(
                "edits[{index}].oldText is not unique; include more surrounding text"
            ));
        }
        ranges.push((start, start + edit.old_text.len(), edit.new_text.as_str()));
    }
    ranges.sort_unstable_by_key(|(start, _, _)| *start);
    if ranges.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return Err("edits overlap; merge overlapping changes into one replacement".into());
    }
    let mut result = original.to_owned();
    for (start, end, text) in ranges.into_iter().rev() {
        result.replace_range(start..end, text);
    }
    Ok(result)
}

fn mutation_target(path: &str) -> Result<PathBuf, String> {
    let path = resolve_path(path)?;
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {
            let target = std::fs::canonicalize(&path).map_err(|e| e.to_string())?;
            if !target.is_file() {
                return Err("target must be a regular file".into());
            }
            Ok(target)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            super::catalog::resolved_target(&path)
                .ok_or_else(|| "cannot resolve target path".into())
        }
        Err(e) => Err(e.to_string()),
    }
}

fn edit_file(versions: &FileVersions, args: EditArgs) -> Result<String, String> {
    let _guard = MUTATIONS.lock();
    let path = mutation_target(&args.path)?;
    let original = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let updated = apply_edits(&original, &args.edits)?;
    versions.publish(&path, updated.as_bytes())?;
    Ok(format!(
        "Updated {} ({} replacements)",
        path.display(),
        args.edits.len()
    ))
}

fn write_file(versions: &FileVersions, args: WriteArgs) -> Result<String, String> {
    let _guard = MUTATIONS.lock();
    let path = mutation_target(&args.path)?;
    let parent = path.parent().ok_or("file has no parent directory")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    versions.publish(&path, args.content.as_bytes())?;
    Ok(format!(
        "Wrote {} bytes to {}",
        args.content.len(),
        path.display()
    ))
}

fn result(outcome: Result<String, String>) -> ToolResult {
    match outcome {
        Ok(content) => ToolResult::ok(content),
        Err(error) => ToolResult::err(error),
    }
}

impl Tool for Read {
    fn name(&self) -> &'static str {
        "read"
    }
    fn description(&self) -> &str {
        "Read a UTF-8 text file. Paths are absolute or relative to cwd; ~/ is supported. Returns at most 2000 lines / 32 KiB. Use the returned next offset to continue."
    }
    fn prompt_snippet(&self, lang: Lang) -> &str {
        i18n::text(lang, Key::ToolReadSnippet)
    }
    fn prompt_guidelines(&self, lang: Lang) -> &str {
        i18n::text(lang, Key::ToolReadRules)
    }
    fn schema(&self) -> Value {
        json!({"type":"object", "properties": {
            "path":{"type":"string"},
            "offset":{"type":"integer", "minimum":1, "description":"First line, 1-based; default 1"},
            "limit":{"type":"integer", "minimum":1, "maximum":2000, "description":"Maximum number of lines"}
        }, "required":["path"], "additionalProperties":false})
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a mut ToolContext,
        args: Value,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let versions = ctx.file_versions.clone();
        Box::pin(async move {
            match serde_json::from_value::<ReadArgs>(args) {
                Ok(args) => result(read_versioned(&versions, args).await),
                Err(e) => ToolResult::err(format!("invalid arguments: {e}")),
            }
        })
    }
}

impl Tool for Edit {
    fn name(&self) -> &'static str {
        "edit"
    }
    fn description(&self) -> &str {
        "Edit an existing UTF-8 file with exact text replacements. Each oldText must be nonempty, unique and non-overlapping in the original file. All replacements are validated before any write."
    }
    fn prompt_snippet(&self, lang: Lang) -> &str {
        i18n::text(lang, Key::ToolEditSnippet)
    }
    fn prompt_guidelines(&self, lang: Lang) -> &str {
        i18n::text(lang, Key::ToolEditRules)
    }
    fn schema(&self) -> Value {
        json!({"type":"object", "properties": {
            "path":{"type":"string"},
            "edits":{"type":"array", "minItems":1, "items": {
                "type":"object", "properties": {
                    "oldText":{"type":"string", "minLength":1},
                    "newText":{"type":"string"}
                }, "required":["oldText","newText"], "additionalProperties":false
            }}
        }, "required":["path","edits"], "additionalProperties":false})
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a mut ToolContext,
        args: Value,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let versions = ctx.file_versions.clone();
        Box::pin(async move {
            match serde_json::from_value::<EditArgs>(args) {
                Ok(args) => result(
                    tokio::task::spawn_blocking(move || edit_file(&versions, args))
                        .await
                        .unwrap_or_else(|e| Err(e.to_string())),
                ),
                Err(e) => ToolResult::err(format!("invalid arguments: {e}")),
            }
        })
    }
}

impl Tool for Write {
    fn name(&self) -> &'static str {
        "write"
    }
    fn description(&self) -> &str {
        "Create or overwrite a UTF-8 text file. Creates missing parent directories. Use edit for partial changes."
    }
    fn prompt_snippet(&self, lang: Lang) -> &str {
        i18n::text(lang, Key::ToolWriteSnippet)
    }
    fn prompt_guidelines(&self, lang: Lang) -> &str {
        i18n::text(lang, Key::ToolWriteRules)
    }
    fn schema(&self) -> Value {
        json!({"type":"object", "properties": {"path":{"type":"string"}, "content":{"type":"string"}}, "required":["path","content"], "additionalProperties":false})
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a mut ToolContext,
        args: Value,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let versions = ctx.file_versions.clone();
        Box::pin(async move {
            match serde_json::from_value::<WriteArgs>(args) {
                Ok(args) => result(
                    tokio::task::spawn_blocking(move || write_file(&versions, args))
                        .await
                        .unwrap_or_else(|e| Err(e.to_string())),
                ),
                Err(e) => ToolResult::err(format!("invalid arguments: {e}")),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record_read(versions: &FileVersions, path: &std::path::Path) {
        versions
            .0
            .lock()
            .insert(path.canonicalize().unwrap(), Revision::read(path).unwrap());
    }

    fn root() -> PathBuf {
        let path = std::env::temp_dir().join(format!("koala-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn replacement(old: &str, new: &str) -> Replacement {
        Replacement {
            old_text: old.into(),
            new_text: new.into(),
        }
    }

    #[test]
    fn replacements_use_original_text_and_reject_ambiguous_or_overlapping_matches() {
        assert_eq!(
            apply_edits(
                "alpha beta",
                &[replacement("alpha", "beta"), replacement("beta", "gamma")]
            )
            .unwrap(),
            "beta gamma"
        );
        assert_eq!(
            apply_edits("\u{feff}甲\r\n乙\r\n", &[replacement("乙", "丙")]).unwrap(),
            "\u{feff}甲\r\n丙\r\n"
        );
        for (original, edits) in [
            ("aaa", vec![replacement("aa", "x")]),
            (
                "abcdef",
                vec![replacement("abc", "x"), replacement("cde", "y")],
            ),
            (
                "abcdef",
                vec![replacement("abc", "x"), replacement("abc", "y")],
            ),
            ("abc", vec![replacement("", "x")]),
            ("abc", vec![]),
            ("abc", vec![replacement("absent", "x")]),
        ] {
            assert!(apply_edits(original, &edits).is_err());
        }
    }

    #[tokio::test]
    async fn stale_and_unread_writes_preserve_external_edits() {
        let root = root();
        let path = root.join("file.txt");
        let name = path.display().to_string();
        let versions = FileVersions::default();
        std::fs::write(&path, "original").unwrap();
        let write = || {
            write_file(
                &versions,
                WriteArgs {
                    path: name.clone(),
                    content: "new".into(),
                },
            )
        };
        assert!(write().is_err());
        read_versioned(
            &versions,
            ReadArgs {
                path: name.clone(),
                offset: None,
                limit: None,
            },
        )
        .await
        .unwrap();
        std::fs::write(&path, "external change").unwrap();
        assert!(write().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external change");
        read_versioned(
            &versions,
            ReadArgs {
                path: name.clone(),
                offset: None,
                limit: None,
            },
        )
        .await
        .unwrap();
        write().unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(write().is_err());
        assert!(!path.exists());
        let missing = read_versioned(
            &versions,
            ReadArgs {
                path: name.clone(),
                offset: None,
                limit: None,
            },
        )
        .await;
        assert!(missing.is_err());
        write().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_batch_leaves_file_intact_and_write_creates_or_overwrites() {
        let root = root();
        let path = root.join("nested/file.txt");
        let versions = FileVersions::default();
        let filename = path.to_string_lossy().to_string();
        write_file(
            &versions,
            WriteArgs {
                path: filename.clone(),
                content: "alpha beta".into(),
            },
        )
        .unwrap();
        let error = edit_file(
            &versions,
            EditArgs {
                path: filename.clone(),
                edits: vec![
                    replacement("alpha", "changed"),
                    replacement("missing", "fail"),
                ],
            },
        )
        .unwrap_err();
        assert!(error.contains("not found"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "alpha beta");
        edit_file(
            &versions,
            EditArgs {
                path: filename.clone(),
                edits: vec![replacement("alpha", "甲"), replacement("beta", "乙")],
            },
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "甲 乙");
        edit_file(
            &versions,
            EditArgs {
                path: filename.clone(),
                edits: vec![replacement("甲", "next")],
            },
        )
        .unwrap();
        write_file(
            &versions,
            WriteArgs {
                path: filename,
                content: String::new(),
            },
        )
        .unwrap();
        assert!(std::fs::read(&path).unwrap().is_empty());
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn read_skips_oversized_lines_before_requested_offset() {
        let root = root();
        let path = root.join("input.txt");
        std::fs::write(&path, format!("{}\nsecond\nthird", "x".repeat(100_000))).unwrap();
        let page = read_file(ReadArgs {
            path: path.display().to_string(),
            offset: NonZeroUsize::new(2),
            limit: NonZeroUsize::new(1),
        })
        .await
        .unwrap();
        assert!(page.contains("offset=3"));
        assert!(page.ends_with("second\n"));
        std::fs::write(&path, "x".repeat(100_000)).unwrap();
        let error = read_file(ReadArgs {
            path: path.display().to_string(),
            offset: NonZeroUsize::new(2),
            limit: None,
        })
        .await
        .unwrap_err();
        assert!(error.contains("beyond end of file (1 lines)"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn read_pages_by_lines_and_bytes_without_splitting_unicode() {
        let root = root();
        let path = root.join("input.txt");
        std::fs::write(&path, "甲\n乙\n丙").unwrap();
        let filename = path.to_string_lossy().to_string();
        let first = read_file(ReadArgs {
            path: filename.clone(),
            offset: None,
            limit: NonZeroUsize::new(2),
        })
        .await
        .unwrap();
        assert!(first.contains("offset=3"));
        assert!(first.ends_with("甲\n乙\n"));
        let last = read_file(ReadArgs {
            path: filename.clone(),
            offset: NonZeroUsize::new(3),
            limit: None,
        })
        .await
        .unwrap();
        assert!(last.contains("end of file"));
        assert!(last.ends_with('丙'));
        assert!(
            read_file(ReadArgs {
                path: filename.clone(),
                offset: NonZeroUsize::new(4),
                limit: None
            })
            .await
            .is_err()
        );
        std::fs::write(
            &path,
            format!("{}\n{}\n", "中".repeat(7000), "文".repeat(7000)),
        )
        .unwrap();
        let page = read_file(ReadArgs {
            path: filename.clone(),
            offset: None,
            limit: None,
        })
        .await
        .unwrap();
        assert!(page.contains("offset=2"));
        assert!(!page.contains('文'));
        assert!(page.len() < MAX_READ_BYTES + 200);
        std::fs::write(&path, "x".repeat(MAX_READ_BYTES + 1)).unwrap();
        assert!(
            read_file(ReadArgs {
                path: filename.clone(),
                offset: None,
                limit: None
            })
            .await
            .unwrap_err()
            .contains("bounded extraction")
        );
        std::fs::write(&path, [0xff]).unwrap();
        assert!(
            read_file(ReadArgs {
                path: filename.clone(),
                offset: None,
                limit: None
            })
            .await
            .is_err()
        );
        std::fs::write(&path, "").unwrap();
        assert!(
            read_file(ReadArgs {
                path: filename,
                offset: None,
                limit: None
            })
            .await
            .unwrap()
            .contains("empty file")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mutations_follow_symlinks_and_preserve_executable_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = root();
        let path = root.join("script");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o751)).unwrap();
        let link = root.join("link");
        symlink(&path, &link).unwrap();
        let versions = FileVersions::default();
        record_read(&versions, &path);
        edit_file(
            &versions,
            EditArgs {
                path: link.to_string_lossy().to_string(),
                edits: vec![replacement("old", "new")],
            },
        )
        .unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o751
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
