//! Executable plugin ABI v2: one JSON configuration on stdin, logs on stdout,
//! exit 0 for pass, `WARNING_EXIT_CODE` for a warning and any other status for
//! failure. The daemon enforces the deadline. A plugin may explain a warning or
//! failure by writing plain text to the file named by `RESULT_FILE_ENV`; the
//! daemon reports it as the check's detail.
//! Invoked with `--remediation`, a plugin instead prints its suggestions for a
//! failing check (given the same configuration) and exits 0 without checking.
use anyhow::Result;
use async_trait::async_trait;
use serde::de::DeserializeOwned;

pub const REMEDIATION_FLAG: &str = "--remediation";
/// Distinct from 1 (an error returned from main) and 101 (a panic).
pub const WARNING_EXIT_CODE: i32 = 3;
pub const RESULT_FILE_ENV: &str = "BIT_RESULT_FILE";

/// Returned as the error of `BitCheck::check` to report a warning rather than a
/// failure: `return Err(Warning(text).into())`.
#[derive(Debug)]
pub struct Warning(pub String);
impl std::fmt::Display for Warning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Warning {}

/// Best effort: without a result the daemon still reports the exit status.
fn write_result(text: &str) {
    if let Some(path) = std::env::var_os(RESULT_FILE_ENV) {
        if let Err(e) = std::fs::write(path, text) {
            println!("cannot write the result file: {e}");
        }
    }
}

#[async_trait]
pub trait BitCheck: DeserializeOwned + Send + Sync {
    async fn check(&self) -> Result<()>;
    /// What an operator should try when this check fails, in plain text.
    fn remediation(&self) -> String;
}
pub async fn run<C: BitCheck>() -> Result<()> {
    let config: C = serde_json::from_reader(std::io::stdin())?;
    if std::env::args().nth(1).as_deref() == Some(REMEDIATION_FLAG) {
        print!("{}", config.remediation());
        return Ok(());
    }
    println!("check started");
    match config.check().await {
        Ok(()) => {
            println!("PASS");
            Ok(())
        }
        Err(e) => {
            write_result(&format!("{e:#}"));
            if e.is::<Warning>() {
                println!("WARN: {e:#}");
                std::process::exit(WARNING_EXIT_CODE);
            }
            println!("FAIL: {e:#}");
            Err(e)
        }
    }
}
