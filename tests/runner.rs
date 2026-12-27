mod common;
use bit_rs::{
    config::{CheckConfig, Config, Kind},
    daemon::Service,
    plugin::RESULT_FILE_ENV,
    proto::State,
};
use std::time::Duration;
use tokio::sync::watch;

fn check(dir: &std::path::Path, name: &str, body: &str, timeout_ms: u64) -> CheckConfig {
    let path = dir.join(name);
    common::write_script(&path, body);
    CheckConfig {
        name: name.into(),
        command: path,
        kind: Kind::Regression,
        rate_hz: None,
        timeout_ms,
        exclusive: false,
        fail_after: 1,
        config: serde_json::json!({}),
    }
}
async fn settled(service: &Service) -> Vec<bit_rs::proto::Check> {
    tokio::time::timeout(Duration::from_secs(5), service.drain())
        .await
        .unwrap();
    service.snapshot().await
}
#[tokio::test]
async fn parallel_outcomes_and_atomic_rejection() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        statsd: None,
        checks: vec![
            check(dir.path(), "pass", "sleep 0.2; exit 0", 2000),
            check(dir.path(), "fail", "exit 7", 2000),
            check(dir.path(), "timeout", "sleep 20", 100),
        ],
    };
    config.validate().unwrap();
    let (_stop, rx) = watch::channel(false);
    let service = Service::new(config, rx);
    assert!(service
        .launch(vec!["pass".into(), "missing".into()])
        .await
        .is_err());
    assert!(service
        .launch(vec!["pass".into(), "pass".into()])
        .await
        .is_err());
    assert!(service
        .snapshot()
        .await
        .iter()
        .all(|c| c.state == State::Idle as i32));
    let started = service.launch(vec![]).await.unwrap();
    assert_eq!(started.len(), 3);
    assert!(started
        .iter()
        .all(|c| c.running && c.state == State::Idle as i32));
    assert!(service.launch(vec!["pass".into()]).await.is_err());
    let finished = settled(&service).await;
    assert_eq!(
        finished
            .iter()
            .map(|c| (c.name.as_str(), c.state))
            .collect::<Vec<_>>(),
        vec![
            ("fail", State::Failed as i32),
            ("pass", State::Passed as i32),
            ("timeout", State::TimedOut as i32)
        ]
    );
    assert!(finished
        .iter()
        .all(|c| c.finished_unix_ms >= c.started_unix_ms
            && c.run_id == 1
            && !c.running
            && c.progress.is_empty()));
}
#[tokio::test]
async fn rerun_keeps_last_result_until_it_finishes() {
    let dir = tempfile::tempdir().unwrap();
    // Passes on the first run, fails on the second (slowly).
    let marker = dir.path().join("ran");
    let body = format!(
        "if [ -e '{0}' ]; then sleep 0.3; exit 1; fi; touch '{0}'",
        marker.display()
    );
    let (_stop, rx) = watch::channel(false);
    let service = Service::new(
        Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            statsd: None,
            checks: vec![check(dir.path(), "flip", &body, 2000)],
        },
        rx,
    );
    service.launch(vec![]).await.unwrap();
    let first = settled(&service).await.pop().unwrap();
    assert_eq!(first.state, State::Passed as i32);
    service.launch(vec![]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mid = service.snapshot().await.pop().unwrap();
    assert!(mid.running);
    assert_eq!(mid.run_id, 2);
    assert_eq!(mid.progress, "running; see journalctl -u bitd");
    // Sampled mid-run, the check still reports the last finished result.
    assert_eq!(
        (mid.state, mid.detail.as_str(), mid.finished_unix_ms),
        (State::Passed as i32, "passed", first.finished_unix_ms)
    );
    let second = settled(&service).await.pop().unwrap();
    assert_eq!(second.state, State::Failed as i32);
    assert!(!second.running && second.progress.is_empty());
    assert!(second.finished_unix_ms >= second.started_unix_ms);
}
#[tokio::test]
async fn exclusive_regressions_run_alone_and_health_keeps_going() {
    let dir = tempfile::tempdir().unwrap();
    // Each regression records its start and end; overlaps show up as an
    // exclusive check's interval intersecting another's.
    let log = dir.path().join("log");
    let body = |tag: &str| {
        format!(
            "echo start {tag} >> '{0}'; sleep 0.3; echo end {tag} >> '{0}'",
            log.display()
        )
    };
    let mut a = check(dir.path(), "a_exclusive", &body("a"), 2000);
    a.exclusive = true;
    let mut b = check(dir.path(), "b_exclusive", &body("b"), 2000);
    b.exclusive = true;
    let c = check(dir.path(), "c_shared", &body("c"), 2000);
    let d = check(dir.path(), "d_shared", &body("d"), 2000);
    let mut health = check(dir.path(), "health", "exit 0", 1000);
    health.kind = Kind::Health;
    health.rate_hz = Some(0.001);
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        statsd: None,
        checks: vec![a, b, c, d, health],
    };
    config.validate().unwrap();
    let (_stop, rx) = watch::channel(false);
    let service = Service::new(config, rx);
    let started = service.launch(vec![]).await.unwrap();
    assert_eq!(started.len(), 4);
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Health is never held back by an exclusive regression.
    service.launch(vec!["health".into()]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let health = service.snapshot().await.pop().unwrap();
    assert_eq!(health.state, State::Passed as i32);
    let finished = settled(&service).await;
    assert!(finished.iter().all(|c| c.state == State::Passed as i32));
    let log = std::fs::read_to_string(&log).unwrap();
    let events: Vec<&str> = log.lines().collect();
    assert_eq!(events.len(), 8);
    let mut running = Vec::new();
    for event in events {
        let (what, tag) = event.split_once(' ').unwrap();
        if what == "start" {
            let exclusive = ["a", "b"].contains(&tag);
            assert!(
                running.is_empty()
                    || (!exclusive && !running.iter().any(|t| ["a", "b"].contains(t))),
                "{tag} started while {running:?} ran"
            );
            running.push(tag);
        } else {
            running.retain(|t| *t != tag);
        }
    }
    // Queued time does not count against the timeout or the reported start.
    assert!(finished
        .iter()
        .all(|c| c.finished_unix_ms - c.started_unix_ms < 1000));
}
#[tokio::test]
async fn shutdown_fails_queued_regressions() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = check(dir.path(), "a", "sleep 5", 10000);
    a.exclusive = true;
    let b = check(dir.path(), "b", "exit 0", 1000);
    let (stop, rx) = watch::channel(false);
    let service = Service::new(
        Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            statsd: None,
            checks: vec![a, b],
        },
        rx,
    );
    service.launch(vec!["a".into()]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    service.launch(vec!["b".into()]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let queued = service.snapshot().await;
    assert!(queued[1].running);
    assert_eq!(queued[1].state, State::Idle as i32);
    assert!(
        queued[1].progress.starts_with("queued"),
        "{}",
        queued[1].progress
    );
    stop.send(true).unwrap();
    let finished = settled(&service).await;
    assert!(finished.iter().all(|c| c.state == State::Failed as i32));
    assert!(finished.iter().all(|c| c.detail == "daemon stopped"));
}
#[tokio::test]
async fn health_schedule_never_overlaps_and_regressions_stay_idle() {
    let dir = tempfile::tempdir().unwrap();
    let mut health = check(dir.path(), "health", "sleep 0.1", 1000);
    health.kind = Kind::Health;
    health.rate_hz = Some(50.0);
    let (stop, rx) = watch::channel(false);
    let service = Service::new(
        Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            statsd: None,
            checks: vec![health, check(dir.path(), "regression", "exit 0", 1000)],
        },
        rx,
    );
    service.start_health().await;
    tokio::time::sleep(Duration::from_millis(350)).await;
    let checks = service.snapshot().await;
    assert!((2..=4).contains(&checks[0].run_id));
    assert_eq!(checks[1].run_id, 0);
    stop.send(true).unwrap();
    settled(&service).await;
    assert!(service.launch(vec![]).await.is_err());
}
#[tokio::test]
async fn scheduled_misses_report_only_after_fail_after_in_a_row() {
    let dir = tempfile::tempdir().unwrap();
    // Runs 1 and 3 pass; 2, 4, 5, ... fail.
    let count = dir.path().join("count");
    let body = format!(
        "n=$(( $(cat '{0}' 2>/dev/null || echo 0) + 1 )); echo $n > '{0}'; \
         [ $n -eq 1 ] || [ $n -eq 3 ]",
        count.display()
    );
    let mut health = check(dir.path(), "flaky", &body, 1000);
    health.kind = Kind::Health;
    health.rate_hz = Some(10.0);
    health.fail_after = 2;
    let (stop, rx) = watch::channel(false);
    let service = Service::new(
        Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            statsd: None,
            checks: vec![health],
        },
        rx,
    );
    service.start_health().await;
    // The state each finished run left visible, by run ID.
    let mut seen = std::collections::BTreeMap::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !seen.contains_key(&5) {
            let c = service.snapshot().await.pop().unwrap();
            if !c.running && c.run_id > 0 {
                seen.insert(c.run_id, c.state);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    stop.send(true).unwrap();
    settled(&service).await;
    let passed = State::Passed as i32;
    assert_eq!(
        (seen[&1], seen[&2], seen[&3], seen[&4], seen[&5]),
        (passed, passed, passed, passed, State::Failed as i32)
    );
    // An explicit run reports its own result immediately.
    let (_stop, rx) = watch::channel(false);
    let mut health = check(dir.path(), "broken", "exit 1", 1000);
    health.kind = Kind::Health;
    health.rate_hz = Some(0.001);
    health.fail_after = 5;
    let service = Service::new(
        Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            statsd: None,
            checks: vec![health],
        },
        rx,
    );
    service.launch(vec!["broken".into()]).await.unwrap();
    assert_eq!(
        settled(&service).await.pop().unwrap().state,
        State::Failed as i32
    );
}
#[tokio::test]
async fn shutdown_and_timeout_kill_helpers() {
    for shutdown in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("orphan");
        let body = format!("(sleep 0.4; touch '{}') &\nwait", marker.display());
        let (stop, rx) = watch::channel(false);
        let service = Service::new(
            Config {
                listen: "127.0.0.1:0".parse().unwrap(),
                statsd: None,
                checks: vec![check(
                    dir.path(),
                    "child",
                    &body,
                    if shutdown { 5000 } else { 100 },
                )],
            },
            rx,
        );
        service.launch(vec![]).await.unwrap();
        if shutdown {
            tokio::time::sleep(Duration::from_millis(50)).await;
            stop.send(true).unwrap();
        }
        settled(&service).await;
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert!(!marker.exists(), "plugin helper outlived its process group");
    }
}
#[test]
fn reject_invalid_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        statsd: None,
        checks: vec![check(dir.path(), "test", "exit 0", 1000)],
    };
    config.validate().unwrap();
    config.listen = "0.0.0.0:40041".parse().unwrap();
    assert!(config.validate().is_err());
    config.listen = "127.0.0.1:0".parse().unwrap();
    config.checks[0].kind = Kind::Health;
    assert!(config.validate().is_err());
    for rate in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        config.checks[0].rate_hz = Some(rate);
        assert!(config.validate().is_err());
    }
    config.checks[0].rate_hz = Some(0.2);
    config.validate().unwrap();
    config.checks[0].exclusive = true;
    assert!(
        config.validate().is_err(),
        "health checks cannot be exclusive"
    );
    config.checks[0].exclusive = false;
    config.checks[0].fail_after = 0;
    assert!(config.validate().is_err());
    config.checks[0].fail_after = 3;
    config.validate().unwrap();
    config.checks[0].kind = Kind::Regression;
    config.checks[0].rate_hz = None;
    assert!(
        config.validate().is_err(),
        "regressions cannot tolerate misses"
    );
    config.checks[0].fail_after = 1;
    config.validate().unwrap();
    config.checks.push(config.checks[0].clone());
    assert!(config.validate().is_err());
}
#[tokio::test]
async fn remediation_is_queried_without_running_checks() {
    let dir = tempfile::tempdir().unwrap();
    let ran = dir.path().join("ran");
    let ran = ran.display();
    let mut answers = check(
        dir.path(),
        "answers",
        &format!("[ \"$1\" = --remediation ] || {{ touch {ran}; exit 1; }}\ncat >/dev/null\nprintf '  Restart it.\\n'"),
        1000,
    );
    answers.config = serde_json::json!({"hint": 1});
    let broken = check(dir.path(), "broken", "exit 4", 1000);
    let silent = check(dir.path(), "silent", "cat >/dev/null", 1000);
    let (_stop, rx) = watch::channel(false);
    let service = Service::new(
        Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            statsd: None,
            checks: vec![answers, broken, silent],
        },
        rx,
    );
    service.load_remediation().await;
    let checks = service.snapshot().await;
    let text = |name: &str| {
        checks
            .iter()
            .find(|c| c.name == name)
            .unwrap()
            .remediation
            .clone()
    };
    assert_eq!(text("answers"), "Restart it.");
    assert_eq!(text("broken"), "");
    assert_eq!(text("silent"), "");
    assert!(checks
        .iter()
        .all(|c| c.state == State::Idle as i32 && c.run_id == 0));
    assert!(!dir.path().join("ran").exists());
}
#[tokio::test]
async fn warnings_and_details_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let long = format!("cat >/dev/null; printf '%05000d' 0 > \"${RESULT_FILE_ENV}\"; exit 1");
    let mut warns = check(
        dir.path(),
        "warns",
        &format!("cat >/dev/null; printf 'two files\\nbehind\\n' > \"${RESULT_FILE_ENV}\"; exit 3"),
        2000,
    );
    // A warning is a finished check, so fail_after never holds it back.
    warns.kind = Kind::Health;
    warns.rate_hz = Some(0.001);
    warns.fail_after = 5;
    let (stop, rx) = watch::channel(false);
    let service = Service::new(
        Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            statsd: None,
            checks: vec![
                check(dir.path(), "fails", "cat >/dev/null; exit 7", 2000),
                check(dir.path(), "long", &long, 2000),
                warns,
            ],
        },
        rx,
    );
    // Gauges: health checks only, and only once they have a result.
    let statsd = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    service.launch(vec![]).await.unwrap();
    service.start_health().await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while service
            .snapshot()
            .await
            .iter()
            .any(|c| c.finished_unix_ms == 0)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    service.start_statsd(statsd.local_addr().unwrap());
    let mut buffer = [0; 256];
    let size = tokio::time::timeout(Duration::from_secs(5), statsd.recv(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buffer[..size], b"bitd_check_state:1|g|#check:warns");
    stop.send(true).unwrap();
    let checks = settled(&service).await;
    assert_eq!(checks[0].state, State::Failed as i32);
    assert_eq!(checks[0].detail, "exit status: 7; see journalctl -u bitd");
    assert_eq!(checks[1].state, State::Failed as i32);
    assert_eq!(checks[1].detail.chars().count(), 4097);
    assert_eq!(checks[2].state, State::Warning as i32);
    assert_eq!(checks[2].detail, "two files\nbehind");
}
