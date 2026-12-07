use std::io::Write as _;
use std::path::{Path, PathBuf};

/// A sibling temporary file avoids partially truncating the destination on failure.
pub(super) fn atomic_write(path: &Path, content: &[u8]) -> std::io::Result<()> {
    atomic_write_checked(path, content, true, || Ok(()))
}

pub(super) fn atomic_write_checked(
    path: &Path,
    content: &[u8],
    replace: bool,
    check: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    struct Temporary(PathBuf);
    impl Drop for Temporary {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("file has no parent directory"))?;
    let temporary = Temporary(parent.join(format!(".koala-write-{}", uuid::Uuid::new_v4())));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary.0)?;
    if let Ok(metadata) = std::fs::metadata(path) {
        file.set_permissions(metadata.permissions())?;
    }
    file.write_all(content)?;
    file.sync_all()?;
    drop(file);
    check()?;
    if replace {
        std::fs::rename(&temporary.0, path)
    } else {
        std::fs::hard_link(&temporary.0, path)
    }
}
