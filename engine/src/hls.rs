use super::*;
use std::sync::atomic::AtomicU64;

// A one-second initial segment reduces player startup; steady-state stays at
// two seconds. Copied HLS cuts at keyframes so each fragment starts decodably.
pub(super) const HLS_INITIAL_SEGMENT_SECONDS: u32 = 1;
pub(super) const HLS_SEGMENT_SECONDS: u32 = 2;
// A copied VOD may have 3-6s GOPs after short opening scenes.
pub(super) const HLS_COPIED_VOD_TARGET_DURATION: u32 = 6;
pub(super) const HLS_WINDOW_SECONDS: u32 = 120;
pub(super) const HLS_DELETE_GRACE_SECONDS: u32 = 60;
pub(super) const HLS_MIN_DELETE_GRACE_SECONDS: u32 = 12;
pub(super) const HLS_CACHE_TRIM_BYTES: u64 = 256 * 1024 * 1024;
pub(super) const HLS_CACHE_MAX_BYTES: u64 = 768 * 1024 * 1024;
pub(super) const HLS_MAX_SEGMENT_BYTES: u64 = 32 * 1024 * 1024;
const DEMUXED_FILE_LIMIT: usize = 384;
// WebVTT segments are tiny (~200 bytes) and players like hls.js buffer AV up to
// 75s ahead while fetching subtitle segments near currentTime. Keep a wider
// caption retention window so AV prefetch never deletes the viewer's current
// .vtt segment out from under them, while staying well inside the 256-file
// cache watchdog.
pub(super) const HLS_CAPTION_DELETE_GRACE_SECONDS: u32 = 120;
pub(super) const HLS_CAPTION_MAX_LAG_SECONDS: u32 = 180;
pub(super) const HLS_VOD_COPY_MAX_BIT_RATE: u64 = 80_000_000;
const NORMAL_LEAD_SECONDS: u32 = 40;
pub(super) const PACED_COPY_BIT_RATE: u64 = HLS_CACHE_TRIM_BYTES * 8
    / (HLS_DELETE_GRACE_SECONDS + NORMAL_LEAD_SECONDS) as u64;

#[derive(Clone, Copy)]
pub(super) struct MediaSpace {
    pub(super) available: u64,
    pub(super) capacity: u64,
}

impl MediaSpace {
    #[cfg(unix)]
    pub(super) fn read(path: &std::path::Path) -> Option<Self> {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut status = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: the path remains live and statvfs initializes status on success.
        if unsafe { libc::statvfs(path.as_ptr(), status.as_mut_ptr()) } != 0 {
            return None;
        }
        let status = unsafe { status.assume_init() };
        let bytes = |blocks: u64| blocks.saturating_mul(status.f_frsize as u64);
        Some(Self {
            available: if status.f_flag & libc::ST_RDONLY == 0 {
                bytes(status.f_bavail as u64)
            } else {
                0
            },
            capacity: bytes(status.f_blocks as u64),
        })
    }

    #[cfg(not(unix))]
    pub(super) fn read(_: &std::path::Path) -> Option<Self> {
        Some(Self { available: u64::MAX, capacity: u64::MAX })
    }

    fn budget(self, stored: u64) -> u64 {
        HLS_CACHE_MAX_BYTES.min(self.capacity).min(stored.saturating_add(self.available))
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Pressure {
    #[default]
    Normal,
    ReduceLead,
    Hold,
}
/// A video-only first fragment makes some existing readers permanently choose
/// no audio. Keep the selected audio's first packet inside that fragment when
/// the inspected streams begin at different timestamps. No re-encoding is needed.
pub(super) fn initial_segment_seconds(probe: &Probe, audio_index: Option<u32>) -> u32 {
    let parse = |stream: &ProbeStream| {
        stream
            .start_time
            .as_deref()?
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
    };
    let delay = probe
        .video()
        .ok()
        .and_then(|video| {
            let audio = probe
                .streams
                .iter()
                .find(|s| s.index == audio_index && s.codec_type.as_deref() == Some("audio"))?;
            Some(parse(audio)? - parse(video)?)
        })
        .unwrap_or(0.0);
    if delay > 0.25 {
        (delay + 1.0).ceil().clamp(1.0, 30.0) as u32
    } else {
        HLS_INITIAL_SEGMENT_SECONDS
    }
}

// An on-demand encoder runs far faster than realtime (a remux or a 1080p
// ultrafast encode measured 10-50x) and can finish a short input inside a
// single throttle tick. A rolling playlist window then publishes a completed
// VOD whose prefix has already slid out — a viewer starting at zero receives
// only the tail (ROK-MEDIA-20261024-MKV-COPY). VOD therefore lists every
// produced segment and never slides; like Plex's transcoder throttle buffer,
// suspend the encoder once it runs this far past the furthest segment a
// viewer fetched, resume it as the viewer catches up, and reclaim watched
// prefix files HLS_DELETE_GRACE_SECONDS behind that fetch. The pause point is
// bounded by how often the encoder is checked (HLS_THROTTLE_TICK) plus what
// its socket buffered while suspended (up to ~390x realtime during the
// one-second segments), so the viewer's next segment is always listed.
#[cfg(test)]
const HLS_WINDOW_SEGMENTS: u64 = (HLS_WINDOW_SECONDS / HLS_SEGMENT_SECONDS) as u64;
#[cfg(test)]
pub(super) const HLS_THROTTLE_AHEAD_SEGMENTS: u64 = HLS_WINDOW_SEGMENTS / 3;
#[cfg(test)]
pub(super) const HLS_THROTTLE_RESUME_SEGMENTS: u64 = HLS_WINDOW_SEGMENTS / 6;
pub(super) const HLS_THROTTLE_TICK: Duration = Duration::from_millis(100);
/// Longer than `Reconnect::OnDemand` waits for a source that comes back.
pub(super) const ON_DEMAND_STALL_LIMIT: Duration = Duration::from_secs(45);
pub(super) const LIVE_STALL_LIMIT: Duration = Duration::from_secs(20);
pub(super) const READ_OUT_SILENCE: Duration = Duration::from_secs(5);

/// Consumption-paced on-demand encoding. Live inputs are never suspended:
/// they arrive in realtime and an upstream socket must keep being read.
#[derive(Default)]
pub(super) struct Throttle {
    pub(super) enabled: bool,
    pub(super) copied: Option<Arc<CopiedSegments>>,
    /// Furthest AV (or video) segment a viewer fetched.
    requested: u64,
    /// Furthest separate audio segment a viewer fetched (demuxed fMP4 HLS).
    audio_requested: Option<u64>,
    /// Furthest WebVTT caption segment a viewer fetched (if captions were ever requested).
    caption_requested: Option<u64>,
    paused: bool,
    resumed: Option<Instant>,
    timeline: HashMap<u64, f64>,
    audio_timeline: HashMap<u64, f64>,
    caption_timeline: HashMap<u64, f64>,
    produced_seconds: f64,
    consumed_seconds: f64,
    audio_consumed_seconds: f64,
    caption_consumed_seconds: f64,
    last_segment: Option<u64>,
    deleted_below: u64,
    audio_deleted_below: u64,
    caption_deleted_below: u64,
    pending_deletions: Vec<String>,
    last_ahead: f64,
    pressure: Pressure,
}
impl Throttle {
    pub(super) fn copied_vod(demuxed: bool) -> Self {
        Self {
            copied: Some(Arc::new(CopiedSegments {
                demuxed,
                ..Default::default()
            })),
            ..Self::on_demand()
        }
    }

    pub(super) fn on_demand() -> Self {
        Self {
            enabled: true,
            ..Default::default()
        }
    }
    pub(super) fn caption_deleted_below(&self) -> u64 {
        self.caption_deleted_below
    }
    pub(super) fn deleted_below(&self) -> u64 {
        self.deleted_below
    }
    pub(super) fn audio_deleted_below(&self) -> u64 {
        self.audio_deleted_below
    }
    pub(super) fn observe(&mut self, file: &str) {
        if let Some(segment) = segment_number(file) {
            self.requested = self.requested.max(segment);
            if let Some(end) = self.timeline.get(&segment) {
                self.consumed_seconds = self.consumed_seconds.max(*end);
            }
        } else if let Some(audio) = audio_segment_number(file) {
            self.audio_requested = Some(self.audio_requested.map_or(audio, |prev| prev.max(audio)));
            if let Some(end) = self.audio_timeline.get(&audio) {
                self.audio_consumed_seconds = self.audio_consumed_seconds.max(*end);
            }
        } else if let Some(caption) = caption_number(file) {
            self.caption_requested = Some(
                self.caption_requested
                    .map_or(caption, |prev| prev.max(caption)),
            );
            if let Some(end) = self.caption_timeline.get(&caption) {
                self.caption_consumed_seconds = self.caption_consumed_seconds.max(*end);
            }
        }
    }
    /// Actual EXTINF durations, including shorter initial and irregular copied GOPs.
    ///
    /// VOD playlists list every produced segment, so this also queues prefix
    /// cleanup: files whose media ends more than HLS_DELETE_GRACE_SECONDS
    /// behind the viewer's furthest fetch are reclaimed. Live sessions never
    /// run the throttle; their producer keeps the rolling window and deletes
    /// what slides out, exactly as before.
    pub(super) fn apply_playlist(&mut self, playlist: &str) {
        let mut duration = 0.0;
        let mut listed: Vec<(u64, &str)> = Vec::new();
        for line in playlist.lines() {
            if let Some(value) = line.strip_prefix("#EXTINF:") {
                duration = value
                    .split(',')
                    .next()
                    .and_then(|v| v.parse::<f64>().ok())
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(0.0);
            } else if let Some(index) = segment_number(line) {
                if self.last_segment.is_none_or(|last| index > last) {
                    self.produced_seconds += duration;
                    self.timeline.insert(index, self.produced_seconds);
                    self.last_segment = Some(index);
                }
                if index <= self.requested {
                    if let Some(end) = self.timeline.get(&index) {
                        self.consumed_seconds = self.consumed_seconds.max(*end);
                    }
                }
                listed.push((index, line));
                duration = 0.0;
            }
        }
        // Keep the whole timeline: a completed long feature is still only a
        // few thousand entries, and a late fetch of any listed segment must
        // resolve its end time or prefix cleanup would stall forever.
        // Reclaim the contiguous watched prefix. A file leaves only after its
        // media ended a full grace period behind the furthest fetch, so a
        // viewer's buffered media is never pulled from under it.
        let below = self.consumed_seconds - f64::from(HLS_DELETE_GRACE_SECONDS);
        for (index, file) in listed {
            if index < self.deleted_below {
                continue;
            }
            let Some(&end) = self.timeline.get(&index) else {
                break;
            };
            if end >= below {
                break;
            }
            self.pending_deletions.push(file.to_owned());
            self.deleted_below = index + 1;
        }
        self.last_ahead = self.produced_seconds - self.consumed_seconds;
    }
    /// Separate audio rendition prefix cleanup for demuxed fMP4 HLS.
    pub(super) fn apply_audio_playlist(&mut self, playlist: &str) {
        let mut end = 0.0;
        let mut duration = None;
        let mut listed: Vec<(u64, f64, &str)> = Vec::new();
        for line in playlist.lines() {
            if let Some(value) = line.strip_prefix("#EXTINF:") {
                duration = value
                    .split(',')
                    .next()
                    .and_then(|v| v.parse::<f64>().ok())
                    .filter(|v| v.is_finite() && *v >= 0.0);
            } else if !line.is_empty() && !line.starts_with('#') {
                let Some(seconds) = duration.take() else {
                    return;
                };
                let Some(index) = audio_segment_number(line) else {
                    return;
                };
                end += seconds;
                self.audio_timeline.insert(index, end);
                if self.audio_requested.is_some_and(|req| index <= req) {
                    self.audio_consumed_seconds = self.audio_consumed_seconds.max(end);
                }
                listed.push((index, end, line));
            }
        }
        let below = if self.audio_requested.is_some() {
            (self.audio_consumed_seconds - f64::from(HLS_DELETE_GRACE_SECONDS))
                .max(self.consumed_seconds - f64::from(HLS_CAPTION_MAX_LAG_SECONDS))
        } else {
            self.consumed_seconds - f64::from(HLS_DELETE_GRACE_SECONDS)
        };
        for (index, segment_end, file) in listed {
            if index < self.audio_deleted_below {
                continue;
            }
            if segment_end >= below {
                break;
            }
            self.pending_deletions.push(file.to_owned());
            self.audio_deleted_below = index + 1;
        }
    }
    /// Caption segment durations may differ from AV cuts. Reclaim only the
    /// caption prefix ending behind the viewer's caption consumption (or a wider
    /// AV grace window when captions have not been fetched yet), bounded so
    /// retained caption files never exceed the cache watchdog.
    pub(super) fn apply_caption_playlist(&mut self, playlist: &str) {
        let mut end = 0.0;
        let mut duration = None;
        let mut listed: Vec<(u64, f64, &str)> = Vec::new();
        for line in playlist.lines() {
            if let Some(value) = line.strip_prefix("#EXTINF:") {
                duration = value
                    .split(',')
                    .next()
                    .and_then(|v| v.parse::<f64>().ok())
                    .filter(|v| v.is_finite() && *v >= 0.0);
            } else if !line.is_empty() && !line.starts_with('#') {
                let Some(seconds) = duration.take() else {
                    return;
                };
                let Some(index) = caption_number(line) else {
                    return;
                };
                end += seconds;
                self.caption_timeline.insert(index, end);
                if self.caption_requested.is_some_and(|req| index <= req) {
                    self.caption_consumed_seconds = self.caption_consumed_seconds.max(end);
                }
                listed.push((index, end, line));
            }
        }
        let below = if self.caption_requested.is_some() {
            (self.caption_consumed_seconds - f64::from(HLS_DELETE_GRACE_SECONDS))
                .max(self.consumed_seconds - f64::from(HLS_CAPTION_MAX_LAG_SECONDS))
        } else {
            self.consumed_seconds - f64::from(HLS_CAPTION_DELETE_GRACE_SECONDS)
        };
        for (index, segment_end, file) in listed {
            if index < self.caption_deleted_below {
                continue;
            }
            if segment_end >= below {
                break;
            }
            self.pending_deletions.push(file.to_owned());
            self.caption_deleted_below = index + 1;
        }
    }
    pub(super) fn ahead(&self) -> f64 {
        self.last_ahead
    }
    pub(super) fn all_fetched(&self) -> bool {
        self.last_segment.is_none_or(|last| self.requested >= last)
    }
    /// Prefix segment files ready to reclaim; names come from the producer's
    /// own playlist and the caller still rejects path separators.
    pub(super) fn take_pending_deletions(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_deletions)
    }
    pub(super) fn apply_ahead(&mut self, child: &Child, ahead: f64) {
        let (pause, resume) = match self.pressure {
            Pressure::Normal => (ahead > f64::from(NORMAL_LEAD_SECONDS), ahead <= 20.0),
            Pressure::ReduceLead => (ahead >= 12.0, ahead <= 6.0),
            Pressure::Hold => (true, false),
        };
        if !self.paused && pause {
            self.paused = suspend(child, true);
        } else if self.paused && resume && suspend(child, false) {
            self.paused = false;
            self.resumed = Some(Instant::now());
        }
    }
    /// While suspended, or just resumed, the playlist legitimately stops moving.
    pub(super) fn holding(&self) -> bool {
        self.paused
            || self
                .resumed
                .is_some_and(|at| at.elapsed() < ON_DEMAND_STALL_LIMIT)
    }
    /// Some(true) to suspend, Some(false) to resume, for the newest listed segment.
    #[cfg(test)]
    pub(super) fn transition(&self, newest: u64) -> Option<bool> {
        let ahead = newest.saturating_sub(self.requested);
        if !self.paused && ahead > HLS_THROTTLE_AHEAD_SEGMENTS {
            Some(true)
        } else if self.paused && ahead <= HLS_THROTTLE_RESUME_SEGMENTS {
            Some(false)
        } else {
            None
        }
    }
    /// Suspend or resume the encoder for the newest segment it has listed.
    #[cfg(test)]
    pub(super) fn apply(&mut self, child: &Child, newest: u64) {
        match self.transition(newest) {
            Some(true) => self.paused = suspend(child, true),
            Some(false) if suspend(child, false) => {
                self.paused = false;
                self.resumed = Some(Instant::now());
            }
            _ => {}
        }
    }
}

/// SIGSTOP/SIGCONT the encoder. A stopped process still dies on SIGKILL, so
/// every existing cleanup path keeps working while it is suspended.
#[cfg(unix)]
fn suspend(child: &Child, stop: bool) -> bool {
    let Some(pid) = child.id().and_then(|pid| libc::pid_t::try_from(pid).ok()) else {
        return false;
    };
    // SAFETY: kill(2) on our own unreaped child's pid; no memory is shared.
    unsafe { libc::kill(pid, if stop { libc::SIGSTOP } else { libc::SIGCONT }) == 0 }
}
#[cfg(not(unix))]
fn suspend(_: &Child, _: bool) -> bool {
    false
}

pub(super) fn segment_number(file: &str) -> Option<u64> {
    if !matches!(media_type(file), Some("video/mp2t" | "video/iso.segment")) {
        return None;
    }
    let stem = file
        .strip_prefix("segment-index-")
        .or_else(|| file.strip_prefix("segment-"))?;
    stem.rsplit_once('.')?.0.parse().ok()
}

pub(super) fn audio_segment_number(file: &str) -> Option<u64> {
    if media_type(file) != Some("video/iso.segment") {
        return None;
    }
    file.strip_prefix("segment-audio-")?
        .strip_suffix(".m4s")?
        .parse()
        .ok()
}

#[derive(Default)]
pub(super) struct CopiedSegments {
    pub(super) demuxed: bool,
    video: AtomicU64,
    audio: AtomicU64,
}

impl CopiedSegments {
    pub(super) async fn check(
        &self,
        path: &std::path::Path,
        playlist: &[u8],
        audio: bool,
    ) -> Result<(), String> {
        let text = std::str::from_utf8(playlist).map_err(|_| "Invalid HLS output")?;
        let cursor = if audio { &self.audio } else { &self.video };
        let checked = cursor.load(Ordering::Relaxed);
        let mut through = checked;
        let mut files = 0;
        // FFmpeg publishes each numbered segment by rename and never rewrites it.
        for name in text.lines() {
            let Some(index) = segment_number(name).or_else(|| audio_segment_number(name)) else {
                continue;
            };
            if index < checked {
                continue;
            }
            files += 1;
            if files > DEMUXED_FILE_LIMIT {
                return Err("Invalid HLS output".into());
            }
            let file = tokio::fs::symlink_metadata(path.with_file_name(name))
                .await
                .map_err(|_| "Media not found")?;
            if !file.is_file() {
                return Err("Media not found".into());
            }
            if file.len() > HLS_MAX_SEGMENT_BYTES {
                return Err(MSG_COPIED_HLS_GOP_INCOMPATIBLE.into());
            }
            through = through.max(index + 1);
        }
        cursor.fetch_max(through, Ordering::Relaxed);
        Ok(())
    }
}

pub(super) fn caption_number(file: &str) -> Option<u64> {
    if media_type(file) != Some("text/vtt") {
        return None;
    }
    file.strip_prefix("index")?
        .strip_suffix(".vtt")?
        .parse()
        .ok()
}

/// Reclaim AV, separate audio, and WebVTT with their own playlist clocks, including after EOF.
/// Never relax the cache watchdog to compensate for missing prefix cleanup.
pub(super) async fn reclaim_vod_prefix(dir: &std::path::Path, throttle: &mut Throttle) {
    reclaim_vod_with_space(dir, throttle, MediaSpace::read).await;
}

pub(super) async fn reclaim_vod_with_space(
    dir: &std::path::Path,
    throttle: &mut Throttle,
    space: impl FnOnce(&std::path::Path) -> Option<MediaSpace>,
) {
    let av_playlist = tokio::fs::read_to_string(dir.join("index.m3u8")).await.ok();
    if let Some(playlist) = &av_playlist {
        throttle.apply_playlist(playlist);
    }
    let audio_playlist = tokio::fs::read_to_string(dir.join("audio.m3u8")).await.ok();
    if let Some(playlist) = &audio_playlist {
        throttle.apply_audio_playlist(playlist);
    }
    if let Ok(playlist) = tokio::fs::read_to_string(dir.join("index_vtt.m3u8")).await {
        throttle.apply_caption_playlist(&playlist);
    }
    for file in throttle.take_pending_deletions() {
        if segment_number(&file).is_some()
            || audio_segment_number(&file).is_some()
            || caption_number(&file).is_some()
        {
            let _ = tokio::fs::remove_file(dir.join(file)).await;
        }
    }
    let Some(playlist) = av_playlist else {
        return;
    };
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    let mut total_bytes = 0u64;
    let mut sizes = HashMap::new();
    let mut audio_sizes = HashMap::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        let len = meta.len();
        total_bytes = total_bytes.saturating_add(len);
        if let Some(name) = entry.file_name().to_str() {
            if let Some(index) = segment_number(name) {
                sizes.insert(index, (name.to_owned(), len));
            } else if let Some(index) = audio_segment_number(name) {
                audio_sizes.insert(index, (name.to_owned(), len));
            }
        }
    }
    let Some(space) = space(dir) else {
        return;
    };
    let budget = space.budget(total_bytes);
    let reserve = HLS_MAX_SEGMENT_BYTES.min(budget / 8);
    let pause_at = budget.saturating_sub(reserve);
    let slow_at = HLS_CACHE_TRIM_BYTES.min(pause_at.saturating_sub(reserve));
    throttle.pressure = if total_bytes >= slow_at { Pressure::ReduceLead } else { Pressure::Normal };
    if total_bytes < pause_at {
        return;
    }
    if throttle.ahead() >= 4.0 {
        throttle.pressure = Pressure::Hold;
        return;
    }
    let min_below = throttle.consumed_seconds - f64::from(HLS_MIN_DELETE_GRACE_SECONDS);
    for line in playlist.lines() {
        if total_bytes < pause_at {
            break;
        }
        let Some(index) = segment_number(line) else {
            continue;
        };
        if index < throttle.deleted_below {
            continue;
        }
        let Some(&end) = throttle.timeline.get(&index) else {
            break;
        };
        if end >= min_below {
            break;
        }
        if let Some((file, len)) = sizes.remove(&index) {
            if tokio::fs::remove_file(dir.join(file)).await.is_ok() {
                total_bytes = total_bytes.saturating_sub(len);
            }
        }
        throttle.deleted_below = index + 1;
    }
    if total_bytes >= pause_at {
        if let Some(audio_playlist) = audio_playlist {
            let audio_min_below = if throttle.audio_requested.is_some() {
                throttle.audio_consumed_seconds - f64::from(HLS_MIN_DELETE_GRACE_SECONDS)
            } else {
                min_below
            };
            for line in audio_playlist.lines() {
                if total_bytes < pause_at {
                    break;
                }
                let Some(index) = audio_segment_number(line) else {
                    continue;
                };
                if index < throttle.audio_deleted_below {
                    continue;
                }
                let Some(&end) = throttle.audio_timeline.get(&index) else {
                    break;
                };
                if end >= audio_min_below {
                    break;
                }
                if let Some((file, len)) = audio_sizes.remove(&index) {
                    if tokio::fs::remove_file(dir.join(file)).await.is_ok() {
                        total_bytes = total_bytes.saturating_sub(len);
                    }
                }
                throttle.audio_deleted_below = index + 1;
            }
        }
    }
    if total_bytes >= pause_at {
        throttle.pressure = Pressure::Hold;
    }
}

/// Newest AV segment the encoder has completed and listed.
#[cfg(test)]
pub(super) async fn newest_segment(dir: &std::path::Path) -> Option<u64> {
    let bytes = tokio::fs::read(dir.join("index.m3u8")).await.ok()?;
    if bytes.len() > 128 * 1024 {
        return None;
    }
    String::from_utf8_lossy(&bytes)
        .lines()
        .rev()
        .find_map(segment_number)
}

pub(super) fn dimensions(caps: &Capabilities) -> Result<(u32, u32), String> {
    if caps.max_width < 2 || caps.max_height < 2 {
        return Err("Invalid playback dimensions".into());
    }
    Ok((caps.max_width / 2 * 2, caps.max_height / 2 * 2))
}
fn anamorphic_sar(video: &ProbeStream) -> Option<(u32, u32)> {
    let raw = video.sample_aspect_ratio.as_deref()?;
    let (num, den) = raw.split_once(':')?;
    let num = num.parse::<u32>().ok().filter(|&v| v > 0)?;
    let den = den.parse::<u32>().ok().filter(|&v| v > 0)?;
    (num != den).then_some((num, den))
}
pub(super) fn display_width(video: &ProbeStream) -> Option<u32> {
    let width = video.width?;
    match anamorphic_sar(video) {
        Some((num, den)) => Some(
            ((u64::from(width) * u64::from(num) + u64::from(den) / 2) / u64::from(den))
                .clamp(2, u64::from(u32::MAX)) as u32,
        ),
        None => Some(width),
    }
}
fn anamorphic_size(width: u32, height: u32) -> String {
    format!(
        "w='trunc(min(iw*sar,min({width},iw*sar*{height}/ih))/2)*2':h='trunc(min(ih,min({height},ih*{width}/(iw*sar)))/2)*2'"
    )
}
pub(super) fn hdr_size(width: u32, height: u32) -> String {
    // Fit both axes, including portrait, without upscaling; round down to even pixels.
    format!(
        "w='trunc(min(iw,min({width},iw*{height}/ih))/2)*2':h='trunc(min(ih,min({height},ih*{width}/iw))/2)*2'"
    )
}
pub(super) fn hdr_filter(width: u32, height: u32) -> String {
    hdr_filter_with_size(&hdr_size(width, height))
}
pub(super) fn hdr_filter_for(video: &ProbeStream, width: u32, height: u32) -> String {
    if anamorphic_sar(video).is_some() {
        hdr_filter_with_size(&anamorphic_size(width, height))
    } else {
        hdr_filter(width, height)
    }
}
fn hdr_filter_with_size(size: &str) -> String {
    // zimg resizes BEFORE transfer conversion when both are in one zscale. Keep
    // explicit PQ/HLG -> float-linear RGB first to avoid averaging encoded light.
    // Fuse bounded linear-light resize with the linear BT709 primaries transform;
    // the expensive tone mapper and remaining conversions then run at target size.
    // Only FFmpeg 5.1-compatible options; preserve SDR tags and drop HDR side data.
    format!(
        "zscale=transfer=linear:npl=100,format=gbrpf32le,zscale={size}:filter=bilinear:primaries=bt709,tonemap=tonemap=mobius:desat=2,zscale=transfer=bt709:matrix=bt709:range=limited,format=yuv420p,sidedata=mode=delete,setsar=1"
    )
}
pub(super) fn scale_size_for(video: &ProbeStream, width: u32, height: u32) -> String {
    if anamorphic_sar(video).is_some() {
        anamorphic_size(width, height)
    } else {
        format!(
            "w='min(iw,{width})':h='min(ih,{height})':force_original_aspect_ratio=decrease:force_divisible_by=2"
        )
    }
}
pub(super) fn scale_filter(width: u32, height: u32) -> String {
    format!(
        "scale=w='min(iw,{width})':h='min(ih,{height})':force_original_aspect_ratio=decrease:force_divisible_by=2:flags=fast_bilinear,setsar=1"
    )
}
pub(super) fn scale_filter_for(video: &ProbeStream, width: u32, height: u32) -> String {
    if anamorphic_sar(video).is_some() {
        format!(
            "scale={}:flags=fast_bilinear,setsar=1",
            anamorphic_size(width, height)
        )
    } else {
        scale_filter(width, height)
    }
}
pub(super) fn advertised_target(playlist: &str) -> Option<u32> {
    playlist.lines().find_map(|line| {
        line.strip_prefix("#EXT-X-TARGETDURATION:")?.parse().ok()
    })
}

pub(super) async fn check_copied_vod(
    dir: &std::path::Path,
    demuxed: bool,
) -> Result<(), CacheFailure> {
    let audio = demuxed.then_some("audio.m3u8");
    for name in std::iter::once("index.m3u8").chain(audio) {
        let mut header = String::new();
        tokio::fs::File::open(dir.join(name))
            .await
            .map_err(|_| CacheFailure::Other)?
            .take(4096)
            .read_to_string(&mut header)
            .await
            .map_err(|_| CacheFailure::Other)?;
        if advertised_target(&header).ok_or(CacheFailure::Other)? > HLS_COPIED_VOD_TARGET_DURATION {
            return Err(CacheFailure::SegmentLimit);
        }
    }
    check_cache(dir, None).await
}

pub(super) fn stable_hls_target_duration(bytes: Vec<u8>) -> Vec<u8> {
    let mut playlist = match String::from_utf8(bytes) {
        Ok(playlist) => playlist,
        Err(error) => return error.into_bytes(),
    };
    let prefix = "#EXT-X-TARGETDURATION:";
    if let Some(start) = playlist.find(prefix) {
        let value_start = start + prefix.len();
        let value_end = playlist[value_start..]
            .find(['\r', '\n'])
            .map_or(playlist.len(), |offset| value_start + offset);
        let advertised = playlist[value_start..value_end].parse::<u32>().unwrap_or(0);
        if advertised < HLS_SEGMENT_SECONDS {
            playlist.replace_range(value_start..value_end, &HLS_SEGMENT_SECONDS.to_string());
        }
    }
    playlist.into_bytes()
}

/// An unfinished on-demand playlist has no ENDLIST yet. Generic HLS readers
/// otherwise treat it as live and choose a later segment before the application
/// can apply its VOD position. Tell existing readers to start at the first
/// available segment; explicit client start positions still take precedence.
/// This is a media-playlist hint, not a change to the control/session protocol.
pub(super) fn vod_start_playlist(bytes: Vec<u8>) -> Vec<u8> {
    let mut playlist = match String::from_utf8(bytes) {
        Ok(playlist) => playlist,
        Err(error) => return error.into_bytes(),
    };
    if !playlist.starts_with("#EXTM3U")
        || !playlist.lines().any(|line| line.starts_with("#EXTINF:"))
        || playlist
            .lines()
            .any(|line| line.starts_with("#EXT-X-START:"))
    {
        return playlist.into_bytes();
    }
    if let Some(header_end) = playlist.find('\n') {
        let hint = if playlist[..header_end].ends_with('\r') {
            "#EXT-X-START:TIME-OFFSET=0,PRECISE=YES\r\n"
        } else {
            "#EXT-X-START:TIME-OFFSET=0,PRECISE=YES\n"
        };
        playlist.insert_str(header_end + 1, hint);
    }
    playlist.into_bytes()
}

/// A player takes the end tag as the end of the film, so it only goes out once
/// the source is known to have been read to its end, and never for a channel.
pub(super) fn without_end(playlist: String) -> String {
    playlist
        .split_inclusive('\n')
        .filter(|line| line.trim_end() != "#EXT-X-ENDLIST")
        .collect()
}

pub(super) async fn listed_seconds(dir: &std::path::Path) -> f64 {
    tokio::fs::read_to_string(dir.join("index.m3u8"))
        .await
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.strip_prefix("#EXTINF:")?.split(',').next()?.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .sum()
}

fn segment_tag(line: &str) -> bool {
    line.starts_with("#EXTINF:")
        || line.starts_with("#EXT-X-BYTERANGE:")
        || line.starts_with("#EXT-X-PROGRAM-DATE-TIME:")
        || line.starts_with("#EXT-X-DISCONTINUITY")
}

pub(super) fn retain_reclaimed_prefix(bytes: Vec<u8>, first_retained: u64) -> Vec<u8> {
    if first_retained == 0 {
        return bytes;
    }
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => return error.into_bytes(),
    };
    let number = |line: &str| {
        segment_number(line)
            .or_else(|| audio_segment_number(line))
            .or_else(|| caption_number(line))
    };
    let mut output = String::with_capacity(text.len());
    let mut pending = String::new();
    let mut active_map: Option<String> = None;
    let mut active_key: Option<String> = None;
    let mut emitted_retained = false;
    for raw in text.split_inclusive('\n') {
        let line = raw.trim_end_matches(['\r', '\n']);
        if let Some(index) = number(line) {
            if index >= first_retained {
                if !emitted_retained {
                    if let Some(key) = active_key.take() {
                        output.push_str(&key);
                    }
                    if let Some(map) = active_map.take() {
                        output.push_str(&map);
                    }
                    emitted_retained = true;
                }
                output.push_str(&pending);
                output.push_str(raw);
            }
            pending.clear();
            continue;
        }
        if line.starts_with("#EXT-X-START:") {
            continue;
        }
        if line.starts_with("#EXT-X-MEDIA-SEQUENCE:") {
            output.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{first_retained}"));
            if raw.ends_with('\n') {
                output.push('\n');
            }
            continue;
        }
        if line.starts_with("#EXT-X-MAP:") {
            if emitted_retained {
                pending.push_str(raw);
            } else {
                active_map = Some(raw.to_owned());
            }
            continue;
        }
        if line.starts_with("#EXT-X-KEY:") {
            if emitted_retained {
                pending.push_str(raw);
            } else {
                active_key = Some(raw.to_owned());
            }
            continue;
        }
        if segment_tag(line) {
            pending.push_str(raw);
        } else {
            output.push_str(raw);
        }
    }
    if !text
        .lines()
        .any(|line| line.starts_with("#EXT-X-MEDIA-SEQUENCE:"))
    {
        if let Some(end) = output.find('\n') {
            let rest = output.split_off(end + 1);
            output.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{first_retained}\n"));
            output.push_str(&rest);
        }
    }
    output.into_bytes()
}

#[cfg(test)]
mod startup_hint_tests {
    use super::vod_start_playlist;

    #[test]
    fn unfinished_vod_starts_at_the_first_segment_without_waiting_for_eof() {
        let playlist = b"#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\nsegment-000000000.ts\n".to_vec();
        let result = vod_start_playlist(playlist);
        let text = std::str::from_utf8(&result).unwrap();
        assert!(text.starts_with("#EXTM3U\n#EXT-X-START:TIME-OFFSET=0,PRECISE=YES\n"));
        assert!(!text.contains("#EXT-X-ENDLIST"));
        assert_eq!(vod_start_playlist(result.clone()), result);
    }

    #[test]
    fn master_playlists_and_explicit_start_hints_are_preserved() {
        for playlist in [
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\nindex.m3u8\n",
            "#EXTM3U\n#EXT-X-START:TIME-OFFSET=12\n#EXTINF:2,\nsegment-000000000.ts\n",
        ] {
            assert_eq!(
                vod_start_playlist(playlist.as_bytes().to_vec()),
                playlist.as_bytes()
            );
        }
    }
}

pub(super) fn without_drawing_cues(bytes: Vec<u8>) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return bytes;
    };
    let drawing = |line: &str| {
        let mut tokens = line.split_whitespace();
        tokens.next() == Some("m")
            && line.split_whitespace().count() >= 3
            && tokens.all(|token| {
                matches!(token, "m" | "n" | "l" | "b" | "s" | "p" | "c")
                    || token.parse::<f64>().is_ok()
            })
    };
    let blocks: Vec<&str> = text.split("\n\n").collect();
    let kept: Vec<&str> = blocks
        .iter()
        .copied()
        .filter(|block| {
            let mut lines = block.lines().skip_while(|line| !line.contains("-->"));
            if lines.next().is_none() {
                return true;
            }
            let payload: Vec<&str> = lines.filter(|line| !line.trim().is_empty()).collect();
            payload.is_empty() || !payload.iter().all(|line| drawing(line))
        })
        .collect();
    if kept.len() == blocks.len() {
        return bytes;
    }
    kept.join("\n\n").into_bytes()
}

pub(super) fn media_type(file: &str) -> Option<&'static str> {
    if matches!(file, "init.mp4" | "init-index.mp4" | "init-audio.mp4") {
        return Some("video/mp4");
    }
    if matches!(
        file,
        "index.m3u8" | "audio.m3u8" | "master.m3u8" | "index_vtt.m3u8"
    ) {
        return Some("application/vnd.apple.mpegurl");
    }
    // Original containers are handed over whole; the WebCodecs client demuxes
    // them, so a neutral type is both accurate and preferable to a guess.
    if file.starts_with("source.") {
        return match file.rsplit('.').next() {
            Some("mp4") => Some("video/mp4"),
            Some("mov") => Some("video/quicktime"),
            Some("mkv") => Some("video/x-matroska"),
            Some("webm") => Some("video/webm"),
            Some("ts") => Some("video/mp2t"),
            _ => None,
        };
    }
    if let Some(digits) = file
        .strip_prefix("index")
        .and_then(|f| f.strip_suffix(".vtt"))
    {
        return (!digits.is_empty()
            && digits.len() <= 16
            && digits.bytes().all(|b| b.is_ascii_digit()))
        .then_some("text/vtt");
    }
    if let Some(digits) = file
        .strip_prefix("segment-index-")
        .or_else(|| file.strip_prefix("segment-audio-"))
        .and_then(|f| f.strip_suffix(".m4s"))
    {
        return (digits.len() >= 9
            && digits.len() <= 16
            && digits.bytes().all(|b| b.is_ascii_digit()))
        .then_some("video/iso.segment");
    }
    let digits = file
        .strip_prefix("segment-")?
        .strip_suffix(".ts")
        .or_else(|| file.strip_prefix("segment-")?.strip_suffix(".m4s"))?;
    if digits.len() >= 9 && digits.len() <= 16 && digits.bytes().all(|b| b.is_ascii_digit()) {
        Some(if file.ends_with(".m4s") {
            "video/iso.segment"
        } else {
            "video/mp2t"
        })
    } else {
        None
    }
}

// HLS list_size bounds completed segments, NOT an open segment waiting for a
// keyframe. Poll even while leases are refreshed. These are watchdog limits,
// not hard disk quotas: deploy the media root on a quota-limited filesystem.
#[cfg(test)]
pub(super) async fn cache_safe(dir: &std::path::Path, stall_limit: Option<Duration>) -> bool {
    check_cache(dir, stall_limit).await.is_ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CacheFailure {
    SegmentLimit,
    Other,
}

pub(super) async fn check_cache(
    dir: &std::path::Path,
    stall_limit: Option<Duration>,
) -> Result<(), CacheFailure> {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return Err(CacheFailure::Other);
    };
    let demuxed = tokio::fs::try_exists(dir.join("audio.m3u8"))
        .await
        .unwrap_or(false);
    // Demuxed fMP4 HLS writes separate video and audio segment files alongside
    // optional WebVTT files; raise only the file-count ceiling, never byte caps.
    let max_files = if demuxed { DEMUXED_FILE_LIMIT } else { 256 };
    let mut bytes = 0u64;
    let mut count = 0usize;
    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(_) => return Err(CacheFailure::Other),
        };
        count += 1;
        let Ok(meta) = entry.metadata().await else {
            continue;
        }; // deletion race
        bytes = bytes.saturating_add(meta.len());
        // The configured 120s window plus 60s delete grace can retain up to
        // 180 two-second AV/VTT files; leave a small margin for playlists.
        if count > max_files || meta.len() > HLS_MAX_SEGMENT_BYTES || bytes > HLS_CACHE_MAX_BYTES {
            tracing::warn!(file_count = count, file_bytes = meta.len(), total_bytes = bytes,
                "Playback cache watchdog limit exceeded");
            if meta.len() > HLS_MAX_SEGMENT_BYTES && entry.file_name().to_str().is_some_and(|name| {
                let name = name.strip_suffix(".tmp").unwrap_or(name);
                matches!(media_type(name), Some("video/mp2t" | "video/iso.segment"))
            }) {
                return Err(CacheFailure::SegmentLimit);
            }
            return Err(CacheFailure::Other);
        }
    }
    if let Some(limit) = stall_limit {
        if !progressing(dir, limit).await {
            tracing::warn!("Playback playlist stalled; closing session");
            return Err(CacheFailure::Other);
        }
    }
    Ok(())
}

pub(super) async fn progressing(dir: &std::path::Path, limit: Duration) -> bool {
    tokio::fs::metadata(dir.join("index.m3u8"))
        .await
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age <= limit)
}

/// An output that wrote something, and nothing more for this long.
pub(super) async fn silent_for(dir: &std::path::Path, limit: Duration) -> bool {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return false;
    };
    let mut newest = None;
    while let Ok(Some(entry)) = entries.next_entry().await {
        if let Ok(meta) = entry.metadata().await {
            if meta.len() > 0 {
                newest = newest.max(meta.modified().ok());
            }
        }
    }
    newest
        .and_then(|written| written.elapsed().ok())
        .is_some_and(|ago| ago >= limit)
}

pub(super) struct DemuxedAudioMeta {
    pub(super) language: String,
    pub(super) channels: Option<u32>,
    pub(super) width: Option<u32>,
    pub(super) height: Option<u32>,
    pub(super) video_codec: String,
    pub(super) video_range: &'static str,
    pub(super) audio_codec: String,
}

pub(super) fn rfc6381_video(video: &ProbeStream, hdr_kind: HdrKind, copied: bool) -> String {
    if !copied {
        return "avc1.4d4028".into();
    }
    match video.codec_name.as_deref() {
        Some("h264") => {
            let (profile, constraints) = match video.profile.as_deref() {
                Some("High") => ("64", "00"),
                Some("High 10") => ("6e", "00"),
                Some("Main") => ("4d", "40"),
                _ => ("42", "e0"),
            };
            let level = video.level.unwrap_or(41).clamp(10, 62);
            format!("avc1.{profile}{constraints}{level:02x}")
        }
        Some("hevc") => {
            if hdr_kind == HdrKind::DolbyVisionOnly {
                return "dvh1.05.06".into();
            }
            let (profile_idc, compatibility) = if video.pix_fmt.as_deref() == Some("yuv420p10le") {
                ("2", "4")
            } else {
                ("1", "6")
            };
            let level = video.level.unwrap_or(150).clamp(30, 186);
            format!("hvc1.{profile_idc}.{compatibility}.L{level}.B0")
        }
        Some("av1") => "av01.0.08M.08".into(),
        Some("vp9") => "vp09.00.40.08".into(),
        _ => String::new(),
    }
}

pub(super) fn rfc6381_audio(codec: Option<&str>) -> String {
    match codec {
        Some("aac") => "mp4a.40.2".into(),
        Some("ac3") => "ac-3".into(),
        Some("eac3") => "ec-3".into(),
        Some(other)
            if other.len() <= 16 && other.bytes().all(|byte| byte.is_ascii_alphanumeric()) =>
        {
            other.to_owned()
        }
        _ => "mp4a.40.2".into(),
    }
}

pub(super) fn video_range(hdr_kind: HdrKind) -> &'static str {
    match hdr_kind {
        HdrKind::Sdr => "SDR",
        HdrKind::Hdr10 | HdrKind::DolbyVisionOnly => "PQ",
        HdrKind::Hlg => "HLG",
    }
}

pub(super) async fn playback_ready(
    dir: &std::path::Path,
    subtitle: Option<&SelectedSubtitle>,
) -> bool {
    playback_ready_with_audio(dir, subtitle, None).await
}

pub(super) async fn playback_ready_with_audio(
    dir: &std::path::Path,
    subtitle: Option<&SelectedSubtitle>,
    demuxed_audio: Option<&DemuxedAudioMeta>,
) -> bool {
    if !playlist_ready_for(dir, "index.m3u8").await {
        return false;
    }
    if demuxed_audio.is_some() && !playlist_ready_for(dir, "audio.m3u8").await {
        return false;
    }
    if let Some(subtitle) = subtitle {
        let Ok(playlist) = tokio::fs::read_to_string(dir.join("index_vtt.m3u8")).await else {
            return false;
        };
        let mut caption_ready = false;
        for file in playlist
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
        {
            if media_type(file) == Some("text/vtt")
                && tokio::fs::metadata(dir.join(file))
                    .await
                    .is_ok_and(|m| m.len() > 0)
            {
                caption_ready = true;
                break;
            }
        }
        if !caption_ready {
            return false;
        }
        return write_master(dir, demuxed_audio, Some(subtitle)).await;
    }
    if demuxed_audio.is_some() {
        return write_master(dir, demuxed_audio, None).await;
    }
    true
}

#[derive(Default)]
pub(super) struct AudioReadiness {
    checked_through: Option<u64>,
    audio_segment: Option<u64>,
    checks: u32,
    ts_bytes: u64,
    elapsed: Duration,
}

impl AudioReadiness {
    const MAX_CHECKS: u32 = 8;

    pub(super) fn report(&self, output_ready: bool) {
        tracing::debug!(
            checks = self.checks,
            local_audio_check_ms = self.elapsed.as_millis() as u64,
            local_audio_ts_bytes = self.ts_bytes,
            audio_packets = self.audio_segment.is_some(),
            output_ready,
            "HLS startup audio inspection"
        );
    }

    async fn ready(&mut self, dir: &std::path::Path, demuxed: bool) -> bool {
        let name = if demuxed { "audio.m3u8" } else { "index.m3u8" };
        let segment_index: fn(&str) -> Option<u64> = if demuxed {
            audio_segment_number
        } else {
            segment_number
        };
        let Ok(playlist) = tokio::fs::read_to_string(dir.join(name)).await else {
            return false;
        };
        let mut map = None;
        for line in playlist.lines() {
            if let Some(init) = line
                .strip_prefix("#EXT-X-MAP:URI=\"")
                .and_then(|s| s.strip_suffix('"'))
            {
                map = Some(init);
                continue;
            }
            let Some(index) = segment_index(line) else {
                continue;
            };
            if self.audio_segment == Some(index) {
                return true;
            }
            if self.checked_through.is_some_and(|checked| checked >= index) {
                continue;
            }
            if self.checks == Self::MAX_CHECKS {
                break;
            }
            let segment = dir.join(line);
            let started = Instant::now();
            let result = if media_type(line) == Some("video/mp2t") {
                let budget = HLS_MAX_SEGMENT_BYTES - self.ts_bytes;
                if budget == 0 {
                    break;
                }
                tokio::task::spawn_blocking(move || crate::audio_packets::in_ts(&segment, budget)).await
            } else if let Some(init) = map.filter(|init| media_type(init) == Some("video/mp4")) {
                let init = dir.join(init);
                tokio::task::spawn_blocking(move || {
                    crate::audio_packets::in_fmp4(&init, &segment).map(|present| (present, 0))
                })
                .await
            } else {
                return false;
            };
            self.checks += 1;
            self.elapsed += started.elapsed();
            let Ok(Ok((has_audio, ts_bytes))) = result else {
                return false;
            };
            self.ts_bytes += ts_bytes;
            self.checked_through = Some(index);
            if has_audio {
                self.audio_segment = Some(index);
                return true;
            }
        }
        false
    }
}

pub(super) async fn output_ready(
    dir: &std::path::Path,
    subtitle: Option<&SelectedSubtitle>,
    demuxed_audio: Option<&DemuxedAudioMeta>,
    shared_captions: bool,
    audio_readiness: Option<&mut AudioReadiness>,
) -> bool {
    if let Some(audio) = audio_readiness {
        if !audio.ready(dir, demuxed_audio.is_some()).await {
            return false;
        }
    }
    if shared_captions {
        shared_caption_ready(dir, subtitle).await
    } else {
        playback_ready_with_audio(dir, subtitle, demuxed_audio).await
    }
}

/// Readers reload an unfinished playlist at its advertised target duration,
/// including VOD still being produced. A shorter initial buffer can starve
/// before that reload. VOD needs one full interval. Live needs a second to cover
/// the upstream and replay HLS readers' independent reload cycles.
/// Completed short streams need no additional buffering.
pub(super) struct PublishedBuffer {
    pub(super) published_at: Option<std::time::SystemTime>,
}

pub(super) async fn startup_buffer(
    dir: &std::path::Path,
    live: bool,
    min_target_seconds: u32,
) -> Option<PublishedBuffer> {
    startup_buffer_for(dir, "index.m3u8", live, min_target_seconds).await
}

pub(super) async fn startup_buffer_for(
    dir: &std::path::Path,
    playlist_name: &str,
    live: bool,
    min_target_seconds: u32,
) -> Option<PublishedBuffer> {
    use tokio::io::AsyncReadExt;
    // Read and stat the same published inode. A producer can replace the path
    // again before an external sampler sees it; that newer mtime would hide
    // the actual readiness interval.
    let mut file = tokio::fs::File::open(dir.join(playlist_name)).await.ok()?;
    let published_at = file.metadata().await.ok().and_then(|m| m.modified().ok());
    let mut playlist = String::new();
    file.read_to_string(&mut playlist).await.ok()?;
    if playlist.lines().any(|line| line == "#EXT-X-ENDLIST") {
        return Some(PublishedBuffer { published_at });
    }
    let target = playlist
        .lines()
        .find_map(|line| {
            line.strip_prefix("#EXT-X-TARGETDURATION:")?
                .parse::<f64>()
                .ok()
        })
        .filter(|n| n.is_finite() && *n > 0.0);
    let Some(target) = target else {
        return None;
    };
    // The delivery path advertises at least `min_target_seconds` (steady-state
    // 2s for live/transcoded HLS, or 6s for copied VOD HLS), even while FFmpeg's
    // initial segments still advertise a smaller target duration.
    let target = target.max(f64::from(min_target_seconds));
    let mut pending = 0.0;
    let mut duration = 0.0;
    for line in playlist.lines() {
        if let Some(value) = line.strip_prefix("#EXTINF:") {
            pending = value
                .split(',')
                .next()
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|n| n.is_finite() && *n > 0.0)
                .unwrap_or(0.0);
        } else if !line.is_empty() && !line.starts_with('#') {
            if !matches!(media_type(line), Some("video/mp2t" | "video/iso.segment"))
                || !tokio::fs::metadata(dir.join(line))
                    .await
                    .is_ok_and(|m| m.len() > 0)
            {
                return None;
            }
            duration += pending;
            pending = 0.0;
        }
    }
    (duration + 0.000001 >= target * if live { 2.0 } else { 1.0 })
        .then_some(PublishedBuffer { published_at })
}

#[cfg(test)]
async fn startup_buffer_ready(dir: &std::path::Path, live: bool) -> bool {
    startup_buffer(dir, live, HLS_SEGMENT_SECONDS)
        .await
        .is_some()
}

#[cfg(test)]
mod live_buffer_tests {
    use super::*;

    #[test]
    fn first_fragment_contains_the_selected_delayed_audio_without_using_other_tracks() {
        let probe: Probe = serde_json::from_value(serde_json::json!({"streams":[
            {"index":0,"codec_type":"video","codec_name":"h264","start_time":"1.483422"},
            {"index":1,"codec_type":"audio","codec_name":"aac","start_time":"2.629089"},
            {"index":2,"codec_type":"audio","codec_name":"aac","start_time":"1.400000"},
            {"index":3,"codec_type":"audio","codec_name":"aac","start_time":"999.0"}
        ]}))
        .unwrap();
        assert_eq!(initial_segment_seconds(&probe, Some(1)), 3);
        assert_eq!(initial_segment_seconds(&probe, Some(2)), 1);
        assert_eq!(initial_segment_seconds(&probe, None), 1);
        assert_eq!(initial_segment_seconds(&probe, Some(3)), 30);
    }

    #[tokio::test]
    async fn live_readiness_requires_published_reload_buffer_but_accepts_short_end() {
        let dir = tempfile::tempdir().unwrap();
        let mut playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n".to_owned();
        for i in 0..3 {
            playlist.push_str(&format!("#EXTINF:2.002,\nsegment-{i:09}.ts\n"));
            tokio::fs::write(dir.path().join("index.m3u8"), &playlist)
                .await
                .unwrap();
            assert!(!startup_buffer_ready(dir.path(), true).await);
            tokio::fs::write(dir.path().join(format!("segment-{i:09}.ts")), b"media")
                .await
                .unwrap();
            assert_eq!(startup_buffer_ready(dir.path(), true).await, i >= 1);
        }
        tokio::fs::write(dir.path().join("index.m3u8"), "#EXTM3U\n#EXT-X-ENDLIST\n")
            .await
            .unwrap();
        assert!(startup_buffer_ready(dir.path(), true).await);
    }

    #[tokio::test]
    async fn one_second_initial_segments_use_the_delivered_two_second_target() {
        let dir = tempfile::tempdir().unwrap();
        let mut playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n".to_owned();
        for i in 0..6 {
            playlist.push_str(&format!("#EXTINF:1,\nsegment-{i:09}.ts\n"));
            tokio::fs::write(dir.path().join(format!("segment-{i:09}.ts")), b"media")
                .await
                .unwrap();
            tokio::fs::write(dir.path().join("index.m3u8"), &playlist)
                .await
                .unwrap();
            assert_eq!(startup_buffer_ready(dir.path(), true).await, i >= 3);
        }
    }

    #[tokio::test]
    async fn unfinished_vod_covers_one_reload_without_waiting_for_live_holdback() {
        let dir = tempfile::tempdir().unwrap();
        let mut playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n".to_owned();
        for i in 0..2 {
            playlist.push_str(&format!("#EXTINF:1,\nsegment-{i:09}.ts\n"));
            tokio::fs::write(dir.path().join(format!("segment-{i:09}.ts")), b"media")
                .await
                .unwrap();
            tokio::fs::write(dir.path().join("index.m3u8"), &playlist)
                .await
                .unwrap();
            assert_eq!(startup_buffer_ready(dir.path(), false).await, i == 1);
            assert!(!startup_buffer_ready(dir.path(), true).await);
        }
    }

    #[tokio::test]
    async fn copied_vod_startup_buffer_waits_for_six_seconds_unless_finished() {
        let dir = tempfile::tempdir().unwrap();
        let mut playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n".to_owned();
        for i in 0..3 {
            playlist.push_str(&format!("#EXTINF:2.0,\nsegment-{i:09}.m4s\n"));
            tokio::fs::write(dir.path().join(format!("segment-{i:09}.m4s")), b"media")
                .await
                .unwrap();
            tokio::fs::write(dir.path().join("index.m3u8"), &playlist)
                .await
                .unwrap();
            assert_eq!(
                startup_buffer(dir.path(), false, HLS_COPIED_VOD_TARGET_DURATION)
                    .await
                    .is_some(),
                i == 2,
                "unfinished copied VOD must buffer >= 6s before serving EXT-X-TARGETDURATION:6 (segment {i})"
            );
        }
        // Short finished streams (< 6s) with #EXT-X-ENDLIST are ready immediately.
        let short_dir = tempfile::tempdir().unwrap();
        tokio::fs::write(short_dir.path().join("segment-000000000.m4s"), b"media")
            .await
            .unwrap();
        tokio::fs::write(
            short_dir.path().join("index.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment-000000000.m4s\n#EXT-X-ENDLIST\n",
        )
        .await
        .unwrap();
        assert!(
            startup_buffer(short_dir.path(), false, HLS_COPIED_VOD_TARGET_DURATION)
                .await
                .is_some()
        );
    }
}

pub(super) async fn shared_caption_ready(
    dir: &std::path::Path,
    subtitle: Option<&SelectedSubtitle>,
) -> bool {
    if !playlist_ready_for(dir, "index.m3u8").await {
        return false;
    }
    match subtitle {
        Some(subtitle) => write_master(dir, None, Some(subtitle)).await,
        None => true,
    }
}

async fn write_master(
    dir: &std::path::Path,
    demuxed_audio: Option<&DemuxedAudioMeta>,
    subtitle: Option<&SelectedSubtitle>,
) -> bool {
    let Ok(av) = tokio::fs::read_to_string(dir.join("index.m3u8")).await else {
        return false;
    };
    let Some(segment) = av
        .lines()
        .find(|line| matches!(media_type(line), Some("video/mp2t" | "video/iso.segment")))
    else {
        return false;
    };
    let Ok(info) = tokio::fs::metadata(dir.join(segment)).await else {
        return false;
    };
    let duration = av
        .lines()
        .find_map(|line| line.strip_prefix("#EXTINF:"))
        .and_then(|value| value.split(',').next())
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(HLS_SEGMENT_SECONDS as f64);
    let mut seg_bytes = info.len();
    if demuxed_audio.is_some() {
        if let Ok(audio_pl) = tokio::fs::read_to_string(dir.join("audio.m3u8")).await {
            if let Some(audio_seg) = audio_pl
                .lines()
                .find(|line| audio_segment_number(line).is_some())
            {
                if let Ok(audio_info) = tokio::fs::metadata(dir.join(audio_seg)).await {
                    seg_bytes = seg_bytes.saturating_add(audio_info.len());
                }
            }
        }
    }
    let bandwidth =
        ((seg_bytes as f64 * 8.0 / duration * 1.25).ceil() as u64).clamp(64000, 128000000);
    // FFmpeg can omit STREAM-INF until a sparse subtitle's first packet arrives.
    // Publish our one-variant master from already ready local media instead. Its
    // bandwidth is an initial measured estimate, not a source/codec assertion.
    let version = if demuxed_audio.is_some() { 7 } else { 6 };
    let mut master = format!("#EXTM3U\n#EXT-X-VERSION:{version}\n");
    if let Some(audio) = demuxed_audio {
        let channels_attr = audio
            .channels
            .filter(|&ch| ch > 0)
            .map(|ch| format!(",CHANNELS=\"{ch}\""))
            .unwrap_or_default();
        master.push_str(&format!(
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\",DEFAULT=YES,AUTOSELECT=YES,LANGUAGE=\"{}\"{channels_attr},URI=\"audio.m3u8\"\n",
            audio.language
        ));
    }
    if let Some(subtitle) = subtitle {
        let language = subtitle.language.as_deref().unwrap_or("und");
        master.push_str(&format!(
            "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"Subtitles\",DEFAULT=YES,AUTOSELECT=YES,LANGUAGE=\"{language}\",URI=\"index_vtt.m3u8\"\n"
        ));
    }
    master.push_str(&format!("#EXT-X-STREAM-INF:BANDWIDTH={bandwidth}"));
    if let Some(audio) = demuxed_audio {
        if let (Some(w), Some(h)) = (audio.width, audio.height) {
            if w > 0 && h > 0 {
                master.push_str(&format!(",RESOLUTION={w}x{h}"));
            }
        }
        if !audio.video_codec.is_empty() && !audio.audio_codec.is_empty() {
            master.push_str(&format!(
                ",CODECS=\"{},{}\"",
                audio.video_codec, audio.audio_codec
            ));
        }
        master.push_str(&format!(",VIDEO-RANGE={}", audio.video_range));
        master.push_str(",AUDIO=\"aud\"");
    }
    if subtitle.is_some() {
        master.push_str(",SUBTITLES=\"subs\"");
    }
    master.push_str("\nindex.m3u8\n");
    if tokio::fs::write(dir.join("master.m3u8.tmp"), master)
        .await
        .is_err()
    {
        return false;
    }
    tokio::fs::rename(dir.join("master.m3u8.tmp"), dir.join("master.m3u8"))
        .await
        .is_ok()
}

async fn playlist_ready_for(dir: &std::path::Path, playlist_name: &str) -> bool {
    let Ok(playlist) = tokio::fs::read_to_string(dir.join(playlist_name)).await else {
        return false;
    };
    if playlist.contains("#EXT-X-MAP:") {
        let map_file = playlist
            .lines()
            .find_map(|line| {
                line.strip_prefix("#EXT-X-MAP:URI=\"")?
                    .strip_suffix('"')
            })
            .unwrap_or("init.mp4");
        if media_type(map_file) != Some("video/mp4")
            || !tokio::fs::metadata(dir.join(map_file))
                .await
                .is_ok_and(|m| m.len() > 0)
        {
            return false;
        }
    }
    for line in playlist
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
    {
        if matches!(media_type(line), Some("video/mp2t" | "video/iso.segment"))
            && tokio::fs::metadata(dir.join(line))
                .await
                .is_ok_and(|m| m.len() > 0)
        {
            return true;
        }
    }
    false
}
