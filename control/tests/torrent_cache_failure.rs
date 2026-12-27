#![cfg(target_os = "linux")]
//! Ready-viewer ENOSPC on a kernel-bounded torrent cache through the service API.
use serde_json::{json, Value};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::process::{Child, Command};
#[path = "../../test-support/servers.rs"]
mod servers;
mod support;
#[allow(dead_code)]
#[path = "support/torrent.rs"]
mod torrent_fixture;
const BOOTSTRAP: &str = "torrent-cache-fixture-bootstrap-not-production";
/// Has to exceed the 512 MiB that the torrent worker keeps free.
const CACHE_BYTES: u64 = 640 * 1024 * 1024;

async fn reply(response: reqwest::Response) -> Value {
    assert!(response.status().is_success(), "fixture control API failed");
    response
        .json()
        .await
        .map_err(|_| "fixture JSON invalid")
        .unwrap()
}
async fn ready(child: &mut Child, client: &reqwest::Client, base: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            assert!(
                child.try_wait().unwrap().is_none(),
                "service exited before readiness"
            );
            if client
                .get(format!("{base}/ready"))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("service readiness deadline");
}
async fn session(client: &reqwest::Client, base: &str, key: &str, source: &str, id: &str) -> Value {
    reply(client.post(format!("{base}/v1/sessions")).bearer_auth(key)
        .header("Idempotency-Key", id)
        .json(&json!({"namespace":"fixture","input":{"url":source,"live":false,"file_index":0},
          "output":{"protocol":"hls","video_codecs":["h264"],"audio_codecs":["aac"],"max_width":320,"max_height":180}}))
        .send().await.map_err(|_| "session request failed").unwrap()).await
}
async fn playback(client: &reqwest::Client, base: &str, viewer: &Value, ffmpeg: &str) {
    let media = format!(
        "{base}{}",
        viewer["playback"]["url"]
            .as_str()
            .expect("viewer media URL")
    );
    let response = client
        .get(&media)
        .send()
        .await
        .map_err(|_| "playlist request failed")
        .unwrap();
    assert!(
        response.status().is_success(),
        "ready viewer playlist must be served"
    );
    let decoded = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new(ffmpeg)
            .args([
                "-v",
                "error",
                "-nostdin",
                "-protocol_whitelist",
                "file,http,tcp,crypto,data",
                "-i",
            ])
            .arg(&media)
            .args([
                "-threads",
                "2",
                "-frames:v",
                "1",
                "-pix_fmt",
                "rgb24",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("HTTP decode deadline")
    .unwrap();
    assert!(decoded.status.success(), "actual HTTP HLS must decode");
    assert_eq!(decoded.stdout.len(), 320 * 180 * 3);
}

fn allocation(path: &Path) -> (u64, u64) {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let mut status = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    assert_eq!(
        unsafe { libc::statvfs(path.as_ptr(), status.as_mut_ptr()) },
        0
    );
    let status = unsafe { status.assume_init() };
    let mut filesystem = std::mem::MaybeUninit::<libc::statfs>::uninit();
    assert_eq!(
        unsafe { libc::statfs(path.as_ptr(), filesystem.as_mut_ptr()) },
        0
    );
    assert_eq!(
        unsafe { filesystem.assume_init() }.f_type,
        libc::TMPFS_MAGIC,
        "cache must be the fixture's real tmpfs mount"
    );
    (
        status.f_blocks * status.f_frsize,
        (status.f_blocks - status.f_bfree) * status.f_frsize,
    )
}
fn control_url(base: &str, viewer: &Value) -> String {
    format!("{base}/v1/sessions/{}", viewer["id"].as_str().unwrap())
}
async fn reclaimed(client: &reqwest::Client, base: &str, key: &str) {
    tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            let caps = reply(
                client
                    .get(format!("{base}/v1/capabilities"))
                    .bearer_auth(key)
                    .send()
                    .await
                    .map_err(|_| "capacity request failed")
                    .unwrap(),
            )
            .await;
            if caps["available"]["inputs"] == 1
                && caps["available"]["outputs"] == 1
                && caps["available"]["viewers"] == 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("failed/released viewer must reclaim admission");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires real service/FFmpeg image, network none, NET_ADMIN and 640 MiB cache tmpfs"]
async fn standalone_ready_torrent_cache_enospc_fails_reclaims_and_recovers() {
    use std::io::Write;
    support::isolated_address();
    assert_eq!(
        std::env::var("PLAYBACK_TEST_DATA_DIR").as_deref(),
        Ok("/fixture/state")
    );
    let data = Path::new("/fixture/state");
    let cache = data.join("torrent-cache");
    assert_eq!(
        allocation(&cache).0,
        CACHE_BYTES,
        "dedicated kernel cache bound"
    );
    let ffmpeg = std::env::var("PLAYBACK_TEST_FFMPEG").unwrap();
    let root = tempfile::tempdir().unwrap();
    let movie = root.path().join("clip.mkv");
    let generated = Command::new(&ffmpeg)
        .args([
            "-v",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "120",
            "-c:v",
            "libx264",
            "-threads",
            "2",
            "-preset",
            "ultrafast",
            "-g",
            "25",
            "-b:v",
            "256k",
            "-minrate",
            "256k",
            "-maxrate",
            "256k",
            "-bufsize",
            "256k",
            "-x264-params",
            "nal-hrd=cbr",
            "-c:a",
            "aac",
            "-b:a",
            "32k",
        ])
        .arg(&movie)
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(generated.status.success(), "synthetic clip must encode");
    let payload = std::fs::metadata(&movie).unwrap().len();
    let recovered_movie = root.path().join("recovered.mkv");
    let recovered_media = Command::new(&ffmpeg)
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(&movie)
        .args(["-t", "4", "-c", "copy"])
        .arg(&recovered_movie)
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(
        recovered_media.status.success(),
        "small recovery clip must remux"
    );
    let (source, _, swarm) = torrent_fixture::publish(&movie, Duration::from_millis(80)).await;
    let (recovered_source, _, recovered_swarm) =
        torrent_fixture::publish(&recovered_movie, Duration::ZERO).await;
    let servers::Gateway {
        mut child, address, ..
    } = servers::gateway(
        Command::new(
            std::env::var("PLAYBACK_TEST_SERVICE_BINARY")
                .unwrap_or_else(|_| env!("CARGO_BIN_EXE_playback-gateway").into()),
        )
        .env("API_KEY", BOOTSTRAP)
        .env("DATA_DIR", data)
        .env("TORRENT_ENABLED", "true")
        .env("FFMPEG_PATH", &ffmpeg)
        .env(
            "FFPROBE_PATH",
            std::env::var("PLAYBACK_TEST_FFPROBE").unwrap(),
        )
        .env("MAX_OUTPUTS", "1")
        .stdout(Stdio::null()),
    )
    .await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(35))
        .build()
        .unwrap();
    let base = format!("http://{address}");
    ready(&mut child, &client, &base).await;
    let issued = reply(client.post(format!("{base}/v1/keys")).bearer_auth(BOOTSTRAP)
        .json(&json!({"label":"ready cache full fixture","namespaces":["fixture"],
          "scopes":["capabilities","create","read","renew","release"],"quotas":{"inputs":1,"outputs":1,"viewers":2}}))
        .send().await.map_err(|_| "key request failed").unwrap()).await;
    let key = issued["secret"].as_str().unwrap().to_owned();
    let viewer = session(&client, &base, &key, &source, "before-full").await;
    assert_eq!(
        viewer["status"], "ready",
        "ENOSPC must affect an already-ready viewer"
    );
    playback(&client, &base, &viewer, &ffmpeg).await;
    let used = allocation(&cache).1;
    assert!(
        used < payload,
        "ready decoded playback must precede exhaustion with missing payload pieces"
    );
    println!(
        "Ready public HLS decoded before failure; payload={} cache_allocated={} bytes.",
        payload, used
    );
    let fill = cache.join("capacity-fixture.bin");
    let mut file = std::fs::File::create(&fill).unwrap();
    let block = vec![0u8; 1024 * 1024];
    loop {
        match file.write_all(&block) {
            Ok(()) => {}
            Err(error) => {
                assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
                break;
            }
        }
    }
    assert_eq!(allocation(&cache).1, CACHE_BYTES);
    println!("Actual torrent-cache tmpfs reached ENOSPC at {CACHE_BYTES} allocated bytes.");
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let state = reply(
                client
                    .get(control_url(&base, &viewer))
                    .bearer_auth(&key)
                    .send()
                    .await
                    .map_err(|_| "viewer state request failed")
                    .unwrap(),
            )
            .await;
            if state["status"] == "failed" {
                assert_eq!(state["error_code"], "processing_failed");
                assert!(
                    state.get("playback").is_none(),
                    "failed viewer must stop advertising playback"
                );
                break;
            }
            assert_eq!(
                state["status"], "ready",
                "storage failure must not expire the viewer"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("ENOSPC must fail the already-ready public viewer");
    println!("Ready viewer transitioned to failed/processing_failed after cache exhaustion.");
    let media = format!("{base}{}", viewer["playback"]["url"].as_str().unwrap());
    assert!(
        !client
            .get(&media)
            .send()
            .await
            .map_err(|_| "failed media request failed")
            .unwrap()
            .status()
            .is_success(),
        "failed viewer media must be refused"
    );
    reclaimed(&client, &base, &key).await;
    swarm.idle().await;
    drop(file);
    std::fs::remove_file(fill).unwrap();
    assert!(allocation(&cache).1 < CACHE_BYTES);
    assert!(client
        .delete(control_url(&base, &viewer))
        .bearer_auth(&key)
        .send()
        .await
        .map_err(|_| "failed viewer release failed")
        .unwrap()
        .status()
        .is_success());
    // Recovery must use the same still-running service and unchanged storage policy.
    let fresh = session(&client, &base, &key, &recovered_source, "after-full").await;
    assert_eq!(fresh["status"], "ready");
    playback(&client, &base, &fresh, &ffmpeg).await;
    assert!(client
        .delete(control_url(&base, &fresh))
        .bearer_auth(&key)
        .send()
        .await
        .map_err(|_| "fresh viewer release failed")
        .unwrap()
        .status()
        .is_success());
    reclaimed(&client, &base, &key).await;
    assert_eq!(
        unsafe { libc::kill(child.id().unwrap() as libc::pid_t, libc::SIGTERM) },
        0
    );
    assert!(tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    recovered_swarm.idle().await;
    println!("Failed peer stopped and admission reclaimed; removing cache pressure restored real HTTP decode in the same process; fresh release reclaimed all admission.");
}
