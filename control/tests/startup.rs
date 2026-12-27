#![cfg(unix)]
use std::{
    os::unix::fs::PermissionsExt,
    path::Path,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::{Child, Command},
};

#[path = "../../test-support/scripts.rs"]
mod scripts;
#[path = "../../test-support/servers.rs"]
mod servers;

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
    let servers::Gateway {
        child,
        address,
        log,
    } = servers::gateway(
        Command::new(env!("CARGO_BIN_EXE_playback-gateway"))
            .env("API_KEY", "startup-fixture-bootstrap-not-production")
            .env("DATA_DIR", root.path().join("state"))
            .env("FFMPEG_PATH", ffmpeg)
            .env("FFPROBE_PATH", ffprobe)
            .env("TORRENT_ENABLED", "false")
            .stdout(std::process::Stdio::piped()),
    )
    .await;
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
        log.await.unwrap()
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

fn gateway_with(tools: &Path, data: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_playback-gateway"));
    command
        .env("API_KEY", "startup-fixture-bootstrap-not-production")
        .env("DATA_DIR", data)
        .env("FFMPEG_PATH", tools.join("ffmpeg"))
        .env("FFPROBE_PATH", tools.join("ffprobe"))
        .env("TORRENT_ENABLED", "false")
        .stdout(std::process::Stdio::null());
    command
}

async fn terminated(mut child: Child) -> std::process::ExitStatus {
    let pid = child.id().expect("the gateway must still run") as libc::pid_t;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    tokio::time::timeout(Duration::from_secs(15), child.wait())
        .await
        .expect("the gateway must stop")
        .unwrap()
}

#[tokio::test]
async fn a_stop_right_after_the_start_is_orderly() {
    let root = tempfile::tempdir().unwrap();
    write_script(&root.path().join("ffmpeg"), PASSING_SCRIPT);
    write_script(&root.path().join("ffprobe"), PASSING_SCRIPT);
    let stops = (0..20).map(|n| {
        let mut command = gateway_with(root.path(), &root.path().join(format!("state-{n}")));
        async move {
            let gateway = servers::gateway(&mut command).await;
            terminated(gateway.child).await
        }
    });
    let ended = futures::future::join_all(stops).await;
    assert!(ended.iter().all(|status| status.success()), "{ended:?}");
}

#[tokio::test]
async fn a_stop_during_the_start_does_not_wait_for_the_media_tools() {
    let root = tempfile::tempdir().unwrap();
    let asked = root.path().join("asked");
    write_script(
        &root.path().join("ffmpeg"),
        &format!("#!/bin/sh\n: > '{}'\nexec sleep 60\n", asked.display()),
    );
    write_script(&root.path().join("ffprobe"), PASSING_SCRIPT);
    let child = gateway_with(root.path(), &root.path().join("state"))
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !asked.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the gateway must ask ffmpeg");
    let status = terminated(child).await;
    assert!(status.success(), "{status}");
}
