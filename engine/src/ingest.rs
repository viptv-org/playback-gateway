//! Private live replay. Only the ingest process has network protocols enabled;
//! output readers can open generated local files, never upstream child URLs.
use super::*;
use std::{collections::BTreeMap, sync::Weak};

#[cfg(test)]
const REPLAY_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReplayKind {
    Ts,
    Matroska,
}
impl ReplayKind {
    pub(super) fn for_probe(probe: &Probe) -> Self {
        if probe
            .streams
            .iter()
            .find(|s| s.is_video())
            .is_some_and(|s| s.codec_name.as_deref() == Some("ffv1"))
            || probe.streams.iter().any(|s| {
                s.codec_type.as_deref() == Some("audio") && s.codec_name.as_deref() == Some("flac")
            })
            || probe
                .streams
                .iter()
                .any(|s| s.codec_type.as_deref() == Some("subtitle"))
        {
            Self::Matroska
        } else {
            Self::Ts
        }
    }
    fn extensions(self) -> &'static str {
        match self {
            Self::Ts => "ts,m3u8",
            Self::Matroska => "mkv,m3u8",
        }
    }
}

fn matroska_segment_number(file: &str) -> Option<u64> {
    let digits = file.strip_prefix("segment-")?.strip_suffix(".mkv")?;
    (digits.len() >= 9 && digits.len() <= 16 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

// Orphan cleanup recognizes private generated files without advertising them
// as viewer-facing media resources.
pub(super) fn generated_replay_file(file: &str) -> bool {
    matroska_segment_number(file).is_some()
}

/// Parses the private segment list: at most twelve generated segment names,
/// strictly increasing. Anything else (paths, URLs, reordering) is refused.
pub(super) fn matroska_playlist(text: &str) -> Result<Vec<u64>, ()> {
    if text.len() > 16 * 1024 || !text.starts_with("#EXTM3U") {
        return Err(());
    }
    let numbers: Vec<_> = text
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|name| matroska_segment_number(name).ok_or(()))
        .collect::<Result<_, _>>()?;
    if numbers.len() > 12 || numbers.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(());
    }
    Ok(numbers)
}

// The segment muxer limits its playlist, not files. Retain three evicted
// segments for already-reading outputs; never delete an unlisted/open new file.
async fn matroska_window(dir: &std::path::Path) -> Result<bool, ()> {
    let text = match tokio::fs::read_to_string(dir.join("index.m3u8")).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(()),
    };
    let numbers = matroska_playlist(&text)?;
    if numbers.is_empty() {
        return Ok(false);
    }
    let keep = numbers[0].saturating_sub(3);
    let mut files = tokio::fs::read_dir(dir).await.map_err(|_| ())?;
    while let Some(file) = files.next_entry().await.map_err(|_| ())? {
        let name = file.file_name();
        if name
            .to_str()
            .and_then(matroska_segment_number)
            .is_some_and(|number| number < keep)
        {
            match tokio::fs::remove_file(file.path()).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(()),
            }
        }
    }
    for number in numbers {
        if !tokio::fs::metadata(dir.join(format!("segment-{number:09}.mkv")))
            .await
            .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn within_budget(dir: &std::path::Path, limit: u64) -> bool {
    let Ok(mut files) = tokio::fs::read_dir(dir).await else {
        return false;
    };
    let mut bytes = 0u64;
    loop {
        match files.next_entry().await {
            Ok(Some(file)) => {
                let metadata = match file.metadata().await {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(_) => return false,
                };
                bytes = bytes.saturating_add(metadata.len());
                if bytes > limit {
                    return false;
                }
            }
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
}

/// The private Matroska replay's segment muxer. Every segment is a complete
/// Matroska file that starts on a keyframe; every output joins them with
/// `joinable`.
pub(super) fn matroska_replay_args(cmd: &mut Command, dir: &std::path::Path) {
    cmd.args([
        "-f",
        "segment",
        "-segment_format",
        "matroska",
        "-segment_time",
        "2",
        "-segment_list_type",
        "m3u8",
        "-segment_list_size",
        "12",
        "-segment_list_flags",
        "+live",
        "-segment_list",
    ])
    .arg(dir.join("index.m3u8"))
    .arg(dir.join("segment-%09d.mkv"));
}

#[cfg(not(test))]
const INGEST_STALL: Duration = Duration::from_secs(10);
#[cfg(test)]
const INGEST_STALL: Duration = Duration::from_secs(3);
#[cfg(not(test))]
const ADOPT_STALL: Duration = Duration::from_secs(6);
#[cfg(test)]
const ADOPT_STALL: Duration = Duration::from_millis(1000);
const INGEST_RECONNECTS: u32 = 5;
/// Looks without anything new after which a new viewer no longer waits.
const LOOKS_UNTIL_ENDED: u32 = 3;
// EXTINF rounds away the last audio frame; keep a resumed clock strictly ahead.
const RESUME_MARGIN_SECONDS: f64 = 0.1;
const RETIRE_WAIT: Duration = Duration::from_secs(5);
/// How long a replay stays for an output that has not read all of it yet.
const READ_OUT_WAIT: Duration = Duration::from_secs(30);
/// For how long the replay of a recording surely still has its first part.
const RECORDING_BEGINS: Duration = Duration::from_secs(15);

fn reconnect_delay(attempt: u32) -> Duration {
    Duration::from_millis(500 << attempt.min(3))
}

enum IngestMaps {
    Auto,
    Explicit(Vec<u32>),
}

struct IngestCommand {
    ffmpeg: PathBuf,
    source: String,
    headers: String,
    maps: IngestMaps,
    kind: ReplayKind,
    dir: PathBuf,
    playlist: PathBuf,
    copyts: bool,
}
impl IngestCommand {
    fn build(
        &self,
        sanitizer: Option<&sanitize::HlsSanitizer>,
        start: &channel_end::Start,
        resumes_at: Option<f64>,
        capture_stderr: bool,
    ) -> Command {
        let mut cmd = Command::new(&self.ffmpeg);
        let (says, stderr) = match (capture_stderr, start.listing()) {
            (true, _) => ("info", Stdio::piped()),
            (false, Some(_)) => ("warning", Stdio::piped()),
            (false, None) => ("error", Stdio::null()),
        };
        cmd.kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr);
        cmd.args(["-hide_banner", "-loglevel", says, "-nostdin", "-y"]);
        if self.copyts {
            cmd.arg("-copyts");
        }
        let input = source_input(
            &mut cmd,
            &self.source,
            &self.headers,
            sanitizer,
            Reconnect::Live,
        );
        start.args(&mut cmd);
        cmd.arg("-i").arg(input);
        match &self.maps {
            IngestMaps::Auto => {
                cmd.args(["-map", "0:V:0?", "-map", "0:a?"]);
            }
            IngestMaps::Explicit(maps) => {
                for original in maps {
                    cmd.arg("-map").arg(format!("0:{original}"));
                }
            }
        }
        cmd.args(["-c", "copy"]);
        if matches!(self.maps, IngestMaps::Auto) {
            cmd.args(["-sn", "-dn", "-map_metadata:g", "-1", "-map_chapters", "-1"]);
        } else {
            cmd.args(["-dn", "-map_metadata", "-1", "-map_chapters", "-1"]);
        }
        if self.copyts {
            cmd.args(["-max_interleave_delta", "1000000"]);
        }
        if let Some(seconds) = resumes_at {
            let offset = seconds + RESUME_MARGIN_SECONDS;
            cmd.arg("-output_ts_offset").arg(format!("{offset:.6}"));
        }
        match self.kind {
            ReplayKind::Ts => {
                cmd.args([
                    "-f",
                    "hls",
                    "-hls_time",
                    "2",
                    "-hls_list_size",
                    "12",
                    "-hls_delete_threshold",
                    "3",
                    "-hls_flags",
                    if resumes_at.is_some() {
                        "delete_segments+temp_file+independent_segments+omit_endlist+append_list"
                    } else {
                        "delete_segments+temp_file+independent_segments+omit_endlist"
                    },
                    "-hls_segment_filename",
                ])
                .arg(self.dir.join("segment-%09d.ts"))
                .arg(&self.playlist);
            }
            ReplayKind::Matroska => matroska_replay_args(&mut cmd, &self.dir),
        }
        cmd
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
struct FfmpegInputInfo {
    format_name: Option<String>,
    has_length: bool,
    has_subtitle: bool,
    has_unidentified: bool,
    local_to_original: BTreeMap<u32, u32>,
}

fn parse_stream_index(text: &str) -> Option<u32> {
    let digits: String = text.chars().take_while(|c| c.is_ascii_digit()).collect();
    (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
}

fn parse_ffmpeg_input_info(stderr: &[u8]) -> FfmpegInputInfo {
    let text = String::from_utf8_lossy(stderr);
    let mut info = FfmpegInputInfo::default();
    let mut in_input = false;
    let mut in_mapping = false;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Input #0, ") {
            if let Some(format) = rest.split(", from ").next().filter(|s| !s.is_empty()) {
                info.format_name = Some(format.to_owned());
            }
            in_input = true;
            in_mapping = false;
            continue;
        }
        if line.starts_with("Output #") {
            in_input = false;
            in_mapping = false;
            continue;
        }
        if line.starts_with("Stream mapping:") {
            in_input = false;
            in_mapping = true;
            continue;
        }
        if in_input && line.trim_start().starts_with("Duration: ") {
            info.has_length = !line.contains("Duration: N/A");
        } else if in_input && line.contains("Stream #0:") && line.contains(": Subtitle:") {
            info.has_subtitle = true;
        } else if in_input
            && line.contains("Stream #0:")
            && (line.contains(": Unknown:")
                || line.contains(": Data: bin_data")
                || line.split_once(": Audio: ").is_some_and(|(_, sound)| {
                    let codec = sound.split([' ', ',']).next().unwrap_or_default();
                    let tag = sound
                        .split_once(" / 0x")
                        .and_then(|(_, tag)| u32::from_str_radix(tag.split(')').next()?, 16).ok())
                        .unwrap_or_default();
                    let format = info.format_name.as_deref().unwrap_or_default();
                    sound_only::guessed_sound(format, codec, tag)
                }))
        {
            info.has_unidentified = true;
        } else if in_mapping {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("Stream #0:") {
                if let Some((orig, arrow)) = rest.split_once("-> #0:") {
                    if let (Some(orig), Some(local)) =
                        (parse_stream_index(orig.trim()), parse_stream_index(arrow.trim()))
                    {
                        info.local_to_original.insert(local, orig);
                    }
                }
            } else if !line.starts_with(' ') && !line.is_empty() {
                in_mapping = false;
            }
        }
    }
    info
}

fn ingest_startup_unrecoverable(stderr: &[u8]) -> bool {
    let failure = probe::probe_failure(stderr);
    if matches!(
        failure,
        probe::ProbeFailure::Http(_)
            | probe::ProbeFailure::Network
            | probe::ProbeFailure::Timeout
            | probe::ProbeFailure::Protocol
    ) {
        return true;
    }
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    [
        "connection refused",
        "name or service not known",
        "failed to resolve hostname",
        "no route to host",
        "network is unreachable",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

// FFmpeg can unlink a published segment before the probe process starts.
async fn latest_ts_segment(dir: &std::path::Path) -> Option<std::fs::File> {
    for _ in 0..2 {
        let playlist = tokio::fs::read_to_string(dir.join("index.m3u8")).await.ok()?;
        for line in playlist
            .lines()
            .rev()
            .filter(|line| line.starts_with("segment-") && media_type(line) == Some("video/mp2t"))
        {
            if let Ok(file) = tokio::fs::File::open(dir.join(line)).await {
                if file
                    .metadata()
                    .await
                    .is_ok_and(|m| m.is_file() && m.len() > 0)
                {
                    return Some(file.into_std().await);
                }
            }
        }
    }
    None
}

type StderrFlush = tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>;

struct StderrLog {
    buffer: Arc<std::sync::Mutex<Vec<u8>>>,
    flush: Option<StderrFlush>,
}

impl StderrLog {
    fn empty() -> Self {
        Self {
            buffer: Arc::default(),
            flush: None,
        }
    }

    fn append(&self, bytes: &[u8]) {
        let mut buf = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        let remaining = (64 * 1024usize).saturating_sub(buf.len());
        buf.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
    }

    fn collected(&self) -> Vec<u8> {
        self.buffer.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Includes bytes written before the call that the collector has not read yet.
    async fn flushed(&self) -> Vec<u8> {
        if let Some(flush) = &self.flush {
            let (reply, done) = tokio::sync::oneshot::channel();
            if flush.send(reply).is_ok() {
                let _ = done.await;
            }
        }
        self.collected()
    }
}

/// False once the pipe has reached end of file or failed.
fn drain_available(stderr: &tokio::process::ChildStderr, log: &StderrLog) -> bool {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let mut chunk = [0u8; 4096];
        loop {
            // SAFETY: the descriptor stays owned by `stderr` for the whole call
            // and Tokio opened it non-blocking, so an empty pipe returns EAGAIN.
            let count = unsafe {
                libc::read(stderr.as_raw_fd(), chunk.as_mut_ptr().cast(), chunk.len())
            };
            match count {
                0 => return false,
                n if n > 0 => log.append(&chunk[..n as usize]),
                _ => match std::io::Error::last_os_error().kind() {
                    std::io::ErrorKind::Interrupted => {}
                    std::io::ErrorKind::WouldBlock => return true,
                    _ => return false,
                },
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (stderr, log);
        true
    }
}

fn spawn_stderr_collector(
    mut stderr: tokio::process::ChildStderr,
) -> (StderrLog, tokio::task::JoinHandle<()>) {
    let (flush, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let log = StderrLog {
        buffer: Arc::default(),
        flush: Some(flush),
    };
    let collected = StderrLog {
        buffer: log.buffer.clone(),
        flush: None,
    };
    let task = tokio::spawn(async move {
        let mut chunk = [0u8; 4096];
        loop {
            tokio::select! {
                read = stderr.read(&mut chunk) => match read {
                    Ok(0) | Err(_) => break,
                    Ok(n) => collected.append(&chunk[..n]),
                },
                Some(reply) = requests.recv() => {
                    let open = drain_available(&stderr, &collected);
                    let _ = reply.send(());
                    if !open {
                        break;
                    }
                }
            }
        }
    });
    (log, task)
}

#[derive(Default)]
struct ReplayProgress {
    newest: Option<u64>,
    segments: u64,
    produced_seconds: f64,
    longest_seconds: f64,
}
impl ReplayProgress {
    fn apply(&mut self, playlist: &str, dir: &std::path::Path) -> bool {
        let mut duration = 0.0;
        let mut advanced = false;
        for line in playlist.lines() {
            if let Some(value) = line.strip_prefix("#EXTINF:") {
                duration = value
                    .split(',')
                    .next()
                    .and_then(|value| value.trim().parse::<f64>().ok())
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .unwrap_or(0.0);
            } else if !line.is_empty() && !line.starts_with('#') {
                let number = line
                    .strip_prefix("segment-")
                    .and_then(|rest| rest.split('.').next())
                    .and_then(|digits| digits.parse::<u64>().ok());
                if let Some(number) = number.filter(|n| self.newest.is_none_or(|newest| *n > newest)) {
                    self.newest = Some(number);
                    self.segments += 1;
                    // When FFmpeg gets nothing at all it lists an empty part with
                    // the length of the one before.
                    if std::fs::metadata(dir.join(line)).is_ok_and(|part| part.len() == 0) {
                        duration = 0.0;
                    }
                    self.produced_seconds += duration;
                    self.longest_seconds = self.longest_seconds.max(duration);
                    advanced |= duration > 0.0;
                }
                duration = 0.0;
            }
        }
        advanced
    }
    // Copied segments end at keyframes: long-GOP channels publish less often.
    fn cadence(&self) -> Duration {
        Duration::from_secs_f64(self.longest_seconds.clamp(0.0, 30.0))
    }
}

#[derive(Clone, Copy)]
struct Liveness {
    progressed: Instant,
    cadence: Duration,
}
impl Liveness {
    fn stalled_for(&self, base: Duration, cadences: u32) -> bool {
        self.progressed.elapsed() >= base.max(self.cadence * cadences)
    }
}

pub(super) struct SharedIngest {
    pub(super) playlist: PathBuf,
    pub(super) probe: Arc<Probe>,
    indices: BTreeMap<u32, u32>,
    kind: ReplayKind,
    pub(super) captions: Option<Arc<captions::Captions>>,
    initial_segments: BTreeMap<u32, u32>,
    recording_since: Option<Instant>,
    running: Arc<std::sync::atomic::AtomicBool>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    liveness: Arc<std::sync::Mutex<Liveness>>,
    retire: Arc<tokio::sync::Notify>,
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
    cleanup_tasks: CleanupTasks,
}

impl SharedIngest {
    pub(super) fn initial_segment_seconds(&self, audio_index: Option<u32>) -> u32 {
        audio_index
            .and_then(|index| self.initial_segments.get(&index).copied())
            .unwrap_or(HLS_INITIAL_SEGMENT_SECONDS)
    }
    pub(super) fn index(&self, original: u32) -> Result<u32, String> {
        self.indices
            .get(&original)
            .copied()
            .ok_or_else(|| "Replay track unavailable".into())
    }
    /// The private replay is segmented Matroska, which a reader must join (see
    /// `joinable`) rather than read through the HLS demuxer.
    pub(super) fn matroska(&self) -> bool {
        self.kind == ReplayKind::Matroska
    }
    /// Whether an output that joins now begins with the first part, not near the
    /// newest one as on a channel.
    fn begins(&self) -> bool {
        self.recording_since
            .is_some_and(|since| since.elapsed() < RECORDING_BEGINS)
    }
    /// How an output reads this replay. Its process then needs [`Self::feed`].
    pub(super) fn input(&self) -> progressive::ReaderInput<'_> {
        if self.matroska() {
            progressive::ReaderInput::Joined
        } else {
            progressive::ReaderInput::Playlist {
                extensions: self.kind.extensions(),
                playlist: &self.playlist,
                from_first: self.begins(),
            }
        }
    }
    /// Joins a Matroska replay into a reader started with [`Self::input`]. The
    /// join ends with the replay, at the first write to a reader that is gone,
    /// or when `stopped` resolves, and then closes the reader's stdin.
    pub(super) fn feed(
        &self,
        reader: &mut Child,
        stopped: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let (Some(mut stdin), Some(replay)) = (reader.stdin.take(), self.playlist.parent()) else {
            return;
        };
        let (replay, from_first) = (replay.to_owned(), self.begins());
        tokio::spawn(async move {
            tokio::select! {
                error = joinable::follow(&replay, from_first, &mut stdin) => {
                    tracing::debug!(?error, "Matroska replay join ended");
                }
                _ = stopped => {}
            }
        });
    }
    pub(super) fn running(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::Acquire)
    }
    /// The channel has closed, and the replay has got all that it listed. It is
    /// still looked at for some time and may go on.
    pub(super) fn closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::Acquire)
    }
    /// Nothing more comes in: given up or closed.
    pub(super) fn ended(&self) -> bool {
        !self.running() || self.closed()
    }
    pub(super) fn stalled(&self) -> bool {
        self.liveness
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stalled_for(ADOPT_STALL, 2)
    }
    fn retire(&self) {
        self.retire.notify_one();
    }
}
impl Drop for SharedIngest {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        if let Some(task) = self.task.take() {
            let mut tasks = self.cleanup_tasks.lock().unwrap_or_else(|e| e.into_inner());
            tasks.retain(|task| !task.is_finished());
            tasks.push(task);
        }
    }
}

/// Replay retains the first real video, if any, and every audio track in a deterministic
/// order. Qualified text subtitles follow the audio tracks; every original
/// index is verified against the actual replay, never guessed by a caller.
pub(super) fn replay_indices(probe: &Probe) -> Option<BTreeMap<u32, u32>> {
    let mut indices = BTreeMap::new();
    if let Some(video) = probe.picture().ok()? {
        if !matches!(
            video.codec_name.as_deref(),
            Some("h264" | "hevc" | "mpeg2video" | "ffv1")
        ) {
            return None;
        }
        indices.insert(video.index?, 0);
    }
    let mut audio: Vec<_> = probe
        .streams
        .iter()
        .filter(|s| s.codec_type.as_deref() == Some("audio"))
        .collect();
    if audio.len() > 32 {
        return None;
    }
    audio.sort_by_key(|s| s.index);
    for stream in audio {
        if !matches!(
            stream.codec_name.as_deref(),
            Some("aac" | "mp2" | "mp3" | "ac3" | "eac3" | "flac")
        ) {
            return None;
        }
        if indices.insert(stream.index?, indices.len() as u32).is_some() {
            return None;
        }
    }
    let mut subtitles: Vec<_> = probe
        .streams
        .iter()
        .filter(|s| s.codec_type.as_deref() == Some("subtitle"))
        .collect();
    if subtitles.len() > 32 || !subtitles.is_empty() && !cfg!(target_os = "linux") {
        return None;
    }
    subtitles.sort_by_key(|s| s.index);
    for stream in subtitles {
        if stream.codec_name.as_deref() != Some("subrip") {
            return None;
        }
        let index = stream.index.filter(|index| *index <= 65535)?;
        if indices.insert(index, indices.len() as u32).is_some() {
            return None;
        }
    }
    Some(indices)
}

#[derive(Clone)]
pub(super) struct IngestEntry {
    ingest: Weak<SharedIngest>,
    terminated: Arc<std::sync::atomic::AtomicBool>,
}
impl IngestEntry {
    async fn wait_terminated(&self, limit: Duration) -> bool {
        timeout(limit, async {
            while !self.terminated.load(std::sync::atomic::Ordering::Acquire) {
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .is_ok()
    }
}
pub(super) type IngestRegistry = Mutex<HashMap<[u8; 32], IngestEntry>>;
pub(super) type IngestFlights = Mutex<HashMap<[u8; 32], Weak<Mutex<()>>>>;

struct StartingIngest {
    session: Option<Session>,
    terminated: Arc<std::sync::atomic::AtomicBool>,
    cleanup_tasks: CleanupTasks,
}
impl StartingIngest {
    async fn cleanup(mut self) {
        if let Some(session) = self.session.take() {
            session.cleanup().await;
            self.terminated
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }
}
impl Drop for StartingIngest {
    fn drop(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        let terminated = self.terminated.clone();
        let task = tokio::spawn(async move {
            session.cleanup().await;
            terminated.store(true, std::sync::atomic::Ordering::Release);
        });
        let mut tasks = self.cleanup_tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.retain(|task| !task.is_finished());
        tasks.push(task);
    }
}

pub(super) enum LiveIngestProbe {
    Ready(Arc<SharedIngest>),
    Fallback,
}

fn ingest_key(scope: &str, source: &str, headers: &str) -> [u8; 32] {
    let mut digest = Sha256::new();
    for value in [scope, source, headers] {
        digest.update((value.len() as u64).to_be_bytes());
        digest.update(value.as_bytes());
    }
    digest.finalize().into()
}

type SkippedParts = tokio::task::JoinHandle<std::collections::BTreeSet<u64>>;

fn skipped_parts(child: &mut tokio::process::Child) -> Option<SkippedParts> {
    child.stderr.take().map(channel_end::skipped_parts)
}

struct FinishIngest {
    key: [u8; 32],
    dir: PathBuf,
    playlist: PathBuf,
    probe: Arc<Probe>,
    indices: BTreeMap<u32, u32>,
    kind: ReplayKind,
    captions: Option<Arc<captions::Captions>>,
    initial_segments: BTreeMap<u32, u32>,
    command: IngestCommand,
    start: channel_end::Start,
    skipped: Option<SkippedParts>,
    progress: ReplayProgress,
    session: Session,
    terminated: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(target_os = "linux")]
    caption_pipes: Option<captions::Pipes>,
    stderr_drainer: Option<tokio::task::JoinHandle<()>>,
}

impl PlaybackManager {
    async fn ingest_flight(&self, key: [u8; 32]) -> Arc<Mutex<()>> {
        let mut flights = self.ingest_flights.lock().await;
        flights.retain(|_, value| value.strong_count() > 0);
        if let Some(flight) = flights.get(&key).and_then(Weak::upgrade) {
            flight
        } else {
            let flight = Arc::new(Mutex::new(()));
            flights.insert(key, Arc::downgrade(&flight));
            flight
        }
    }

    async fn adopt_or_retire_ingest(
        &self,
        key: [u8; 32],
        scope: &str,
        source: &str,
        headers: &str,
        expected: Option<(&BTreeMap<u32, u32>, ReplayKind)>,
    ) -> Result<Option<Arc<SharedIngest>>, String> {
        let entry = self.ingests.lock().await.get(&key).cloned();
        if let Some(existing) = entry.as_ref().and_then(|entry| entry.ingest.upgrade()) {
            if let Some((indices, kind)) = expected {
                if existing.indices != *indices || existing.kind != kind {
                    return Err("Input cleanup pending".into());
                }
            }
            if existing.running() && !existing.stalled() {
                return Ok(Some(existing));
            }
            tracing::warn!(
                ingest_id = existing
                    .playlist
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|p| p.to_str()),
                running = existing.running(),
                "Retiring a stalled live ingest before starting a fresh one"
            );
            existing.retire();
            self.evict_probe_cache(source, headers, true, Some(scope))
                .await;
        }
        if let Some(entry) = &entry {
            if !entry.wait_terminated(RETIRE_WAIT).await {
                return Err("Input cleanup pending".into());
            }
        }
        Ok(None)
    }

    async fn first_start(&self, source: &str, headers: &str) -> channel_end::Start {
        let _open = self.upstreams.open(source, "playlist");
        channel_end::first(source, headers).await
    }

    pub(super) async fn reuse_live_ingest(
        &self,
        scope: &str,
        source: &str,
        headers: &str,
    ) -> Result<Option<Arc<SharedIngest>>, String> {
        let key = ingest_key(scope, source, headers);
        let flight = self.ingest_flight(key).await;
        let _flight = flight.lock().await;
        self.adopt_or_retire_ingest(key, scope, source, headers, None)
            .await
    }

    async fn inspect_local_segment(
        &self,
        segment: std::fs::File,
        dir: &std::path::Path,
        permits: Arc<InputPermits>,
        replay_max_bytes: u64,
    ) -> Result<Probe, String> {
        let entries = format!(
            "{}:frame=stream_index,interlaced_frame,top_field_first:frame_tags=:frame_side_data=",
            probe::FULL_PROBE_ENTRIES
        );
        let mut inspect = Command::new(&self.config.ffprobe);
        contain_media_process(&mut inspect);
        inspect
            .kill_on_drop(true)
            .stdin(Stdio::from(segment))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "pipe",
                "-threads",
                "1",
                "-skip_frame",
                "nokey",
                "-read_intervals",
                "%+#8",
                "-show_frames",
                "-show_entries",
                &entries,
                "-of",
                "json",
                "-i",
                "pipe:0",
            ]);
        let child = inspect
            .spawn()
            .map_err(|_| "Replay inspection unavailable")?;
        tracing::info!(
            process_id = child.id(),
            inspection_profile = "local_replay_facts_v1",
            inspection_program = %self.config.ffprobe.display(),
            ingest_id = dir.file_name().and_then(|p| p.to_str()),
            "Replay inspection launched"
        );
        let mut guard = ProbeChild {
            child: Some(child),
            permits: Some(permits),
            cleanup_tasks: self.cleanup_tasks.clone(),
            upstream: None,
        };
        let stdout = guard
            .child
            .as_mut()
            .and_then(|child| child.stdout.take())
            .ok_or("Replay inspection unavailable")?;
        let facts = timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = probe_output(stdout, 1024 * 1024) => result,
                _ = async {
                    loop {
                        if !within_budget(dir, replay_max_bytes).await { break; }
                        sleep(Duration::from_millis(100)).await;
                    }
                } => Err(crate::probe::ProbeFailure::Oversized),
            }
        })
        .await;
        let success = timeout(
            Duration::from_secs(2),
            guard.child.as_mut().expect("inspection child").wait(),
        )
        .await;
        guard.reap().await;
        if !matches!(success, Ok(Ok(status)) if status.success()) {
            return Err("Replay inspection unavailable".into());
        }
        let mut replay = match facts {
            Ok(Ok(bytes)) => probe::decoded_field_order(&bytes)
                .map_err(|_| "Invalid replay metadata".to_owned())?,
            _ => return Err("Replay inspection unavailable".into()),
        };
        if let Some(format) = replay.format.as_object_mut() {
            format.remove("duration");
            format.remove("size");
        }
        for stream in replay.streams.iter_mut().filter(|s| s.is_video()) {
            let missing_avg = stream
                .avg_frame_rate
                .as_deref()
                .is_none_or(|rate| !compat::frame_rate_within(Some(rate), u32::MAX));
            if missing_avg
                && stream
                    .r_frame_rate
                    .as_deref()
                    .is_some_and(|rate| compat::frame_rate_within(Some(rate), u32::MAX))
            {
                stream.avg_frame_rate = stream.r_frame_rate.clone();
            }
        }
        Ok(replay)
    }

    async fn finish_shared_ingest(&self, state: FinishIngest) -> Arc<SharedIngest> {
        let FinishIngest {
            key,
            dir,
            playlist,
            probe,
            indices,
            kind,
            captions,
            initial_segments,
            command,
            mut start,
            mut skipped,
            mut progress,
            mut session,
            terminated,
            #[cfg(target_os = "linux")]
            caption_pipes,
            mut stderr_drainer,
        } = state;
        let replay_max_bytes = self.replay_max_bytes;
        let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let alive = running.clone();
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let nothing_new = closed.clone();
        let liveness = Arc::new(std::sync::Mutex::new(Liveness {
            progressed: Instant::now(),
            cadence: progress.cadence(),
        }));
        let observed = liveness.clone();
        let retire = Arc::new(tokio::sync::Notify::new());
        let retired = retire.clone();
        let (cancel, mut cancelled) = tokio::sync::oneshot::channel();
        let active_captions = captions.clone();
        let upstreams = self.upstreams.clone();
        let reconnects = kind == ReplayKind::Ts && captions.is_none();
        let playlist_source = probe.playlist();
        let recording_since = start.listing().map(|_| Instant::now());
        let ingest_id = dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        // Count bytes as well as segments: a hostile source with rare keyframes
        // must not grow a nominally time-bounded replay without a storage limit.
        let task = tokio::spawn(async move {
            #[cfg(target_os = "linux")]
            let _caption_pipes = caption_pipes;
            let started = Instant::now();
            let mut last_progress = Instant::now();
            let mut attempts = 0u32;
            let mut attempts_before = 0;
            let mut had = None;
            let mut started_at = 0.0;
            let reason = loop {
                tokio::select! {
                    _ = &mut cancelled => break "released",
                    _ = retired.notified() => break "retired",
                    _ = sleep(Duration::from_millis(100)) => {}
                }
                if kind == ReplayKind::Matroska && matroska_window(&session.dir).await.is_err() {
                    break "replay_invalid";
                }
                if !within_budget(&session.dir, replay_max_bytes).await {
                    break "replay_budget";
                }
                if active_captions
                    .as_ref()
                    .is_some_and(|cache| !cache.healthy())
                {
                    break "captions_failed";
                }
                // Before the playlist: an encoder lists its last segment as it exits.
                let status = session.child.as_mut().map(|child| child.try_wait());
                if let Ok(text) = tokio::fs::read_to_string(&command.playlist).await {
                    if progress.apply(&text, &session.dir) {
                        last_progress = Instant::now();
                        attempts = 0;
                        had = None;
                        nothing_new.store(false, std::sync::atomic::Ordering::Release);
                    }
                }
                let current = Liveness {
                    progressed: last_progress,
                    cadence: progress.cadence(),
                };
                *observed.lock().unwrap_or_else(|e| e.into_inner()) = current;
                let exit = match status {
                    Some(Ok(None)) if !current.stalled_for(INGEST_STALL, 3) => continue,
                    Some(Ok(None)) => None,
                    Some(Ok(Some(status))) => Some(status),
                    _ => None,
                };
                tracing::warn!(
                    ingest_id = %ingest_id,
                    exit_code = ?exit.and_then(|status| status.code()),
                    clean_exit = exit.is_some_and(|status| status.success()),
                    stalled = exit.is_none(),
                    segments = progress.segments,
                    produced_seconds = progress.produced_seconds,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    attempt = attempts,
                    "Live ingest upstream ended"
                );
                if let Some(mut child) = session.child.take() {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                }
                if let Some(drainer) = stderr_drainer.take() {
                    drainer.abort();
                }
                session.upstream.take();
                if !reconnects {
                    break "upstream_ended";
                }
                let without_error = exit.is_some_and(|status| status.success());
                let told = match skipped.take() {
                    Some(told) => timeout(Duration::from_secs(1), told).await.ok(),
                    None => None,
                };
                let told = told.and_then(Result::ok).unwrap_or_default();
                let read = progress.produced_seconds - started_at;
                let goes_on = start.after(read, &told, without_error);
                // A part that always breaks off brings something every time.
                if goes_on.as_ref() == Some(&start) {
                    attempts = attempts.max(attempts_before);
                }
                if goes_on.is_none() {
                    had = start.listing().cloned().or(had);
                }
                let look = goes_on.is_none() && (playlist_source && without_error || had.is_some());
                let next = loop {
                    if attempts >= INGEST_RECONNECTS {
                        break Err("reconnects_exhausted");
                    }
                    let next = async {
                        sleep(reconnect_delay(attempts)).await;
                        if !look {
                            return goes_on.clone().or(Some(channel_end::Start::Usual));
                        }
                        let _open = upstreams.open(&command.source, "playlist");
                        channel_end::look(&mut had, &command.source, &command.headers).await
                    };
                    let next = tokio::select! {
                        _ = &mut cancelled => break Err("released"),
                        _ = retired.notified() => break Err("retired"),
                        next = next => next,
                    };
                    attempts += 1;
                    if let Some(next) = next {
                        break Ok(next);
                    }
                    if attempts >= LOOKS_UNTIL_ENDED {
                        nothing_new.store(true, std::sync::atomic::Ordering::Release);
                    }
                    tracing::info!(
                        ingest_id = %ingest_id,
                        attempt = attempts,
                        "Live channel has ended and lists nothing new"
                    );
                };
                start = match next {
                    Ok(next) => next,
                    Err(reason) => break reason,
                };
                started_at = progress.produced_seconds;
                attempts_before = attempts;
                let nothing_left = goes_on.is_some() && attempts > LOOKS_UNTIL_ENDED;
                nothing_new.store(nothing_left, std::sync::atomic::Ordering::Release);
                let mut cmd = command.build(
                    session.sanitizer.as_deref(),
                    &start,
                    Some(started_at),
                    false,
                );
                match cmd.spawn() {
                    Ok(mut child) => {
                        skipped = skipped_parts(&mut child);
                        session.child = Some(child);
                        session.upstream = Some(upstreams.open(&command.source, "ingest"));
                        last_progress = Instant::now();
                        tracing::info!(
                            ingest_id = %ingest_id,
                            attempt = attempts,
                            resume_seconds = progress.produced_seconds,
                            "Live ingest reconnected"
                        );
                    }
                    Err(_) => break "spawn_failed",
                }
            };
            alive.store(false, std::sync::atomic::Ordering::Release);
            tracing::info!(
                ingest_id = %ingest_id,
                reason,
                segments = progress.segments,
                produced_seconds = progress.produced_seconds,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Live ingest stopped"
            );
            let read_out = nothing_new.load(std::sync::atomic::Ordering::Acquire);
            if read_out && reason == "reconnects_exhausted" {
                tokio::select! {
                    _ = &mut cancelled => {}
                    _ = retired.notified() => {}
                    _ = sleep(READ_OUT_WAIT) => {}
                }
            }
            if let Some(drainer) = stderr_drainer.take() {
                drainer.abort();
            }
            session.cleanup().await;
            terminated.store(true, std::sync::atomic::Ordering::Release);
        });
        let ingest = Arc::new(SharedIngest {
            playlist,
            probe,
            indices,
            kind,
            captions,
            initial_segments,
            recording_since,
            running,
            closed,
            liveness,
            retire,
            cancel: Some(cancel),
            task: Some(task),
            cleanup_tasks: self.cleanup_tasks.clone(),
        });
        let mut ingests = self.ingests.lock().await;
        ingests.get_mut(&key).expect("registered ingest").ingest = Arc::downgrade(&ingest);
        ingests.retain(|_, entry| {
            entry.ingest.strong_count() > 0
                || !entry.terminated.load(std::sync::atomic::Ordering::Acquire)
        });
        ingest
    }

    pub(super) async fn prepare_live_ingest(
        &self,
        scope: &str,
        source: &str,
        headers: &str,
    ) -> Result<LiveIngestProbe, String> {
        self.initialize().await?;
        let key = ingest_key(scope, source, headers);
        let flight = self.ingest_flight(key).await;
        let _flight = flight.lock().await;
        if let Some(existing) = self
            .adopt_or_retire_ingest(key, scope, source, headers, None)
            .await?
        {
            return Ok(LiveIngestProbe::Ready(existing));
        }
        if self
            .cached_probe_hit(source, headers, true, Some(scope))
            .await
            .is_some()
        {
            return Ok(LiveIngestProbe::Fallback);
        }
        let permit = self
            .ingest_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| MSG_INGEST_CAPACITY)?;
        let permits = Arc::new(InputPermits {
            _playback: permit.into(),
            _provider: None,
        });
        tokio::fs::create_dir_all(&self.config.root)
            .await
            .map_err(|_| "Media storage unavailable")?;
        let root = tokio::fs::canonicalize(&self.config.root)
            .await
            .map_err(|_| "Media storage unavailable")?;
        let dir = root.join(Uuid::new_v4().to_string());
        tokio::fs::create_dir(&dir)
            .await
            .map_err(|_| "Media storage unavailable")?;
        let playlist = dir.join("index.m3u8");
        let session = Session {
            caption_track: None,
            stream: None,
            _source_probe: None,
            sanitizer: None,
            direct: None,
            ingest: None,
            capability: String::new(),
            dir: dir.clone(),
            child: None,
            diagnostics: None,
            touched: Instant::now(),
            stable_target_duration: false,
            target_duration: None,
            audio_target_duration: None,
            fmp4_hls: false,
            vtt_target_duration: None,
            supervised_live: true,
            throttle: Throttle::default(),
            permits,
            cleanup_tasks: self.cleanup_tasks.clone(),
            upstream: None,
            source_end: None,
        };
        let terminated = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut startup = StartingIngest {
            session: Some(session),
            terminated: terminated.clone(),
            cleanup_tasks: self.cleanup_tasks.clone(),
        };
        {
            let mut ingests = self.ingests.lock().await;
            ingests.retain(|_, entry| {
                entry.ingest.strong_count() > 0
                    || !entry.terminated.load(std::sync::atomic::Ordering::Acquire)
            });
            ingests.insert(
                key,
                IngestEntry {
                    ingest: Weak::new(),
                    terminated: terminated.clone(),
                },
            );
        }
        let authenticated_hls = probe::needs_hls_sanitizer(source, headers);
        if authenticated_hls {
            let permits = startup
                .session
                .as_ref()
                .expect("startup session")
                .permits
                .clone();
            match sanitize::HlsSanitizer::start(source, &sanitize::header_map(headers), Some(permits))
                .await
            {
                Ok(sanitizer) => {
                    startup.session.as_mut().expect("startup session").sanitizer = Some(sanitizer);
                }
                Err(_) => {
                    startup.cleanup().await;
                    return Err(
                        "Could not inspect source video safely; try another stream".into(),
                    );
                }
            }
        }
        let command = IngestCommand {
            ffmpeg: self.config.ffmpeg.clone(),
            source: source.to_owned(),
            headers: headers.to_owned(),
            maps: IngestMaps::Auto,
            kind: ReplayKind::Ts,
            dir: dir.clone(),
            playlist: playlist.clone(),
            copyts: false,
        };
        self.upstreams.settle_probe(source).await;
        let start = channel_end::Start::Usual;
        let mut cmd = command.build(
            startup
                .session
                .as_ref()
                .expect("startup session")
                .sanitizer
                .as_deref(),
            &start,
            None,
            true,
        );
        let mut changes = output_changes::OutputChanges::new(&dir);
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(error) => {
                startup.cleanup().await;
                if error.kind() == std::io::ErrorKind::NotFound {
                    return Ok(LiveIngestProbe::Fallback);
                }
                return Err("Playback engine unavailable".into());
            }
        };
        let (stderr_log, stderr_task) = match child.stderr.take() {
            Some(stderr) => {
                let (log, task) = spawn_stderr_collector(stderr);
                (log, Some(task))
            }
            None => (StderrLog::empty(), None),
        };
        {
            let session = startup.session.as_mut().expect("startup session");
            session.child = Some(child);
            session.upstream = Some(self.upstreams.open(source, "ingest"));
        }
        let mut progress = ReplayProgress::default();
        let started_wall_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        tracing::info!(
            process_id = startup
                .session
                .as_ref()
                .and_then(|s| s.child.as_ref())
                .and_then(|child| child.id()),
            started_wall_ns,
            "Playback producer launched"
        );
        let replay_max_bytes = self.replay_max_bytes;
        let ready_state = {
            let session = startup.session.as_mut().expect("startup session");
            timeout(Duration::from_secs(20), async {
                loop {
                    if !matches!(session.child.as_mut().map(|c| c.try_wait()), Some(Ok(None))) {
                        return Some(false);
                    }
                    if !within_budget(&dir, replay_max_bytes).await {
                        return None;
                    }
                    if let Ok(text) = tokio::fs::read_to_string(&playlist).await {
                        progress.apply(&text, &dir);
                    }
                    if playback_ready(&dir, None).await {
                        return Some(true);
                    }
                    changes.wait().await;
                }
            })
            .await
            .ok()
            .flatten()
        };
        if ready_state != Some(true) {
            startup.cleanup().await;
            let stderr = stderr_log.flushed().await;
            if ready_state.is_none()
                || authenticated_hls
                || ingest_startup_unrecoverable(&stderr)
            {
                tracing::warn!(live = true, "Playback source inspection failed");
                return Err("Could not inspect source video safely; try another stream".into());
            }
            sleep(Duration::from_millis(250)).await;
            return Ok(LiveIngestProbe::Fallback);
        }
        let stderr_snapshot = stderr_log.flushed().await;
        let info = parse_ffmpeg_input_info(&stderr_snapshot);
        if info.has_subtitle
            || info.has_length
                && info.format_name.as_deref() == Some("hls")
                && self.first_start(source, headers).await.listing().is_some()
        {
            startup.cleanup().await;
            if let Some(task) = stderr_task {
                task.abort();
            }
            sleep(Duration::from_millis(250)).await;
            return Ok(LiveIngestProbe::Fallback);
        }
        let Some(segment) = latest_ts_segment(&dir).await else {
            startup.cleanup().await;
            if let Some(task) = stderr_task {
                task.abort();
            }
            return Err("Could not inspect source video safely; try another stream".into());
        };
        let permits = startup
            .session
            .as_ref()
            .expect("startup session")
            .permits
            .clone();
        let mut replay = match self
            .inspect_local_segment(segment, &dir, permits, replay_max_bytes)
            .await
        {
            Ok(replay) => replay,
            Err(_) => {
                startup.cleanup().await;
                if let Some(task) = stderr_task {
                    task.abort();
                }
                return Err("Could not inspect source video safely; try another stream".into());
            }
        };
        let identified = info.format_name.is_some() && !info.has_unidentified;
        replay.disguised_hls = authenticated_hls;
        if let Some(format_name) = info.format_name {
            if let Some(map) = replay.format.as_object_mut() {
                map.insert("format_name".into(), serde_json::json!(format_name));
            } else {
                replay.format = serde_json::json!({ "format_name": format_name });
            }
        } else if authenticated_hls || probe::hls_path(source) {
            if let Some(map) = replay.format.as_object_mut() {
                map.insert("format_name".into(), serde_json::json!("hls"));
            } else {
                replay.format = serde_json::json!({ "format_name": "hls" });
            }
        }
        if identified {
            let permits = startup
                .session
                .as_ref()
                .expect("startup session")
                .permits
                .clone();
            replay.sound_only = self
                .sound_only(&replay, source, headers, Some(permits))
                .await
                .unwrap_or(false);
        }
        let has_data_stream = replay
            .streams
            .iter()
            .any(|s| s.codec_type.as_deref() == Some("data"));
        let ts_compatible = !has_data_stream
            && !replay.image_only_hls()
            && replay_indices(&replay).is_some()
            && ReplayKind::for_probe(&replay) == ReplayKind::Ts;
        if !ts_compatible {
            startup.cleanup().await;
            if let Some(task) = stderr_task {
                task.abort();
            }
            sleep(Duration::from_millis(250)).await;
            return Ok(LiveIngestProbe::Fallback);
        }
        if !info.local_to_original.is_empty()
            && replay
                .streams
                .iter()
                .all(|s| s.index.is_some_and(|local| info.local_to_original.contains_key(&local)))
        {
            let mut remapped = replay.clone();
            for stream in &mut remapped.streams {
                if let Some(local) = stream.index {
                    stream.index = info.local_to_original.get(&local).copied();
                }
            }
            if let Some(mapped) = replay_indices(&remapped) {
                if mapped
                    .iter()
                    .all(|(orig, local)| info.local_to_original.get(local) == Some(orig))
                {
                    replay = remapped;
                }
            }
        }
        let indices = replay_indices(&replay).expect("validated replay indices");
        let initial_segments = indices
            .keys()
            .map(|original| {
                (
                    *original,
                    hls::initial_segment_seconds(&replay, Some(*original)),
                )
            })
            .collect();
        let probe = Arc::new(replay);
        self.store_probe_cache(source, headers, true, Some(scope), probe.clone())
            .await;
        let mut session = startup.session.take().expect("prepared ingest session");
        session._source_probe = Some(probe.clone());
        let ingest = self
            .finish_shared_ingest(FinishIngest {
                key,
                dir,
                playlist,
                probe,
                indices,
                kind: ReplayKind::Ts,
                captions: None,
                initial_segments,
                command,
                start,
                skipped: None,
                progress,
                session,
                terminated,
                #[cfg(target_os = "linux")]
                caption_pipes: None,
                stderr_drainer: stderr_task,
            })
            .await;
        Ok(LiveIngestProbe::Ready(ingest))
    }

    pub(super) async fn shared_ingest(
        &self,
        scope: &str,
        source: &str,
        headers: &str,
        probe: Arc<Probe>,
    ) -> Result<Arc<SharedIngest>, String> {
        self.initialize().await?;
        let indices = replay_indices(&probe).ok_or("Source replay unsupported")?;
        let kind = ReplayKind::for_probe(&probe);
        let captions = probe
            .streams
            .iter()
            .any(|s| s.codec_type.as_deref() == Some("subtitle"))
            .then(|| Arc::new(captions::Captions::default()));
        let replay_max_bytes = self.replay_max_bytes;
        let key = ingest_key(scope, source, headers);
        let flight = self.ingest_flight(key).await;
        let _flight = flight.lock().await;
        if let Some(existing) = self
            .adopt_or_retire_ingest(key, scope, source, headers, Some((&indices, kind)))
            .await?
        {
            return Ok(existing);
        }
        let permit = self
            .ingest_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| MSG_INGEST_CAPACITY)?;
        let permits = Arc::new(InputPermits {
            _playback: permit.into(),
            _provider: None,
        });
        tokio::fs::create_dir_all(&self.config.root)
            .await
            .map_err(|_| "Media storage unavailable")?;
        let root = tokio::fs::canonicalize(&self.config.root)
            .await
            .map_err(|_| "Media storage unavailable")?;
        let dir = root.join(Uuid::new_v4().to_string());
        tokio::fs::create_dir(&dir)
            .await
            .map_err(|_| "Media storage unavailable")?;
        let playlist = dir.join("index.m3u8");
        let session = Session {
            caption_track: None,
            stream: None,
            _source_probe: Some(probe.clone()),
            sanitizer: None,
            direct: None,
            ingest: None,
            capability: String::new(),
            dir: dir.clone(),
            child: None,
            diagnostics: None,
            touched: Instant::now(),
            stable_target_duration: false,
            target_duration: None,
            audio_target_duration: None,
            fmp4_hls: false,
            vtt_target_duration: None,
            supervised_live: true,
            throttle: Throttle::default(),
            permits,
            cleanup_tasks: self.cleanup_tasks.clone(),
            upstream: None,
            source_end: None,
        };
        let terminated = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut startup = StartingIngest {
            session: Some(session),
            terminated: terminated.clone(),
            cleanup_tasks: self.cleanup_tasks.clone(),
        };
        {
            let mut ingests = self.ingests.lock().await;
            ingests.retain(|_, entry| {
                entry.ingest.strong_count() > 0
                    || !entry.terminated.load(std::sync::atomic::Ordering::Acquire)
            });
            ingests.insert(
                key,
                IngestEntry {
                    ingest: Weak::new(),
                    terminated: terminated.clone(),
                },
            );
        }
        let session = startup.session.as_mut().expect("startup session");
        session.sanitizer =
            sanitize::for_reader(&probe, source, headers, Some(session.permits.clone())).await?;
        let mut ordered: Vec<_> = indices.iter().collect();
        ordered.sort_by_key(|(_, replay)| **replay);
        let command = IngestCommand {
            ffmpeg: self.config.ffmpeg.clone(),
            source: source.to_owned(),
            headers: headers.to_owned(),
            maps: IngestMaps::Explicit(ordered.into_iter().map(|(original, _)| *original).collect()),
            kind,
            dir: dir.clone(),
            playlist: playlist.clone(),
            copyts: captions.is_some(),
        };
        let start = if probe.playlist() && probe.duration().is_some() {
            self.first_start(source, headers).await
        } else {
            channel_end::Start::Usual
        };
        self.upstreams.settle_probe(source).await;
        let mut cmd = command.build(session.sanitizer.as_deref(), &start, None, false);
        #[cfg(target_os = "linux")]
        let mut caption_pipes = match &captions {
            Some(cache) => Some(captions::Pipes::attach(&mut cmd, &probe, cache.clone())?),
            None => None,
        };
        let mut changes = output_changes::OutputChanges::new(&dir);
        let mut child = cmd.spawn().map_err(|_| "Playback engine unavailable")?;
        let skipped = skipped_parts(&mut child);
        session.child = Some(child);
        session.upstream = Some(self.upstreams.open(source, "ingest"));
        let mut progress = ReplayProgress::default();
        let started_wall_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        tracing::info!(
            process_id = session.child.as_ref().and_then(|child| child.id()),
            started_wall_ns,
            "Playback producer launched"
        );
        #[cfg(target_os = "linux")]
        if let Some(pipes) = &mut caption_pipes {
            pipes.spawned();
        }
        let ready = timeout(Duration::from_secs(20), async {
            loop {
                if !matches!(session.child.as_mut().map(|c| c.try_wait()), Some(Ok(None))) {
                    return false;
                }
                if !within_budget(&dir, replay_max_bytes).await {
                    return false;
                }
                if captions.as_ref().is_some_and(|cache| !cache.healthy()) {
                    return false;
                }
                if let Ok(text) = tokio::fs::read_to_string(&playlist).await {
                    progress.apply(&text, &dir);
                }
                let ready = match kind {
                    ReplayKind::Ts => playback_ready(&dir, None).await,
                    ReplayKind::Matroska => match matroska_window(&dir).await {
                        Ok(ready) => ready,
                        Err(()) => return false,
                    },
                };
                if ready {
                    return true;
                }
                changes.wait().await;
            }
        })
        .await
        .unwrap_or(false);
        if !ready {
            startup.cleanup().await;
            return Err("Source replay unavailable".into());
        }
        // Inspect the generated replay before trusting original-to-local indices.
        // This is a local read, with provider protocols and headers absent.
        let mut inspect = Command::new(&self.config.ffprobe);
        contain_media_process(&mut inspect);
        inspect
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        inspect
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-allowed_extensions",
                kind.extensions(),
                "-show_streams",
                "-of",
                "json",
                "-i",
            ])
            .arg(&playlist);
        let child = inspect
            .spawn()
            .map_err(|_| "Replay inspection unavailable")?;
        tracing::info!(
            process_id = child.id(),
            inspection_profile = "local_replay_streams_v1",
            inspection_program = %self.config.ffprobe.display(),
            allowed_extensions = kind.extensions(),
            ingest_id = playlist
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|p| p.to_str()),
            "Replay inspection launched"
        );
        let mut guard = ProbeChild {
            child: Some(child),
            permits: Some(session.permits.clone()),
            cleanup_tasks: self.cleanup_tasks.clone(),
            upstream: None,
        };
        let stdout = guard
            .child
            .as_mut()
            .and_then(|child| child.stdout.take())
            .ok_or("Replay inspection unavailable")?;
        let facts = timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = probe_output(stdout, 1024 * 1024) => result,
                _ = async {
                    loop {
                        if kind == ReplayKind::Matroska && matroska_window(&dir).await.is_err() { break; }
                        if !within_budget(&dir,replay_max_bytes).await { break; }
                        sleep(Duration::from_millis(100)).await;
                    }
                } => Err(crate::probe::ProbeFailure::Oversized),
            }
        })
        .await;
        let success = timeout(
            Duration::from_secs(2),
            guard.child.as_mut().expect("inspection child").wait(),
        )
        .await;
        guard.reap().await;
        let replay: Probe = match facts {
            Ok(Ok(bytes)) => {
                serde_json::from_slice(&bytes).map_err(|_| "Invalid replay metadata")?
            }
            _ => {
                startup.cleanup().await;
                return Err("Replay inspection unavailable".into());
            }
        };
        if !matches!(success, Ok(Ok(status)) if status.success())
            || !indices.iter().all(|(original, local)| {
                let source = probe.streams.iter().find(|s| s.index == Some(*original));
                let target = replay.streams.iter().find(|s| s.index == Some(*local));
                matches!((source, target), (Some(a), Some(b)) if
                    a.codec_type == b.codec_type && a.codec_name == b.codec_name
                    && a.width == b.width && a.height == b.height && a.channels == b.channels)
            })
        {
            startup.cleanup().await;
            return Err("Replay stream mapping changed".into());
        }
        let initial_segments = indices
            .iter()
            .map(|(original, local)| {
                (
                    *original,
                    hls::initial_segment_seconds(&replay, Some(*local)),
                )
            })
            .collect();
        let session = startup.session.take().expect("prepared ingest session");
        let ingest = self
            .finish_shared_ingest(FinishIngest {
                key,
                dir,
                playlist,
                probe,
                indices,
                kind,
                captions,
                initial_segments,
                command,
                start,
                skipped,
                progress,
                session,
                terminated,
                #[cfg(target_os = "linux")]
                caption_pipes,
                stderr_drainer: None,
            })
            .await;
        Ok(ingest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe() -> Probe {
        serde_json::from_value(serde_json::json!({"streams": [
            {"index":9,"codec_type":"audio","codec_name":"aac"},
            {"index":5,"codec_type":"video","codec_name":"h264"},
            {"index":3,"codec_type":"audio","codec_name":"ac3"},
            {"index":12,"codec_type":"data","codec_name":"bin_data"}
        ]}))
        .unwrap()
    }

    #[test]
    fn sparse_original_indices_map_video_then_sorted_audio_without_product_fields() {
        assert_eq!(
            replay_indices(&probe()).unwrap(),
            BTreeMap::from([(5, 0), (3, 1), (9, 2)])
        );
    }

    #[test]
    fn replay_indices_start_with_the_sound_only_when_the_source_has_no_picture() {
        let mut facts = probe();
        facts.streams.remove(1);
        assert_eq!(replay_indices(&facts), None);
        facts.sound_only = true;
        assert_eq!(replay_indices(&facts), Some(BTreeMap::from([(3, 0), (9, 1)])));
        assert_eq!(ReplayKind::for_probe(&facts).extensions(), "ts,m3u8");
    }

    #[test]
    fn mpeg2_video_uses_lossless_ts_replay_without_changing_decoder_eligibility() {
        let mut facts = probe();
        facts.streams[1].codec_name = Some("mpeg2video".into());
        assert_eq!(replay_indices(&facts), replay_indices(&probe()));
    }

    #[test]
    fn verified_ffv1_or_flac_select_private_matroska_with_the_same_sparse_indices() {
        let mut facts = probe();
        assert_eq!(ReplayKind::for_probe(&facts).extensions(), "ts,m3u8");
        facts.streams[1].codec_name = Some("ffv1".into());
        assert_eq!(ReplayKind::for_probe(&facts).extensions(), "mkv,m3u8");
        assert_eq!(replay_indices(&facts), replay_indices(&probe()));
        facts = probe();
        facts.streams[0].codec_name = Some("flac".into());
        assert_eq!(ReplayKind::for_probe(&facts).extensions(), "mkv,m3u8");
        assert_eq!(replay_indices(&facts), replay_indices(&probe()));
    }

    #[tokio::test]
    async fn matroska_cleanup_retains_list_grace_and_open_files_and_rejects_unowned_paths() {
        let root = tempfile::tempdir().unwrap();
        for index in 0..20 {
            tokio::fs::write(
                root.path().join(format!("segment-{index:09}.mkv")),
                b"fixture",
            )
            .await
            .unwrap();
        }
        let manifest = format!(
            "#EXTM3U\n{}",
            (7..19)
                .map(|index| format!("segment-{index:09}.mkv\n"))
                .collect::<String>()
        );
        tokio::fs::write(root.path().join("index.m3u8"), &manifest)
            .await
            .unwrap();
        assert_eq!(matroska_window(root.path()).await, Ok(true));
        for index in 0..20 {
            assert_eq!(
                root.path().join(format!("segment-{index:09}.mkv")).exists(),
                index >= 4
            );
        }
        for bad in [
            "../unowned.mkv",
            "segment-000000019.mkv\nsegment-000000007.mkv",
            "https://fixture.invalid/private.mkv",
        ] {
            tokio::fs::write(root.path().join("index.m3u8"), format!("#EXTM3U\n{bad}\n"))
                .await
                .unwrap();
            assert_eq!(matroska_window(root.path()).await, Err(()));
            assert!(root.path().join("segment-000000004.mkv").exists());
        }
    }

    #[tokio::test]
    async fn matroska_logical_budget_counts_an_open_unlisted_segment() {
        let root = tempfile::tempdir().unwrap();
        let file = tokio::fs::File::create(root.path().join("segment-000000019.mkv"))
            .await
            .unwrap();
        file.set_len(REPLAY_BYTES + 1).await.unwrap();
        assert!(!within_budget(root.path(), REPLAY_BYTES).await);
        assert!(within_budget(root.path(), REPLAY_BYTES + 1).await);
    }

    #[tokio::test]
    async fn crashed_private_matroska_is_cleaned_but_foreign_files_remain() {
        let root = tempfile::tempdir().unwrap();
        let generated = root.path().join(Uuid::new_v4().to_string());
        let foreign = root.path().join(Uuid::new_v4().to_string());
        for dir in [&generated, &foreign] {
            tokio::fs::create_dir(dir).await.unwrap();
            for file in [
                "index.m3u8",
                "segment-000000000.mkv",
                "segment-000000001.mkv.tmp",
            ] {
                tokio::fs::write(dir.join(file), b"owned fixture")
                    .await
                    .unwrap();
            }
        }
        tokio::fs::write(foreign.join("notes.txt"), b"foreign fixture")
            .await
            .unwrap();
        lease::cleanup_orphans(root.path()).await.unwrap();
        assert!(!generated.exists());
        assert!(foreign.join("notes.txt").exists());
        assert!(foreign.join("segment-000000000.mkv").exists());
        assert!(
            media_type("segment-000000000.mkv").is_none(),
            "private cleanup must not enable public Matroska resources"
        );
    }

    #[test]
    fn subtitle_unknown_codec_missing_and_duplicate_index_require_original_pipeline() {
        let mut facts = probe();
        facts.streams[3].codec_type = Some("subtitle".into());
        assert!(replay_indices(&facts).is_none());
        facts = probe();
        facts.streams[0].codec_name = Some("opus".into());
        assert!(replay_indices(&facts).is_none());
        facts = probe();
        facts.streams[0].index = None;
        assert!(replay_indices(&facts).is_none());
        facts = probe();
        facts.streams[0].index = Some(5);
        assert!(replay_indices(&facts).is_none());
        facts = probe();
        for index in 100..133 {
            let mut stream = facts.streams[0].clone();
            stream.index = Some(index);
            facts.streams.push(stream);
        }
        assert!(replay_indices(&facts).is_none());
    }

    #[test]
    fn replay_progress_counts_each_generated_segment_once_across_window_slides() {
        let dir = tempfile::tempdir().unwrap();
        let mut progress = ReplayProgress::default();
        let mut apply = |playlist| progress.apply(playlist, dir.path());
        assert!(apply("#EXTM3U\n#EXTINF:2.000000,\nsegment-000000000.ts\n#EXTINF:4.5,\nsegment-000000001.ts\n"));
        assert!(!apply("#EXTM3U\n#EXTINF:2.000000,\nsegment-000000000.ts\n#EXTINF:4.5,\nsegment-000000001.ts\n"));
        assert!(apply("#EXTM3U\n#EXTINF:4.5,\nsegment-000000001.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:2,\nsegment-000000002.mkv\n"));
        assert!(!apply("#EXTM3U\n#EXTINF:2,\n../segment-000000009.ts\n"));
        std::fs::write(dir.path().join("segment-000000003.ts"), "").unwrap();
        assert!(!apply("#EXTM3U\n#EXTINF:2,\nsegment-000000003.ts\n"));
        assert_eq!(progress.segments, 4);
        assert_eq!(progress.produced_seconds, 8.5);
        assert_eq!(progress.cadence(), Duration::from_millis(4500));
    }

    #[test]
    fn a_resumed_ingest_appends_with_a_continued_clock_and_never_ends_the_replay() {
        let command = IngestCommand {
            ffmpeg: "ffmpeg".into(),
            source: "https://fixture.invalid/live.ts".into(),
            headers: String::new(),
            maps: IngestMaps::Explicit(vec![5, 3]),
            kind: ReplayKind::Ts,
            dir: "/replay".into(),
            playlist: "/replay/index.m3u8".into(),
            copyts: false,
        };
        let args = |start, resumes_at| {
            let cmd = command.build(None, &start, resumes_at, false);
            cmd.as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let first = args(channel_end::Start::Usual, None);
        let flags = |args: &[String]| args[args.iter().position(|a| a == "-hls_flags").unwrap() + 1].clone();
        assert_eq!(flags(&first), "delete_segments+temp_file+independent_segments+omit_endlist");
        assert!(!first.iter().any(|arg| arg == "-output_ts_offset"));
        let resumed = args(channel_end::Start::Part(4), Some(12.0));
        let start = resumed.iter().position(|a| a == "-live_start_index").unwrap();
        assert!(start < resumed.iter().position(|a| a == "-i").unwrap());
        assert_eq!(resumed[start + 1], "4");
        assert!(flags(&resumed).ends_with("+omit_endlist+append_list"));
        let offset = resumed.iter().position(|a| a == "-output_ts_offset").unwrap();
        assert_eq!(resumed[offset + 1], "12.100000");
        assert!(offset < resumed.iter().position(|a| a == "-f").unwrap());
        assert!(resumed.windows(2).any(|pair| pair == ["-map", "0:5"]));
    }

    #[cfg(unix)]
    fn scripted_ingest(root: &std::path::Path, encoder: &str) -> Arc<PlaybackManager> {
        let probe = root.join("probe");
        crate::scripts::install_script(&probe, format!("#!/bin/sh\nprintf '%s' '{}'\n", serde_json::to_string(&live_facts()).unwrap()));
        let ffmpeg = root.join("encoder");
        crate::scripts::install_script(&ffmpeg, encoder);
        std::fs::create_dir(root.join("media")).unwrap();
        PlaybackManager::new(Config {
            ffmpeg,
            ffprobe: probe,
            root: root.join("media"),
            max_sessions: 2,
            ttl: Duration::from_secs(60),
        })
    }

    fn live_facts() -> serde_json::Value {
        serde_json::json!({"streams": [
            {"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":360},
            {"index":1,"codec_type":"audio","codec_name":"aac","channels":2}
        ]})
    }

    const SEGMENT_WRITER: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.args"
printf x >> "$0.count"
for last do :; done
dir=${last%/*}
n=$(cat "$0.next" 2>/dev/null || echo 0)
printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:%s\n' "$n" > "$last.tmp"
for i in 1 2 3; do
    name=$(printf 'segment-%09d.ts' "$n")
    printf 'fixture' > "$dir/$name"
    printf '#EXTINF:0.2,\n%s\n' "$name" >> "$last.tmp"
    n=$((n+1))
done
printf '%s' "$n" > "$0.next"
mv "$last.tmp" "$last"
"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn a_live_ingest_reconnects_after_a_clean_upstream_eof_with_one_connection_at_a_time() {
        let root = tempfile::tempdir().unwrap();
        let manager = scripted_ingest(root.path(), &format!("{SEGMENT_WRITER}sleep 1\nexit 0\n"));
        let probe: Arc<Probe> = Arc::new(serde_json::from_value(live_facts()).unwrap());
        let ingest = manager
            .shared_ingest("scope", "https://fixture.invalid/live.ts", "", probe)
            .await
            .unwrap();
        let mut peak = 0;
        timeout(Duration::from_secs(10), async {
            while std::fs::read_to_string(root.path().join("encoder.count")).unwrap_or_default().len() < 3 {
                peak = peak.max(manager.upstream_connections());
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert!(ingest.running());
        assert_eq!(peak, 1);
        let args = std::fs::read_to_string(root.path().join("encoder.args")).unwrap();
        let runs: Vec<_> = args.lines().collect();
        assert!(!runs[0].contains("append_list"));
        assert!(runs[1].contains("+append_list") && runs[1].contains("-output_ts_offset 0.700000"));
        assert!(runs[2].contains("+append_list") && runs[2].contains("-output_ts_offset 1.300000"));
        drop(ingest);
        manager.shutdown().await;
        assert_eq!(manager.upstream_connections(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stalled_shared_ingest_is_retired_and_the_next_viewer_gets_a_fresh_one() {
        let root = tempfile::tempdir().unwrap();
        let manager = scripted_ingest(root.path(), &format!("{SEGMENT_WRITER}exec sleep 30\n"));
        let probe: Arc<Probe> = Arc::new(serde_json::from_value(live_facts()).unwrap());
        let source = "https://fixture.invalid/live.ts";
        let first = manager
            .shared_ingest("scope", source, "", probe.clone())
            .await
            .unwrap();
        let joined = manager
            .shared_ingest("scope", source, "", probe.clone())
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&first, &joined));
        drop(joined);
        sleep(ADOPT_STALL + Duration::from_millis(300)).await;
        assert!(first.stalled() && first.running());
        let fresh = manager
            .shared_ingest("scope", source, "", probe)
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&first, &fresh));
        assert!(!first.running());
        assert!(fresh.running() && !fresh.stalled());
        assert_eq!(manager.upstream_connections(), 1);
        assert_eq!(std::fs::read_to_string(root.path().join("encoder.count")).unwrap(), "xx");
        drop((first, fresh));
        manager.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn every_replay_writer_finishes_startup_cleanup_before_it_creates_a_replay() {
        let mapped = "printf 'Input #0, mpegts, from '\\''https://fixture.invalid/live.ts'\\'':\\nStream mapping:\\n  Stream #0:0 -> #0:0 (copy)\\n  Stream #0:1 -> #0:1 (copy)\\n' >&2\n";
        for writer in ["shared_ingest", "prepare_live_ingest"] {
            let root = tempfile::tempdir().unwrap();
            let manager = scripted_ingest(root.path(), &format!("{SEGMENT_WRITER}{mapped}exec sleep 30\n"));
            let orphan = root.path().join("media").join(Uuid::new_v4().to_string());
            std::fs::create_dir(&orphan).unwrap();
            std::fs::write(orphan.join("index.m3u8"), "#EXTM3U\n").unwrap();
            let held = manager.lifecycle.write().await;
            let source = "https://fixture.invalid/live.ts";
            let ingest = match writer {
                "shared_ingest" => manager
                    .shared_ingest("scope", source, "", Arc::new(serde_json::from_value(live_facts()).unwrap()))
                    .await
                    .unwrap(),
                _ => match manager.prepare_live_ingest("scope", source, "").await.unwrap() {
                    LiveIngestProbe::Ready(ingest) => ingest,
                    LiveIngestProbe::Fallback => panic!("{writer} fell back to a separate probe"),
                },
            };
            assert!(!orphan.exists(), "{writer} created a replay before startup cleanup");
            manager.initialize().await.unwrap();
            assert!(ingest.playlist.exists(), "startup cleanup deleted the replay {writer} created");
            drop(held);
            drop(ingest);
            manager.shutdown().await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stderr_snapshot_includes_output_the_collector_has_not_read_yet() {
        let root = tempfile::tempdir().unwrap();
        let written = root.path().join("written");
        let fifo = std::ffi::CString::new(written.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("printf 'Stream mapping:\\n' >&2; printf x > \"$0\"; exec sleep 30")
            .arg(&written)
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (log, _task) = spawn_stderr_collector(child.stderr.take().unwrap());
        assert_eq!(std::fs::read(&written).unwrap(), b"x");
        assert!(log.collected().is_empty());
        assert_eq!(log.flushed().await, b"Stream mapping:\n");
        child.kill().await.unwrap();
    }

    #[tokio::test]
    async fn replay_budget_counts_partial_segments_and_fails_closed() {
        let root = tempfile::tempdir().unwrap();
        assert!(within_budget(root.path(), REPLAY_BYTES).await);
        let file = tokio::fs::File::create(root.path().join("segment-000000000.ts.tmp"))
            .await
            .unwrap();
        file.set_len(REPLAY_BYTES + 1).await.unwrap();
        assert!(!within_budget(root.path(), REPLAY_BYTES).await);
        assert!(within_budget(root.path(), REPLAY_BYTES + 1).await);
        assert!(!within_budget(&root.path().join("missing"), REPLAY_BYTES).await);
    }

    #[test]
    fn ffmpeg_input_info_parses_format_subtitles_and_stream_mapping() {
        let stderr = b"\
Input #0, mpegts, from 'http://fixture.invalid/live.ts':
  Stream #0:3[0x101](eng): Audio: aac (LC), 48000 Hz, stereo
  Stream #0:5[0x100]: Video: h264 (High), yuv420p, 1280x720
  Stream #0:9[0x102](spa): Audio: ac3, 48000 Hz, 5.1
Output #0, hls, to '/replay/index.m3u8':
  Stream #0:0: Video: h264
Stream mapping:
  Stream #0:5 -> #0:0 (copy)
  Stream #0:3 -> #0:1 (copy)
  Stream #0:9 -> #0:2 (copy)
";
        let info = parse_ffmpeg_input_info(stderr);
        assert!(!info.has_length);
        assert_eq!(info.format_name.as_deref(), Some("mpegts"));
        assert!(!info.has_subtitle && !info.has_unidentified);
        assert_eq!(
            info.local_to_original,
            BTreeMap::from([(0, 5), (1, 3), (2, 9)])
        );

        let sub_stderr = b"\
Input #0, matroska,webm, from 'http://fixture.invalid/sub.mkv':
  Stream #0:0: Video: h264
  Stream #0:1: Audio: aac
  Stream #0:2: Subtitle: subrip
Output #0, hls, to '/replay/index.m3u8':
";
        let sub_info = parse_ffmpeg_input_info(sub_stderr);
        assert_eq!(sub_info.format_name.as_deref(), Some("matroska,webm"));
        assert!(sub_info.has_subtitle);

        for (length, known) in [("N/A", false), ("00:01:00.00", true)] {
            let line = format!("  Duration: {length}, start: 1.400000, bitrate: 0 kb/s");
            let stderr = format!("Input #0, hls, from 'fixture':\n{line}\n");
            assert_eq!(parse_ffmpeg_input_info(stderr.as_bytes()).has_length, known);
        }
        for (line, unidentified) in [
            ("Unknown: none (4[0][0][0] / 0x0034)", true),
            ("Data: bin_data ([6][0][0][0] / 0x0006)", true),
            ("Audio: mp3 (mp3float) (4[0][0][0] / 0x0034), 0 channels, fltp", true),
            ("Data: timed_id3 (ID3  / 0x20334449)", false),
            ("Audio: aac (LC) ([15][0][0][0] / 0x000F), 48000 Hz, stereo, fltp", false),
            ("Audio: ac3 (AC-3 / 0x332D4341), 48000 Hz, stereo, fltp", false),
            ("Audio: aac (LC), 48000 Hz, stereo, fltp", false),
            ("Video: h264 (High), yuv420p", false),
        ] {
            let stderr = format!("Input #0, mpegts, from 'fixture':\n  Stream #0:0[0x100]: {line}\n");
            let info = parse_ffmpeg_input_info(stderr.as_bytes());
            assert_eq!(info.has_unidentified, unidentified, "{line}");
        }
    }

    #[tokio::test]
    async fn replay_probe_keeps_segment_readable_after_playlist_rotation() {
        use std::io::Read;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("segment-000000000.ts");
        std::fs::write(&path, b"media").unwrap();
        std::fs::write(root.path().join("index.m3u8"), "#EXTM3U\nsegment-000000000.ts\n").unwrap();
        let mut input = latest_ts_segment(root.path()).await.unwrap();
        std::fs::remove_file(path).unwrap();
        let mut bytes = Vec::new();
        input.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"media");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_start_reuses_ingest_facts_with_one_upstream_connection_and_no_separate_probe() {
        let root = tempfile::tempdir().unwrap();
        let probe = root.path().join("probe");
        crate::scripts::install_script(
            &probe,
            r#"#!/bin/sh
prev=""
for arg do
    if [ "$prev" = "-i" ]; then
        printf '%s\n' "$arg" >> "$0.inputs"
    fi
    prev="$arg"
done
printf '%s' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1280,"height":720,"pix_fmt":"yuv420p","profile":"High","level":40,"avg_frame_rate":"30/1","r_frame_rate":"30/1","field_order":"progressive"},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2,"tags":{"language":"eng"}},{"index":2,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2,"tags":{"language":"spa"}}],"format":{"format_name":"mpegts","duration":"2.0"}}'
"#,
        );
        let ffmpeg = root.path().join("encoder");
        crate::scripts::install_script(
            &ffmpeg,
            r#"#!/bin/sh
for arg do
    case "$arg" in
        *omit_endlist*)
            printf 'Input #0, mpegts, from '\''http://fixture.invalid/live.ts'\'':\nStream mapping:\n  Stream #0:5 -> #0:0 (copy)\n  Stream #0:3 -> #0:1 (copy)\n  Stream #0:9 -> #0:2 (copy)\n' >&2
            ;;
    esac
done
for last do :; done
dir=${last%/*}
printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n' > "$last.tmp"
for n in 000000000 000000001 000000002; do
    printf 'fixture' > "$dir/segment-$n.ts"
    printf '#EXTINF:2,\nsegment-%s.ts\n' "$n" >> "$last.tmp"
done
mv "$last.tmp" "$last"
exec sleep 30
"#,
        );
        let manager = PlaybackManager::new(Config {
            ffmpeg,
            ffprobe: probe,
            root: root.path().join("media"),
            max_sessions: 2,
            ttl: Duration::from_secs(60),
        });
        let source = "https://fixture.invalid/live.ts";
        let first = manager
            .prepare_shared_with_selection(
                source.into(),
                HashMap::new(),
                0.0,
                Some(Capabilities {
                    max_width: 1920,
                    max_height: 1080,
                    ..Capabilities::default()
                }),
                false,
                true,
                TrackSelection::default(),
                "scope".into(),
            )
            .await
            .unwrap();
        assert_eq!(manager.source_upstream_connections(source), 1);
        assert_eq!(manager.upstream_connections(), 1);
        let first_plan = first.plan.clone().unwrap();
        assert!(first_plan.shared_ingest);
        assert_eq!(first_plan.video_mode, "copy");
        assert_eq!(first_plan.audio_track, Some(3));
        let first_resp = first.start().await.unwrap();
        assert_eq!(first_resp.audio_tracks.len(), 2);
        assert_eq!(first_resp.selected_audio.as_ref().unwrap().input_index, 3);
        assert_eq!(manager.source_upstream_connections(source), 1);

        let second = manager
            .prepare_shared_with_selection(
                source.into(),
                HashMap::new(),
                0.0,
                Some(Capabilities {
                    max_width: 640,
                    max_height: 360,
                    ..Capabilities::default()
                }),
                false,
                true,
                TrackSelection {
                    audio_track_index: Some(9),
                    ..TrackSelection::default()
                },
                "scope".into(),
            )
            .await
            .unwrap();
        let second_plan = second.plan.clone().unwrap();
        assert!(second_plan.shared_ingest);
        assert_eq!(second_plan.video_mode, "encode");
        assert_eq!(second_plan.audio_track, Some(9));
        let second_resp = second.start().await.unwrap();
        assert_eq!(second_resp.selected_audio.as_ref().unwrap().input_index, 9);
        assert_eq!(manager.source_upstream_connections(source), 1);
        assert_eq!(manager.upstream_connections(), 1);

        let inputs = std::fs::read_to_string(root.path().join("probe.inputs")).unwrap();
        let lines: Vec<_> = inputs.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].starts_with("http"));
        assert_eq!(lines[0], "pipe:0");

        assert!(manager.stop(&first_resp.id).await);
        assert_eq!(manager.source_upstream_connections(source), 1);
        assert!(manager.stop(&second_resp.id).await);
        manager.shutdown().await;
        assert_eq!(manager.source_upstream_connections(source), 0);
        assert_eq!(manager.upstream_connections(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_live_ingest_before_first_segment_cleans_up_and_recovers() {
        let root = tempfile::tempdir().unwrap();
        let probe = root.path().join("probe");
        crate::scripts::install_script(
            &probe,
            format!(
                "#!/bin/sh\nprintf x >> \"$0.count\"\nprintf '%s' '{}'\n",
                serde_json::to_string(&live_facts()).unwrap()
            ),
        );
        let ffmpeg = root.path().join("encoder");
        crate::scripts::install_script(
            &ffmpeg,
            format!(
                r#"#!/bin/sh
if [ ! -f "$0.failed_once" ]; then
    touch "$0.failed_once"
    printf 'HTTP error 404 Not Found\n' >&2
    exit 1
fi
{}exec sleep 30
"#,
                SEGMENT_WRITER.trim_start_matches("#!/bin/sh\n")
            ),
        );
        let manager = PlaybackManager::new(Config {
            ffmpeg,
            ffprobe: probe,
            root: root.path().join("media"),
            max_sessions: 2,
            ttl: Duration::from_secs(60),
        });
        let source = "https://fixture.invalid/flaky.ts";
        let failed = manager
            .prepare_shared_with_selection(
                source.into(),
                HashMap::new(),
                0.0,
                None,
                false,
                true,
                TrackSelection::default(),
                "scope".into(),
            )
            .await;
        assert!(failed.is_err());
        assert!(!root.path().join("probe.count").exists());
        assert_eq!(manager.source_upstream_connections(source), 0);
        assert_eq!(manager.upstream_connections(), 0);
        assert_eq!(std::fs::read_dir(root.path().join("media")).unwrap().count(), 0);

        let recovered = manager
            .prepare_shared_with_selection(
                source.into(),
                HashMap::new(),
                0.0,
                None,
                false,
                true,
                TrackSelection::default(),
                "scope".into(),
            )
            .await
            .unwrap();
        assert_eq!(manager.source_upstream_connections(source), 1);
        drop(recovered);
        manager.shutdown().await;
        assert_eq!(manager.source_upstream_connections(source), 0);
        assert_eq!(std::fs::read_dir(root.path().join("media")).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_ingest_falls_back_to_probe_when_ts_segment_contains_unrepresented_data() {
        let root = tempfile::tempdir().unwrap();
        let probe = root.path().join("probe");
        crate::scripts::install_script(
            &probe,
            r#"#!/bin/sh
prev=""
input=""
for arg do
    if [ "$prev" = "-i" ]; then input="$arg"; fi
    prev="$arg"
done
printf '%s\n' "$input" >> "$0.inputs"
case "$input" in
    pipe:0)
        printf '%s' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":360},{"index":1,"codec_type":"data","codec_name":"bin_data"}]}'
        ;;
    *)
        printf '%s' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":360,"pix_fmt":"yuv420p","profile":"High","level":31,"avg_frame_rate":"30/1","r_frame_rate":"30/1","field_order":"progressive"},{"index":1,"codec_type":"audio","codec_name":"flac","channels":2}],"format":{"format_name":"matroska,webm"}}'
        ;;
esac
"#,
        );
        let ffmpeg = root.path().join("encoder");
        crate::scripts::install_script(
            &ffmpeg,
            format!("{}exec sleep 30\n", SEGMENT_WRITER),
        );
        let manager = PlaybackManager::new(Config {
            ffmpeg,
            ffprobe: probe,
            root: root.path().join("media"),
            max_sessions: 2,
            ttl: Duration::from_secs(60),
        });
        let source = "https://fixture.invalid/flac.mkv";
        let prepared = manager
            .prepare_shared_with_selection(
                source.into(),
                HashMap::new(),
                0.0,
                None,
                false,
                true,
                TrackSelection::default(),
                "scope".into(),
            )
            .await
            .unwrap();
        let plan = prepared.plan.as_ref().unwrap();
        assert!(plan.shared_ingest);
        assert_eq!(plan.audio_mode, "encode");
        assert_eq!(manager.source_upstream_connections(source), 0);
        let inputs = std::fs::read_to_string(root.path().join("probe.inputs")).unwrap();
        let lines: Vec<_> = inputs.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "pipe:0");
        assert_eq!(lines[1], source);
        drop(prepared);
        manager.shutdown().await;
    }
}
