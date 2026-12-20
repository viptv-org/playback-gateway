#![cfg(unix)]
use std::{
    os::unix::fs::PermissionsExt,
    path::Path,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    process::Command,
};

#[path = "../../test-support/scripts.rs"]
mod scripts;

const PASSING_SCRIPT: &str = r#"#!/bin/sh
if [ "$1 $2" = "-hide_banner -h" ]; then
  echo '  -tls_verify <boolean> ED..... Verify the certificates and hostname (default true)'
  exit 0
fi
if [ "$1 $2" = "-hide_banner -buildconf" ]; then
  echo '--enable-gnutls'
  exit 0
fi
exit 0
"#;

fn rejecting_script(version: &str, rejection: &str) -> String {
    format!(
        r#"#!/bin/sh
if [ "$1 $2" = "-hide_banner -h" ]; then
  echo '  -tls_verify <boolean> ED..... Verify the certificates and hostname (default true)'
  exit 0
fi
if [ "$1 $2" = "-hide_banner -buildconf" ]; then
  echo '--enable-gnutls'
  exit 0
fi
if [ "$1" = "-version" ]; then
  echo '{version}'
  exit 0
fi
echo "{rejection}" >&2
exit 1
"#
    )
}

fn write_script(path: &Path, body: &str) {
    scripts::install_script(path, body);
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

async fn request(address: std::net::SocketAddr, path: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut bytes = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    String::from_utf8(bytes).unwrap()
}

async fn run_gateway(ffmpeg: &Path, ffprobe: &Path) -> (String, String, String) {
    let root = tempfile::tempdir().unwrap();
    let reservation = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = reservation.local_addr().unwrap();
    drop(reservation);
    let mut child = Command::new(env!("CARGO_BIN_EXE_playback-gateway"))
        .env("API_KEY", "startup-fixture-bootstrap-not-production")
        .env("DATA_DIR", root.path().join("state"))
        .env("BIND_ADDRESS", address.to_string())
        .env("FFMPEG_PATH", ffmpeg)
        .env("FFPROBE_PATH", ffprobe)
        .env("TORRENT_ENABLED", "false")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            assert!(
                child.try_wait().unwrap().is_none(),
                "gateway exited before serving health"
            );
            if TcpStream::connect(address).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let health = request(address, "/health").await;
    let ready = request(address, "/ready").await;
    assert_eq!(
        unsafe { libc::kill(child.id().unwrap() as libc::pid_t, libc::SIGTERM) },
        0
    );
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(output.status.success(), "gateway shutdown failed");
    let logs = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (health, ready, logs)
}

#[tokio::test]
async fn rejected_ffprobe_option_is_logged_and_health_is_unhealthy() {
    let scripts = tempfile::tempdir().unwrap();
    let ffmpeg = scripts.path().join("ffmpeg");
    let ffprobe = scripts.path().join("ffprobe");
    write_script(&ffmpeg, PASSING_SCRIPT);
    write_script(
        &ffprobe,
        &rejecting_script(
            "ffprobe version 6.1.1-startup-fixture",
            "Failed to set value '8388608' for option 'request_size': Option not found",
        ),
    );
    let (health, ready, logs) = run_gateway(&ffmpeg, &ffprobe).await;
    assert!(health.starts_with("HTTP/1.1 503"), "{health}");
    assert!(health.contains(r#""status":"unhealthy""#), "{health}");
    assert!(ready.starts_with("HTTP/1.1 503"), "{ready}");
    assert_eq!(logs.matches("rejected option").count(), 1, "{logs}");
    assert!(logs.contains(&ffprobe.display().to_string()), "{logs}");
    assert!(logs.contains("ffprobe version 6.1.1-startup-fixture"), "{logs}");
    assert!(logs.contains("request_size"), "{logs}");
}

#[tokio::test]
async fn rejected_ffmpeg_option_is_logged_and_health_is_unhealthy() {
    let scripts = tempfile::tempdir().unwrap();
    let ffmpeg = scripts.path().join("ffmpeg");
    let ffprobe = scripts.path().join("ffprobe");
    write_script(&ffprobe, PASSING_SCRIPT);
    write_script(
        &ffmpeg,
        &rejecting_script(
            "ffmpeg version 6.1.1-startup-fixture",
            "Unrecognized option 'request_size'.",
        ),
    );
    let (health, ready, logs) = run_gateway(&ffmpeg, &ffprobe).await;
    assert!(health.starts_with("HTTP/1.1 503"), "{health}");
    assert!(health.contains(r#""status":"unhealthy""#), "{health}");
    assert!(ready.starts_with("HTTP/1.1 503"), "{ready}");
    assert_eq!(logs.matches("rejected option").count(), 1, "{logs}");
    assert!(logs.contains(&ffmpeg.display().to_string()), "{logs}");
    assert!(logs.contains("ffmpeg version 6.1.1-startup-fixture"), "{logs}");
    assert!(logs.contains("request_size"), "{logs}");
}

#[tokio::test]
async fn unrecognized_ffprobe_exit_warns_and_keeps_health_green() {
    let scripts = tempfile::tempdir().unwrap();
    let ffmpeg = scripts.path().join("ffmpeg");
    let ffprobe = scripts.path().join("ffprobe");
    write_script(&ffmpeg, PASSING_SCRIPT);
    write_script(
        &ffprobe,
        &rejecting_script("ffprobe version 6.1.1-unknown-fixture", "boom"),
    );
    let (health, ready, logs) = run_gateway(&ffmpeg, &ffprobe).await;
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    assert!(health.contains(r#""status":"ok""#), "{health}");
    assert!(ready.starts_with("HTTP/1.1 200"), "{ready}");
    assert!(!logs.contains("rejected option"), "{logs}");
    assert!(logs.contains("WARN"), "{logs}");
    assert!(logs.contains("inconclusive"), "{logs}");
    assert!(logs.contains(&ffprobe.display().to_string()), "{logs}");
    assert!(logs.contains("ffprobe version 6.1.1-unknown-fixture"), "{logs}");
    assert!(logs.contains("boom"), "{logs}");
}

#[tokio::test]
async fn accepted_media_options_keep_health_and_readiness_green() {
    let scripts = tempfile::tempdir().unwrap();
    let ffmpeg = scripts.path().join("ffmpeg");
    let ffprobe = scripts.path().join("ffprobe");
    write_script(&ffmpeg, PASSING_SCRIPT);
    write_script(&ffprobe, PASSING_SCRIPT);
    let (health, ready, logs) = run_gateway(&ffmpeg, &ffprobe).await;
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    assert!(health.contains(r#""status":"ok""#), "{health}");
    assert!(ready.starts_with("HTTP/1.1 200"), "{ready}");
    assert!(!logs.contains("rejected option"), "{logs}");
}
