use std::{
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

#[path = "../../test-support/port_probes.rs"]
mod port_probes;

const CRATES: [&str; 6] = [
    "engine",
    "control",
    "ffi",
    "runtime-host",
    "torrent-policy",
    "telemetry",
];

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name != "target") {
                rust_sources(&path, out);
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn offenders(patterns: &[&str]) -> Vec<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut sources = Vec::new();
    for krate in CRATES {
        rust_sources(&root.join(krate), &mut sources);
    }
    assert!(
        sources.len() > 50,
        "the walk must reach the workspace sources"
    );
    let mut found = Vec::new();
    for source in sources {
        let relative = source
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if relative == "control/tests/fixture_rules.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&source).unwrap();
        for (line, content) in text.lines().enumerate() {
            if patterns.iter().any(|pattern| content.contains(pattern)) {
                found.push(format!("{relative}:{}", line + 1));
            }
        }
    }
    found
}

#[test]
fn the_gateway_image_is_built_from_every_crate() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let read = |file: &str| std::fs::read_to_string(root.join(file)).unwrap();
    let workspace = read("Cargo.toml");
    let members = workspace
        .lines()
        .find_map(|line| line.strip_prefix("members = ["))
        .unwrap();
    let mut members: Vec<_> = members.split('"').skip(1).step_by(2).collect();
    let image = read("Dockerfile");
    for member in &members {
        assert!(
            image.contains(&format!("COPY {member} ./{member}\n")),
            "cargo reads every crate of the workspace, and the Dockerfile doesn't copy {member}"
        );
    }
    let mut checked = CRATES;
    members.sort_unstable();
    checked.sort_unstable();
    assert_eq!(members, checked, "the rules in this file read every crate");
}

#[test]
fn not_contacted_assertions_ignore_host_port_probes() {
    let found = offenders(&[".accept().is_ok()", ".accept().is_err()"]);
    assert!(
        found.is_empty(),
        "use port_probes::contacted so a host port scanner is not mistaken for gateway traffic: {found:?}"
    );
}

#[test]
fn tests_take_real_ffmpeg_only_from_the_opt_in_variables() {
    let found = offenders(&["var(\"FFMPEG_PATH\")", "var(\"FFPROBE_PATH\")"]);
    assert!(
        found.is_empty(),
        "real-FFmpeg tests are #[ignore] and read PLAYBACK_TEST_FFMPEG/PLAYBACK_TEST_FFPROBE: {found:?}"
    );
}

#[test]
fn started_gateways_choose_their_own_port() {
    let found = offenders(&["env(\"BIND_ADDRESS\", "]);
    assert!(
        found.is_empty(),
        "start the gateway with servers::gateway: a port reserved and released for it can be taken before it is opened: {found:?}"
    );
}

async fn send(address: std::net::SocketAddr, bytes: &'static [u8]) -> TcpStream {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(bytes).await.unwrap();
    stream
}

#[tokio::test]
async fn safe_method_probes_are_not_contact() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let _head = send(address, b"HEAD / HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    let _options = send(address, b"OPTIONS * HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!port_probes::contacted(listener.into_std().unwrap()));
}

#[tokio::test]
async fn media_requests_and_silent_or_binary_connections_are_contact() {
    for bytes in [
        &b"GET /secret.ts HTTP/1.1\r\n\r\n"[..],
        &b"\x13BitTorrent protocol"[..],
        &b""[..],
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _probe = send(listener.local_addr().unwrap(), b"HEAD / HTTP/1.1\r\n\r\n").await;
        let mut stream = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        stream.write_all(bytes).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            port_probes::contacted(listener.into_std().unwrap()),
            "{:?}",
            String::from_utf8_lossy(bytes)
        );
    }
}

#[tokio::test]
async fn fixtures_skip_probes_and_serve_the_next_media_request() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut probe = send(address, b"HEAD / HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    let _media = send(address, b"GET /live.ts HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    let (_, head) = port_probes::accept_request(&listener).await.unwrap();
    assert!(head.starts_with(b"GET /live.ts "));
    let mut rest = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(1), probe.read_to_end(&mut rest)).await;
    assert!(rest.is_empty(), "a probe gets no fixture response");
}
