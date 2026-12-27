//! The machine's list of paths that the cloud checks leave out.

use anyhow::{bail, Context, Result};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// Paths in `file`, one per line, relative to the home directory. It is read on
/// every check, so edits need no restart. A missing file ignores nothing.
pub fn read(file: &Path) -> Result<Vec<PathBuf>> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
    };
    let paths: Vec<PathBuf> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .collect();
    require_relative(&paths).with_context(|| format!("in {}", file.display()))?;
    Ok(paths)
}

/// Refuses paths that could never match, which would silently ignore nothing.
pub fn require_relative<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) -> Result<()> {
    for p in paths {
        if p.as_os_str().is_empty() || !p.components().all(|c| matches!(c, Component::Normal(_))) {
            bail!("{p:?} must be a plain path relative to home");
        }
    }
    Ok(())
}
