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
/// Matroska file that starts on a keyframe; progressive readers join them with
/// `joinable`, shared HLS outputs read the playlist directly.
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
// EXTINF rounds away the last audio frame; keep a resumed clock strictly ahead.
const RESUME_MARGIN_SECONDS: f64 = 0.1;
const RETIRE_WAIT: Duration = Duration::from_secs(5);

fn reconnect_delay(attempt: u32) -> Duration {
    Duration::from_millis(500 << attempt.min(3))
}

struct IngestCommand {
    ffmpeg: PathBuf,
    source: String,
    headers: String,
    maps: Vec<u32>,
    kind: ReplayKind,
    dir: PathBuf,
    playlist: PathBuf,
    copyts: bool,
}
impl IngestCommand {
    /// A resumed run appends to the existing playlist and continues the
    /// replay clock where the previous run's segments ended.
    fn build(&self, sanitizer: Option<&sanitize::HlsSanitizer>, resume_at: Option<f64>) -> Command {
        let mut cmd = Command::new(&self.ffmpeg);
        cmd.kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
        if self.copyts {
            cmd.arg("-copyts");
        }
        let input = source_input(&mut cmd, &self.source, &self.headers, sanitizer);
        cmd.arg("-i").arg(input);
        for original in &self.maps {
            cmd.arg("-map").arg(format!("0:{original}"));
        }
        cmd.args([
            "-c",
            "copy",
            "-dn",
            "-map_metadata",
            "-1",
            "-map_chapters",
            "-1",
        ]);
        if self.copyts {
            cmd.args(["-max_interleave_delta", "1000000"]);
        }
        if let Some(offset) = resume_at {
            let offset = offset + RESUME_MARGIN_SECONDS;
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
                    if resume_at.is_some() {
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

/// Every replay segment seen so far, by its generated sequence number.
#[derive(Default)]
struct ReplayProgress {
    newest: Option<u64>,
    segments: u64,
    produced_seconds: f64,
    longest_seconds: f64,
}
impl ReplayProgress {
    fn apply(&mut self, playlist: &str) -> bool {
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
                    self.produced_seconds += duration;
                    self.longest_seconds = self.longest_seconds.max(duration);
                    advanced = true;
                }
                duration = 0.0;
            }
        }
        advanced
    }
    /// Copied segments end at keyframes, so a long-GOP channel legitimately
    /// publishes less often than the nominal segment length.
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
    indices: BTreeMap<u32, u32>,
    kind: ReplayKind,
    pub(super) captions: Option<Arc<captions::Captions>>,
    initial_segments: BTreeMap<u32, u32>,
    running: Arc<std::sync::atomic::AtomicBool>,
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
    pub(super) fn extensions(&self) -> &'static str {
        self.kind.extensions()
    }
    pub(super) fn index(&self, original: u32) -> Result<u32, String> {
        self.indices
            .get(&original)
            .copied()
            .ok_or_else(|| "Replay track unavailable".into())
    }
    /// The private replay is segmented Matroska, which a progressive reader
    /// must join (see `joinable`) rather than read through the HLS demuxer.
    pub(super) fn matroska(&self) -> bool {
        self.kind == ReplayKind::Matroska
    }
    pub(super) fn running(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::Acquire)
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

/// Replay retains the first real video and every audio track in a deterministic
/// order. Qualified text subtitles follow the audio tracks; every original
/// index is verified against the actual replay, never guessed by a caller.
pub(super) fn replay_indices(probe: &Probe) -> Option<BTreeMap<u32, u32>> {
    let video = probe.streams.iter().find(|s| s.is_video())?;
    if !matches!(
        video.codec_name.as_deref(),
        Some("h264" | "hevc" | "mpeg2video" | "ffv1")
    ) {
        return None;
    }
    let mut indices = BTreeMap::from([(video.index?, 0)]);
    let mut audio: Vec<_> = probe
        .streams
        .iter()
        .filter(|s| s.codec_type.as_deref() == Some("audio"))
        .collect();
    if audio.len() > 32 {
        return None;
    }
    audio.sort_by_key(|s| s.index);
    for (ordinal, stream) in audio.into_iter().enumerate() {
        if !matches!(
            stream.codec_name.as_deref(),
            Some("aac" | "mp2" | "mp3" | "ac3" | "eac3" | "flac")
        ) {
            return None;
        }
        if indices.insert(stream.index?, ordinal as u32 + 1).is_some() {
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

impl PlaybackManager {
    pub(super) async fn shared_ingest(
        &self,
        scope: &str,
        source: &str,
        headers: &str,
        probe: Arc<Probe>,
    ) -> Result<Arc<SharedIngest>, String> {
        let indices = replay_indices(&probe).ok_or("Source replay unsupported")?;
        let kind = ReplayKind::for_probe(&probe);
        let captions = probe
            .streams
            .iter()
            .any(|s| s.codec_type.as_deref() == Some("subtitle"))
            .then(|| Arc::new(captions::Captions::default()));
        let replay_max_bytes = self.replay_max_bytes;
        let mut digest = Sha256::new();
        for value in [scope, source, headers] {
            digest.update((value.len() as u64).to_be_bytes());
            digest.update(value.as_bytes());
        }
        let key: [u8; 32] = digest.finalize().into();
        let flight = {
            let mut flights = self.ingest_flights.lock().await;
            flights.retain(|_, value| value.strong_count() > 0);
            if let Some(flight) = flights.get(&key).and_then(Weak::upgrade) {
                flight
            } else {
                let flight = Arc::new(Mutex::new(()));
                flights.insert(key, Arc::downgrade(&flight));
                flight
            }
        };
        let _flight = flight.lock().await;
        let entry = self.ingests.lock().await.get(&key).cloned();
        if let Some(existing) = entry.as_ref().and_then(|entry| entry.ingest.upgrade()) {
            if existing.indices != indices || existing.kind != kind {
                return Err("Input cleanup pending".into());
            }
            if existing.running() && !existing.stalled() {
                return Ok(existing);
            }
            tracing::warn!(
                ingest_id = existing.playlist.parent().and_then(|p| p.file_name()).and_then(|p| p.to_str()),
                running = existing.running(),
                "Retiring a stalled live ingest before starting a fresh one"
            );
            existing.retire();
        }
        if let Some(entry) = &entry {
            if !entry.wait_terminated(RETIRE_WAIT).await {
                return Err("Input cleanup pending".into());
            }
        }
        let permit = self
            .ingest_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| MSG_PLAYBACK_CAPACITY)?;
        let permits = Arc::new(InputPermits {
            _playback: permit.into(),
            _provider: None,
        });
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
            touched: Instant::now(),
            stable_target_duration: false,
            target_duration: None,
            supervised_live: true,
            throttle: Throttle::default(),
            permits,
            cleanup_tasks: self.cleanup_tasks.clone(),
            upstream: None,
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
            maps: ordered.into_iter().map(|(original, _)| *original).collect(),
            kind,
            dir: dir.clone(),
            playlist: playlist.clone(),
            copyts: captions.is_some(),
        };
        let mut cmd = command.build(session.sanitizer.as_deref(), None);
        #[cfg(target_os = "linux")]
        let mut caption_pipes = match &captions {
            Some(cache) => Some(captions::Pipes::attach(&mut cmd, &probe, cache.clone())?),
            None => None,
        };
        let mut changes = output_changes::OutputChanges::new(&dir);
        session.child = Some(cmd.spawn().map_err(|_| "Playback engine unavailable")?);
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
                    progress.apply(&text);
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
            _ => return Err("Replay inspection unavailable".into()),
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
        let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let alive = running.clone();
        let liveness = Arc::new(std::sync::Mutex::new(Liveness {
            progressed: Instant::now(),
            cadence: progress.cadence(),
        }));
        let observed = liveness.clone();
        let retire = Arc::new(tokio::sync::Notify::new());
        let retired = retire.clone();
        let (cancel, mut cancelled) = tokio::sync::oneshot::channel();
        let mut session = startup.session.take().expect("prepared ingest session");
        let active_captions = captions.clone();
        let upstreams = self.upstreams.clone();
        let reconnects = kind == ReplayKind::Ts && captions.is_none();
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
                if let Ok(text) = tokio::fs::read_to_string(&command.playlist).await {
                    if progress.apply(&text) {
                        last_progress = Instant::now();
                        attempts = 0;
                    }
                }
                let current = Liveness {
                    progressed: last_progress,
                    cadence: progress.cadence(),
                };
                *observed.lock().unwrap_or_else(|e| e.into_inner()) = current;
                let exit = match session.child.as_mut().map(|child| child.try_wait()) {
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
                session.upstream.take();
                if !reconnects {
                    break "upstream_ended";
                }
                if attempts >= INGEST_RECONNECTS {
                    break "reconnects_exhausted";
                }
                tokio::select! {
                    _ = &mut cancelled => break "released",
                    _ = retired.notified() => break "retired",
                    _ = sleep(reconnect_delay(attempts)) => {}
                }
                attempts += 1;
                let mut cmd = command.build(session.sanitizer.as_deref(), Some(progress.produced_seconds));
                match cmd.spawn() {
                    Ok(child) => {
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
            session.cleanup().await;
            terminated.store(true, std::sync::atomic::Ordering::Release);
        });
        let ingest = Arc::new(SharedIngest {
            playlist,
            indices,
            kind,
            captions,
            initial_segments,
            running,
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
        let mut progress = ReplayProgress::default();
        assert!(progress.apply("#EXTM3U\n#EXTINF:2.000000,\nsegment-000000000.ts\n#EXTINF:4.5,\nsegment-000000001.ts\n"));
        assert!(!progress.apply("#EXTM3U\n#EXTINF:2.000000,\nsegment-000000000.ts\n#EXTINF:4.5,\nsegment-000000001.ts\n"));
        assert!(progress.apply("#EXTM3U\n#EXTINF:4.5,\nsegment-000000001.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:2,\nsegment-000000002.mkv\n"));
        assert!(!progress.apply("#EXTM3U\n#EXTINF:2,\n../segment-000000009.ts\n"));
        assert_eq!(progress.segments, 3);
        assert_eq!(progress.produced_seconds, 8.5);
        assert_eq!(progress.cadence(), Duration::from_millis(4500));
    }

    #[test]
    fn a_resumed_ingest_appends_with_a_continued_clock_and_never_ends_the_replay() {
        let command = IngestCommand {
            ffmpeg: "ffmpeg".into(),
            source: "https://fixture.invalid/live.ts".into(),
            headers: String::new(),
            maps: vec![5, 3],
            kind: ReplayKind::Ts,
            dir: "/replay".into(),
            playlist: "/replay/index.m3u8".into(),
            copyts: false,
        };
        let args = |resume| {
            let cmd = command.build(None, resume);
            cmd.as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let first = args(None);
        let flags = |args: &[String]| args[args.iter().position(|a| a == "-hls_flags").unwrap() + 1].clone();
        assert_eq!(flags(&first), "delete_segments+temp_file+independent_segments+omit_endlist");
        assert!(!first.iter().any(|arg| arg == "-output_ts_offset"));
        let resumed = args(Some(12.0));
        assert!(flags(&resumed).ends_with("+omit_endlist+append_list"));
        let offset = resumed.iter().position(|a| a == "-output_ts_offset").unwrap();
        assert_eq!(resumed[offset + 1], "12.100000");
        assert!(offset < resumed.iter().position(|a| a == "-f").unwrap());
        assert!(resumed.windows(2).any(|pair| pair == ["-map", "0:5"]));
    }

    #[cfg(unix)]
    fn scripted_ingest(root: &std::path::Path, encoder: &str) -> Arc<PlaybackManager> {
        use std::os::unix::fs::PermissionsExt;
        let probe = root.join("probe");
        std::fs::write(&probe, format!("#!/bin/sh\nprintf '%s' '{}'\n", serde_json::to_string(&live_facts()).unwrap())).unwrap();
        let ffmpeg = root.join("encoder");
        std::fs::write(&ffmpeg, encoder).unwrap();
        for file in [&probe, &ffmpeg] {
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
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
printf x >> "$0.count"
printf '%s\n' "$*" >> "$0.args"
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
}
