mod common;
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
    Router,
};
use serde_json::{json, Value};
use std::{
    io::Cursor,
    process::Stdio,
    sync::{Arc, Mutex},
};
use tokio::io::AsyncWriteExt;

#[derive(Clone)]
struct Mock {
    mode: &'static str,
    requests: Arc<Mutex<Vec<String>>>,
}
async fn endpoint(
    State(mock): State<Mock>,
    Path(path): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    mock.requests.lock().unwrap().push(path.clone());
    if path == "204" {
        return StatusCode::NO_CONTENT.into_response();
    }
    if path == "portal" {
        return "login page".into_response();
    }
    if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer test-token") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let id = "0123456789abcdef0123456789abcdef";
    let value = match path.as_str() {
        "api/queue/status" => {
            let uploaded = mock
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r == "api/queue/add");
            if !uploaded {
                json!({"active":mock.mode == "busy", "current":null, "jobs":[], "results":[]})
            } else if mock.mode == "timeout" {
                json!({"results":[{"id":"another-job", "status":"success"}]})
            } else {
                json!({"results":[{"id":id, "status":if mock.mode == "failed" {"failed"} else {"success"}, "error":"mock failure"}]})
            }
        }
        "api/upload-image" => {
            assert!(body.windows(8).any(|w| w == b"\x89PNG\r\n\x1a\n"));
            json!({"value":"input-fixture.png"})
        }
        "api/queue/add" => {
            let data: Value = serde_json::from_slice(&body).unwrap();
            if data["workflow"] == "imgedit2" {
                assert_eq!(data["image"], "input-fixture.png");
            } else {
                assert_eq!(data["workflow"], "imggen-quantized");
                assert_eq!(
                    (data["width"].as_u64(), data["height"].as_u64()),
                    (Some(130), Some(130))
                );
            }
            json!({"id":id})
        }
        "api/queue/start" | "api/queue/cancel" => json!({"ok":true}),
        "api/video/status" => {
            let requests = mock.requests.lock().unwrap();
            let analyzed = requests.iter().any(|r| r == "api/video/analyze");
            let exported = requests.iter().any(|r| r == "api/video/export");
            if !analyzed {
                json!({"state": if mock.mode == "v-review" {"review"} else {"done"}})
            } else if mock.mode == "v-timeout" {
                json!({"state":"analyzing"})
            } else if mock.mode == "v-error" {
                json!({"state":"error", "error":"vision model unavailable"})
            } else if !exported {
                let segments = if mock.mode == "v-miss" {
                    json!([{"start":2.5, "end":3.0}])
                } else {
                    json!([{"start":4.0, "end":5.0}, {"start":8.0, "end":10.0}])
                };
                json!({"state":"review", "calls_done":10, "avg_call_s":5.9, "segments":segments})
            } else {
                json!({"state":"done", "output":"video/bitd-cozy-video.mp4"})
            }
        }
        "api/video/analyze" => {
            if mock.mode == "v-busy" {
                return (StatusCode::CONFLICT, axum::Json(json!({"error":"busy"}))).into_response();
            }
            let data: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(data["fresh"], true);
            assert_eq!(data["remote_video"]["host"], "");
            assert!(data["remote_video"]["path"]
                .as_str()
                .unwrap()
                .ends_with("clip.mp4"));
            assert_eq!(
                (data["stride"].as_f64(), data["precision"].as_f64()),
                (Some(2.0), Some(1.0))
            );
            assert_eq!(data["prompt"], "dolphins");
            json!({"ok":true})
        }
        "api/video/export" => {
            let data: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(data["keep"], json!([false, true]));
            assert_eq!(data["basename"], "bitd-cozy-video");
            json!({"ok":true})
        }
        "api/video/cancel" => json!({"ok":true}),
        "api/queue/image" => {
            if mock.mode == "invalid" {
                return "not an image".into_response();
            }
            // Edited result: grey 2x upscale (as an edit model may resize),
            // with a red block unless the mode tests a missing marking.
            let (w, h) = if mock.mode == "aspect" {
                (128, 96)
            } else {
                (128, 128)
            };
            let image = image::RgbImage::from_fn(w, h, |x, y| {
                if mock.mode != "nored" && (16..64).contains(&x) && (16..64).contains(&y) {
                    image::Rgb([230, 20, 25])
                } else {
                    image::Rgb([120, 120, 120])
                }
            });
            let mut bytes = Cursor::new(Vec::new());
            image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
            return bytes.into_inner().into_response();
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    axum::Json(value).into_response()
}
async fn server(mode: &'static str) -> (String, Mock, tokio::task::JoinHandle<()>) {
    let mock = Mock {
        mode,
        requests: Arc::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/*path", any(endpoint))
        .with_state(mock.clone());
    let handle = tokio::spawn(async {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{address}"), mock, handle)
}
async fn plugin(binary: &str, config: Value) -> std::process::Output {
    let mut child = tokio::process::Command::new(binary)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(config.to_string().as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), child.wait_with_output())
        .await
        .unwrap()
        .unwrap()
}
#[tokio::test]
async fn internet_success_fallback_captive_portal_and_bad_config() {
    let (url, _, server) = server("success").await;
    let binary = env!("CARGO_BIN_EXE_bit-check-internet");
    assert!(plugin(
        binary,
        json!({"urls":[format!("{url}/portal"), format!("{url}/204")]})
    )
    .await
    .status
    .success());
    assert!(!plugin(binary, json!({"urls":[format!("{url}/portal")]}))
        .await
        .status
        .success());
    assert!(!plugin(binary, json!({"unknown":true}))
        .await
        .status
        .success());
    server.abort();
}
#[tokio::test]
async fn cozy_video_checks_segments_export_and_cleans_up() {
    for mode in [
        "success",
        "v-review",
        "v-busy",
        "v-miss",
        "v-timeout",
        "v-error",
        "v-short",
        "v-readonly",
    ] {
        let (url, mock, server) = server(mode).await;
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "test-token\n").unwrap();
        let clip = dir.path().join("clip.mp4");
        std::fs::write(&clip, b"fixture").unwrap();
        let expect = dir.path().join("expect.json");
        std::fs::write(
            &expect,
            json!({"prompt":"dolphins","stride":2,"precision":1,
                   "match":{"start":7.5,"end":10.0,"tolerance":1.5},
                   "negatives":[[0.0,2.0],[10.75,13.8]]})
            .to_string(),
        )
        .unwrap();
        let out_dir = dir.path().join("out");
        let exported = out_dir.join("video/bitd-cozy-video.mp4");
        std::fs::create_dir_all(exported.parent().unwrap()).unwrap();
        std::fs::write(&exported, b"mp4").unwrap();
        // As under bitd's ProtectSystem=strict without a writable path.
        let set_mode = |m| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                exported.parent().unwrap(),
                std::fs::Permissions::from_mode(m),
            )
            .unwrap()
        };
        if mode == "v-readonly" {
            set_mode(0o555);
        }
        let duration = if mode == "v-short" { "1.0" } else { "2.1" };
        let ffprobe = script(
            dir.path(),
            "ffprobe",
            &format!(
                "[ \"$7\" = '{}' ] || exit 3\necho '{{\"format\":{{\"duration\":\"{duration}\"}},\
                 \"streams\":[{{\"codec_type\":\"video\"}},{{\"codec_type\":\"audio\"}}]}}'",
                exported.display()
            ),
        );
        let output = plugin(
            env!("CARGO_BIN_EXE_bit-check-cozy-video"),
            json!({"url":url,"token_file":token,"video":clip,"expect_file":expect,
                   "ffprobe_command":ffprobe,"output_dir":out_dir,"max_seconds":1}),
        )
        .await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.success(),
            mode == "success",
            "{mode}: {stderr}"
        );
        let requests = mock.requests.lock().unwrap();
        let has = |p: &str| requests.iter().any(|r| r == p);
        match mode {
            // Someone's unexported work: look, touch nothing.
            "v-review" => {
                assert_eq!(requests.as_slice(), ["api/video/status"]);
                assert!(stderr.contains("awaiting review"), "{stderr}");
            }
            "v-busy" => assert!(stderr.contains("busy"), "{stderr}"),
            "v-miss" => assert!(stderr.contains("no segment within 1.5 s"), "{stderr}"),
            "v-timeout" => {
                assert!(has("api/video/cancel"), "{mode}");
                assert!(stderr.contains("analysis did not finish"), "{stderr}");
            }
            "v-error" => assert!(stderr.contains("vision model unavailable"), "{stderr}"),
            "v-short" => assert!(stderr.contains("export is 1.00 s"), "{stderr}"),
            "v-readonly" => {
                set_mode(0o755);
                assert!(stderr.contains("could not remove the export"), "{stderr}");
            }
            _ => {}
        }
        let exports = ["success", "v-short", "v-readonly"].contains(&mode);
        assert_eq!(has("api/video/export"), exports, "{mode}");
        // The check deletes only what its own export wrote.
        assert_eq!(
            exported.exists(),
            !exports || mode == "v-readonly",
            "{mode}"
        );
        assert!(!has("api/video/cancel") || mode == "v-timeout", "{mode}");
        server.abort();
    }
}
/// Fake anixpkgs `png`: checks the `<seed>-<w>-<h>.random <out>` call and
/// writes a 64x64 noise fixture.
fn fake_png(dir: &std::path::Path) -> std::path::PathBuf {
    let mut state = 0x2545_f491u32;
    let noise = image::RgbImage::from_fn(64, 64, |_, _| {
        let mut px = [0u8; 3];
        for c in &mut px {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *c = (state >> 24) as u8;
        }
        image::Rgb(px)
    });
    let fixture = dir.join("noise.png");
    noise.save(&fixture).unwrap();
    script(
        dir,
        "png",
        &format!(
            "[ \"$1\" = seed7-64-64.random ] || exit 3\nexec cp {} \"$2\"",
            fixture.display()
        ),
    )
}
/// Executable script with `body`, for fake external tools.
fn script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    common::write_script(&path, body);
    path
}
/// Fake ComfyUI restart: appends its arguments to `<dir>/restarts`.
fn fake_restart(dir: &std::path::Path) -> (Value, std::path::PathBuf) {
    let log = dir.join("restarts");
    let path = script(
        dir,
        "restart",
        &format!("echo \"$@\" >> '{}'", log.display()),
    );
    (json!([path, "restart", "comfyui.service"]), log)
}
fn restarts(log: &std::path::Path) -> String {
    std::fs::read_to_string(log).unwrap_or_default()
}
#[tokio::test]
async fn cozy_tracks_result_validates_image_and_cleans_up_only_its_job() {
    for mode in [
        "success", "busy", "failed", "invalid", "timeout", "nored", "aspect",
    ] {
        let (url, mock, server) = server(mode).await;
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "test-token\n").unwrap();
        let png = fake_png(dir.path());
        let (restart, log) = fake_restart(dir.path());
        let output = plugin(
            env!("CARGO_BIN_EXE_bit-check-cozy-imgedit2"),
            json!({"url":url,"token_file":token,"max_seconds":1,"png_command":png,
                   "seed":"seed7","width":64,"height":64,"restart_command":restart}),
        )
        .await;
        // Every submitted job ends with exactly one restart; a busy queue
        // means someone else's job, which must not be disturbed.
        let expected = if mode == "busy" {
            ""
        } else {
            "restart comfyui.service\n"
        };
        assert_eq!(restarts(&log), expected, "{mode}");
        assert_eq!(
            output.status.success(),
            mode == "success",
            "{mode}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let requests = mock.requests.lock().unwrap();
        if mode == "busy" {
            assert_eq!(requests.as_slice(), ["api/queue/status"]);
        }
        // Jobs that never yielded a usable result are cancelled; a finished
        // job whose output fails validation has nothing left to cancel.
        let cancelled = requests.contains(&"api/queue/cancel".to_string());
        assert_eq!(
            cancelled,
            ["failed", "invalid", "timeout"].contains(&mode),
            "{mode}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        if mode == "nored" {
            assert!(stderr.contains("no clear red markings"), "{stderr}");
        }
        if mode == "aspect" {
            assert!(stderr.contains("aspect ratio"), "{stderr}");
        }
        if mode == "timeout" {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("no output within 1 seconds"), "{stderr}");
            assert!(!requests.iter().any(|r| r == "api/queue/image"));
        }
        assert!(!requests
            .iter()
            .any(|r| r.contains("clear") || r.contains("stop")));
        server.abort();
    }
}
#[tokio::test]
async fn cozy_fails_before_queueing_when_png_fails() {
    let (url, mock, server) = server("success").await;
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "test-token\n").unwrap();
    let png = fake_png(dir.path());
    let (restart, log) = fake_restart(dir.path());
    let output = plugin(
        env!("CARGO_BIN_EXE_bit-check-cozy-imgedit2"),
        json!({"url":url,"token_file":token,"png_command":png,"seed":"other",
               "width":64,"height":64,"restart_command":restart}),
    )
    .await;
    assert!(!output.status.success());
    assert_eq!(restarts(&log), "");
    assert_eq!(
        mock.requests.lock().unwrap().as_slice(),
        ["api/queue/status"]
    );
    server.abort();
}
#[tokio::test]
async fn cozy_imggen_checks_size_content_and_deadline() {
    for mode in ["success", "aspect", "nored", "timeout", "failed", "busy"] {
        let (url, mock, server) = server(mode).await;
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "test-token\n").unwrap();
        let (restart, log) = fake_restart(dir.path());
        let output = plugin(
            env!("CARGO_BIN_EXE_bit-check-cozy-imggen-quantized"),
            json!({"url":url,"token_file":token,"max_seconds":1,"width":130,"height":130,
                   "restart_command":restart}),
        )
        .await;
        let expected = if mode == "busy" {
            ""
        } else {
            "restart comfyui.service\n"
        };
        assert_eq!(restarts(&log), expected, "{mode}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.success(),
            mode == "success",
            "{mode}: {stderr}"
        );
        let requests = mock.requests.lock().unwrap();
        match mode {
            "aspect" => assert!(stderr.contains("times a whole factor"), "{stderr}"),
            "nored" => assert!(stderr.contains("blank"), "{stderr}"),
            "timeout" => {
                assert!(stderr.contains("no output within 1 seconds"), "{stderr}");
                assert!(requests.contains(&"api/queue/cancel".to_string()));
            }
            "busy" => assert_eq!(requests.as_slice(), ["api/queue/status"]),
            _ => {}
        }
        assert!(!requests.iter().any(|r| r.contains("upload")));
        server.abort();
    }
}
#[tokio::test]
async fn cozy_fails_when_comfyui_restart_fails_but_reports_job_errors_first() {
    for (mode, restart, expected) in [
        ("success", "exit 1", "ComfyUI restart failed"),
        ("failed", "exit 1", "Cozy job failed"),
        ("success", "exit 0", ""),
    ] {
        let (url, _mock, server) = server(mode).await;
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "test-token\n").unwrap();
        let restart = script(dir.path(), "restart", restart);
        let output = plugin(
            env!("CARGO_BIN_EXE_bit-check-cozy-imggen-quantized"),
            json!({"url":url,"token_file":token,"max_seconds":1,"width":130,"height":130,
                   "restart_command":[restart]}),
        )
        .await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), expected.is_empty(), "{stderr}");
        assert!(stderr.contains(expected), "{stderr}");
        server.abort();
    }
}
/// MAVLink v2 HEARTBEAT from `system_id` with `autopilot`, CRC included.
fn heartbeat(system_id: u8, autopilot: u8) -> Vec<u8> {
    let mut frame = vec![
        0xfd, 9, 0, 0, 0, system_id, 1, 0, 0, 0, 0, 0, 0, 0, 2, autopilot, 0x51, 3, 3,
    ];
    let mut crc: u16 = 0xffff;
    for &b in frame[1..].iter().chain(std::iter::once(&50u8)) {
        let mut tmp = b ^ (crc & 0xff) as u8;
        tmp ^= tmp << 4;
        crc = (crc >> 8) ^ (u16::from(tmp) << 8) ^ (u16::from(tmp) << 3) ^ (u16::from(tmp) >> 4);
    }
    frame.extend_from_slice(&crc.to_le_bytes());
    frame
}
/// A one-connection MAVLink TCP endpoint that streams `frames` in small chunks.
async fn mavlink_server(frames: Vec<u8>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            for chunk in frames.chunks(7) {
                if stream.write_all(chunk).await.is_err() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            // Hold the connection open like a quiet router.
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        }
    });
    (address, handle)
}
#[tokio::test]
async fn ardupilot_needs_an_autopilot_heartbeat() {
    let binary = env!("CARGO_BIN_EXE_bit-check-ardupilot");
    let mut gcs_then_copter = heartbeat(255, 8);
    gcs_then_copter.extend(heartbeat(1, 3));
    for (frames, system_id, passes) in [
        (gcs_then_copter.clone(), json!(1), true),
        (gcs_then_copter, json!(2), false),
        (heartbeat(255, 8), json!(null), false),
        (vec![], json!(null), false),
    ] {
        let (address, server) = mavlink_server(frames).await;
        let output = plugin(
            binary,
            json!({"address":address,"max_seconds":0.5,"system_id":system_id}),
        )
        .await;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.success(), passes, "{stdout}");
        if !passes {
            assert!(stdout.contains("no autopilot heartbeat"), "{stdout}");
        }
        server.abort();
    }
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = closed.local_addr().unwrap().to_string();
    drop(closed);
    let output = plugin(binary, json!({"address":address})).await;
    assert!(!output.status.success());
    assert!(!plugin(binary, json!({"address":"x:1","max_seconds":0}))
        .await
        .status
        .success());
}
/// Fake `ros2`: `topic echo --once --no-daemon ... <topic> [type]` behaves per topic.
fn fake_ros2(dir: &std::path::Path) -> std::path::PathBuf {
    script(
        dir,
        "ros2",
        r#"[ "$1 $2 $3 $4" = "topic echo --once --no-daemon" ] || exit 9
[ -n "$ROS_HOME" ] && [ -n "$ROS_LOG_DIR" ] || exit 8
for topic; do :; done
case "$*" in
  */ap/time*) echo "sec: 1"; echo "nanosec: 2" ;;
  */silent*) exec sleep 30 ;;
  */empty*) exit 0 ;;
  *) echo "WARNING: topic [$topic] does not appear to be published yet"; exit 1 ;;
esac"#,
    )
}
#[tokio::test]
async fn ros2_topics_need_a_message_on_every_topic() {
    let dir = tempfile::tempdir().unwrap();
    let ros2 = fake_ros2(dir.path());
    let binary = env!("CARGO_BIN_EXE_bit-check-ros2-topics");
    let topic = |name: &str| json!({"name":name, "type":"builtin_interfaces/msg/Time"});
    for (topics, expected) in [
        (json!([topic("/ap/time")]), ""),
        (json!([{"name":"/ap/time"}, topic("/ap/time")]), ""),
        (
            json!([topic("/ap/time"), topic("/silent")]),
            "no message on /silent within 0.5 s",
        ),
        (json!([topic("/empty")]), "exited without a message"),
        (
            json!([{"name":"/missing"}]),
            "does not appear to be published",
        ),
        (json!([]), "topics must not be empty"),
        (json!([{"name":"no_slash"}]), "invalid topic name"),
    ] {
        let started = std::time::Instant::now();
        let output = plugin(
            binary,
            json!({"ros2":ros2,"topics":topics,"max_seconds":0.5}),
        )
        .await;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.success(), expected.is_empty(), "{stdout}");
        assert!(stdout.contains(expected), "{stdout}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
}
fn fake_nvidia_smi(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    script(
        dir,
        "nvidia-smi",
        &format!(
            "[ \"$1\" = --query-gpu=index,enforced.power.limit,power.default_limit,name ] || exit 3\n{body}"
        ),
    )
}
#[tokio::test]
async fn nvidia_power_flags_capped_gpus() {
    let cases = [
        ("echo '0, 30.00, 30.00, RTX 500'", 0, ""),
        ("echo '0, 20.00, 30.00, RTX 500'", 0, ""),
        (
            "echo '0, 6.00, 30.00, RTX 500'",
            3,
            "capped at 6.00 W of 30.00 W",
        ),
        (
            "echo '0, [N/A], [N/A], A'; echo '1, 6.00, 30.00, B'",
            3,
            "GPU 1 (B) capped",
        ),
        ("echo '0, [N/A], [N/A], RTX 500'", 1, "no GPU reported"),
        ("echo 'garbage'", 1, "unexpected nvidia-smi row"),
        (
            "echo 'no devices' >&2; exit 9",
            1,
            "nvidia-smi failed: no devices",
        ),
    ];
    for (body, code, message) in cases {
        let dir = tempfile::tempdir().unwrap();
        let smi = fake_nvidia_smi(dir.path(), body);
        let output = plugin(
            env!("CARGO_BIN_EXE_bit-check-nvidia-power"),
            json!({"nvidia_smi":smi}),
        )
        .await;
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(code), "{body}: {text}");
        assert!(text.contains(message), "{body}: {text}");
    }
    let output = plugin(
        env!("CARGO_BIN_EXE_bit-check-nvidia-power"),
        json!({"nvidia_smi":"/nonexistent/nvidia-smi"}),
    )
    .await;
    assert!(!output.status.success());
    for config in [json!({"bogus":1}), json!({"min_fraction":0.0})] {
        let output = plugin(env!("CARGO_BIN_EXE_bit-check-nvidia-power"), config).await;
        assert!(!output.status.success());
    }
}
#[tokio::test]
async fn avahi_flags_inactive_daemon_renamed_host_and_unresolvable_name() {
    let get_fqdn =
        "--system call org.freedesktop.Avahi / org.freedesktop.Avahi.Server GetHostNameFqdn";
    let healthy = "VmRSS:\t    3956 kB\n";
    let cases = [
        (
            "exit 0",
            healthy,
            "echo 's \"box.local\"'",
            "exit 0",
            true,
            "serves and resolves box.local",
        ),
        (
            "exit 0",
            healthy,
            "echo 's \"BOX.local\"'",
            "exit 0",
            true,
            "serves and resolves BOX.local",
        ),
        (
            "exit 3",
            healthy,
            "exit 0",
            "exit 0",
            false,
            "avahi-daemon is not active",
        ),
        (
            "exit 0",
            "VmRSS:\t   52832 kB\n",
            "echo 's \"box.local\"'",
            "exit 0",
            false,
            "avahi-daemon uses 51 MB of memory (limit 24 MB)",
        ),
        (
            "exit 0",
            "Name:\tavahi-daemon\n",
            "echo 's \"box.local\"'",
            "exit 0",
            false,
            "no VmRSS",
        ),
        (
            "exit 0",
            healthy,
            "echo 's \"box-3.local\"'",
            "exit 0",
            false,
            "Avahi serves this machine as box-3.local, not box.local",
        ),
        (
            "exit 0",
            healthy,
            "echo 'no bus' >&2; exit 1",
            "exit 0",
            false,
            "host name failed: no bus",
        ),
        (
            "exit 0",
            healthy,
            "echo nonsense",
            "exit 0",
            false,
            "unexpected GetHostNameFqdn reply",
        ),
        (
            "exit 0",
            healthy,
            "echo 's \"box.local\"'",
            "exit 2",
            false,
            "could not resolve box.local",
        ),
        (
            "exit 0",
            healthy,
            "echo 's \"box.local\"'",
            "exec sleep 5",
            false,
            "did not resolve box.local within 2 attempts of 1500 ms",
        ),
    ];
    for (active, status, busctl, resolve, pass, message) in cases {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("proc/42")).unwrap();
        std::fs::write(dir.path().join("proc/42/status"), status).unwrap();
        let config = json!({
            "hostname": "box.local",
            "systemctl": script(dir.path(), "systemctl", &format!(
                "case \"$*\" in\n\
                 'is-active --quiet avahi-daemon.service') {active} ;;\n\
                 'show --property=MainPID --value avahi-daemon.service') echo 42 ;;\n\
                 *) exit 9 ;;\nesac")),
            "busctl": script(dir.path(), "busctl",
                &format!("[ \"$*\" = '{get_fqdn}' ] || exit 9\n{busctl}")),
            "avahi_resolve_host_name": script(dir.path(), "resolve",
                &format!("[ \"$*\" = '-4 box.local' ] || exit 9\n{resolve}")),
            "proc_dir": dir.path().join("proc"),
        });
        let output = plugin(env!("CARGO_BIN_EXE_bit-check-avahi"), config).await;
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.success(), pass, "{message}: {text}");
        assert!(text.contains(message), "{message}: {text}");
    }
    for config in [
        json!({"hostname":"box"}),
        json!({"hostname":"box.local","bogus":1}),
        json!({}),
    ] {
        let output = plugin(env!("CARGO_BIN_EXE_bit-check-avahi"), config).await;
        assert!(!output.status.success());
    }
}
fn fake_systemctl(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    script(
        dir,
        "systemctl",
        &format!(
            "[ \"$1 $2 $3\" = '--user show --property=LoadState,ActiveState,SubState,Result' ] || exit 3\n\
             [ \"$DBUS_SESSION_BUS_ADDRESS\" = \"unix:path=$XDG_RUNTIME_DIR/bus\" ] || exit 4\n{body}"
        ),
    )
}
#[tokio::test]
async fn user_units_flags_failed_missing_and_unrun_units() {
    let ok = "LoadState=loaded\nActiveState=active\nSubState=exited\nResult=success\n";
    let failed = "LoadState=loaded\nActiveState=failed\nSubState=failed\nResult=exit-code\n";
    let missing = "LoadState=not-found\nActiveState=inactive\nSubState=dead\nResult=success\n";
    let cases = [
        (
            format!("printf '{ok}\\n{ok}'"),
            true,
            "b.service: loaded active/exited",
        ),
        (
            format!("printf '{ok}\\n{failed}'"),
            false,
            "b.service failed (result: exit-code)",
        ),
        (
            format!("printf '{missing}\\n{ok}'"),
            false,
            "a.service is not-found",
        ),
        (format!("printf '{ok}'"), false, "expected 2 unit blocks"),
        (
            "echo 'bus gone' >&2; exit 1".into(),
            false,
            "systemctl --user show failed: bus gone",
        ),
    ];
    for (body, pass, message) in cases {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bus"), "").unwrap();
        let systemctl = fake_systemctl(dir.path(), &body);
        let output = plugin(
            env!("CARGO_BIN_EXE_bit-check-user-units"),
            json!({"units":["a.service","b.service"],"systemctl":systemctl,"runtime_dir":dir.path()}),
        )
        .await;
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.success(), pass, "{body}: {text}");
        assert!(text.contains(message), "{body}: {text}");
    }
    // No user bus: the user manager is not running, so the check is skipped.
    let dir = tempfile::tempdir().unwrap();
    let output = plugin(
        env!("CARGO_BIN_EXE_bit-check-user-units"),
        json!({"units":["a.service"],"systemctl":"/nonexistent","runtime_dir":dir.path()}),
    )
    .await;
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("skipped"));
    for config in [
        json!({"units":[]}),
        json!({"units":["-H"]}),
        json!({"units":["a"],"bogus":1}),
        json!({}),
    ] {
        let output = plugin(env!("CARGO_BIN_EXE_bit-check-user-units"), config).await;
        assert!(!output.status.success());
    }
}
fn fake_system_systemctl(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    script(
        dir,
        "systemctl",
        &format!(
            "[ \"$*\" = 'show --property=Id,ActiveState,SubState,Result,NRestarts,InactiveExitTimestampMonotonic -- *' ] || exit 3\n{body}"
        ),
    )
}
#[tokio::test]
async fn systemd_units_flags_failed_and_crash_looping_units() {
    let ok = "Id=ok.service\nActiveState=active\nSubState=running\nResult=success\nNRestarts=0\nInactiveExitTimestampMonotonic=5\n";
    let mount = "Id=-.mount\nActiveState=active\nSubState=mounted\nResult=success\nInactiveExitTimestampMonotonic=0\n";
    let failed = "Id=bad.service\nActiveState=failed\nSubState=failed\nResult=exit-code\nNRestarts=0\nInactiveExitTimestampMonotonic=5\n";
    let looping = "Id=loop.service\nActiveState=activating\nSubState=auto-restart\nResult=exit-code\nNRestarts=9\nInactiveExitTimestampMonotonic=5\n";
    let cases = [
        (
            format!("printf '{ok}\\n{mount}'"),
            json!({}),
            true,
            "2 units loaded, 0 problems",
        ),
        (
            format!("printf '{ok}\\n{failed}'"),
            json!({}),
            false,
            "bad.service failed (result: exit-code)",
        ),
        (
            format!("printf '{looping}\\n{ok}'"),
            json!({}),
            false,
            "loop.service is crash looping (waiting to restart, 9 restarts",
        ),
        (
            format!("printf '{looping}\\n{failed}'"),
            json!({"ignore":["loop.service","bad.service"]}),
            true,
            "0 problems",
        ),
        ("printf 'garbage\\n'".into(), json!({}), false, "omitted Id"),
        ("true".into(), json!({}), false, "listed no units"),
        (
            "echo 'no bus' >&2; exit 1".into(),
            json!({}),
            false,
            "systemctl show failed: no bus",
        ),
    ];
    for (body, mut config, pass, message) in cases {
        let dir = tempfile::tempdir().unwrap();
        config["systemctl"] = json!(fake_system_systemctl(dir.path(), &body));
        let output = plugin(env!("CARGO_BIN_EXE_bit-check-systemd-units"), config).await;
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.success(), pass, "{body}: {text}");
        assert!(text.contains(message), "{body}: {text}");
    }
    for config in [
        json!({"bogus":1}),
        json!({"max_restarts":0}),
        json!({"ignore":"a"}),
    ] {
        let output = plugin(env!("CARGO_BIN_EXE_bit-check-systemd-units"), config).await;
        assert!(!output.status.success());
    }
}
/// Fake `ssh-keygen -F HOST -f FILE`: exit 0 when FILE has a line starting
/// whose first field is HOST, 1 otherwise, and 255 for a file named `broken`.
fn fake_ssh_keygen(dir: &std::path::Path) -> std::path::PathBuf {
    script(
        dir,
        "ssh-keygen",
        "[ \"$1 $3\" = '-F -f' ] || exit 3\n\
         case \"$4\" in */broken) echo 'bad file' >&2; exit 255;; esac\n\
         cut -d' ' -f1 \"$4\" | grep -qxF -- \"$2\"",
    )
}
#[tokio::test]
async fn ssh_known_hosts_needs_an_entry_per_host_in_any_file() {
    let dir = tempfile::tempdir().unwrap();
    let keygen = fake_ssh_keygen(dir.path());
    let user = dir.path().join("known_hosts");
    let global = dir.path().join("ssh_known_hosts");
    let absent = dir.path().join("absent");
    std::fs::write(&user, "[localhost]:4444 ssh-ed25519 AAAA\n").unwrap();
    std::fs::write(&global, "github.com ssh-ed25519 AAAA\n").unwrap();
    std::fs::write(dir.path().join("broken"), "").unwrap();
    let cases = [
        (
            json!([&absent, &user, &global]),
            json!(["github.com", "[localhost]:4444"]),
            true,
            "github.com: known in",
        ),
        (
            json!([&absent, &user]),
            json!(["github.com", "[localhost]:4444"]),
            false,
            "no known_hosts entry for github.com in",
        ),
        (json!([&absent]), json!(["github.com"]), false, "absent"),
        (
            json!([dir.path().join("broken")]),
            json!(["github.com"]),
            false,
            "bad file",
        ),
    ];
    for (files, hosts, pass, message) in cases {
        let output = plugin(
            env!("CARGO_BIN_EXE_bit-check-ssh-known-hosts"),
            json!({"hosts":hosts,"files":files,"ssh_keygen":keygen}),
        )
        .await;
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.success(), pass, "{files}: {text}");
        assert!(text.contains(message), "{files}: {text}");
    }
    for config in [
        json!({"hosts":[],"files":[&user]}),
        json!({"hosts":["github.com"],"files":[]}),
        json!({"hosts":["-v"],"files":[&user]}),
        json!({"hosts":["github.com"],"files":[&user],"bogus":1}),
        json!({"hosts":["github.com"]}),
    ] {
        let output = plugin(env!("CARGO_BIN_EXE_bit-check-ssh-known-hosts"), config).await;
        assert!(!output.status.success());
    }
}
async fn remediation(binary: &str, config: Value) -> String {
    let mut child = tokio::process::Command::new(binary)
        .arg("--remediation")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(config.to_string().as_bytes())
        .await
        .unwrap();
    let output = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(output.status.success(), "{binary}");
    String::from_utf8(output.stdout).unwrap()
}
#[tokio::test]
async fn every_plugin_gives_config_aware_remediation_without_checking() {
    let (url, mock, server) = server("success").await;
    let cases = [
        (
            env!("CARGO_BIN_EXE_bit-check-internet"),
            json!({"urls":["https://example.invalid/204"]}),
            "https://example.invalid/204",
        ),
        (
            env!("CARGO_BIN_EXE_bit-check-avahi"),
            json!({"hostname":"box.local"}),
            "avahi-resolve-host-name -4 box.local",
        ),
        (
            env!("CARGO_BIN_EXE_bit-check-nvidia-power"),
            json!({"nvidia_smi":"/opt/nvidia-smi"}),
            "/opt/nvidia-smi -q -d POWER",
        ),
        (
            env!("CARGO_BIN_EXE_bit-check-cozy-imgedit2"),
            json!({"url":url,"token_file":"/secret/token","png_command":"/bin/png"}),
            "/secret/token",
        ),
        (
            env!("CARGO_BIN_EXE_bit-check-cozy-imggen-quantized"),
            json!({"url":url,"token_file":"/secret/token","workflow":"wf9"}),
            "The wf9 job",
        ),
        (
            env!("CARGO_BIN_EXE_bit-check-cozy-video"),
            json!({"url":url,"token_file":"/secret/token","video":"/store/clip.mp4",
                   "expect_file":"/store/clip.json","ffprobe_command":"/bin/ffprobe",
                   "output_dir":"/out"}),
            "trim /store/clip.mp4 as /store/clip.json expects",
        ),
        (
            env!("CARGO_BIN_EXE_bit-check-ardupilot"),
            json!({"address":"127.0.0.1:5790"}),
            "ss -tlnp | grep 5790",
        ),
        (
            env!("CARGO_BIN_EXE_bit-check-ros2-topics"),
            json!({"ros2":"/bin/ros2","topics":[{"name":"/ap/time"}]}),
            "each of /ap/time",
        ),
        (
            env!("CARGO_BIN_EXE_bit-check-user-units"),
            json!({"units":["codex-settings-update.service"]}),
            "each of: codex-settings-update.service",
        ),
        (
            env!("CARGO_BIN_EXE_bit-check-systemd-units"),
            json!({"max_restarts":5,"window_seconds":120}),
            ">= 5 restarts with the latest under 120s ago",
        ),
        (
            env!("CARGO_BIN_EXE_bit-check-ssh-known-hosts"),
            json!({"hosts":["github.com"],"files":["/home/u/.ssh/known_hosts"]}),
            "ssh-keyscan -t ed25519,ecdsa,rsa github.com",
        ),
        (
            env!("CARGO_BIN_EXE_bit-check-ssh-known-hosts"),
            json!({"hosts":["github.com"],"files":["/home/u/.ssh/known_hosts"],
                   "seeds":["/home/u/data/.ssh/known_hosts"]}),
            "cat /home/u/data/.ssh/known_hosts >> /home/u/.ssh/known_hosts",
        ),
        (
            env!("CARGO_BIN_EXE_bit-check-backup-freshness"),
            json!({"history_file":"/state/history.jsonl","targets":[{"dir":"wiki"}],
                   "max_age_hours":12}),
            "more than 12h without a successful transfer",
        ),
        (
            env!("CARGO_BIN_EXE_bit-check-cloud-quota"),
            json!({"files":["/state/about-box.json"],"max_used_percent":85}),
            "above 85% of its quota",
        ),
        (
            env!("CARGO_BIN_EXE_bit-check-restore-drill"),
            json!({"rcrsync":"/bin/rcrsync","targets":[{"dir":"data","subdir":"tester","sqlite":["tester.db"]}]}),
            "data/tester",
        ),
    ];
    for (binary, config, expected) in cases {
        let text = remediation(binary, config).await;
        assert!(text.contains(expected), "{binary}: {text}");
        assert!(!text.contains("check started"), "{binary}: {text}");
    }
    assert!(mock.requests.lock().unwrap().is_empty());
    server.abort();
}
fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}
#[tokio::test]
async fn backup_freshness_needs_a_recent_success_per_target() {
    let dir = tempfile::tempdir().unwrap();
    let history = dir.path().join("history.jsonl");
    let now = now_s();
    let op_line = |op: &str, ago_h: u64, dir: &str, subdir: &str, ok: bool| {
        format!(
            "{{\"ts\":{},\"op\":\"{op}\",\"dir\":\"{dir}\",\"subdir\":\"{subdir}\",\"ok\":{ok},\"host\":\"ats\"}}\n",
            now - ago_h * 3600
        )
    };
    let line =
        |ago_h: u64, dir: &str, subdir: &str, ok: bool| op_line("override", ago_h, dir, subdir, ok);
    std::fs::write(
        &history,
        [
            line(2, "wiki", "", true),
            line(300, "data", "folio", true),
            line(200, "data", "folio", false),
            line(20, "data", "folio", false),
            "{\"ts\":1}{\"garbage\"\n".to_string(),
            line(1, "data", "gmail", false),
            line(30, "data", "tester", true),
            line(1, "data", "tester", false),
            // Downloads are not backups.
            op_line("copy", 1, "data", "vikunja", true),
            op_line("init", 1, "data", "vikunja", true),
            // A recent restore gives a grace period until the first backup.
            op_line("restore", 3, "data", "navidrome", true),
            line(100, "data", "disciple", true),
            op_line("restore", 2, "data", "disciple", true),
            op_line("restore", 50, "data", "la-quiz-web", true),
            op_line("restore", 1, "data", "budgets", false),
            // A restore older than the last backup gives no grace.
            op_line("restore", 60, "data", "folio2", true),
            line(59, "data", "folio2", true),
        ]
        .concat(),
    )
    .unwrap();
    let binary = env!("CARGO_BIN_EXE_bit-check-backup-freshness");
    let cases = [
        (
            json!([{"dir":"wiki"}, {"dir":"data","subdir":"tester"}]),
            true,
            "2 backups fresh",
        ),
        (
            json!([{"dir":"wiki"}, {"dir":"data","subdir":"folio"}]),
            false,
            "data/folio last succeeded 12.5 days ago (2 failures since)",
        ),
        (
            json!([{"dir":"data","subdir":"gmail"}]),
            false,
            "data/gmail has no recorded success (1 failures)",
        ),
        (
            json!([{"dir":"configs"}]),
            false,
            "configs has no recorded success",
        ),
        (
            json!([{"dir":"data","subdir":"vikunja"}]),
            false,
            "data/vikunja has no recorded success",
        ),
        (
            json!([{"dir":"data","subdir":"navidrome"}, {"dir":"data","subdir":"disciple"}]),
            true,
            "data/disciple: restored 2.0h ago; awaiting its first backup",
        ),
        (
            json!([{"dir":"data","subdir":"la-quiz-web"}]),
            false,
            "data/la-quiz-web has no recorded success",
        ),
        (
            json!([{"dir":"data","subdir":"budgets"}]),
            false,
            "data/budgets has no recorded success",
        ),
        (
            json!([{"dir":"data","subdir":"folio2"}]),
            false,
            "data/folio2 last succeeded 2.5 days ago",
        ),
    ];
    for (targets, pass, message) in cases {
        let config = json!({"history_file": history, "targets": targets});
        let output = plugin(binary, config).await;
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.success(), pass, "{targets}: {text}");
        assert!(text.contains(message), "{targets}: {text}");
        assert!(
            text.contains("skipped 1 unparsable history lines"),
            "{text}"
        );
    }
    let output = plugin(
        binary,
        json!({"history_file": history, "targets": [{"dir":"data","subdir":"tester"}], "max_age_hours": 24}),
    )
    .await;
    assert!(!output.status.success());
    let output = plugin(
        binary,
        json!({"history_file": history, "targets": [{"dir":"data","subdir":"vikunja"}], "ops": ["copy"]}),
    )
    .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let missing = json!({"history_file": dir.path().join("nope"), "targets": [{"dir":"wiki"}]});
    for config in [
        missing,
        json!({"history_file": history, "targets": []}),
        json!({"history_file": history, "targets": [{"dir":"wiki"}], "max_age_hours": 0}),
        json!({"history_file": history, "targets": [{"dir":"wiki","bogus":1}]}),
        json!({"history_file": history}),
        json!({"history_file": history, "targets": [{"dir":"wiki"}], "ops": []}),
    ] {
        let output = plugin(binary, config.clone()).await;
        assert!(!output.status.success(), "{config}");
    }
}
#[tokio::test]
async fn cloud_quota_fails_when_full_or_unreported() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_s();
    let write = |name: &str, ago_h: u64, about: Value| {
        let path = dir.path().join(name);
        let remote = name.trim_end_matches(".json");
        std::fs::write(
            &path,
            json!({"ts": now - ago_h * 3600, "remote": remote, "about": about}).to_string(),
        )
        .unwrap();
        path
    };
    let gib = 1024.0 * 1024.0 * 1024.0;
    let ok = write(
        "drive.json",
        1,
        json!({"total": 100.0 * gib, "used": 40.0 * gib, "free": 60.0 * gib}),
    );
    let full = write(
        "box.json",
        1,
        json!({"total": 10.0 * gib, "used": 10.26 * gib, "free": 0}),
    );
    let stale = write(
        "dropbox.json",
        100,
        json!({"total": 2.0 * gib, "used": 0.1 * gib}),
    );
    let unlimited = write("s3.json", 1, json!({"used": 5.0 * gib}));
    let bad = dir.path().join("bad.json");
    std::fs::write(&bad, "{not json").unwrap();
    let binary = env!("CARGO_BIN_EXE_bit-check-cloud-quota");
    let cases = [
        (
            json!([ok, unlimited]),
            json!({}),
            true,
            "drive: 40.00 of 100.00 GiB used (40%)",
        ),
        (
            json!([ok]),
            json!({"max_used_percent": 30}),
            false,
            "drive: 40.00 of 100.00 GiB used (40%)",
        ),
        (
            json!([ok, full]),
            json!({}),
            false,
            "box: 10.26 of 10.00 GiB used (103%)",
        ),
        (
            json!([stale]),
            json!({}),
            false,
            "dropbox: usage last reported 4.2 days ago",
        ),
        (
            json!([stale]),
            json!({"max_age_hours": 200}),
            true,
            "dropbox: 0.10 of 2.00 GiB used (5%)",
        ),
        (json!([bad]), json!({}), false, "unreadable usage file"),
        (
            json!([dir.path().join("nope.json")]),
            json!({}),
            false,
            "nope.json",
        ),
    ];
    for (files, extra, pass, message) in cases {
        let mut config = extra.clone();
        config["files"] = files.clone();
        let output = plugin(binary, config).await;
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.success(), pass, "{files} {extra}: {text}");
        assert!(text.contains(message), "{files} {extra}: {text}");
    }
    for config in [
        json!({"files": []}),
        json!({"files": [ok], "max_used_percent": 0}),
        json!({"files": [ok], "max_used_percent": 101}),
        json!({"files": [ok], "bogus": true}),
    ] {
        let output = plugin(binary, config.clone()).await;
        assert!(!output.status.success(), "{config}");
    }
}

/// Copies the files that a `+ /path` filter rule names from `cloud/<dir>/<subdir>`.
fn fake_rcrsync(dir: &std::path::Path, cloud: &std::path::Path) -> std::path::PathBuf {
    script(
        dir,
        "rcrsync",
        &format!(
            "[ \"$1 $2 $4 $6\" = '--no-history --filter-from --local-dir restore' ] || exit 9\n\
             filter=$3 root=$5 src={}/$7/$8\n\
             [ -d \"$src\" ] || exit 3\n\
             mkdir -p \"$root\"\n\
             sed -n 's|^+ /||p' \"$filter\" | while read -r f; do\n\
               [ -f \"$src/$f\" ] || continue\n\
               mkdir -p \"$root/$(dirname \"$f\")\" && cp \"$src/$f\" \"$root/$f\"\n\
             done",
            cloud.display()
        ),
    )
}
#[tokio::test]
async fn restore_drill_restores_and_checks_every_database() {
    let dir = tempfile::tempdir().unwrap();
    let cloud = dir.path().join("cloud");
    let put = |path: &str, body: &str| {
        let path = cloud.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    };
    // The live copy was torn mid-write; the snapshot beside it is good.
    put("data/tester/tester.db", "torn");
    put("data/tester/.anix-state/snapshots/tester.db", "good");
    put("data/tester/big.bin", "not downloaded");
    put("data/vikunja/vikunja.db", "good");
    put("data/corrupt/x.db", "torn");
    put("data/partial/a.db", "good");
    let rcrsync = fake_rcrsync(dir.path(), &cloud);
    let sqlite3 = script(
        dir.path(),
        "sqlite3",
        "[ \"$1 $3\" = '-readonly PRAGMA integrity_check;' ] || exit 9\n\
         if [ \"$(cat \"$2\")\" = good ]; then echo ok; else echo '*** page 2 corrupt'; fi",
    );
    let target = |subdir: &str, dbs: &[&str]| json!({"dir":"data","subdir":subdir,"sqlite":dbs});
    let cases = [
        (
            json!([
                target("tester", &["tester.db"]),
                target("vikunja", &["vikunja.db"])
            ]),
            true,
            "2 restores verified",
        ),
        (
            json!([
                target("corrupt", &["x.db"]),
                target("vikunja", &["vikunja.db"])
            ]),
            false,
            "data/corrupt: x.db failed integrity_check: *** page 2 corrupt",
        ),
        (
            json!([target("gone", &["a.db"])]),
            false,
            "data/gone: nothing in the cloud",
        ),
        (
            json!([target("partial", &["a.db", "b.db"])]),
            false,
            "data/partial: b.db missing from the backup",
        ),
    ];
    for (targets, pass, message) in cases {
        let output = plugin(
            env!("CARGO_BIN_EXE_bit-check-restore-drill"),
            json!({"rcrsync":rcrsync,"sqlite3":sqlite3,"work_dir":dir.path(),"targets":targets}),
        )
        .await;
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.success(), pass, "{targets}: {text}");
        assert!(text.contains(message), "{targets}: {text}");
    }
    // Scratch directories are removed.
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with(".tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    for config in [
        json!({"rcrsync":rcrsync,"targets":[]}),
        json!({"rcrsync":rcrsync,"targets":[target("tester", &[])]}),
        json!({"rcrsync":rcrsync,"targets":[target("tester", &["tester.db"])],"bogus":1}),
        json!({"targets":[target("tester", &["tester.db"])]}),
        json!({"rcrsync":dir.path().join("absent"),"targets":[target("tester", &["tester.db"])]}),
    ] {
        let output = plugin(
            env!("CARGO_BIN_EXE_bit-check-restore-drill"),
            config.clone(),
        )
        .await;
        assert!(!output.status.success(), "{config}");
    }
}
#[tokio::test]
async fn cloud_sync_pass_warning_failure_and_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("local");
    std::fs::create_dir(&local).unwrap();
    let fixture = |name: &str, value: Value| {
        std::fs::write(dir.path().join(name), value.to_string()).unwrap();
    };
    let file = |path: &str, day: u32| {
        json!({"Path":path,"Name":path,"Size":4,"ModTime":format!("2026-12-{day}T10:00:00Z"),
               "IsDir":false,"Hashes":{"dropbox":"aa"}})
    };
    fixture("synced.json", json!([file("a", 10), file("b", 20)]));
    // The contents of b decide, since only its time differs.
    fixture("local.json", json!([file("a", 10), file("b", 15)]));
    fixture("hashed.json", json!([file("b", 15)]));
    fixture(
        "drifted.json",
        json!([file("a", 10), file("b", 20), file("c", 20)]),
    );
    let rclone = dir.path().join("rclone");
    common::write_script(
        &rclone,
        &format!(
            "cd '{}'\ncase \"$*\" in\n\
             *--files-from-raw*) cat hashed.json;;\n\
             *box:synced) cat synced.json;;\n\
             *box:drifted) cat drifted.json;;\n\
             *box:login) echo '2026/12/26 10:00:00 ERROR : token expired: invalid_grant' >&2; exit 1;;\n\
             *box:gone) echo 'directory not found' >&2; exit 3;;\n\
             *box:*) echo x >> tries; echo 'dial tcp: no route' >&2; exit 1;;\n\
             *) cat local.json;;\nesac",
            dir.path().display()
        ),
    );
    let config = |remote: &str| {
        json!({"rclone":rclone,"rclone_config":"/nonexistent","remote":remote,"local":local,
               "rcrsync_args":"stuff","attempts":2,"retry_seconds":0})
    };
    for (remote, code, message) in [
        ("box:synced", 0, "2 files match box:synced"),
        (
            "box:drifted",
            3,
            "cloud is ahead: rcrsync copy stuff\ncloud only (1): c",
        ),
        (
            "box:login",
            1,
            "cannot log in to box:login: token expired: invalid_grant",
        ),
        ("box:gone", 1, "box:gone does not exist"),
        ("box:offline", 3, "after 2 tries: dial tcp: no route"),
    ] {
        let output = plugin(env!("CARGO_BIN_EXE_bit-check-cloud-sync"), config(remote)).await;
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(code), "{remote}: {text}");
        assert!(text.contains(message), "{remote}: {text}");
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("tries"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    let ignored = |lines: &str| {
        let file = dir.path().join("ignore.txt");
        std::fs::write(&file, lines).unwrap();
        let mut config = config("box:drifted");
        config["ignore"] = json!({"file":file,"local":"stuff"});
        config
    };
    for (lines, code, message) in [
        (
            "stuff/x\nother\n",
            3,
            "would also transfer ignored paths: x",
        ),
        ("stuff\n", 0, "is on the ignore list"),
        ("/stuff\n", 1, "must be a plain path relative to home"),
    ] {
        let output = plugin(env!("CARGO_BIN_EXE_bit-check-cloud-sync"), ignored(lines)).await;
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(code), "{lines}: {text}");
        assert!(text.contains(message), "{lines}: {text}");
    }
    let mut missing = config("box:synced");
    missing["local"] = json!(dir.path().join("absent"));
    let mut unknown = config("box:synced");
    unknown["bogus"] = json!(1);
    for config in [missing, unknown, json!({"remote":"box:synced"})] {
        let output = plugin(env!("CARGO_BIN_EXE_bit-check-cloud-sync"), config.clone()).await;
        assert_eq!(output.status.code(), Some(1), "{config}");
    }
}
#[tokio::test]
async fn home_coverage_reports_unsynced_files_only() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    for (path, bytes) in [
        ("synced/a", 9),
        ("nested/synced/a", 9),
        ("nested/extra/b", 2000),
        ("photos/c", 3000),
        ("photos/deep/.d", 1000),
        ("code/e", 9),
        ("note.txt", 5),
        (".hidden/f", 9),
    ] {
        let path = home.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![0; bytes]).unwrap();
    }
    std::fs::create_dir(home.join("empty")).unwrap();
    std::os::unix::fs::symlink(home.join("synced"), home.join("link")).unwrap();
    let run = |covered: Value, ignore: Value| {
        plugin(
            env!("CARGO_BIN_EXE_bit-check-home-coverage"),
            json!({"home":home,"covered":covered,"ignore":ignore}),
        )
    };
    let output = run(json!(["synced", "nested/synced"]), json!(["code"])).await;
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(3), "{text}");
    let expected = "4 files (6.0 KB) in the home directory have no cloud copy configured\n\
                    photos/: 2 files, 4.0 KB\nnested/: 1 file, 2.0 KB\nnote.txt: 1 file, 5 B\n";
    assert!(text.contains(expected), "{text}");
    let all = json!(["code", "photos", "nested/extra", "note.txt"]);
    let output = run(json!(["synced", "nested/synced"]), all).await;
    assert!(output.status.success());
    for covered in [json!(["/synced"]), json!([""]), json!(["../synced"])] {
        assert_eq!(run(covered, json!([])).await.status.code(), Some(1));
    }

    let file = dir.path().join("ignore.txt");
    let run = || {
        plugin(
            env!("CARGO_BIN_EXE_bit-check-home-coverage"),
            json!({"home":home,"covered":["synced","nested/synced"],"ignore":["code"],"ignore_file":file}),
        )
    };
    assert_eq!(
        run().await.status.code(),
        Some(3),
        "a missing file is empty"
    );
    std::fs::write(&file, "photos/\n\nnested/extra\nnote.txt\n").unwrap();
    assert!(run().await.status.success());
    std::fs::write(&file, "~/photos\n/photos\n").unwrap();
    assert_eq!(run().await.status.code(), Some(1));
}
