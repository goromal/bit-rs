use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use bit_rs::plugin::BitCheck;
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Proves that app-state backups can be restored, not just that they are
/// recent: downloads each target's SQLite files (and the consistent
/// snapshots stored beside them under `.anix-state/snapshots/`) into a scratch
/// directory with `rcrsync restore` and requires `PRAGMA integrity_check` to
/// return `ok`. Transfers are not recorded in rcrsync's history, so a drill
/// never counts as a backup or a restore.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreDrill {
    rcrsync: String,
    #[serde(default = "sqlite3")]
    sqlite3: String,
    /// Scratch parent directory; the system temp dir when unset.
    #[serde(default)]
    work_dir: Option<PathBuf>,
    targets: Vec<Target>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    /// rcrsync CLOUD_DIR name, e.g. `data`.
    dir: String,
    /// rcrsync subdir argument; empty for the whole directory.
    #[serde(default)]
    subdir: String,
    /// SQLite files relative to the target root.
    sqlite: Vec<String>,
}
fn sqlite3() -> String {
    "sqlite3".into()
}
const SNAPSHOTS: &str = ".anix-state/snapshots";

impl Target {
    fn label(&self) -> String {
        if self.subdir.is_empty() {
            self.dir.clone()
        } else {
            format!("{}/{}", self.dir, self.subdir)
        }
    }
    /// rclone filter rules: each database and its snapshot, nothing else.
    fn filter(&self) -> String {
        let mut rules = String::new();
        for db in &self.sqlite {
            rules += &format!("+ /{db}\n+ /{SNAPSHOTS}/{db}\n");
        }
        rules + "- **\n"
    }
}

impl RestoreDrill {
    async fn drill(&self, target: &Target, scratch: &Path) -> Result<()> {
        let root = scratch.join("root");
        let filter = scratch.join("filter");
        std::fs::write(&filter, target.filter())?;
        let mut args = vec![
            "--no-history".to_string(),
            "--filter-from".into(),
            filter.display().to_string(),
            "--local-dir".into(),
            root.display().to_string(),
            "restore".into(),
            target.dir.clone(),
        ];
        if !target.subdir.is_empty() {
            args.push(target.subdir.clone());
        }
        let output = tokio::process::Command::new(&self.rcrsync)
            .args(&args)
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| format!("running {}", self.rcrsync))?;
        match output.status.code() {
            Some(0) => {}
            Some(3) => bail!("nothing in the cloud"),
            _ => bail!(
                "rcrsync restore failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }
        for db in &target.sqlite {
            let snapshot = root.join(SNAPSHOTS).join(db);
            let path = if snapshot.is_file() {
                snapshot
            } else {
                root.join(db)
            };
            ensure!(path.is_file(), "{db} missing from the backup");
            let output = tokio::process::Command::new(&self.sqlite3)
                .arg("-readonly")
                .arg(&path)
                .arg("PRAGMA integrity_check;")
                .kill_on_drop(true)
                .output()
                .await
                .with_context(|| format!("running {}", self.sqlite3))?;
            let result = String::from_utf8_lossy(&output.stdout);
            ensure!(
                output.status.success() && result.trim() == "ok",
                "{db} failed integrity_check: {}{}",
                result.trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
            let bytes = std::fs::metadata(&path)?.len();
            println!("{}: {db} ok ({bytes} bytes)", target.label());
        }
        Ok(())
    }
}

#[async_trait]
impl BitCheck for RestoreDrill {
    fn remediation(&self) -> String {
        let labels: Vec<String> = self.targets.iter().map(Target::label).collect();
        format!(
            "A backed-up database could not be downloaded or is corrupt, so restoring \
             this machine would lose that app's data ({}).\n\
             - Download errors: `rcrsync -v restore <dir> <subdir> --local-dir /tmp/drill`; \
             expired auth needs `rclone config reconnect <remote>:`.\n\
             - Corrupt or missing database: run that app's backup job now \
             (`systemctl start <name>-backup`), wait for it, then rerun this check.\n\
             - Live data is untouched; check it with `anix-state status`.",
            labels.join(", ")
        )
    }
    async fn check(&self) -> Result<()> {
        if self.targets.is_empty() {
            bail!("no targets configured");
        }
        if let Some(t) = self.targets.iter().find(|t| t.sqlite.is_empty()) {
            bail!("{} lists no sqlite files", t.label());
        }
        let mut failed = Vec::new();
        for target in &self.targets {
            let scratch = match &self.work_dir {
                Some(dir) => tempfile::tempdir_in(dir),
                None => tempfile::tempdir(),
            }
            .context("creating a scratch directory")?;
            if let Err(e) = self.drill(target, scratch.path()).await {
                failed.push(format!("{}: {e:#}", target.label()));
            }
        }
        if !failed.is_empty() {
            bail!("{}", failed.join("; "));
        }
        println!("{} restores verified", self.targets.len());
        Ok(())
    }
}
#[tokio::main]
async fn main() -> Result<()> {
    bit_rs::plugin::run::<RestoreDrill>().await
}
