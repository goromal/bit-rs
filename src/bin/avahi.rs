use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use bit_rs::plugin::BitCheck;
use serde::Deserialize;

/// Fails when avahi-daemon is down, when it serves this machine under a name
/// other than `hostname`, or when `hostname` does not resolve through it.
/// Avahi renames the host (`<name>-2.local`, `-3`, ...) when it sees a
/// conflicting record while probing, most often its own stale announcement
/// after an address change (boot, or IPv6 temporary-address rotation while
/// running); it never switches back by itself, so mDNS peers (Nexus included)
/// list the machine under the new name. Also fails when the daemon's resident
/// memory exceeds `max_rss_mb`: a long-running avahi-daemon has been seen to
/// bloat (52 MB instead of ~4 MB after a month), pinning its single-threaded
/// event loop so every request crawls and this check times out instead of
/// saying why.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Avahi {
    hostname: String,
    #[serde(default = "systemctl")]
    systemctl: String,
    #[serde(default = "busctl")]
    busctl: String,
    #[serde(default = "avahi_resolve_host_name")]
    avahi_resolve_host_name: String,
    #[serde(default = "max_rss_mb")]
    max_rss_mb: u64,
    #[serde(default = "proc_dir")]
    proc_dir: String,
}
fn systemctl() -> String {
    "systemctl".into()
}
fn busctl() -> String {
    "busctl".into()
}
fn avahi_resolve_host_name() -> String {
    "avahi-resolve-host-name".into()
}
fn max_rss_mb() -> u64 {
    24
}
fn proc_dir() -> String {
    "/proc".into()
}

/// A resolve request can queue behind a burst of other mDNS work (e.g. a
/// Nexus discovery browse); give each attempt a bounded share of the deadline.
const RESOLVE_ATTEMPTS: u32 = 2;
const RESOLVE_ATTEMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

/// Parses `VmRSS:   52832 kB` from /proc/<pid>/status, in kB.
fn parse_rss_kb(status: &str) -> Result<u64> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.trim().strip_suffix("kB"))
        .and_then(|v| v.trim().parse().ok())
        .context("no VmRSS in process status")
}

/// Parses `busctl call ... GetHostNameFqdn` output: `s "name.local"`.
fn parse_fqdn(text: &str) -> Result<String> {
    text.trim()
        .strip_prefix("s \"")
        .and_then(|s| s.strip_suffix('"'))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .with_context(|| format!("unexpected GetHostNameFqdn reply {:?}", text.trim()))
}

#[async_trait]
impl BitCheck for Avahi {
    fn remediation(&self) -> String {
        format!(
            "Avahi could not serve {host}.\n\
             - `systemctl status avahi-daemon`; restart it if inactive.\n\
             - Renamed (e.g. -2.local): Avahi saw a name conflict, usually its own stale \
             record after an address change (boot or IPv6 address rotation). \
             `sudo avahi-set-host-name {short}` re-probes the name without a restart \
             (avahi-hostname-heal.timer does this automatically); if it renames again, \
             another LAN device claims {host} (`journalctl -u avahi-daemon | grep conflict`). \
             Then forget the stale entry in Nexus.\n\
             - Bloated (resident memory over {max} MB) or slow: \
             `sudo systemctl restart avahi-daemon` (normal is ~4 MB).\n\
             - `{resolve} -4 {host}` should print this machine's IP.\n\
             - Ensure the firewall allows mDNS (UDP 5353).",
            host = self.hostname,
            short = self.hostname.trim_end_matches(".local"),
            resolve = self.avahi_resolve_host_name,
            max = self.max_rss_mb,
        )
    }
    async fn check(&self) -> Result<()> {
        ensure!(
            self.hostname.ends_with(".local") && !self.hostname.starts_with('-'),
            "hostname must be an mDNS .local name"
        );
        let active = tokio::process::Command::new(&self.systemctl)
            .args(["is-active", "--quiet", "avahi-daemon.service"])
            .kill_on_drop(true)
            .status()
            .await
            .with_context(|| format!("running {}", self.systemctl))?;
        ensure!(active.success(), "avahi-daemon is not active");
        self.check_memory().await?;
        let output = tokio::process::Command::new(&self.busctl)
            .args([
                "--system",
                "call",
                "org.freedesktop.Avahi",
                "/",
                "org.freedesktop.Avahi.Server",
                "GetHostNameFqdn",
            ])
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| format!("running {}", self.busctl))?;
        if !output.status.success() {
            bail!(
                "querying Avahi's host name failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let served = parse_fqdn(&String::from_utf8_lossy(&output.stdout))?;
        ensure!(
            served.eq_ignore_ascii_case(&self.hostname),
            "Avahi serves this machine as {served}, not {} (mDNS host name conflict)",
            self.hostname
        );
        self.resolve().await?;
        println!("Avahi serves and resolves {served}");
        Ok(())
    }
}
impl Avahi {
    async fn check_memory(&self) -> Result<()> {
        let output = tokio::process::Command::new(&self.systemctl)
            .args([
                "show",
                "--property=MainPID",
                "--value",
                "avahi-daemon.service",
            ])
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| format!("running {}", self.systemctl))?;
        ensure!(output.status.success(), "cannot read avahi-daemon's PID");
        let pid: u32 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .context("unexpected avahi-daemon MainPID")?;
        ensure!(pid != 0, "avahi-daemon has no main process");
        let path = format!("{}/{pid}/status", self.proc_dir);
        let status = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("reading {path}"))?;
        let rss_mb = parse_rss_kb(&status)? / 1024;
        ensure!(
            rss_mb <= self.max_rss_mb,
            "avahi-daemon uses {rss_mb} MB of memory (limit {} MB); it is likely \
             bloated and slow, restart it",
            self.max_rss_mb
        );
        Ok(())
    }
    async fn resolve(&self) -> Result<()> {
        for attempt in 1..=RESOLVE_ATTEMPTS {
            let run = tokio::process::Command::new(&self.avahi_resolve_host_name)
                .args(["-4", &self.hostname])
                .kill_on_drop(true)
                .status();
            match tokio::time::timeout(RESOLVE_ATTEMPT_TIMEOUT, run).await {
                Ok(status) => {
                    let status = status
                        .with_context(|| format!("running {}", self.avahi_resolve_host_name))?;
                    ensure!(
                        status.success(),
                        "Avahi could not resolve {}",
                        self.hostname
                    );
                    return Ok(());
                }
                Err(_) => println!("resolving {} timed out (attempt {attempt})", self.hostname),
            }
        }
        bail!(
            "Avahi did not resolve {} within {} attempts of {} ms",
            self.hostname,
            RESOLVE_ATTEMPTS,
            RESOLVE_ATTEMPT_TIMEOUT.as_millis()
        )
    }
}
#[tokio::main]
async fn main() -> Result<()> {
    bit_rs::plugin::run::<Avahi>().await
}

#[cfg(test)]
mod tests {
    use super::{parse_fqdn, parse_rss_kb};

    #[test]
    fn parses_proc_status_rss() {
        let status = "Name:\tavahi-daemon\nVmHWM:\t   52848 kB\nVmRSS:\t   52832 kB\n";
        assert_eq!(parse_rss_kb(status).unwrap(), 52832);
        assert!(parse_rss_kb("Name:\tx\n").is_err());
    }

    #[test]
    fn parses_busctl_string_reply() {
        assert_eq!(parse_fqdn("s \"box-3.local\"\n").unwrap(), "box-3.local");
        assert!(parse_fqdn("s \"\"").is_err());
        assert!(parse_fqdn("garbage").is_err());
    }
}
