//! Engine failure reasons for operators. Raw stderr can carry URLs, hosts,
//! paths and header values, so only a category and an allowlisted detail leave.
use super::*;
use std::collections::VecDeque;

const TAIL_BYTES: usize = 8 * 1024;
const DETAIL_CHARS: usize = 160;
const DRAIN_WAIT: Duration = Duration::from_millis(250);

pub(super) struct StderrTail {
    buffer: Arc<std::sync::Mutex<VecDeque<u8>>>,
    task: tokio::task::JoinHandle<()>,
}
impl StderrTail {
    pub(super) fn attach(child: &mut Child) -> Option<Self> {
        let mut stderr = child.stderr.take()?;
        let buffer = Arc::new(std::sync::Mutex::new(VecDeque::with_capacity(TAIL_BYTES)));
        let collected = buffer.clone();
        let task = tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            while let Ok(read @ 1..) = stderr.read(&mut chunk).await {
                let mut tail = collected.lock().unwrap_or_else(|e| e.into_inner());
                tail.extend(&chunk[..read]);
                let excess = tail.len().saturating_sub(TAIL_BYTES);
                tail.drain(..excess);
            }
        });
        Some(Self { buffer, task })
    }
    pub(super) async fn reason(&mut self) -> Reason {
        classify(&self.drained().await)
    }
    pub(super) async fn network_trouble(&mut self) -> bool {
        network_trouble(&self.drained().await)
    }
    async fn drained(&mut self) -> Vec<u8> {
        // A finished JoinHandle panics when it is polled again.
        if !self.task.is_finished() {
            let _ = timeout(DRAIN_WAIT, &mut self.task).await;
        }
        let tail = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        tail.iter().copied().collect()
    }
}
impl Drop for StderrTail {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Reason {
    pub(super) category: &'static str,
    pub(super) detail: String,
}

const CATEGORIES: &[(&str, &[&str])] = &[
    ("signal", &["received signal", "exiting normally, received"]),
    (
        "forbidden_reference",
        &[
            "forbidden for security reasons",
            "not on whitelist",
            "not a common multimedia extension",
            "blocked for security reasons",
            "mismatches allowed extensions",
        ],
    ),
    ("playlist_reload", &["failed to reload playlist"]),
    ("segment_unavailable", &["failed to open segment", "skipping"]),
    ("storage_full", &["no space left"]),
    ("permission", &["permission denied", "operation not permitted"]),
    ("out_of_memory", &["cannot allocate memory"]),
    (
        "timestamps",
        &["monotonic", "invalid dts", "invalid pts", "timestamp"],
    ),
    ("bitstream", &["malformed", "no startcode", "bitstream"]),
    ("stream_mapping", &["matches no streams", "stream map"]),
    (
        "codec_parameters",
        &["codec parameters", "codec not currently supported", "could not find tag"],
    ),
    (
        "output_write",
        &["error writing", "error muxing", "could not write header", "to the muxer", "error closing"],
    ),
    ("decode", &["decoding", "decoder"]),
    ("encode", &["encoder", "encoding"]),
    ("hardware", &["vaapi", "qsv", "vulkan", "hwaccel", "hardware"]),
    ("input_open", &["error opening input"]),
    ("invalid_data", &["invalid data", "invalid argument"]),
];

pub(super) fn classify(stderr: &[u8]) -> Reason {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<_> = text
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    for line in lines.iter().rev() {
        let lower = line.to_ascii_lowercase();
        if let Some((category, _)) = CATEGORIES
            .iter()
            .find(|(_, needles)| needles.iter().any(|needle| lower.contains(needle)))
        {
            return Reason {
                category,
                detail: sanitize_line(line),
            };
        }
    }
    Reason {
        category: if lines.is_empty() { "silent" } else { "unclassified" },
        detail: lines.last().map(|line| sanitize_line(line)).unwrap_or_default(),
    }
}

/// Reads who logged a line, never what it says: FFmpeg's messages change
/// between versions, its component prefix does not.
pub(super) fn network_trouble(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr)
        .split(['\n', '\r'])
        .any(|line| {
            let mut tokens = line.split_whitespace();
            while let Some(name) = tokens.next().and_then(|token| token.strip_prefix('[')) {
                if tokens.next() != Some("@") {
                    break;
                }
                if matches!(name, "http" | "https" | "httpproxy" | "tls" | "tcp" | "crypto") {
                    return true;
                }
                tokens.next();
            }
            false
        })
}

fn component(token: &str) -> Option<&str> {
    let name = token.strip_prefix('[')?;
    (!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'#'))
        .then_some(name)
}

fn allowed_word(word: &str) -> bool {
    let word = word.trim_end_matches([',', ';', ':', '!', '.']);
    !word.is_empty()
        && word.len() <= 24
        && (word.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-' || b == b'_')
            || word.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-' | b':' | b'+'))
            || matches!(word, "h264" | "hevc" | "h265" | "mpeg2video" | "ac3" | "eac3" | "mp2" | "mp3" | "mp4"))
}

pub(super) fn sanitize_line(line: &str) -> String {
    let mut words = Vec::new();
    let mut tokens = line.split_whitespace().peekable();
    while let Some(token) = tokens.next() {
        if let Some(name) = component(token) {
            if tokens.peek() == Some(&"@") {
                tokens.next();
                tokens.next();
            }
            words.push(format!("[{name}]"));
            continue;
        }
        if allowed_word(token) {
            words.push(token.to_owned());
        } else if words.last().map(String::as_str) != Some("<redacted>") {
            words.push("<redacted>".to_owned());
        }
    }
    let mut detail = words.join(" ");
    if detail.len() > DETAIL_CHARS {
        let cut = (0..=DETAIL_CHARS)
            .rev()
            .find(|index| detail.is_char_boundary(*index))
            .unwrap_or(0);
        detail.truncate(cut);
    }
    detail
}

pub(super) fn exit_meaning(code: Option<i32>) -> &'static str {
    match code {
        None => "killed_by_signal",
        Some(0) => "clean_exit",
        Some(255) => "operation_not_permitted_or_interrupted",
        Some(254) => "file_not_found",
        Some(251) => "io_error",
        Some(244) => "out_of_memory",
        Some(243) => "permission_denied",
        Some(234) => "invalid_argument",
        Some(228) => "no_space",
        Some(183) => "invalid_data",
        Some(187) => "external_library",
        Some(1) => "generic_error",
        Some(_) => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_meaningful_line_names_the_category_and_identifying_tokens_never_survive() {
        let stderr = b"[hls @ 0x55d0c0a1b2c0] Opening 'http://user:secret@provider.example:8080/live/user/pass/1.ts' for reading\n\
[hls @ 0x55d0c0a1b2c0] A HLS playlist item '/var/lib/playback-gateway/media/abc/segment-000000004.ts' referred to an external file 'http://10.0.0.7/x'. Opening this file was forbidden for security reasons\n\
Authorization: Bearer abc123SECRETtoken\n";
        let reason = classify(stderr);
        assert_eq!(reason.category, "forbidden_reference");
        assert!(reason.detail.starts_with("[hls] A HLS playlist item <redacted> referred to an external file <redacted>"), "{}", reason.detail);
        for leaked in ["provider", "example", "secret", "user", "10.0.0.7", "var", "segment-", "0x55", "abc123", "Bearer"] {
            assert!(!reason.detail.contains(leaked), "{leaked} leaked: {}", reason.detail);
        }
    }

    #[test]
    fn network_trouble_is_told_by_who_logged_it() {
        for line in [
            "[https @ 0x55d0c0a1b2c0] HTTP error 403 Forbidden",
            "[http @ 0x55d0c0a1b2c0] in words nobody has seen yet",
            "[in#0/matroska,webm @ 0x55d0c0a1b2c0] [tls @ 0x55d0c0a1b2c1] Error in the pull function.",
            "frame=1\r[tcp @ 0x55d0c0a1b2c0] Connection timed out",
        ] {
            assert!(network_trouble(line.as_bytes()), "{line}");
        }
        for line in [
            "",
            "[h264 @ 0x55d0c0a1b2c0] error while decoding MB 53 20, bytestream -7",
            "[matroska,webm @ 0x55d0c0a1b2c0] File ended prematurely at pos. 9 (0x9)",
            "[hls @ 0x55d0c0a1b2c0] Opening 'https://fixture.invalid/[http @ 0x1]' for reading",
        ] {
            assert!(!network_trouble(line.as_bytes()), "{line}");
        }
    }

    #[test]
    fn unknown_and_empty_stderr_are_reported_without_content() {
        assert_eq!(
            classify(b""),
            Reason {
                category: "silent",
                detail: String::new()
            }
        );
        let reason = classify(b"[mpegts @ 0x1] something odd host.example.net=abc\n");
        assert_eq!(reason.category, "unclassified");
        assert_eq!(reason.detail, "[mpegts] something odd <redacted>");
    }

    #[test]
    fn timestamp_and_signal_failures_are_distinguished() {
        assert_eq!(
            classify(b"[hls @ 0x2] Application provided invalid, non monotonically increasing dts to muxer in stream 0: 900 >= 900\n").category,
            "timestamps"
        );
        assert_eq!(classify(b"Exiting normally, received signal 15.\n").category, "signal");
        assert_eq!(exit_meaning(Some(255)), "operation_not_permitted_or_interrupted");
        assert_eq!(exit_meaning(None), "killed_by_signal");
    }

    #[tokio::test]
    async fn the_tail_keeps_the_final_error_of_a_long_running_process() {
        let mut child = tokio::process::Command::new("/bin/sh")
            .args([
                "-c",
                "i=0; while [ $i -lt 400 ]; do echo \"[hls @ 0x1] noise line $i\" >&2; i=$((i+1)); done; echo '[hls @ 0x1] Failed to reload playlist 0' >&2; exit 1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut tail = StderrTail::attach(&mut child).unwrap();
        assert!(!child.wait().await.unwrap().success());
        let reason = tail.reason().await;
        assert_eq!(reason.category, "playlist_reload");
        assert_eq!(reason.detail, "[hls] Failed to reload playlist 0");
    }
}
