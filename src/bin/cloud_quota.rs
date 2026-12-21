use anyhow::{bail, Result};
use async_trait::async_trait;
use bit_rs::plugin::BitCheck;
use serde::Deserialize;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Fails when a cloud remote is nearly full, judged from the usage files
/// rcrsync writes after each transfer:
/// `{"ts": <unix s>, "remote": "box", "about": <rclone about --json>}`.
/// Reading rcrsync's snapshot keeps this check offline; running rclone here
/// could refresh a single-use OAuth token that the read-only home cannot save.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CloudQuota {
    files: Vec<PathBuf>,
    #[serde(default = "max_used_percent")]
    max_used_percent: f64,
    /// Older snapshots fail: rcrsync has stopped reporting for that remote.
    #[serde(default = "max_age_hours")]
    max_age_hours: f64,
}
fn max_used_percent() -> f64 {
    90.0
}
fn max_age_hours() -> f64 {
    72.0
}

#[derive(Deserialize)]
struct Snapshot {
    ts: u64,
    remote: String,
    about: About,
}
#[derive(Deserialize)]
struct About {
    total: Option<f64>,
    used: Option<f64>,
}

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

#[async_trait]
impl BitCheck for CloudQuota {
    fn remediation(&self) -> String {
        format!(
            "A cloud remote is above {}% of its quota, or rcrsync has not reported its usage within {}h.\n\
             - Current usage: `rclone about <remote>:`.\n\
             - Free space: remove large or stale folders. Box counts trash against the quota, so empty it too.\n\
             - Uploads fail outright at 100% (storage_limit_exceeded), and so do backups.\n\
             - A stale report means no rcrsync transfer succeeded in reaching the remote; see backup_freshness.\n\
             Usage files: {}",
            self.max_used_percent,
            self.max_age_hours,
            self.files.iter().map(|f| f.display().to_string()).collect::<Vec<_>>().join(", ")
        )
    }
    async fn check(&self) -> Result<()> {
        if self.files.is_empty() {
            bail!("no usage files configured");
        }
        if self.max_used_percent <= 0.0 || self.max_used_percent > 100.0 {
            bail!("max_used_percent must be in (0, 100]");
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let max_age = (self.max_age_hours * 3600.0) as u64;
        let mut problems = Vec::new();
        for file in &self.files {
            let text = match std::fs::read_to_string(file) {
                Ok(t) => t,
                Err(e) => {
                    problems.push(format!("{}: {e}", file.display()));
                    continue;
                }
            };
            let snap: Snapshot = match serde_json::from_str(&text) {
                Ok(s) => s,
                Err(e) => {
                    problems.push(format!("{}: unreadable usage file: {e}", file.display()));
                    continue;
                }
            };
            let age = now.saturating_sub(snap.ts);
            if age > max_age {
                problems.push(format!(
                    "{}: usage last reported {:.1} days ago",
                    snap.remote,
                    age as f64 / 86400.0
                ));
                continue;
            }
            match (snap.about.used, snap.about.total) {
                (Some(used), Some(total)) if total > 0.0 => {
                    let percent = 100.0 * used / total;
                    let line = format!(
                        "{}: {:.2} of {:.2} GiB used ({percent:.0}%)",
                        snap.remote,
                        used / GIB,
                        total / GIB
                    );
                    if percent > self.max_used_percent {
                        problems.push(line);
                    } else {
                        println!("{line}");
                    }
                }
                _ => println!("{}: no quota reported", snap.remote),
            }
        }
        if !problems.is_empty() {
            bail!("{}", problems.join("; "));
        }
        Ok(())
    }
}
#[tokio::main]
async fn main() -> Result<()> {
    bit_rs::plugin::run::<CloudQuota>().await
}
