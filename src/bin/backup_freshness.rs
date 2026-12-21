use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use bit_rs::plugin::BitCheck;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Fails when a cloud directory has had no successful rcrsync transfer within
/// `max_age_hours`, judged from rcrsync's history file (one JSON object per
/// attempted transfer). Scheduled backups report success to systemd however
/// the transfer ends, so this is where a failing backup becomes visible.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BackupFreshness {
    history_file: PathBuf,
    #[serde(default = "max_age_hours")]
    max_age_hours: f64,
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
}
fn max_age_hours() -> f64 {
    36.0
}

impl Target {
    fn label(&self) -> String {
        if self.subdir.is_empty() {
            self.dir.clone()
        } else {
            format!("{}/{}", self.dir, self.subdir)
        }
    }
}

#[derive(Default)]
struct Seen {
    last_ok: Option<u64>,
    failures_since: u32,
}

/// Latest success per (dir, subdir) and the failures recorded after it.
/// Unparsable lines (e.g. interleaved concurrent appends) are skipped.
fn scan(history: &str) -> (HashMap<(String, String), Seen>, usize) {
    let mut seen: HashMap<(String, String), Seen> = HashMap::new();
    let mut skipped = 0;
    for line in history.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            skipped += 1;
            continue;
        };
        let (Some(ts), Some(dir), Some(ok)) =
            (v["ts"].as_u64(), v["dir"].as_str(), v["ok"].as_bool())
        else {
            skipped += 1;
            continue;
        };
        let subdir = v["subdir"].as_str().unwrap_or("").to_string();
        let entry = seen.entry((dir.to_string(), subdir)).or_default();
        if ok {
            if entry.last_ok.is_none_or(|t| ts >= t) {
                entry.last_ok = Some(ts);
                entry.failures_since = 0;
            }
        } else if entry.last_ok.is_none_or(|t| ts > t) {
            entry.failures_since += 1;
        }
    }
    (seen, skipped)
}

#[async_trait]
impl BitCheck for BackupFreshness {
    fn remediation(&self) -> String {
        format!(
            "A cloud directory has gone more than {}h without a successful transfer.\n\
             - See why: `journalctl -u orchestratord --since -2d | grep 'ended with an error'`.\n\
             - Rerun one by hand with rclone's output: `rcrsync -v override <dir> [subdir]`.\n\
             - Full remote (storage_limit_exceeded): `rclone about box:`; see the cloud_quota check.\n\
             - Expired auth: `rclone config reconnect <remote>:`.\n\
             History: {}",
            self.max_age_hours,
            self.history_file.display()
        )
    }
    async fn check(&self) -> Result<()> {
        if self.targets.is_empty() {
            bail!("no targets configured");
        }
        if self.max_age_hours <= 0.0 {
            bail!("max_age_hours must be positive");
        }
        let history = std::fs::read_to_string(&self.history_file)
            .with_context(|| format!("reading {}", self.history_file.display()))?;
        let (seen, skipped) = scan(&history);
        if skipped > 0 {
            println!("skipped {skipped} unparsable history lines");
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let max_age = (self.max_age_hours * 3600.0) as u64;
        let mut stale = Vec::new();
        for target in &self.targets {
            let key = (target.dir.clone(), target.subdir.clone());
            let s = seen.get(&key);
            let failures = s.map_or(0, |s| s.failures_since);
            match s.and_then(|s| s.last_ok) {
                Some(t) if now.saturating_sub(t) <= max_age => {
                    println!(
                        "{}: last success {:.1}h ago",
                        target.label(),
                        now.saturating_sub(t) as f64 / 3600.0
                    )
                }
                Some(t) => stale.push(format!(
                    "{} last succeeded {:.1} days ago ({failures} failures since)",
                    target.label(),
                    now.saturating_sub(t) as f64 / 86400.0
                )),
                None => stale.push(format!(
                    "{} has no recorded success ({failures} failures)",
                    target.label()
                )),
            }
        }
        if !stale.is_empty() {
            bail!("{}", stale.join("; "));
        }
        println!("{} backups fresh", self.targets.len());
        Ok(())
    }
}
#[tokio::main]
async fn main() -> Result<()> {
    bit_rs::plugin::run::<BackupFreshness>().await
}
