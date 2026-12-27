use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use bit_rs::ignore;
use bit_rs::plugin::{BitCheck, Warning};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Warns when a local directory and its cloud copy differ, naming the files on
/// each side. Only lists; it never transfers anything.
///
/// Files are compared as rclone's transfers compare them, by size and
/// modification time. Contents are hashed only when just the time differs, so
/// large unchanged files are not re-read on every run.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CloudSync {
    rclone: PathBuf,
    rclone_config: PathBuf,
    /// rclone path, e.g. `dropbox:secrets`.
    remote: String,
    local: PathBuf,
    /// rcrsync arguments naming this directory, e.g. `secrets` or `data 3D`.
    rcrsync_args: String,
    /// rclone `--exclude` patterns, as rcrsync applies them.
    #[serde(default)]
    excludes: Vec<String>,
    /// Machine-wide list of paths to leave out; see `bit_rs::ignore`. Unlike
    /// `excludes`, rcrsync still transfers these.
    ignore: Option<Ignore>,
    /// Entries shown per category. Longer lists are totalled by top-level folder.
    #[serde(default = "max_listed")]
    max_listed: usize,
    /// Tries before an unreachable remote is reported.
    #[serde(default = "attempts")]
    attempts: u32,
    #[serde(default = "retry_seconds")]
    retry_seconds: u64,
    /// Deadline for one listing.
    #[serde(default = "list_timeout_seconds")]
    list_timeout_seconds: u64,
    /// Cap on cloud requests per second; 0 leaves it to rclone. Box lists one
    /// folder per request and rejects bursts, which would also hit backups.
    #[serde(default)]
    tps_limit: f64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ignore {
    file: PathBuf,
    /// `local` relative to the home directory, as the list's paths are.
    local: PathBuf,
}
/// The ignored paths inside `local`, relative to it; `None` when all of it is
/// ignored.
fn ignored_below(paths: &[PathBuf], local: &Path) -> Option<Vec<String>> {
    if paths.iter().any(|p| local.starts_with(p)) {
        return None;
    }
    let below = paths.iter().filter_map(|p| p.strip_prefix(local).ok());
    Some(below.map(|p| p.to_string_lossy().into_owned()).collect())
}
/// Folders of the other machines' ignore lists, when the lists live inside
/// `local` as `<folder>/<machine>/<file>`. Each machine pushes only its own
/// folder and reads no other, so the rest are out of date by design.
struct OtherLists {
    folder: String,
    own: String,
}
impl OtherLists {
    fn new(file: &Path, local: &Path) -> Option<Self> {
        let relative = file.strip_prefix(local).ok()?.to_str()?;
        let [folder, machine, _] = relative.split('/').collect::<Vec<_>>()[..] else {
            return None;
        };
        Some(Self {
            folder: format!("{folder}/"),
            own: format!("{folder}/{machine}/"),
        })
    }
    fn contains(&self, path: &str) -> bool {
        path.starts_with(&self.folder) && !path.starts_with(&self.own)
    }
    /// Takes the other machines' files out of both listings and returns the
    /// machine folders that differ, which a bulk command would still transfer.
    fn take(&self, cloud: &mut Vec<File>, local: &mut Vec<File>) -> Vec<String> {
        let split = |files: &mut Vec<File>| -> HashMap<String, File> {
            files
                .extract_if(.., |f| self.contains(&f.path))
                .map(|f| (f.path.clone(), f))
                .collect()
        };
        let (cloud, local) = (split(cloud), split(local));
        let mut differing: Vec<String> = cloud
            .keys()
            .chain(local.keys())
            .filter(|path| match (cloud.get(*path), local.get(*path)) {
                (Some(c), Some(l)) => c.size != l.size || c.time() != l.time(),
                _ => true,
            })
            .map(|path| {
                path.rsplit_once('/')
                    .map_or(path.as_str(), |(dir, _)| dir)
                    .into()
            })
            .collect();
        differing.sort();
        differing.dedup();
        differing
    }
}
/// rclone filters for exactly `path`, whether it is a file or a directory.
fn exclude_path(path: &str) -> [String; 2] {
    let mut pattern = String::from("/");
    for c in path.chars() {
        if "\\*?[]{}".contains(c) {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    [
        format!("--exclude={pattern}"),
        format!("--exclude={pattern}/**"),
    ]
}
fn list_timeout_seconds() -> u64 {
    75
}
fn max_listed() -> usize {
    10
}
fn attempts() -> u32 {
    3
}
fn retry_seconds() -> u64 {
    20
}
/// rclone's exit status for a directory that does not exist.
const NOT_FOUND: i32 = 3;
/// Errors that retrying cannot fix: the remote needs reconfiguring.
const AUTH_ERRORS: [&str; 5] = [
    "invalid_grant",
    "invalid_access_token",
    "config reconnect",
    "empty token",
    "didn't find section in config",
];

/// Box answers this, blaming server load, when a refresh token is no longer
/// valid, so on its own it cannot be told from a real outage.
const REFRESH_REFUSED: &str = "temporarily_unavailable";
/// Box refresh tokens lapse after 60 days without use.
const REFRESH_TOKEN_DAYS: i64 = 60;

/// The date a remote's access token expired, from rclone's config. That is soon
/// after its last renewal: access tokens last hours at most.
fn token_expiry(config: &str, remote: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Token {
        expiry: String,
    }
    let header = format!("[{remote}]");
    let token = config
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != header)
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| line.split_once('='))
        .find_map(|(key, value)| (key.trim() == "token").then_some(value))?;
    let token: Token = serde_json::from_str(token).ok()?;
    token.expiry.get(..10).map(String::from)
}
/// Days from the Unix epoch to a `YYYY-MM-DD` date.
fn epoch_days(date: &str) -> Option<i64> {
    let mut parts = date.split('-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (parts.next()??, parts.next()??, parts.next()??);
    // Count years from March, so that a leap day comes last.
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let leap_days = year / 4 - year / 100 + year / 400;
    Some(year * 365 + leap_days + (month * 153 + 2) / 5 + day - 1 - 719_468)
}
/// Explains a refused token refresh when the login is old enough to have lapsed.
fn expired_login(error: &str, config: &str, remote: &str, today: i64) -> Option<String> {
    if !error.contains(REFRESH_REFUSED) {
        return None;
    }
    let expiry = token_expiry(config, remote)?;
    let age = today - epoch_days(&expiry)?;
    (age > REFRESH_TOKEN_DAYS).then(|| {
        format!(
            "the {remote} login has probably expired (last renewed around {expiry}, \
             {age} days ago): run `rclone config reconnect {remote}:`"
        )
    })
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct File {
    path: String,
    size: i64,
    mod_time: String,
    #[serde(default)]
    hashes: BTreeMap<String, String>,
}
impl File {
    /// UTC to the second, e.g. `2026-12-20T15:40:35`; rclone runs with TZ=UTC.
    fn time(&self) -> &str {
        self.mod_time.get(..19).unwrap_or(&self.mod_time)
    }
    fn date(&self) -> &str {
        self.mod_time.get(..10).unwrap_or(&self.mod_time)
    }
}

enum ListError {
    NotFound,
    Auth(String),
    Other(String),
}

/// Paths on each side, sorted, with dates where they help.
#[derive(Debug, Default, PartialEq)]
struct Drift {
    cloud_newer: Vec<String>,
    local_newer: Vec<String>,
    /// Contents differ although the times agree.
    undated: Vec<String>,
    cloud_only: Vec<String>,
    local_only: Vec<String>,
}

/// Pairs files by path, then by path ignoring case: Dropbox and Box do not
/// preserve or distinguish case the way the local filesystem does.
fn pair(cloud: Vec<File>, local: Vec<File>) -> (Vec<(File, File)>, Vec<File>, Vec<File>) {
    let mut by_path: HashMap<String, File> =
        local.into_iter().map(|f| (f.path.clone(), f)).collect();
    let (mut pairs, mut unmatched) = (Vec::new(), Vec::new());
    for c in cloud {
        match by_path.remove(&c.path) {
            Some(l) => pairs.push((c, l)),
            None => unmatched.push(c),
        }
    }
    let mut by_folded: HashMap<String, File> = by_path
        .into_values()
        .map(|f| (f.path.to_lowercase(), f))
        .collect();
    let mut cloud_only = Vec::new();
    for c in unmatched {
        match by_folded.remove(&c.path.to_lowercase()) {
            Some(l) => pairs.push((c, l)),
            None => cloud_only.push(c),
        }
    }
    (pairs, cloud_only, by_folded.into_values().collect())
}
/// Same size but a different time: only the contents can tell.
fn needs_hash(cloud: &File, local: &File) -> bool {
    cloud.size == local.size && cloud.time() != local.time()
}
/// `local_hashes` holds the files for which `needs_hash` was true.
fn same(cloud: &File, local: &File, local_hashes: &HashMap<String, File>) -> bool {
    // Google Docs have no size; rclone does not compare them either.
    if cloud.size < 0 {
        return true;
    }
    if cloud.size != local.size {
        return false;
    }
    if !needs_hash(cloud, local) {
        return true;
    }
    let hashes = local_hashes.get(&local.path).map(|f| &f.hashes);
    // Without a common hash, equal sizes are the best evidence available.
    cloud
        .hashes
        .iter()
        .find_map(|(kind, hash)| Some(hash == hashes?.get(kind)?))
        .unwrap_or(true)
}
fn classify(
    pairs: &[(File, File)],
    cloud_only: &[File],
    local_only: &[File],
    local_hashes: &HashMap<String, File>,
) -> Drift {
    let paths = |files: &[File]| files.iter().map(|f| f.path.clone()).collect();
    let mut drift = Drift {
        cloud_only: paths(cloud_only),
        local_only: paths(local_only),
        ..Default::default()
    };
    for (c, l) in pairs {
        if same(c, l, local_hashes) {
            continue;
        }
        let (list, newer, older) = match c.time().cmp(l.time()) {
            std::cmp::Ordering::Greater => (&mut drift.cloud_newer, c, l),
            std::cmp::Ordering::Less => (&mut drift.local_newer, l, c),
            std::cmp::Ordering::Equal => {
                drift.undated.push(l.path.clone());
                continue;
            }
        };
        list.push(format!("{} ({} vs {})", l.path, newer.date(), older.date()));
    }
    for list in [
        &mut drift.cloud_newer,
        &mut drift.local_newer,
        &mut drift.undated,
        &mut drift.cloud_only,
        &mut drift.local_only,
    ] {
        list.sort();
    }
    drift
}
impl Drift {
    fn count(&self) -> usize {
        self.cloud_newer.len()
            + self.local_newer.len()
            + self.undated.len()
            + self.cloud_only.len()
            + self.local_only.len()
    }
    /// The bulk command that loses nothing, if there is one. rcrsync does not
    /// know about `ignored` paths, so nothing is known to be safe with them.
    fn suggestion(&self, rcrsync_args: &str, ignored: &[String]) -> String {
        let cloud_ahead = !self.cloud_newer.is_empty() || !self.cloud_only.is_empty();
        let local_ahead = !self.local_newer.is_empty() || !self.local_only.is_empty();
        let (side, command) = match (cloud_ahead, local_ahead, self.undated.is_empty()) {
            (true, false, true) => ("cloud", "copy"),
            (false, true, true) => ("local", "override"),
            _ => {
                return "both sides changed: compare these files before any bulk rcrsync command"
                    .into()
            }
        };
        if ignored.is_empty() {
            return format!("{side} is ahead: rcrsync {command} {rcrsync_args}");
        }
        format!(
            "{side} is ahead, but rcrsync {command} {rcrsync_args} would also transfer ignored paths: {}",
            ignored.join(", ")
        )
    }
    fn report(
        &self,
        remote: &str,
        rcrsync_args: &str,
        ignored: &[String],
        max_listed: usize,
    ) -> String {
        let count = self.count();
        let mut lines = vec![format!(
            "{count} difference{} from {remote}",
            if count == 1 { "" } else { "s" }
        )];
        // First, so a long file list can never cut it off.
        lines.push(self.suggestion(rcrsync_args, ignored));
        for (label, files) in [
            ("cloud newer", &self.cloud_newer),
            ("local newer", &self.local_newer),
            ("contents differ", &self.undated),
            ("cloud only", &self.cloud_only),
            ("local only", &self.local_only),
        ] {
            if files.is_empty() {
                continue;
            }
            lines.push(format!(
                "{label} ({}): {}",
                files.len(),
                summarize(files, max_listed)
            ));
        }
        lines.join("\n")
    }
}

/// Every file if they fit, else file counts per top-level folder, largest first.
fn summarize(files: &[String], max_listed: usize) -> String {
    if files.len() <= max_listed {
        return files.join(", ");
    }
    let mut folders: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for file in files {
        let key = file.split_once('/').map_or(file.as_str(), |(top, _)| top);
        folders.entry(key).or_default().push(file);
    }
    let mut folders: Vec<_> = folders.into_iter().collect();
    folders.sort_by_key(|(_, files)| std::cmp::Reverse(files.len()));
    let mut shown: Vec<String> = folders
        .iter()
        .take(max_listed)
        .map(|(top, files)| match files[..] {
            [file] => file.to_string(),
            _ => format!("{top}/ ({})", files.len()),
        })
        .collect();
    let rest: usize = folders.iter().skip(max_listed).map(|(_, f)| f.len()).sum();
    if rest > 0 {
        shown.push(format!("and {rest} more"));
    }
    shown.join(", ")
}

impl CloudSync {
    /// The remote's name in rclone's config, e.g. `box` for `box:data`.
    fn remote_name(&self) -> &str {
        self.remote.split(':').next().unwrap_or(&self.remote)
    }
    /// See `expired_login`; `None` too when the config cannot be read.
    fn expired_login(&self, error: &str) -> Option<String> {
        let config = std::fs::read_to_string(&self.rclone_config).ok()?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        let today = i64::try_from(now.as_secs() / 86_400).ok()?;
        expired_login(error, &config, self.remote_name(), today)
    }
    async fn list(&self, path: &str, args: &[&str]) -> Result<Vec<File>, ListError> {
        let deadline = Duration::from_secs(self.list_timeout_seconds);
        let mut command = tokio::process::Command::new(&self.rclone);
        command
            .arg("--config")
            .arg(&self.rclone_config)
            .args(["lsjson", "-R", "--files-only", "--no-mimetype"])
            .args(["--retries", "1", "--low-level-retries", "3"])
            .args(["--contimeout", "10s", "--timeout", "30s"])
            .args(args)
            .arg(path)
            .env("TZ", "UTC")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let output = match tokio::time::timeout(deadline, command.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => return Err(ListError::Other(format!("cannot run rclone: {e}"))),
            Err(_) => {
                return Err(ListError::Other(format!(
                    "no answer within {} s",
                    deadline.as_secs()
                )))
            }
        };
        if output.status.success() {
            return serde_json::from_slice(&output.stdout)
                .map_err(|e| ListError::Other(format!("unexpected rclone output: {e}")));
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        println!("rclone lsjson {path}: {}\n{}", output.status, stderr.trim());
        let last = stderr.lines().last().unwrap_or("no error text");
        // Drop rclone's "<date> <time> LEVEL : " prefix.
        let last = match last.split_once(": ") {
            Some((_, text)) if last.starts_with(|c: char| c.is_ascii_digit()) => text,
            _ => last,
        }
        .to_string();
        if AUTH_ERRORS.iter().any(|e| stderr.contains(e)) {
            Err(ListError::Auth(last))
        } else if output.status.code() == Some(NOT_FOUND) {
            Err(ListError::NotFound)
        } else {
            Err(ListError::Other(last))
        }
    }
    async fn list_local(&self, args: &[&str]) -> Result<Vec<File>> {
        match self.list(&self.local.to_string_lossy(), args).await {
            Ok(files) => Ok(files),
            Err(ListError::NotFound) => bail!("{} does not exist", self.local.display()),
            Err(ListError::Auth(e) | ListError::Other(e)) => {
                bail!("cannot list {}: {e}", self.local.display())
            }
        }
    }
    async fn list_cloud(&self, args: &[&str]) -> Result<Vec<File>> {
        let mut attempt = 1;
        loop {
            match self.list(&self.remote, args).await {
                Ok(files) => return Ok(files),
                Err(ListError::NotFound) => bail!("{} does not exist", self.remote),
                Err(ListError::Auth(e)) => bail!("cannot log in to {}: {e}", self.remote),
                Err(ListError::Other(e)) if attempt >= self.attempts => {
                    // First, so a long error can never cut it off.
                    let hint = self.expired_login(&e).map(|hint| hint + "\n");
                    return Err(Warning(format!(
                        "{}could not compare with {} after {attempt} tries: {e}",
                        hint.unwrap_or_default(),
                        self.remote
                    ))
                    .into());
                }
                Err(ListError::Other(_)) => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_secs(self.retry_seconds)).await;
                }
            }
        }
    }
    /// Local files whose contents must be compared, with their hashes.
    async fn hash_local(&self, pairs: &[(File, File)]) -> Result<HashMap<String, File>> {
        let unsure: Vec<_> = pairs.iter().filter(|(c, l)| needs_hash(c, l)).collect();
        let Some(kind) = unsure.iter().find_map(|(c, _)| c.hashes.keys().next()) else {
            return Ok(HashMap::new());
        };
        let mut names = tempfile::NamedTempFile::new().context("creating a file list")?;
        for (_, l) in &unsure {
            writeln!(names, "{}", l.path)?;
        }
        names.flush()?;
        let list = names.path().to_string_lossy();
        let args = ["--hash", "--hash-type", kind, "--files-from-raw", &list];
        let files = self.list_local(&args).await?;
        Ok(files.into_iter().map(|f| (f.path.clone(), f)).collect())
    }
}

#[async_trait]
impl BitCheck for CloudSync {
    fn remediation(&self) -> String {
        let (args, remote) = (&self.rcrsync_args, &self.remote);
        format!(
            "{} and {remote} differ, or could not be compared.\n\
             - Cloud ahead: `rcrsync copy {args}` (cloud to local; overwrites differing local files).\n\
             - Local ahead: `rcrsync override {args}` (local to cloud; overwrites differing cloud files).\n\
             - Both changed: settle each listed file first; either command would discard one side's edits.\n\
             - \"Cloud only\" may also mean you deleted the local copy: `copy` brings it back.\n\
             - Meant to differ: add the path to the ignore list in RCRSync UI.\n\
             - Cannot log in: `rclone config reconnect {}:`.\n\
             Recheck now with `bitctl run <this check> --wait`.",
            self.local.display(),
            self.remote_name(),
        )
    }
    async fn check(&self) -> Result<()> {
        if self.attempts == 0 {
            bail!("attempts must be positive");
        }
        if !self.local.is_dir() {
            bail!("{} does not exist", self.local.display());
        }
        let mut ignored = match &self.ignore {
            Some(ignore) => match ignored_below(&ignore::read(&ignore.file)?, &ignore.local) {
                Some(ignored) => ignored,
                None => {
                    println!("{} is on the ignore list", self.local.display());
                    return Ok(());
                }
            },
            None => Vec::new(),
        };
        let excludes: Vec<String> = self
            .excludes
            .iter()
            .map(|p| format!("--exclude={p}"))
            .chain(ignored.iter().flat_map(|p| exclude_path(p)))
            .collect();
        let local_args: Vec<&str> = excludes.iter().map(String::as_str).collect();
        let tps_limit = self.tps_limit.to_string();
        let mut cloud_args = local_args.clone();
        cloud_args.push("--hash");
        if self.tps_limit > 0.0 {
            cloud_args.extend(["--tpslimit", &tps_limit]);
        }
        let mut cloud = self.list_cloud(&cloud_args).await?;
        let mut local = self.list_local(&local_args).await?;
        let others = self.ignore.as_ref();
        if let Some(others) = others.and_then(|i| OtherLists::new(&i.file, &self.local)) {
            ignored.extend(others.take(&mut cloud, &mut local));
        }
        let (pairs, cloud_only, local_only) = pair(cloud, local);
        let hashes = self.hash_local(&pairs).await?;
        let drift = classify(&pairs, &cloud_only, &local_only, &hashes);
        if drift.count() > 0 {
            let report = drift.report(&self.remote, &self.rcrsync_args, &ignored, self.max_listed);
            return Err(Warning(report).into());
        }
        println!("{} files match {}", pairs.len(), self.remote);
        Ok(())
    }
}
#[tokio::main]
async fn main() -> Result<()> {
    bit_rs::plugin::run::<CloudSync>().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, size: i64, day: u32, hash: &str) -> File {
        File {
            path: path.into(),
            size,
            mod_time: format!("2026-12-{day:02}T10:00:00.000000000Z"),
            hashes: match hash {
                "" => BTreeMap::new(),
                h => BTreeMap::from([("sha1".into(), h.into())]),
            },
        }
    }
    fn drift(cloud: Vec<File>, local: Vec<File>) -> Drift {
        let hashes = local.iter().map(|f| (f.path.clone(), f.clone())).collect();
        let (pairs, cloud_only, local_only) = pair(cloud, local);
        classify(&pairs, &cloud_only, &local_only, &hashes)
    }

    #[test]
    fn epoch_days_counts_leap_years() {
        assert_eq!(epoch_days("1970-01-01"), Some(0));
        assert_eq!(epoch_days("2000-02-29"), Some(11_016));
        assert_eq!(epoch_days("2000-03-01"), Some(11_017));
        assert_eq!(epoch_days("2026-12-27"), Some(20_814));
        assert_eq!(epoch_days("soon"), None);
    }

    #[test]
    fn old_login_explains_a_refused_refresh() {
        let config = r#"
[dropbox]
type = dropbox
token = {"access_token":"SECRET","expiry":"2026-12-27T17:34:17.1Z"}

[box]
type = box
token = {"access_token":"SECRET","refresh_token":"SECRET","expiry":"2026-07-23T19:11:13.1-07:00"}

[bare]
type = box
"#;
        let error = r#"couldn't fetch token: oauth2: "temporarily_unavailable" "overloading""#;
        let today = epoch_days("2026-12-27").unwrap();
        assert_eq!(
            expired_login(error, config, "box", today).unwrap(),
            "the box login has probably expired (last renewed around 2026-07-23, \
             157 days ago): run `rclone config reconnect box:`"
        );
        // Within the refresh token's life, believe the error.
        let recent = epoch_days("2026-09-21").unwrap();
        assert_eq!(expired_login(error, config, "box", recent), None);
        assert!(expired_login(error, config, "box", recent + 1).is_some());
        assert_eq!(expired_login(error, config, "dropbox", today), None);
        // No token, no such remote, or an unrelated error.
        assert_eq!(expired_login(error, config, "bare", today), None);
        assert_eq!(expired_login(error, config, "gone", today), None);
        assert_eq!(expired_login("no such host", config, "box", today), None);
    }

    #[test]
    fn matching_files_are_not_drift() {
        let cloud = vec![
            file("same", 5, 1, "x"),
            file("touched", 5, 1, "x"),
            file("no-hash", 5, 1, ""),
            file("Case.txt", 5, 1, "x"),
            file("doc.docx", -1, 1, ""),
        ];
        let local = vec![
            file("same", 5, 1, ""),
            file("touched", 5, 9, "x"),
            file("no-hash", 5, 9, "y"),
            file("case.txt", 5, 1, ""),
            file("doc.docx", 900, 2, "z"),
        ];
        assert_eq!(drift(cloud, local), Drift::default());
    }

    #[test]
    fn drift_is_sorted_by_side() {
        let d = drift(
            vec![
                file("b", 5, 20, "x"),
                file("a", 6, 20, "x"),
                file("old", 5, 1, "x"),
                file("odd", 5, 1, "x"),
                file("new", 5, 1, "x"),
            ],
            vec![
                file("b", 5, 15, "y"),
                file("a", 5, 15, "x"),
                file("old", 5, 2, "y"),
                file("odd", 6, 1, "x"),
                file("mine", 5, 1, "x"),
            ],
        );
        assert_eq!(
            d.cloud_newer,
            [
                "a (2026-12-20 vs 2026-12-15)",
                "b (2026-12-20 vs 2026-12-15)"
            ]
        );
        assert_eq!(d.local_newer, ["old (2026-12-02 vs 2026-12-01)"]);
        assert_eq!(d.undated, ["odd"]);
        assert_eq!(
            (&d.cloud_only[..], &d.local_only[..]),
            (&["new".into()][..], &["mine".into()][..])
        );
        assert!(d
            .suggestion("secrets", &[])
            .starts_with("both sides changed"));
    }

    #[test]
    fn suggests_only_commands_that_lose_nothing() {
        let list = || vec!["f".to_string()];
        let cloud = Drift {
            cloud_newer: list(),
            cloud_only: list(),
            ..Default::default()
        };
        assert_eq!(
            cloud.suggestion("data 3D", &[]),
            "cloud is ahead: rcrsync copy data 3D"
        );
        let local = Drift {
            local_only: list(),
            ..Default::default()
        };
        assert_eq!(
            local.suggestion("configs", &[]),
            "local is ahead: rcrsync override configs"
        );
        // copy would overwrite the newer local file, override the reverse.
        let mixed = Drift {
            cloud_only: list(),
            local_newer: list(),
            ..Default::default()
        };
        assert!(mixed.suggestion("x", &[]).starts_with("both"));
        let undated = Drift {
            undated: list(),
            ..Default::default()
        };
        assert!(undated.suggestion("x", &[]).starts_with("both"));
    }

    #[test]
    fn suggestion_names_ignored_paths_it_would_overwrite() {
        let d = Drift {
            cloud_only: vec!["f".into()],
            ..Default::default()
        };
        assert_eq!(
            d.suggestion("secrets", &["google".into()]),
            "cloud is ahead, but rcrsync copy secrets would also transfer ignored paths: google"
        );
    }

    #[test]
    fn ignored_paths_are_taken_relative_to_the_directory() {
        let list = ["secrets/google", "secrets-old", "data/ui", "comfyui"].map(PathBuf::from);
        let below = |local: &str| ignored_below(&list, Path::new(local));
        assert_eq!(below("secrets"), Some(vec!["google".into()]));
        assert_eq!(below("configs"), Some(vec![]));
        assert_eq!(below("data/ui"), None);
        assert_eq!(below("data/ui/x"), None);
        assert_eq!(
            exclude_path("a [1]/*"),
            [r"--exclude=/a \[1\]/\*", r"--exclude=/a \[1\]/\*/**"]
        );
    }

    #[test]
    fn other_machines_lists_are_left_out() {
        let new = |file: &str| OtherLists::new(Path::new(file), Path::new("/h/configs"));
        assert!(new("/h/elsewhere/dell/ignore.txt").is_none());
        assert!(new("/h/configs/ignore.txt").is_none());
        let others = new("/h/configs/lists/dell/ignore.txt").unwrap();
        let mut cloud = vec![
            file("a", 5, 1, ""),
            file("lists/dell/ignore.txt", 5, 1, ""),
            file("lists/ats/ignore.txt", 5, 9, ""),
            file("lists/orin/ignore.txt", 5, 1, ""),
            file("lists-old/x", 5, 1, ""),
        ];
        let mut local = vec![
            file("lists/ats/ignore.txt", 5, 1, ""),
            file("lists/orin/ignore.txt", 5, 1, ""),
            file("lists/gone/ignore.txt", 5, 1, ""),
        ];
        assert_eq!(
            others.take(&mut cloud, &mut local),
            ["lists/ats", "lists/gone"]
        );
        let paths: Vec<_> = cloud.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["a", "lists/dell/ignore.txt", "lists-old/x"]);
        assert!(local.is_empty());
    }

    #[test]
    fn long_lists_are_totalled_by_folder() {
        let files: Vec<String> = ["a/1", "b/1", "b/2", "b/c/3", "d/1", "d/2", "loose"]
            .map(String::from)
            .to_vec();
        assert_eq!(summarize(&files, 7), files.join(", "));
        assert_eq!(summarize(&files, 3), "b/ (3), d/ (2), a/1, and 1 more");
    }

    #[test]
    fn long_lists_are_counted() {
        let d = Drift {
            cloud_only: (0..5).map(|i| format!("f{i}")).collect(),
            ..Default::default()
        };
        assert_eq!(
            d.report("box:x", "x", &[], 2),
            "5 differences from box:x\ncloud is ahead: rcrsync copy x\ncloud only (5): f0, f1, and 3 more"
        );
    }
}
