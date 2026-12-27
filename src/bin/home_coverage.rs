use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use bit_rs::plugin::{BitCheck, Warning};
use serde::Deserialize;
use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// Warns about files in the home directory that no cloud-synced directory
/// covers, totalled per directory. Being covered means only that a sync exists;
/// the cloud_sync checks tell whether it is up to date.
///
/// Hidden top-level entries, symlinks and other filesystems are not examined.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HomeCoverage {
    home: PathBuf,
    /// Cloud-synced directories, relative to `home`.
    covered: Vec<PathBuf>,
    /// Paths relative to `home` that are fine to lose or kept safe elsewhere.
    #[serde(default)]
    ignore: Vec<PathBuf>,
    /// More paths to ignore, one per line. Read on every check, so edits need
    /// no restart. A missing file ignores nothing.
    ignore_file: Option<PathBuf>,
    #[serde(default = "max_listed")]
    max_listed: usize,
}
fn max_listed() -> usize {
    20
}

#[derive(Debug, PartialEq)]
struct Uncovered {
    path: String,
    files: u64,
    bytes: u64,
}
struct Scan<'a> {
    home: &'a Path,
    /// Covered and ignored paths, relative to `home`.
    skip: HashSet<PathBuf>,
    /// Mount points on another device. Read from the kernel's table, since
    /// even a stat of a dead network mount can hang.
    foreign: HashSet<PathBuf>,
    unreadable: u64,
}
/// Mount points in `/proc/self/mountinfo` whose device is not `device`
/// (`major:minor`), so bind mounts of the home filesystem still count as home.
fn foreign_mounts(mountinfo: &str, device: &str) -> HashSet<PathBuf> {
    mountinfo
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ').skip(2);
            let (dev, _root, point) = (fields.next()?, fields.next()?, fields.next()?);
            (dev != device).then(|| point.replace("\\040", " ").into())
        })
        .collect()
}
impl Scan<'_> {
    fn skipped(&self, relative: &Path) -> bool {
        self.skip.contains(relative) || self.foreign.contains(&self.home.join(relative))
    }
    fn entries(&mut self, relative: &Path) -> Vec<(PathBuf, std::fs::Metadata)> {
        let Ok(dir) = std::fs::read_dir(self.home.join(relative)) else {
            self.unreadable += 1;
            return Vec::new();
        };
        let paths: Vec<PathBuf> = dir
            .flatten()
            .map(|e| relative.join(e.file_name()))
            .filter(|p| !self.skipped(p))
            .collect();
        paths
            .into_iter()
            .filter_map(|p| {
                let metadata = std::fs::symlink_metadata(self.home.join(&p)).ok()?;
                Some((p, metadata))
            })
            .collect()
    }
    /// Files and bytes below `relative`, leaving out skipped paths.
    fn total(&mut self, relative: &Path) -> (u64, u64) {
        let (mut files, mut bytes) = (0, 0);
        let mut pending = vec![relative.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for (path, metadata) in self.entries(&dir) {
                if metadata.is_dir() {
                    pending.push(path);
                } else if metadata.is_file() {
                    files += 1;
                    bytes += metadata.len();
                }
            }
        }
        (files, bytes)
    }
    /// Uncovered top-level entries, largest first.
    fn run(&mut self) -> Vec<Uncovered> {
        let mut found = Vec::new();
        for (path, metadata) in self.entries(Path::new("")) {
            let name = path.to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            if metadata.is_file() {
                found.push(Uncovered {
                    path: name,
                    files: 1,
                    bytes: metadata.len(),
                });
            } else if metadata.is_dir() {
                let (files, bytes) = self.total(&path);
                if files > 0 {
                    found.push(Uncovered {
                        path: format!("{name}/"),
                        files,
                        bytes,
                    });
                }
            }
        }
        found.sort_by(|a, b| (b.bytes, &a.path).cmp(&(a.bytes, &b.path)));
        found
    }
}
fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1000.0 {
            return match unit {
                "B" => format!("{bytes} B"),
                _ => format!("{value:.1} {unit}"),
            };
        }
        value /= 1000.0;
    }
    format!("{value:.1} TB")
}
fn report(found: &[Uncovered], max_listed: usize) -> String {
    let (files, bytes) = found
        .iter()
        .fold((0, 0), |(f, b), u| (f + u.files, b + u.bytes));
    let mut lines = vec![format!(
        "{files} files ({}) in the home directory have no cloud copy configured",
        size(bytes)
    )];
    lines.extend(found.iter().take(max_listed).map(|u| {
        let files = match u.files {
            1 => "1 file".to_string(),
            n => format!("{n} files"),
        };
        format!("{}: {files}, {}", u.path, size(u.bytes))
    }));
    if found.len() > max_listed {
        lines.push(format!("and {} more entries", found.len() - max_listed));
    }
    lines.join("\n")
}

impl HomeCoverage {
    /// Every path to leave out, relative to `home`.
    fn skip(&self) -> Result<HashSet<PathBuf>> {
        let mut skip: HashSet<PathBuf> = self.covered.iter().chain(&self.ignore).cloned().collect();
        if let Some(file) = &self.ignore_file {
            match std::fs::read_to_string(file) {
                Ok(text) => skip.extend(
                    text.lines()
                        .map(str::trim)
                        .filter(|line| !line.is_empty())
                        .map(PathBuf::from),
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
            }
        }
        // Anything else could never match, silently ignoring nothing.
        if let Some(p) = skip.iter().find(|p| {
            p.as_os_str().is_empty() || !p.components().all(|c| matches!(c, Component::Normal(_)))
        }) {
            bail!("{p:?} must be a plain path relative to home");
        }
        Ok(skip)
    }
}

#[async_trait]
impl BitCheck for HomeCoverage {
    fn remediation(&self) -> String {
        let ignore = match &self.ignore_file {
            Some(file) => format!(
                "add it to the ignore list in RCRSync UI, or as a line in {}",
                file.display()
            ),
            None => "add it to services.bitd.plugins.home_coverage.settings.ignore".into(),
        };
        format!(
            "Files under {} exist only on this machine. For each entry:\n\
             - Worth keeping: move it into a synced directory, or add its directory to \
             machines.base.cloudDirs in anixpkgs.\n\
             - Not needed: delete it.\n\
             - Fine to lose, or safe elsewhere: {ignore}.\n\
             Hidden top-level entries, symlinks and other filesystems are not examined.",
            self.home.display()
        )
    }
    async fn check(&self) -> Result<()> {
        let skip = self.skip()?;
        let device = std::fs::metadata(&self.home)
            .with_context(|| format!("reading {}", self.home.display()))?
            .dev();
        let device = format!("{}:{}", libc::major(device), libc::minor(device));
        let mountinfo = std::fs::read_to_string("/proc/self/mountinfo")?;
        let mut scan = Scan {
            home: &self.home,
            skip,
            foreign: foreign_mounts(&mountinfo, &device),
            unreadable: 0,
        };
        let found = scan.run();
        if scan.unreadable > 0 {
            println!("{} directories could not be read", scan.unreadable);
        }
        if !found.is_empty() {
            return Err(Warning(report(&found, self.max_listed)).into());
        }
        println!("every file is in a synced or ignored directory");
        Ok(())
    }
}
#[tokio::main]
async fn main() -> Result<()> {
    bit_rs::plugin::run::<HomeCoverage>().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_other_devices_are_foreign() {
        let mountinfo = "22 1 8:2 / / rw - ext4 /dev/sda2 rw\n\
             90 22 8:2 /home/a/x /home/a/x rw - ext4 /dev/sda2 rw\n\
             91 22 0:55 / /home/a/file\\040servers rw - nfs4 nas:/ rw\n";
        assert_eq!(
            foreign_mounts(mountinfo, "8:2"),
            HashSet::from(["/home/a/file servers".into()])
        );
    }

    #[test]
    fn sizes_are_readable() {
        assert_eq!(size(999), "999 B");
        assert_eq!(size(1_500), "1.5 KB");
        assert_eq!(size(206_000_000_000), "206.0 GB");
        assert_eq!(size(2_000_000_000_000), "2.0 TB");
    }
}
