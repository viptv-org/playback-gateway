use super::*;
use crate::{
    credentials::{KeySpec, Quotas},
    protocol::CreateSession,
};
use std::{path::Path, time::Duration};

#[tokio::test]
async fn pending_torrent_admission_blocks_concurrent_inputs_and_cancellation_reclaims_it() {
    use tokio::io::AsyncReadExt;
    let (root, workers, mut principal) = tests::fixture(false).await;
    principal.key.spec.quotas.inputs = 1;
    let mut workers = Arc::try_unwrap(workers).ok().unwrap();
    workers.proxy = EgressProxy::start(NetworkPolicy::loopback_fixture())
        .await
        .unwrap();
    workers.sources = Arc::new(
        Sources::new(
            playback_engine::TorrentConfig {
                enabled: true,
                cache_dir: root.path().join("torrent-cache"),
                enable_dht: false,
                ..Default::default()
            },
            &workers.proxy.url(),
        )
        .unwrap(),
    );
    let workers = Arc::new(workers);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (opened, opening) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = crate::port_probes::accept_request(&listener).await.unwrap();
        let mut header = vec![0; 4096];
        let _ = opened.send(());
        let _ = socket.read(&mut header).await;
    });
    let mut request = tests::request(3840);
    request.input = serde_json::from_value(
        serde_json::json!({"url":format!("http://{address}/first.torrent"),"live":false}),
    )
    .unwrap();
    let first = tokio::spawn({
        let workers = workers.clone();
        let principal = principal.clone();
        let request = request.clone();
        async move { workers.create(&principal, &request, "first", 0).await }
    });
    tokio::time::timeout(Duration::from_secs(3), opening)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        workers
            .preparation_stage(&principal, "first")
            .await
            .unwrap(),
        Some("fetching_metadata")
    );
    let mut other = principal.clone();
    other.key.id = "other-owned-key".into();
    assert_eq!(
        workers.preparation_stage(&other, "first").await.err(),
        Some("session_not_found")
    );
    let mut no_read = principal.clone();
    no_read
        .key
        .spec
        .scopes
        .retain(|scope| *scope != Scope::Read);
    assert_eq!(
        workers.preparation_stage(&no_read, "first").await.err(),
        Some("forbidden")
    );
    request.input.url = format!("http://{address}/other.torrent");
    assert_eq!(
        workers.create(&principal, &request, "other", 0).await.err(),
        Some("input_capacity")
    );
    assert_eq!(workers.available(&principal, 0).unwrap().inputs, 0);
    assert_eq!(
        workers.cancel_preparation(&other, "first").err(),
        Some("session_not_found")
    );
    let mut no_release = principal.clone();
    no_release
        .key
        .spec
        .scopes
        .retain(|scope| *scope != Scope::Release);
    assert_eq!(
        workers.cancel_preparation(&no_release, "first").err(),
        Some("forbidden")
    );
    workers.cancel_preparation(&principal, "first").unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), first)
            .await
            .unwrap()
            .unwrap()
            .err(),
        Some("source_preparation_cancelled")
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        while workers.available(&principal, 0).unwrap().inputs == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(workers.available(&principal, 0).unwrap().inputs, 1);
    assert_eq!(
        workers.preparation_stage(&principal, "first").await.err(),
        Some("session_not_found")
    );
    workers
        .cancel_preparation_in_namespace(
            &principal,
            "cancel-before-admission",
            Some(&request.namespace),
        )
        .unwrap();
    assert_eq!(
        workers
            .create(&principal, &request, "cancel-before-admission", 0)
            .await
            .err(),
        Some("source_preparation_cancelled")
    );
    assert_eq!(workers.available(&principal, 0).unwrap().inputs, 1);
    server.abort();
}

#[tokio::test]
async fn disabled_torrent_request_has_no_media_or_peer_side_effects() {
    let (_root, workers, principal) = tests::fixture(false).await;
    let mut request = tests::request(3840);
    request.input = serde_json::from_value(serde_json::json!({"url":"magnet:?xt=urn:btih:1111111111111111111111111111111111111111","live":false})).unwrap();
    assert_eq!(
        workers
            .create(&principal, &request, "disabled", 0)
            .await
            .err(),
        Some("unsupported_output")
    );
    assert_eq!(workers.engine.available_output_slots(), 1);
    assert!(!workers.torrent_enabled());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires real FFmpeg/ffprobe; deterministic local BitTorrent fixture"]
async fn real_torrent_viewers_share_output_seek_and_reap_owned_input() {
    real_torrent_media_fixture(None, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires real FFmpeg/ffprobe; deterministic local BitTorrent fixture"]
async fn rolling_torrent_viewers_decode_seek_with_bounded_input() {
    real_torrent_media_fixture(Some(256 * 1024), false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires real FFmpeg/ffprobe; deterministic local BitTorrent fixture"]
async fn v2_torrent_waits_for_scoped_decoded_frame_without_renewing_lease() {
    real_torrent_media_fixture(None, true).await;
}

/// A torrent of a file or directory from the Go seeder, with a loopback tracker that names it.
pub(super) struct OwnedTorrent {
    pub url: String,
    pub tracker: String,
    pub metainfo: Vec<u8>,
    queries: Arc<std::sync::atomic::AtomicUsize>,
    seeder: tokio::process::Child,
    http: tokio::task::JoinHandle<()>,
}
impl OwnedTorrent {
    pub async fn publish(path: &Path) -> Self {
        use tokio::io::AsyncBufReadExt;
        let mut seeder = tokio::process::Command::new(
            std::env::var("TORRENT_TEST_SEEDER").expect("owned upstream Go seeder"),
        )
        .env("TORRENT_OWNED_SEED_FILE", path)
        .env("GOMAXPROCS", "2")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
        let mut line = String::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            tokio::io::BufReader::new(seeder.stdout.take().unwrap()).read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let description: serde_json::Value = serde_json::from_str(&line).unwrap();
        let peer_port = u16::try_from(description["peer_port"].as_u64().unwrap()).unwrap();
        let bare = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            description["metainfo"].as_str().unwrap(),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let tracker = format!("{base}/announce");
        let mut metainfo = format!("d8:announce{}:{}", tracker.len(), tracker).into_bytes();
        metainfo.extend_from_slice(&bare[1..]);
        let mut reply = b"d8:intervali30e5:peers6:".to_vec();
        reply.extend_from_slice(&[127, 0, 0, 1]);
        reply.extend_from_slice(&peer_port.to_be_bytes());
        reply.push(b'e');
        let queries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = queries.clone();
        let served = metainfo.clone();
        let route = axum::Router::new()
            .route(
                "/announce",
                axum::routing::get(move || {
                    counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let reply = reply.clone();
                    async move { reply }
                }),
            )
            .route(
                "/clip.torrent",
                axum::routing::get(move || async move { served }),
            );
        let http = tokio::spawn(async move { axum::serve(listener, route).await.unwrap() });
        Self {
            url: format!("{base}/clip.torrent"),
            tracker,
            metainfo,
            queries,
            seeder,
            http,
        }
    }
    pub async fn stop(mut self) {
        self.http.abort();
        drop(self.seeder.stdin.take());
        tokio::time::timeout(Duration::from_secs(2), self.seeder.wait())
            .await
            .unwrap()
            .unwrap();
    }
}

async fn real_torrent_media_fixture(piece_cache_bytes: Option<u64>, client_frame_ack: bool) {
    let ffmpeg = std::env::var("PLAYBACK_TEST_FFMPEG").expect("FFmpeg fixture path");
    let ffprobe = std::env::var("PLAYBACK_TEST_FFPROBE").expect("ffprobe fixture path");
    let root = tempfile::tempdir().unwrap();
    let seed_dir = root.path().join("seed");
    std::fs::create_dir(&seed_dir).unwrap();
    let movie = seed_dir.join("clip.mkv");
    let generated = tokio::process::Command::new(&ffmpeg)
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
            "24",
            "-c:v",
            "libx264",
            "-threads",
            "2",
            "-preset",
            "ultrafast",
            "-g",
            "25",
            "-c:a",
            "aac",
        ])
        .arg(&movie)
        .output()
        .await
        .unwrap();
    assert!(
        generated.status.success(),
        "fixture media generation failed"
    );
    if let Some(budget) = piece_cache_bytes {
        assert!(std::fs::metadata(&movie).unwrap().len() > budget * 4);
    }
    let published = OwnedTorrent::publish(&movie).await;
    let engine = PlaybackManager::new(playback_engine::Config {
        ffmpeg: ffmpeg.clone().into(),
        ffprobe: ffprobe.clone().into(),
        root: root.path().join("media"),
        max_sessions: 4,
        ttl: Duration::from_secs(120),
    });
    let credentials = Arc::new(
        Credentials::from_connection(
            rusqlite::Connection::open_in_memory().unwrap(),
            tests::BOOTSTRAP,
        )
        .unwrap(),
    );
    let key = credentials
        .issue(
            tests::BOOTSTRAP,
            KeySpec {
                label: "Torrent fixture".into(),
                namespaces: vec!["fixture".into()],
                scopes: vec![
                    Scope::Create,
                    Scope::Read,
                    Scope::Renew,
                    Scope::Release,
                    Scope::Capabilities,
                ],
                quotas: Quotas {
                    inputs: 4,
                    outputs: 4,
                    viewers: 10,
                },
                expires_at: None,
            },
            0,
        )
        .unwrap();
    let principal = credentials.authenticate(&key.secret, 0).unwrap();
    let mut workers = Workers::new_with_torrent(
        engine,
        credentials,
        NetworkPolicy::loopback_fixture(),
        playback_engine::TorrentConfig {
            enabled: true,
            piece_cache_bytes,
            cache_dir: root.path().join("torrent-cache"),
            enable_dht: false,
            idle_timeout: Duration::ZERO,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    if let Some(budget) = piece_cache_bytes {
        workers.sources = Arc::new(
            Sources::new(
                playback_engine::TorrentConfig {
                    enabled: true,
                    cache_dir: root.path().join("runtime-cache"),
                    ..Default::default()
                },
                &workers.proxy.url(),
            )
            .unwrap(),
        );
        Arc::get_mut(&mut workers.sources)
            .unwrap()
            .owned_runtime_budget(root.path().join("rolling-runtime-cache"), budget);
    }
    let mut request: CreateSession = serde_json::from_value(serde_json::json!({"namespace":"fixture","input":{"url":published.url,"live":false},"output":{"protocol":"hls","conversion":"video","video_codecs":["h264"],"audio_codecs":["aac"],"max_width":640,"max_height":360}})).unwrap();
    request.client_frame_ack = client_frame_ack;
    let workers = Arc::new(workers);
    let unrelated = tokio::spawn({
        let workers = workers.clone();
        async move {
            let input = serde_json::from_value(serde_json::json!({"url":"magnet:?xt=urn:btih:1111111111111111111111111111111111111111", "live":false})).unwrap();
            workers.sources.resolve("other", &input, None).await
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let held_source = workers
        .sources
        .resolve_with_ack("fixture", &request.input, None, client_frame_ack)
        .await
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(8),
        reqwest::Client::new()
            .get(&held_source.url)
            .header("Range", "bytes=0-65535")
            .send(),
    )
    .await;
    assert!(
        result.is_ok(),
        "verified Range stalled; tracker_queries={} runtime={}",
        published.queries.load(std::sync::atomic::Ordering::Relaxed),
        held_source.fixture_stats().await
    );
    let response = result.unwrap().unwrap();
    assert_eq!(response.status(), 206);
    let bytes = tokio::time::timeout(Duration::from_secs(3), response.bytes())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bytes.as_ref(), &std::fs::read(&movie).unwrap()[..65536]);
    if client_frame_ack {
        let legacy = workers
            .sources
            .resolve("fixture", &request.input, None)
            .await
            .unwrap();
        assert_ne!(legacy.url, held_source.url);
        workers.sources.output_ready(&legacy).await.unwrap();
        assert_eq!(
            held_source.fixture_stats().await["first_frame_reported"],
            false
        );
        drop(legacy);
    }
    let first = workers
        .create(&principal, &request, "first", 0)
        .await
        .unwrap();
    if client_frame_ack {
        assert_eq!(
            held_source.fixture_stats().await["first_frame_reported"],
            false
        );
    }
    let second = workers
        .create(&principal, &request, "second", 2)
        .await
        .unwrap();
    let late = workers
        .create(&principal, &request, "late", 4)
        .await
        .unwrap();
    assert_eq!(first.job_id, second.job_id);
    assert_eq!(first.job_id, late.job_id);
    assert_eq!(workers.available(&principal, 4).unwrap().inputs, 3);
    assert_eq!(workers.input_file(&first).unwrap().name, "media");
    let token = workers
        .sessions
        .lock()
        .unwrap()
        .ensure_media(&principal, &first.id, 4)
        .unwrap()
        .token;
    let target = workers.media_target(&first.id, &token, 4).await.unwrap();
    let path = root.path().join("media").join(&target.id);
    assert_decodable(&ffmpeg, &path, root.path(), "first").await;
    if client_frame_ack {
        let lease = workers
            .sessions
            .lock()
            .unwrap()
            .get(&principal, &first.id, 4)
            .unwrap()
            .expires_at;
        let other_key = workers
            .credentials
            .issue(tests::BOOTSTRAP, principal.key.spec.clone(), 4)
            .unwrap();
        let other = workers
            .credentials
            .authenticate(&other_key.secret, 4)
            .unwrap();
        assert_eq!(
            workers.first_frame(&other, &first.id, 4).await.err(),
            Some("session_not_found")
        );
        let mut no_renew = principal.clone();
        no_renew
            .key
            .spec
            .scopes
            .retain(|scope| *scope != Scope::Renew);
        assert_eq!(
            workers.first_frame(&no_renew, &first.id, 4).await.err(),
            Some("forbidden")
        );
        assert_eq!(
            held_source.fixture_stats().await["first_frame_reported"],
            false
        );
        workers.first_frame(&principal, &first.id, 4).await.unwrap();
        workers.first_frame(&principal, &first.id, 4).await.unwrap();
        assert_eq!(
            held_source.fixture_stats().await["first_frame_reported"],
            true
        );
        assert_eq!(
            workers
                .sessions
                .lock()
                .unwrap()
                .get(&principal, &first.id, 4)
                .unwrap()
                .expires_at,
            lease
        );
    }
    request.position_seconds = 3.0;
    let sought = workers
        .create(&principal, &request, "seek", 5)
        .await
        .unwrap();
    assert_ne!(first.job_id, sought.job_id);
    let sought_response = workers
        .active
        .lock()
        .unwrap()
        .get(&sought.job_id)
        .unwrap()
        .clone();
    let sought_path = root.path().join("media").join(&sought_response.id);
    assert_decodable(&ffmpeg, &sought_path, root.path(), "sought").await;
    assert_seek_frame(&ffmpeg, &sought_path, &movie, root.path()).await;
    let manifests: Vec<_> = std::fs::read_dir(&sought_path)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|file| {
            file.path()
                .extension()
                .is_some_and(|extension| extension == "m3u8")
        })
        .collect();
    assert!(!manifests.is_empty());
    if let Some(budget) = piece_cache_bytes {
        fn allocated(path: &Path) -> u64 {
            std::fs::read_dir(path)
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| {
                    let meta = entry.metadata().unwrap();
                    if meta.is_dir() {
                        allocated(&entry.path())
                    } else {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::MetadataExt;
                            meta.blocks() * 512
                        }
                        #[cfg(not(unix))]
                        {
                            meta.len()
                        }
                    }
                })
                .sum()
        }
        assert!(allocated(&root.path().join("rolling-runtime-cache")) <= budget);
    }
    for viewer in [&first, &second, &late, &sought] {
        workers
            .sessions
            .lock()
            .unwrap()
            .release(&principal, &viewer.id, 6)
            .unwrap();
    }
    drop(held_source);
    unrelated.abort();
    let _ = unrelated.await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    workers.reap(40).await.unwrap();
    assert_eq!(workers.available(&principal, 40).unwrap().inputs, 4);
    assert_eq!(workers.engine.available_output_slots(), 4);
    assert!(workers.input_sources.lock().unwrap().is_empty());
    workers.shutdown().await;
    published.stop().await;
}

async fn assert_seek_frame(ffmpeg: &str, media: &Path, movie: &Path, root: &Path) {
    let playlist = std::fs::read_dir(media)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "m3u8")
        })
        .unwrap();
    for (label, input, seconds) in [
        ("seek-observed", playlist.as_path(), 0.0),
        ("seek-expected", movie, 3.0),
        ("seek-zero", movie, 0.0),
    ] {
        let mut command = tokio::process::Command::new(ffmpeg);
        command.args(["-v", "error", "-nostdin"]);
        if seconds > 0.0 {
            command.args(["-ss", &seconds.to_string()]);
        }
        let result = command
            .arg("-i")
            .arg(input)
            .args(["-frames:v", "1", "-pix_fmt", "rgb24", "-f", "rawvideo"])
            .arg(root.join(label))
            .output()
            .await
            .unwrap();
        assert!(result.status.success());
    }
    let observed = std::fs::read(root.join("seek-observed")).unwrap();
    let expected = std::fs::read(root.join("seek-expected")).unwrap();
    let zero = std::fs::read(root.join("seek-zero")).unwrap();
    assert_eq!(observed.len(), 320 * 180 * 3);
    assert_eq!(observed.len(), expected.len());
    let mse = |reference: &[u8]| {
        observed
            .iter()
            .zip(reference)
            .map(|(a, b)| {
                let delta = f64::from(*a) - f64::from(*b);
                delta * delta
            })
            .sum::<f64>()
            / observed.len() as f64
    };
    assert!(
        mse(&expected) < 100.0,
        "seek first decoded frame must match requested source time; mse={} zero={}",
        mse(&expected),
        mse(&zero)
    );
    assert!(
        mse(&expected) < mse(&zero) * 0.1,
        "seek must not restart at time zero"
    );
}

async fn assert_decodable(ffmpeg: &str, media: &Path, root: &Path, label: &str) {
    let playlist = std::fs::read_dir(media)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "m3u8")
        })
        .expect("output playlist");
    let result = tokio::process::Command::new(ffmpeg)
        .args([
            "-v",
            "error",
            "-nostdin",
            "-protocol_whitelist",
            "file,crypto,data",
            "-i",
        ])
        .arg(playlist)
        .args(["-frames:v", "8", "-f", "framemd5"])
        .arg(root.join(format!("{label}.md5")))
        .output()
        .await
        .unwrap();
    assert!(
        result.status.success(),
        "managed torrent output must decode"
    );
    let frames = std::fs::read_to_string(root.join(format!("{label}.md5"))).unwrap();
    assert!(frames.lines().filter(|line| !line.starts_with('#')).count() >= 8);
}
