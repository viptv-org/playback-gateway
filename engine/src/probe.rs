use super::*;

const PROBE_STDOUT_LIMIT: usize = 1024 * 1024;
const PROBE_STDERR_LIMIT: usize = 64 * 1024;
const HLS_FRAME_SAMPLE: &str = "%+#8";
const ORIGINAL_AUDIO_FRAME_SAMPLE: &str = "%+#48";

pub(super) const PROBE_CACHE_TTL: Duration = Duration::from_secs(1800);
/// Live sources keep their stream identity while content rolls, so a short
/// reuse window absorbs channel hopping without serving long-stale metadata.
pub(super) const LIVE_PROBE_CACHE_TTL: Duration = Duration::from_secs(30);
const PROBE_CACHE_CAP: usize = 512;

#[derive(Deserialize)]
struct ProbeDocument {
    #[serde(flatten)]
    metadata: Probe,
    #[serde(default)]
    frames: Vec<ProbeFrame>,
}

#[derive(Deserialize)]
struct ProbeFrame {
    stream_index: Option<u32>,
    interlaced_frame: Option<u8>,
    top_field_first: Option<u8>,
}

pub(super) const FULL_PROBE_ENTRIES: &str = "format=duration,format_name,start_time,bit_rate,size:stream=index,codec_type,codec_name,codec_tag,start_time,duration,bit_rate,width,height,pix_fmt,sample_aspect_ratio,profile,level,channels,sample_rate,avg_frame_rate,r_frame_rate,color_transfer,field_order:stream_tags=language,title,BPS,BPS-eng:stream_disposition=default,comment,hearing_impaired,visual_impaired,forced,attached_pic:stream_side_data=side_data_type,dv_profile,dv_bl_signal_compatibility_id";

pub(super) fn decoded_field_order(bytes: &[u8]) -> Result<Probe, ProbeFailure> {
    let mut document: ProbeDocument =
        serde_json::from_slice(bytes).map_err(|_| ProbeFailure::InvalidJson)?;
    for audio in document
        .metadata
        .streams
        .iter_mut()
        .filter(|s| s.codec_type.as_deref() == Some("audio"))
    {
        audio.audio_frame_decoded = audio.index.is_some_and(|index| {
            document.frames.iter().any(|frame| frame.stream_index == Some(index))
        });
    }
    for video in document
        .metadata
        .streams
        .iter_mut()
        .filter(|s| s.is_video())
    {
        let frames: Vec<_> = document
            .frames
            .iter()
            .filter(|f| f.stream_index.is_some() && f.stream_index == video.index)
            .collect();
        if let Some(frame) = frames.iter().find(|f| f.interlaced_frame == Some(1)) {
            video.field_order = Some(
                if frame.top_field_first == Some(1) {
                    "tt"
                } else {
                    "bb"
                }
                .into(),
            );
        } else if matches!(video.field_order.as_deref(), None | Some("unknown"))
            && frames.iter().any(|f| f.interlaced_frame == Some(0))
        {
            video.field_order = Some("progressive".into());
        }
    }
    Ok(document.metadata)
}

pub(super) fn hls_path(url: &str) -> bool {
    url::Url::parse(url).ok().is_some_and(|url| {
        let path = url.path().to_ascii_lowercase();
        path.ends_with(".m3u8") || path.ends_with(".m3u")
    })
}

pub(super) fn needs_hls_sanitizer(url: &str, headers: &str) -> bool {
    let fields = sanitize::header_map(headers);
    fields
        .get(crate::NORMALIZE_HLS_HEADER)
        .is_some_and(|v| v == "1")
        || (hls_path(url)
            && fields.keys().any(|name| {
                name != crate::EGRESS_PROXY_HEADER
                    && name != crate::VALIDATED_EGRESS_PROXY_HEADER
                    && name != crate::NORMALIZE_HLS_HEADER
            }))
}

fn hls_field_order_missing(probe: &Probe) -> bool {
    probe.format["format_name"]
        .as_str()
        .is_some_and(|f| f.split(',').any(|f| f == "hls"))
        && probe.video().is_ok_and(|v| {
            v.codec_name.as_deref() == Some("h264")
                && matches!(v.field_order.as_deref(), None | Some("unknown"))
        })
}

fn fast_probe_complete(probe: &Probe) -> bool {
    let has_complete_video = probe.streams.iter().any(|s| {
        s.is_video()
            && s.codec_name.as_deref().is_some_and(|c| !c.is_empty())
            && s.width.is_some_and(|w| w > 0)
            && s.height.is_some_and(|h| h > 0)
            && s.pix_fmt.as_deref().is_some_and(|p| !p.is_empty())
    });
    let audio_complete = probe
        .streams
        .iter()
        .filter(|s| s.codec_type.as_deref() == Some("audio"))
        .all(|s| {
            s.codec_name.as_deref().is_some_and(|c| !c.is_empty())
                && s.channels.is_some_and(|ch| ch > 0)
        });
    has_complete_video && audio_complete
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProbeFailure {
    Spawn,
    OutputRead,
    Oversized,
    /// Metadata that exceeded the stdout budget, which a smaller entry set can fix.
    OversizedOutput,
    InvalidJson,
    Protocol,
    /// FFmpeg refused an HLS segment by its name before reading its bytes.
    SegmentExtension,
    /// An HLS segment was typefound as a still image (a disguise prefix).
    ImageSegment,
    Http(u16),
    Network,
    Timeout,
    Exit,
}
impl ProbeFailure {
    pub(super) fn retryable(self) -> bool {
        matches!(
            self,
            Self::Http(404 | 408 | 429 | 500..=599) | Self::Network | Self::Timeout
        )
    }
}

// Own the child across every await, including cancellation during kill/wait. Diagnostics
// never escape memory; only the closed failure enum (and recognized HTTP code) is logged.
pub(super) struct ProbeChild {
    pub(super) child: Option<Child>,
    pub(super) permits: Option<Arc<InputPermits>>,
    pub(super) cleanup_tasks: CleanupTasks,
    pub(super) upstream: Option<upstream::Upstream>,
}
impl ProbeChild {
    pub(super) async fn reap(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        self.child.take();
        self.upstream.take();
    }
}
impl Drop for ProbeChild {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let _ = child.start_kill();
        let permits = self.permits.take();
        let upstream = self.upstream.take();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let task = runtime.spawn(async move {
                let _ = child.wait().await;
                drop(upstream);
                drop(permits);
            });
            let mut tasks = self.cleanup_tasks.lock().unwrap_or_else(|e| e.into_inner());
            tasks.retain(|task| !task.is_finished());
            tasks.push(task);
        }
    }
}

pub(super) async fn probe_output(
    reader: impl tokio::io::AsyncRead + Unpin,
    limit: usize,
) -> Result<Vec<u8>, ProbeFailure> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| ProbeFailure::OutputRead)?;
    if bytes.len() > limit {
        return Err(ProbeFailure::Oversized);
    }
    Ok(bytes)
}

pub(super) fn probe_failure(stderr: &[u8]) -> ProbeFailure {
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    if text.contains("allowed_segment_extensions") || text.contains("mismatches allowed extensions")
    {
        return ProbeFailure::SegmentExtension;
    }
    if text.contains("hls")
        && [
            "jpeg_pipe",
            "png_pipe",
            "gif_pipe",
            "bmp_pipe",
            "webp_pipe",
            "image2",
        ]
        .iter()
        .any(|s| text.contains(s))
    {
        return ProbeFailure::ImageSegment;
    }
    if [
        "not on whitelist",
        "protocol not found",
        "protocol not allowed",
        "operation not permitted",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        return ProbeFailure::Protocol;
    }
    let mut http = None;
    for prefix in [
        "http error ",
        "server returned ",
        "http/1.1 ",
        "http/1.0 ",
        "http/2 ",
    ] {
        for (_, tail) in text
            .match_indices(prefix)
            .map(|(i, p)| (i, &text[i + p.len()..]))
        {
            if let Some(code) = tail
                .get(..3)
                .filter(|s| {
                    s.bytes().all(|b| b.is_ascii_digit())
                        && tail
                            .as_bytes()
                            .get(3)
                            .is_none_or(|b| b.is_ascii_whitespace())
                })
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|c| (400..=599).contains(c))
            {
                // A permanent status anywhere must not be masked by a later transient one.
                if !ProbeFailure::Http(code).retryable() {
                    return ProbeFailure::Http(code);
                }
                http = Some(code);
            }
        }
    }
    if let Some(code) = http {
        return ProbeFailure::Http(code);
    }
    if [
        "connection timed out",
        "connection reset",
        "operation timed out",
        "i/o timeout",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        return ProbeFailure::Network;
    }
    ProbeFailure::Exit
}

/// FFmpeg could not read an HLS source's segments as media: their names were
/// refused, or they were typefound as still images.
pub(super) fn disguise_signal(result: &Result<Probe, ProbeFailure>) -> bool {
    match result {
        Err(ProbeFailure::SegmentExtension | ProbeFailure::ImageSegment) => true,
        Ok(probe) => probe.image_only_hls(),
        Err(_) => false,
    }
}

pub(super) struct ProbeCacheEntry {
    pub(super) probe: Arc<Probe>,
    pub(super) inserted: Instant,
    /// Live entries expire on the shorter live window; VOD metadata is stable.
    pub(super) live: bool,
}
// Drop expired entries; anything a caller still holds stays for reuse.
fn prune_probe_cache(cache: &mut HashMap<[u8; 32], ProbeCacheEntry>, now: Instant) {
    cache.retain(|_, entry| {
        let ttl = if entry.live {
            LIVE_PROBE_CACHE_TTL
        } else {
            PROBE_CACHE_TTL
        };
        Arc::strong_count(&entry.probe) > 1 || now.duration_since(entry.inserted) < ttl
    });
}

/// Parse the first copied video keyframe timestamp from `ffmpeg -f framecrc -`
/// output (with `-copyts`), returning its media-relative timestamp (`pts - origin`)
/// when it is a decodable keyframe at or before `position`.
pub(super) fn parse_framecrc_keyframe_origin(
    bytes: &[u8],
    origin: f64,
    position: f64,
) -> Option<f64> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut time_base: Option<(f64, f64)> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#tb 0:") {
            let spec = rest.trim();
            if let Some((num, den)) = spec.split_once('/') {
                let n = num.trim().parse::<f64>().ok()?;
                let d = den.trim().parse::<f64>().ok()?;
                if n.is_finite() && d.is_finite() && n > 0.0 && d > 0.0 {
                    time_base = Some((n, d));
                }
            } else if let Ok(n) = spec.parse::<f64>() {
                if n.is_finite() && n > 0.0 {
                    time_base = Some((n, 1.0));
                }
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split(',').map(str::trim).collect();
        if cols.len() < 6 || cols[0] != "0" {
            continue;
        }
        // In FFmpeg framecrc, non-keyframe packets carry `F=0x0`; keyframes omit it.
        if cols[6..].iter().any(|field| *field == "F=0x0") {
            return None;
        }
        let (num, den) = time_base?;
        let ticks = cols[2]
            .parse::<i64>()
            .or_else(|_| cols[1].parse::<i64>())
            .ok()?;
        let timestamp = (ticks as f64) * num / den - origin;
        if timestamp.is_finite() && timestamp >= -0.25 && timestamp <= position + 0.25 {
            return Some(timestamp.clamp(0.0, position));
        }
        return None;
    }
    None
}

impl PlaybackManager {
    /// Measure the exact keyframe timestamp where `ffmpeg -noaccurate_seek -ss`
    /// actually lands on this source. Returning None retains the accurate decode
    /// path; no guessed preroll.
    pub(super) async fn copy_seek_position(
        &self,
        url: &str,
        headers: &str,
        position: f64,
        origin: f64,
        permits: Arc<InputPermits>,
        sanitizer: Option<&sanitize::HlsSanitizer>,
    ) -> Option<f64> {
        if position == 0.0 {
            return Some(0.0);
        }
        let mut cmd = Command::new(&self.config.ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
        let input = source_input(
            &mut cmd,
            url,
            headers,
            sanitizer,
            Reconnect::OnDemandBrief,
        );
        cmd.args([
            "-analyzeduration",
            "1000000",
            "-probesize",
            "1500000",
            "-noaccurate_seek",
            "-copyts",
            "-ss",
            &format!("{position:.6}"),
            "-i",
            &input,
            "-map",
            "0:V:0",
            "-c:v",
            "copy",
            "-frames:v",
            "1",
            "-f",
            "framecrc",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
        let mut child = cmd.spawn().ok()?;
        let upstream = self.upstreams.open(url, "seek_probe");
        let stdout = child.stdout.take()?;
        let mut owned = ProbeChild {
            child: Some(child),
            permits: Some(permits),
            cleanup_tasks: self.cleanup_tasks.clone(),
            upstream: Some(upstream),
        };
        let result = timeout(Duration::from_secs(8), async {
            let bytes = probe_output(stdout, 64 * 1024).await.ok()?;
            if !owned.child.as_mut()?.wait().await.ok()?.success() {
                return None;
            }
            parse_framecrc_keyframe_origin(&bytes, origin, position)
        })
        .await
        .ok()
        .flatten();
        owned.reap().await;
        result
    }
    /// One inspection per source identity. Live and VOD entries share this
    /// bounded cache, told apart by the live discriminator in the digest, so a
    /// channel hop inside the short live TTL no longer pays a fresh ffprobe
    /// (with retries, up to ~10s) before playback can start, while VOD keeps
    /// the longer window its stable metadata allows.
    pub(super) async fn cached_probe(
        &self,
        url: &str,
        headers: &str,
        live: bool,
        permits: Option<Arc<InputPermits>>,
    ) -> Option<Arc<Probe>> {
        self.cached_probe_scoped(url, headers, live, permits, None, false)
            .await
    }
    pub(super) fn probe_cache_key(
        url: &str,
        headers: &str,
        live: bool,
        scope: Option<&str>,
    ) -> [u8; 32] {
        let mut digest = Sha256::new();
        if let Some(scope) = scope {
            digest.update((scope.len() as u64).to_be_bytes());
            digest.update(scope.as_bytes());
        }
        digest.update(url.as_bytes());
        digest.update([0]);
        digest.update(headers.as_bytes());
        digest.update([live as u8]);
        digest.finalize().into()
    }
    pub(super) async fn cached_probe_hit(
        &self,
        url: &str,
        headers: &str,
        live: bool,
        scope: Option<&str>,
    ) -> Option<Arc<Probe>> {
        let key = Self::probe_cache_key(url, headers, live, scope);
        let now = Instant::now();
        let mut cache = self.probe_cache.lock().await;
        prune_probe_cache(&mut cache, now);
        cache.get(&key).map(|entry| entry.probe.clone())
    }
    pub(super) async fn store_probe_cache(
        &self,
        url: &str,
        headers: &str,
        live: bool,
        scope: Option<&str>,
        probe: Arc<Probe>,
    ) {
        let key = Self::probe_cache_key(url, headers, live, scope);
        let now = Instant::now();
        let mut cache = self.probe_cache.lock().await;
        prune_probe_cache(&mut cache, now);
        if cache.len() >= PROBE_CACHE_CAP {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, entry)| (Arc::strong_count(&entry.probe) > 1, entry.inserted))
                .map(|(key, _)| *key)
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(
            key,
            ProbeCacheEntry {
                probe,
                inserted: Instant::now(),
                live,
            },
        );
    }
    pub(super) async fn evict_probe_cache(
        &self,
        url: &str,
        headers: &str,
        live: bool,
        scope: Option<&str>,
    ) {
        let key = Self::probe_cache_key(url, headers, live, scope);
        self.probe_cache.lock().await.remove(&key);
    }
    pub(super) async fn cached_probe_scoped(
        &self,
        url: &str,
        headers: &str,
        live: bool,
        permits: Option<Arc<InputPermits>>,
        scope: Option<&str>,
        sample_original_audio: bool,
    ) -> Option<Arc<Probe>> {
        let key = Self::probe_cache_key(url, headers, live, scope);
        if let Some(probe) = self.cached_probe_hit(url, headers, live, scope).await {
            tracing::info!(live, "Source inspection cache hit");
            return Some(probe);
        }
        let flight = {
            let mut flights = self.probe_flights.lock().await;
            flights.retain(|_, flight| flight.strong_count() > 0);
            if let Some(flight) = flights.get(&key).and_then(std::sync::Weak::upgrade) {
                flight
            } else {
                let flight = Arc::new(Mutex::new(()));
                flights.insert(key, Arc::downgrade(&flight));
                flight
            }
        };
        let _flight = flight.lock().await;
        if let Some(entry) = self.probe_cache.lock().await.get(&key) {
            tracing::info!(live, "Source inspection coalesced");
            return Some(entry.probe.clone());
        }
        tracing::info!(live, "Source inspection cache miss");
        let mut probe = self
            .probe_source(url, headers, permits.clone(), sample_original_audio)
            .await?;
        probe.sound_only = self.sound_only(&probe, url, headers, permits).await.ok()?;
        if probe.sound_only {
            probe.drop_text_tracks();
        }
        let probe = Arc::new(probe);
        self.store_probe_cache(url, headers, live, scope, probe.clone())
            .await;
        Some(probe)
    }

    #[cfg(test)]
    pub(super) async fn probe(
        &self,
        url: &str,
        headers: &str,
        permits: Option<Arc<InputPermits>>,
    ) -> Option<Probe> {
        self.probe_source(url, headers, permits, false).await
    }

    async fn probe_source(
        &self,
        url: &str,
        headers: &str,
        permits: Option<Arc<InputPermits>>,
        sample_original_audio: bool,
    ) -> Option<Probe> {
        let mut unparsable = false;
        for attempt in 0..2 {
            let attempt_started = Instant::now();
            match self
                .probe_attempt(url, headers, permits.clone(), false, sample_original_audio)
                .await
            {
                Ok(probe) => return Some(probe),
                Err(category) => {
                    tracing::warn!(
                        ?category,
                        attempt,
                        probe_ms = attempt_started.elapsed().as_millis() as u64,
                        "Source probe failed"
                    );
                    unparsable |= matches!(
                        category,
                        ProbeFailure::InvalidJson | ProbeFailure::OversizedOutput
                    );
                    if attempt == 1 || !category.retryable() {
                        break;
                    }
                    // Caller-owned playback/provider permits remain held during this delay.
                    sleep(Duration::from_millis(1500)).await;
                }
            }
        }
        if !unparsable {
            return None;
        }
        // Unreadable metadata is usually a noisy or oversized response rather
        // than a dead source. Ask again for the smallest sufficient field set
        // instead of refusing something the server can still deliver.
        match self.probe_attempt(url, headers, permits, true, sample_original_audio).await {
            Ok(probe) => {
                tracing::info!("Reduced source probe succeeded");
                Some(probe)
            }
            Err(category) => {
                tracing::warn!(?category, "Reduced source probe failed");
                None
            }
        }
    }

    pub(super) async fn probe_attempt(
        &self,
        url: &str,
        headers: &str,
        permits: Option<Arc<InputPermits>>,
        reduced: bool,
        sample_original_audio: bool,
    ) -> Result<Probe, ProbeFailure> {
        let frame_sample = if sample_original_audio {
            Some(ORIGINAL_AUDIO_FRAME_SAMPLE)
        } else {
            hls_path(url).then_some(HLS_FRAME_SAMPLE)
        };
        let authenticated_hls = needs_hls_sanitizer(url, headers);
        if authenticated_hls {
            // Credentials belong to the HTTP transport, never FFmpeg's global
            // header block (which may otherwise follow cross-origin children).
            let sanitizer =
                sanitize::HlsSanitizer::start(url, &sanitize::header_map(headers), permits.clone())
                    .await
                    .map_err(|_| ProbeFailure::Protocol)?;
            let mut probe = self
                .probe_command(url, headers, permits, reduced, Some(&sanitizer), Some(HLS_FRAME_SAMPLE))
                .await?;
            // Readers must use the same normalizer, even without an image prefix.
            probe.disguised_hls = true;
            return Ok(probe);
        }
        let mut direct = self
            .probe_command(url, headers, permits.clone(), reduced, None, frame_sample)
            .await;
        // Ordinary HLS uses a single process for metadata and a bounded keyframe
        // sample. Extensionless HLS is discovered from actual demuxer metadata.
        if frame_sample.is_none() && direct.as_ref().is_ok_and(hls_field_order_missing) {
            direct = self
                .probe_command(url, headers, permits.clone(), reduced, None, Some(HLS_FRAME_SAMPLE))
                .await;
        }
        if !disguise_signal(&direct) {
            return direct;
        }
        // Refused segment names (FFmpeg 7.1+) and image-typefound segments
        // are read again through a loopback sanitizer that strips the
        // disguise. It lives only for this probe; readers start their own.
        let Ok(sanitizer) =
            sanitize::HlsSanitizer::start(url, &sanitize::header_map(headers), permits.clone())
                .await
        else {
            tracing::debug!("Disguised HLS sanitizer could not prepare the source");
            return direct;
        };
        match self
            .probe_command(url, headers, permits, reduced, Some(&sanitizer), Some(HLS_FRAME_SAMPLE))
            .await
        {
            Ok(mut probe) if !probe.image_only_hls() => {
                probe.disguised_hls = true;
                tracing::info!("Disguised HLS source probed through the sanitizer");
                Ok(probe)
            }
            Ok(_) => direct,
            Err(failure) => match direct {
                Ok(probe) => Ok(probe),
                Err(_) => Err(failure),
            },
        }
    }

    async fn probe_command(
        &self,
        url: &str,
        headers: &str,
        permits: Option<Arc<InputPermits>>,
        reduced: bool,
        sanitizer: Option<&sanitize::HlsSanitizer>,
        frame_sample: Option<&str>,
    ) -> Result<Probe, ProbeFailure> {
        if frame_sample.is_none() && !reduced && sanitizer.is_none() {
            match self
                .probe_command_with_bounds(
                    url,
                    headers,
                    permits.clone(),
                    false,
                    None,
                    None,
                    "1500000",
                    "1500000",
                )
                .await
            {
                Ok(probe) if fast_probe_complete(&probe) => return Ok(probe),
                Ok(_) => {
                    tracing::debug!(
                        "Fast VOD probe missing stream facts; retrying with standard probe bounds"
                    );
                }
                Err(ProbeFailure::Exit) => {
                    tracing::debug!(
                        "Fast VOD probe exited without stream facts; retrying with standard probe bounds"
                    );
                }
                Err(other) => return Err(other),
            }
        }
        self.probe_command_with_bounds(
            url,
            headers,
            permits,
            reduced,
            sanitizer,
            frame_sample,
            "5000000",
            "5000000",
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn probe_command_with_bounds(
        &self,
        url: &str,
        headers: &str,
        permits: Option<Arc<InputPermits>>,
        reduced: bool,
        sanitizer: Option<&sanitize::HlsSanitizer>,
        frame_sample: Option<&str>,
        analyze_duration: &str,
        probe_size: &str,
    ) -> Result<Probe, ProbeFailure> {
        let mut cmd = Command::new(&self.config.ffprobe);
        cmd.kill_on_drop(true)
            .stdin(Stdio::null())
            .stderr(Stdio::piped());
        cmd.args(["-v", "error"]);
        let input = source_input(&mut cmd, url, headers, sanitizer, Reconnect::Live);
        // The reduced form keeps every field the delivery decision needs, including
        // SDR/HDR transfer evidence, while shrinking a response that failed to parse.
        let entries = if reduced {
            "format=duration,format_name,start_time,bit_rate,size:stream=index,codec_type,codec_name,codec_tag,start_time,bit_rate,width,height,pix_fmt,channels,avg_frame_rate,color_transfer:stream_tags=BPS,BPS-eng:stream_disposition=attached_pic:stream_side_data=side_data_type,dv_profile,dv_bl_signal_compatibility_id"
        } else {
            FULL_PROBE_ENTRIES
        };
        let entries = if let Some(interval) = frame_sample {
            cmd.args([
                "-threads",
                "1",
                "-skip_frame",
                "nokey",
                "-read_intervals",
                interval,
                "-show_frames",
            ]);
            format!(
                "{entries}:frame=stream_index,interlaced_frame,top_field_first:frame_tags=:frame_side_data="
            )
        } else {
            entries.to_owned()
        };
        cmd.args([
            "-analyzeduration",
            analyze_duration,
            "-probesize",
            probe_size,
            "-show_entries",
            &entries,
            "-of",
            "json",
            "-i",
            &input,
        ]);
        cmd.stdout(Stdio::piped());
        let child = cmd.spawn().map_err(|_| ProbeFailure::Spawn)?;
        let upstream = self.upstreams.open(url, "probe");
        let mut owned = ProbeChild {
            child: Some(child),
            permits,
            cleanup_tasks: self.cleanup_tasks.clone(),
            upstream: Some(upstream),
        };
        let child = owned.child.as_mut().ok_or(ProbeFailure::Spawn)?;
        let stdout = child.stdout.take().ok_or(ProbeFailure::OutputRead)?;
        let stderr = child.stderr.take().ok_or(ProbeFailure::OutputRead)?;
        let result = timeout(Duration::from_secs(10), async {
            // Read both pipes concurrently. A limit violation short-circuits all readers
            // and kills the child rather than draining attacker-controlled output forever.
            tokio::try_join!(
                async {
                    probe_output(stdout, PROBE_STDOUT_LIMIT).await.map_err(
                        |failure| match failure {
                            ProbeFailure::Oversized => ProbeFailure::OversizedOutput,
                            other => other,
                        },
                    )
                },
                probe_output(stderr, PROBE_STDERR_LIMIT),
                async { child.wait().await.map_err(|_| ProbeFailure::Exit) },
            )
        })
        .await;
        owned.reap().await;
        let (bytes, stderr, status) = result.map_err(|_| ProbeFailure::Timeout)??;
        if !status.success() {
            // Failed ffprobe commonly emits an empty JSON object (or no stdout).
            // Malformed output is not evidence of a transient upstream input failure.
            if bytes.iter().any(|b| !b.is_ascii_whitespace()) {
                serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes)
                    .map_err(|_| ProbeFailure::InvalidJson)?;
            }
            // The capability never survives into anything a caller could log.
            let stderr = match sanitizer {
                Some(sanitizer) => sanitizer
                    .redact(&String::from_utf8_lossy(&stderr))
                    .into_bytes(),
                None => stderr,
            };
            return Err(probe_failure(&stderr));
        }
        decoded_field_order(&bytes)
    }
}

#[cfg(test)]
mod frame_evidence_tests {
    use super::*;

    #[test]
    fn hls_frame_evidence_prevents_interlaced_h264_copy_without_losing_other_tracks() {
        let probe = decoded_field_order(br#"{"streams":[{"index":4,"codec_type":"video","codec_name":"h264"},{"index":9,"codec_type":"audio","codec_name":"aac"}],"format":{"format_name":"hls"},"frames":[{"stream_index":9},{"stream_index":4,"interlaced_frame":1,"top_field_first":1}]}"#).unwrap();
        assert!(probe.interlaced());
        assert_eq!(probe.streams.len(), 2);
    }

    #[test]
    fn progressive_frame_evidence_does_not_erase_known_interlaced_metadata() {
        let probe = decoded_field_order(br#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","field_order":"tt"}],"frames":[{"stream_index":0,"interlaced_frame":0}]}"#).unwrap();
        assert!(probe.interlaced());
        let probe = decoded_field_order(br#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264"}],"frames":[{"stream_index":0,"interlaced_frame":0}]}"#).unwrap();
        assert_eq!(
            probe.video().unwrap().field_order.as_deref(),
            Some("progressive")
        );
    }
}
