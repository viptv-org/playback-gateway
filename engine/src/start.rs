use super::*;

/// Unpaced, a copied hour of sound fills the output directory between two throttle checks.
const SOUND_ONLY_READ_RATE: &str = "20";

pub(super) fn direct_play_allowed(caps: &Capabilities, env_value: Option<&str>) -> bool {
    let explicit_native_mp4 = caps.direct_mp4 == Some(true) && caps.direct_hls == Some(false);
    caps.direct_play && (explicit_native_mp4 || env_value != Some("0"))
}

fn cpu_filter_threads() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(2)
        .clamp(2, 6)
}

pub(super) fn copied_hls_flags(
    live: bool,
    independent_segments: bool,
    fmp4_hls: bool,
) -> &'static str {
    if independent_segments || fmp4_hls {
        if live {
            "delete_segments+temp_file+independent_segments"
        } else {
            "temp_file+independent_segments"
        }
    } else if live {
        "delete_segments+temp_file"
    } else {
        "temp_file+split_by_time"
    }
}

pub(super) fn copied_segmentation(
    independent_segments: bool,
    live: bool,
    fmp4_hls: bool,
) -> &'static str {
    if independent_segments || live || fmp4_hls {
        "keyframes"
    } else {
        "split"
    }
}

pub(super) fn vaapi_video_args(gop: &str, force_key_frames: &str) -> Vec<String> {
    gpu_video_args(gop, force_key_frames, "h264_vaapi", "VBR")
}

pub(super) fn vulkan_video_args(gop: &str, force_key_frames: &str) -> Vec<String> {
    gpu_video_args(gop, force_key_frames, "h264_vulkan", "vbr")
}

fn gpu_video_args(gop: &str, force_key_frames: &str, encoder: &str, rate: &str) -> Vec<String> {
    [
        "-c:v",
        encoder,
        "-profile:v",
        "main",
        "-level:v",
        "4",
        "-rc_mode",
        rate,
        "-b:v",
        "4000k",
        "-maxrate",
        "5000k",
        "-bufsize",
        "10000k",
        "-bf",
        "0",
        "-fpsmax",
        "30",
        "-g",
        gop,
        "-sc_threshold",
        "0",
        "-force_key_frames",
        force_key_frames,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

pub(super) fn qsv_video_args(gop: &str, force_key_frames: &str, preset: &str) -> Vec<String> {
    [
        "-c:v",
        "h264_qsv",
        "-preset",
        preset,
        "-profile:v",
        "main",
        "-level:v",
        "4.0",
        "-b:v",
        "4000k",
        "-maxrate",
        "5000k",
        "-bufsize",
        "10000k",
        "-look_ahead",
        "0",
        "-async_depth",
        "4",
        "-bf",
        "0",
        "-fpsmax",
        "30",
        "-g",
        gop,
        "-forced_idr",
        "1",
        "-sc_threshold",
        "0",
        "-force_key_frames",
        force_key_frames,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

impl PlaybackManager {
    #[allow(clippy::too_many_arguments)]
    pub async fn start_with_selection(
        &self,
        url: String,
        headers: HashMap<String, String>,
        position: f64,
        capabilities: Option<Capabilities>,
        force: bool,
        live: bool,
        provider_permit: Option<OwnedSemaphorePermit>,
        selection: TrackSelection,
    ) -> Result<PlaybackResponse, String> {
        self.prepare_with_selection(
            url,
            headers,
            position,
            capabilities,
            force,
            live,
            provider_permit,
            selection,
        )
        .await?
        .start()
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn prepare_with_selection(
        &self,
        url: String,
        headers: HashMap<String, String>,
        position: f64,
        capabilities: Option<Capabilities>,
        force: bool,
        live: bool,
        provider_permit: Option<OwnedSemaphorePermit>,
        selection: TrackSelection,
    ) -> Result<PreparedPlayback<'_>, String> {
        self.prepare_with_scope(
            url,
            headers,
            position,
            capabilities,
            force,
            live,
            provider_permit,
            selection,
            None,
        )
        .await
    }

    /// Scope is caller-authorized opaque namespace text, never product identity.
    /// URL, credential headers and egress route additionally bind the ingest.
    #[allow(clippy::too_many_arguments)]
    pub async fn prepare_shared_with_selection(
        &self,
        url: String,
        headers: HashMap<String, String>,
        position: f64,
        capabilities: Option<Capabilities>,
        force: bool,
        live: bool,
        selection: TrackSelection,
        scope: String,
    ) -> Result<PreparedPlayback<'_>, String> {
        self.prepare_with_scope(
            url,
            headers,
            position,
            capabilities,
            force,
            live,
            None,
            selection,
            Some(scope),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn prepare_with_scope(
        &self,
        url: String,
        headers: HashMap<String, String>,
        position: f64,
        capabilities: Option<Capabilities>,
        force: bool,
        live: bool,
        provider_permit: Option<OwnedSemaphorePermit>,
        selection: TrackSelection,
        scope: Option<String>,
    ) -> Result<PreparedPlayback<'_>, String> {
        let reason = selection.conversion_reason.as_deref();
        if reason.is_some_and(|value| {
            !matches!(
                value,
                "container" | "video-codec" | "audio-codec" | "rendering" | "performance"
            )
        }) {
            return Err("Invalid media conversion reason".into());
        }
        let force_video = force && reason != Some("audio-codec");
        let force_audio = reason == Some("audio-codec") || force && reason.is_none();
        if selection
            .audio_track_index
            .is_some_and(|index| index > 65535)
            || selection
                .required_audio_index
                .is_some_and(|index| index > 65535)
        {
            return Err("Requested input audio track index is out of range".into());
        }
        if selection
            .subtitle_track_index
            .is_some_and(|index| index > 65535)
        {
            return Err("Requested input subtitle track index is out of range".into());
        }
        if live && position != 0.0 {
            return Err("Live playback does not support offset seeking".into());
        }
        let _lifecycle = self.lifecycle.read().await;
        if self.slots.is_closed() {
            return Err("Playback is shutting down".into());
        }
        // Never propagate parser/provider/subprocess errors: they may contain credentials.
        let validated = crate::validate_url(&url).map_err(|_| "Invalid playback URL".to_owned())?;
        if !matches!(validated.scheme(), "http" | "https")
            || !validated.username().is_empty()
            || validated.password().is_some()
            || validated.fragment().is_some()
        {
            return Err("Invalid playback URL".into());
        }
        if !position.is_finite() || !(0.0..=604800.0).contains(&position) {
            return Err("Invalid playback position".into());
        }
        let header_block = header_block(&headers)?;
        let caps = capabilities.unwrap_or_default();
        let receiver_hls_ts = caps.receiver_hls_ts();
        let audio_only = (caps.stereo_aac || receiver_hls_ts) && reason == Some("audio-codec");
        let receiver_audio_only = audio_only && caps.receiver.is_some();
        if receiver_hls_ts
            && caps.receiver.as_ref().is_some_and(|receiver| receiver.demuxed_audio)
        {
            return Err("MPEG-TS HLS cannot use demuxed fMP4 audio renditions".into());
        }
        if caps.browser.as_ref().is_some_and(|b| !b.valid()) {
            return Err("Invalid browser capability report".into());
        }
        if !force_audio
            && !force_video
            && !caps.stereo_aac
            && !receiver_hls_ts
            && scope.is_none()
            && caps.direct_play
            && caps.browser.as_ref().is_some_and(|b| b.inspect_original)
            && std::env::var("PLAYBACK_BROWSER_PREPARATION").as_deref() == Ok("1")
            && selection.audio_track_index.is_none()
            && selection.required_audio_index.is_none()
            && selection.subtitle_track_index.is_none()
        {
            let permit = self
                .preparation_slots
                .clone()
                .try_acquire_owned()
                .map_err(|_| MSG_PLAYBACK_CAPACITY.to_owned())?;
            let permits = Arc::new(InputPermits {
                _playback: permit.into(),
                _provider: provider_permit,
            });
            let started = Instant::now();
            let direct = direct::Direct::prepare_with(
                validated.clone(),
                &headers,
                "auto",
                Some(permits.clone()),
                live,
            )
            .await?;
            let format = direct.format.clone();
            let id = Uuid::new_v4().to_string();
            let capability = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
            let filename = if format == "hls" {
                "index.m3u8"
            } else {
                "source.bin"
            };
            let response = PlaybackResponse {
                id: id.clone(),
                url: format!("/media/{id}/{capability}/{filename}"),
                format,
                mode: "direct".into(),
                video_mode: "copy".into(),
                audio_mode: "copy".into(),
                position,
                live,
                duration: 0.0,
                audio_tracks: Vec::new(),
                subtitle_tracks: Vec::new(),
                selected_audio: None,
                selected_subtitle: None,
                subtitles_supported: false,
            };
            return Ok(PreparedPlayback::new(None, async move {
                let _lifecycle = _lifecycle;
                permits.admit_output(&self.slots)?;
                self.sessions.lock().await.insert(
                    id,
                    Session {
                        caption_track: None,
                        ingest: None,
                        stream: None,
                        _source_probe: None,
                        sanitizer: None,
                        direct: Some(direct),
                        capability,
                        dir: PathBuf::new(),
                        child: None,
                        diagnostics: None,
                        touched: Instant::now(),
                        stable_target_duration: false,
                        target_duration: None,
                        audio_target_duration: None,
                        fmp4_hls: false,
                        vtt_target_duration: None,
                        supervised_live: false,
                        throttle: Throttle::default(),
                        permits,
                        cleanup_tasks: self.cleanup_tasks.clone(),
                        upstream: None,
                        source_end: None,
                    },
                );
                tracing::info!(
                    connection_ms = started.elapsed().as_millis() as u64,
                    mode = "client-inspection",
                    "Original media prepared without ffprobe"
                );
                Ok(response)
            }));
        }
        let (cap_width, cap_height) = dimensions(&caps)?;
        // A scoped progressive request declares the decoders it will use for
        // the original codecs; it never falls back to the managed H264/AAC path.
        let progressive_request = scope.is_some()
            && live
            && caps.direct_files == Some(true)
            && caps.direct_hls == Some(false);
        if progressive_request && (caps.stereo_aac || force_audio || force_video) {
            return Err("Progressive delivery cannot apply a conversion policy".into());
        }
        if !progressive_request && (!caps.h264 || !caps.aac) {
            return Err("H264 and AAC playback support is required".into());
        }
        let permit = self
            .preparation_slots
            .clone()
            .try_acquire_owned()
            // Distinct from a provider-connection limit: this is the server's own
            // session budget (PLAYBACK_MAX_SESSIONS), which needs the viewer to stop
            // something rather than to retry. It is reported as 503, not 429.
            .map_err(|_| MSG_PLAYBACK_CAPACITY.to_owned())?;
        let permits = Arc::new(InputPermits {
            _playback: permit.into(),
            _provider: provider_permit,
        });
        self.initialize().await?;
        let probe_started = Instant::now();
        let sample_original_audio = caps.stereo_aac
            && caps.direct_play
            && caps.direct_mp4 == Some(true)
            && !live
            && !force_audio
            && !force_video;
        let (cached_probe, preopened_ingest) = match scope.as_deref().filter(|_| live) {
            Some(scope_name)
                if !progressive_request
                    && caps.direct_hls != Some(false)
                    && selection.subtitle_track_index.is_none()
                    && selection.preferred_subtitle_language.is_none() =>
            {
                match self
                    .prepare_live_ingest(scope_name, validated.as_str(), &header_block)
                    .await?
                {
                    ingest::LiveIngestProbe::Ready(ingest) => {
                        let probe = ingest.probe.clone();
                        (probe, Some(ingest))
                    }
                    ingest::LiveIngestProbe::Fallback => {
                        let probe = self
                            .cached_probe_scoped(
                                validated.as_str(),
                                &header_block,
                                live,
                                Some(permits.clone()),
                                scope.as_deref(),
                                false,
                            )
                            .await
                            .ok_or_else(|| {
                                tracing::warn!(live, "Playback source inspection failed");
                                "Could not inspect source video safely; try another stream"
                                    .to_owned()
                            })?;
                        (probe, None)
                    }
                }
            }
            Some(scope_name) => match self
                .reuse_live_ingest(scope_name, validated.as_str(), &header_block)
                .await?
            {
                Some(ingest) => {
                    let probe = ingest.probe.clone();
                    (probe, Some(ingest))
                }
                None => {
                    let probe = self
                        .cached_probe_scoped(
                            validated.as_str(),
                            &header_block,
                            live,
                            Some(permits.clone()),
                            scope.as_deref(),
                            false,
                        )
                        .await
                        .ok_or_else(|| {
                            tracing::warn!(live, "Playback source inspection failed");
                            "Could not inspect source video safely; try another stream".to_owned()
                        })?;
                    (probe, None)
                }
            },
            None => {
                let probe = self
                    .cached_probe_scoped(
                        validated.as_str(),
                        &header_block,
                        live,
                        Some(permits.clone()),
                        scope.as_deref(),
                        sample_original_audio,
                    )
                    .await
                    .ok_or_else(|| {
                        tracing::warn!(live, "Playback source inspection failed");
                        "Could not inspect source video safely; try another stream".to_owned()
                    })?;
                (probe, None)
            }
        };
        let probe_ms = probe_started.elapsed().as_millis() as u64;
        let probe = cached_probe.for_output();
        let shared_scope = scope.clone().filter(|_| {
            live && caps.direct_hls != Some(false) && ingest::replay_indices(&probe).is_some()
        });
        // The capability envelope gates only the managed/transcode path. Original
        // delivery is decided below from the client's declared decoders, so an
        // HDR, wide-gamut or otherwise unusual source is still playable whenever
        // the client can demux and decode it.
        let selected_input = match probe.select_audio(&selection) {
            Err(error) if receiver_audio_only => return Ok(PreparedPlayback::unsupported(error)),
            result => result?,
        };
        if audio_only && selected_input.is_none() {
            return Ok(PreparedPlayback::unsupported("Source has no audio track to convert"));
        }
        if (caps.stereo_aac || audio_only)
            && !live
            && position > 0.0
            && selected_input.is_some_and(|audio| probe.audio_ends_before(audio, position))
        {
            if audio_only {
                return Ok(PreparedPlayback::unsupported(
                    "Playback position is past the selected audio track",
                ));
            }
            return Err("Playback position is past the selected audio track".into());
        }
        let caption_index = selection
            .subtitle_track_index
            .or_else(|| probe.preferred_subtitle_index(&selection, selected_input));
        let selected_caption = probe.select_subtitle(caption_index)?;
        let mut audio_tracks = probe.titled_tracks("audio", validated.as_str(), &headers);
        let mut subtitle_tracks = probe.titled_tracks("subtitle", validated.as_str(), &headers);
        for track in audio_tracks.iter_mut().chain(subtitle_tracks.iter_mut()) {
            track.selected = selected_input.and_then(|s| s.index) == Some(track.input_index)
                || selected_caption.and_then(|s| s.index) == Some(track.input_index);
        }
        let selected_audio = selected_input.map(|audio| SelectedAudio {
            input_index: audio.index.expect("selection validates stream index"),
            output_index: 0,
            output_audio_ordinal: 0,
            output_stream_index: u32::from(!probe.sound_only),
            language: audio.language(),
            language_status: audio.language_status().into(),
            disposition: audio.disposition.as_ref().map(ProbeDisposition::public),
            title: audio_tracks
                .iter()
                .find(|t| t.selected)
                .map(|t| t.title.clone())
                .unwrap_or_default(),
        });
        let selected_subtitle = selected_caption.map(|caption| SelectedSubtitle {
            input_index: caption.index.expect("selection validates stream index"),
            output_index: 0,
            // HLS captions are a separate single-stream WebVTT rendition.
            output_stream_index: 0,
            language: caption.language(),
            language_status: caption.language_status().into(),
            disposition: caption.disposition.as_ref().map(ProbeDisposition::public),
            title: subtitle_tracks
                .iter()
                .find(|t| t.selected)
                .map(|t| t.title.clone())
                .unwrap_or_default(),
        });
        let cached_probe = if live {
            cached_probe
        } else {
            self.facts_at(position, &cached_probe, validated.as_str(), &header_block, scope.as_deref(), &permits)
                .await?
        };
        let probe = cached_probe.for_output();
        if progressive_request {
            let Some(container) =
                progressive::container(&probe, &caps, selected_input, &selection, live)
            else {
                // No plan: the coordinator reports `unsupported_output`.
                return Ok(PreparedPlayback::new(None, async {
                    Err("Progressive output unsupported".to_owned())
                }));
            };
            let video = probe.video()?;
            let audio_mode = if selected_input.is_some() {
                "copy"
            } else {
                "none"
            };
            let plan = OutputPlan {
                mode: "remux".into(),
                format: container.format().into(),
                video_mode: "copy".into(),
                audio_mode: audio_mode.into(),
                video_codec: video.codec_name.clone().unwrap_or_default(),
                audio_codec: selected_input.and_then(|s| s.codec_name.clone()),
                width: video.width.unwrap_or(0),
                height: video.height.unwrap_or(0),
                audio_track: selected_audio.as_ref().map(|s| s.input_index),
                subtitle_track: None,
                position_micros: 0,
                segmentation: "progressive".into(),
                // One reader per viewer; viewers share the ingest, not the output.
                shareable: false,
                shared_ingest: true,
            };
            let job = progressive::Progressive {
                container,
                scope: scope.expect("progressive requests are scoped"),
                source: validated.to_string(),
                headers: header_block,
                probe: probe.clone(),
                ingest: preopened_ingest,
                permits,
                audio_index: selected_audio.as_ref().map(|s| s.input_index),
                response: PlaybackResponse {
                    id: String::new(),
                    url: String::new(),
                    format: container.format().into(),
                    mode: "remux".into(),
                    video_mode: "copy".into(),
                    audio_mode: audio_mode.into(),
                    position: 0.0,
                    live: true,
                    duration: 0.0,
                    audio_tracks,
                    subtitles_supported: false,
                    subtitle_tracks,
                    selected_audio,
                    selected_subtitle: None,
                },
            };
            return Ok(PreparedPlayback::new(Some(plan), async move {
                let _lifecycle = _lifecycle;
                self.start_progressive(job).await
            }));
        }
        // Original delivery is opt-in, uses inspected tracks, and keeps the
        // provider reservation owned by this session and in-flight reads.
        if shared_scope.is_none()
            && !force_audio
            && !force_video
            && direct_play_allowed(&caps, std::env::var("PLAYBACK_DIRECT_PLAY").ok().as_deref())
        {
            if let Some(format) = direct_format(&probe, &caps, selected_input, &selection) {
                let transport = direct::Direct::prepare_with(
                    validated.clone(),
                    &headers,
                    format,
                    Some(permits.clone()),
                    live,
                )
                .await
                .ok();
                let muxed_fmp4_passthrough = match &transport {
                    Some(transport)
                        if format == "hls"
                            && caps
                                .receiver
                                .as_ref()
                                .is_some_and(|receiver| receiver.demuxed_audio) =>
                    {
                        transport.muxed_fmp4_hls().await
                    }
                    _ => false,
                };
                if let Some(transport) = transport.filter(|_| !muxed_fmp4_passthrough) {
                    let plan = OutputPlan {
                        mode: "direct".into(),
                        format: format.into(),
                        video_mode: "copy".into(),
                        audio_mode: if selected_input.is_some() {
                            "copy"
                        } else {
                            "none"
                        }
                        .into(),
                        video_codec: probe.video()?.codec_name.clone().unwrap_or_default(),
                        audio_codec: selected_input.and_then(|s| s.codec_name.clone()),
                        width: probe.video()?.width.unwrap_or(0),
                        height: probe.video()?.height.unwrap_or(0),
                        audio_track: selected_input.and_then(|s| s.index),
                        subtitle_track: None,
                        position_micros: (position * 1_000_000.0).round() as u64,
                        segmentation: "original".into(),
                        shareable: true,
                        shared_ingest: false,
                    };
                    let id = Uuid::new_v4().to_string();
                    let capability =
                        format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
                    let filename = if format == "hls" {
                        "index.m3u8".to_owned()
                    } else if format == "mp4"
                        && caps.direct_mp4 == Some(true)
                        && caps.direct_hls == Some(false)
                    {
                        // Avoid cacheable `.mp4` path extensions so reverse proxies
                        // / CDNs (e.g. Cloudflare) treat NativeMp4 as DYNAMIC and
                        // forward client Range headers untouched.
                        "source.stream".to_owned()
                    } else {
                        // Original files are served under their own container
                        // name; the client demuxes them itself.
                        format!("source.{format}")
                    };
                    // A native file can only retain one default audio track here;
                    // arbitrary track changes deliberately return to managed HLS.
                    let response = PlaybackResponse {
                        id: id.clone(),
                        url: format!("/media/{id}/{capability}/{filename}"),
                        format: format.into(),
                        mode: "direct".into(),
                        video_mode: "copy".into(),
                        audio_mode: if selected_input.is_some() {
                            "copy"
                        } else {
                            "none"
                        }
                        .into(),
                        position,
                        live,
                        duration: if live {
                            0.0
                        } else {
                            probe.duration().unwrap_or(0.0)
                        },
                        audio_tracks,
                        subtitles_supported: subtitle_tracks.iter().any(|track| track.supported),
                        subtitle_tracks,
                        selected_audio,
                        selected_subtitle: None,
                    };
                    return Ok(PreparedPlayback::new(Some(plan), async move {
                        let _lifecycle = _lifecycle;
                        permits.admit_output(&self.slots)?;
                        self.sessions.lock().await.insert(
                            id,
                            Session {
                                caption_track: None,
                                ingest: None,
                                stream: None,
                                _source_probe: Some(probe.clone()),
                                sanitizer: None,
                                direct: Some(transport),
                                capability,
                                dir: PathBuf::new(),
                                child: None,
                                diagnostics: None,
                                touched: Instant::now(),
                                stable_target_duration: false,
                                target_duration: None,
                                audio_target_duration: None,
                                fmp4_hls: false,
                                vtt_target_duration: None,
                                supervised_live: false,
                                throttle: Throttle::default(),
                                permits,
                                cleanup_tasks: self.cleanup_tasks.clone(),
                                upstream: None,
                                source_end: None,
                            },
                        );
                        tracing::info!(
                            mode = "direct",
                            format,
                            probe_ms,
                            "Playback preparation completed"
                        );
                        Ok(response)
                    }));
                }
                if muxed_fmp4_passthrough {
                    tracing::info!(
                        reason = "muxed_fmp4_demuxed_receiver",
                        "Using managed playback fallback"
                    );
                } else {
                    tracing::info!(
                        reason = "original_transport_unavailable",
                        "Using managed playback fallback"
                    );
                }
            }
        }
        // Managed output re-encodes into the envelope the browser declared, so the
        // inspected source must be inside it. Original delivery above is exempt:
        // there the client's own decoders, not this policy, decide.
        if let Err(error) = probe.ensure_supported() {
            return if receiver_audio_only {
                Ok(PreparedPlayback::unsupported(error))
            } else {
                Err(error)
            };
        }
        let browser_fmp4 = !receiver_hls_ts
            && caps.browser.as_ref().is_some_and(|browser| browser.fmp4);
        let streaming_fmp4 = !caps.direct_play && selected_subtitle.is_none() && browser_fmp4;
        let continuous = streaming_fmp4 && !caps.stereo_aac;
        let video_bit_rate = probe.video_bit_rate();
        let rate_limited = !live && !continuous
            && video_bit_rate.is_some_and(|rate| rate > hls::HLS_VOD_COPY_MAX_BIT_RATE);
        let shared_caption_ingest = live
            && shared_scope.is_some()
            && probe
                .streams
                .iter()
                .any(|stream| stream.codec_type.as_deref() == Some("subtitle"));
        let receiver_fmp4 = caps.receiver.is_some()
            && !receiver_hls_ts
            && !(live && selected_subtitle.is_some())
            && !shared_caption_ingest;
        let declared_video = caps.direct_video_codecs.as_deref().unwrap_or_default();
        let dv_profile = probe.dolby_vision_profile();
        let raw_dv7_blocked = dv_profile == Some(7)
            && caps
                .receiver
                .as_ref()
                .is_some_and(|receiver| receiver.demuxed_audio);
        let receiver_copy = !force_video
            && !rate_limited
            && !raw_dv7_blocked
            && caps
                .receiver
                .as_ref()
                .filter(|_| receiver_fmp4)
                .is_some_and(|receiver| {
                    probe.receiver_video(receiver, declared_video, cap_width, cap_height)
                });
        let h264_copy = probe.h264_copy_allowed(&caps, cap_width, cap_height);
        // The bounded encoders advertise H.264 level 4.0 at up to 30 fps.
        // Keep receiver and high-rate fallback encodes inside that envelope.
        let (width, height) = if let Some(receiver) = &caps.receiver {
            receiver.h264_encode_bounds(cap_width, cap_height)
        } else if rate_limited {
            (cap_width.min(1920), cap_height.min(1080))
        } else {
            (cap_width, cap_height)
        };
        // Encoders never upscale. Normalize excess capability headroom before
        // computing transforms so equivalent output requests share one plan.
        let picture = probe.picture()?;
        let width = width.min(picture.and_then(hls::display_width).unwrap_or(width)) / 2 * 2;
        let height = height.min(picture.and_then(|video| video.height).unwrap_or(height)) / 2 * 2;
        let hdr_kind = probe.hdr_kind()?;
        let hdr_transfer = probe.hdr_transfer()?;
        let hdr = hdr_transfer.is_some();
        let interlaced = probe.interlaced();
        let automatic_deinterlace = probe.frame_interlace_detection_needed();
        let deinterlace_needed = interlaced || automatic_deinterlace;
        let duration = if live { None } else { probe.duration() };
        // Sharing replaces original HLS transport, not the native decoder gate.
        // Preserve previously compatible native HEVC instead of forcing H264.
        let hevc = picture.filter(|video| video.codec_name.as_deref() == Some("hevc"));
        let native_hevc_copy = shared_scope.is_some()
            && hevc.is_some()
            && direct_format(&probe, &caps, selected_input, &selection) == Some("hls");
        let hevc_copy = native_hevc_copy
            || (continuous || live && browser_fmp4)
                && hdr_kind == HdrKind::Sdr
                && !interlaced
                && hevc.is_some_and(|video| {
                    matches!(video.profile.as_deref(), Some("Main" | "Main 10"))
                        && matches!(video.pix_fmt.as_deref(), Some("yuv420p" | "yuv420p10le"))
                        && conservative_frame_rate(video.avg_frame_rate.as_deref())
                        && caps.browser.as_ref().is_some_and(|b| {
                            b.engines.iter().any(|e| {
                                e.codec == "hevc"
                                    && e.evidence != "unknown"
                                    && matches!(e.engine.as_str(), "native" | "mse")
                                    && video.level.is_some_and(|level| {
                                        level > 0 && level <= e.max_level.unwrap_or(150)
                                    })
                                    && e.bit_depth.unwrap_or(8)
                                        >= if video.pix_fmt.as_deref() == Some("yuv420p10le") {
                                            10
                                        } else {
                                            8
                                        }
                                    && compat::frame_rate_within(
                                        video.avg_frame_rate.as_deref(),
                                        e.max_frame_rate.unwrap_or(30),
                                    )
                                    && video.width.zip(e.max_width).is_some_and(|(v, m)| v <= m)
                                    && video.height.zip(e.max_height).is_some_and(|(v, m)| v <= m)
                            })
                        })
                });
        let hevc_copy = hevc_copy || receiver_copy && hevc.is_some();
        let compatible_video = h264_copy || hevc_copy || receiver_copy;
        if audio_only && picture.is_some() && (!compatible_video || rate_limited) {
            return Ok(PreparedPlayback::unsupported(
                "Audio-only conversion requires copyable video at this position",
            ));
        }
        // A disguised HLS source is read through one loopback sanitizer per
        // output job: the seek probe and the job's FFmpeg input share it, and
        // it closes with the session. A shared replay owns its own instead.
        let sanitizer = if shared_scope.is_none() {
            sanitize::for_reader(
                &probe,
                validated.as_str(),
                &header_block,
                Some(permits.clone()),
            )
            .await?
        } else {
            None
        };
        // Copied delivery reports the measured keyframe origin.
        let requested_position = position;
        let seek_origin = if !force_video
            && !rate_limited
            && (streaming_fmp4 || caps.receiver.is_some() || force_audio)
            && compatible_video
        {
            self.copy_seek_position(
                validated.as_str(),
                &header_block,
                requested_position,
                probe.start_time(),
                permits.clone(),
                sanitizer.as_deref(),
            )
            .await
            .filter(|origin| {
                !receiver_hls_ts || requested_position - origin <= f64::from(HLS_COPIED_TARGET_DURATION)
            })
        } else {
            None
        };
        let position = seek_origin.unwrap_or(requested_position);
        let copy_eligible = !force_video && compatible_video && (position == 0.0 || seek_origin.is_some());
        let copy_video = copy_eligible && !rate_limited;
        let encode_video = picture.is_some() && !copy_video;
        if audio_only && encode_video {
            return Ok(PreparedPlayback::unsupported(
                "Audio-only conversion requires copyable video at this position",
            ));
        }
        if encode_video && caps.requires_verified_receiver_video() && caps.h264_encode_bounds().is_none() {
            return Ok(PreparedPlayback::unsupported(
                "Receiver does not support the H.264 encode profile",
            ));
        }
        if encode_video && hdr_kind == HdrKind::DolbyVisionOnly {
            return Err(
                "Dolby Vision Profile 5 requires a Dolby Vision display; select an HDR10 or SDR source"
                    .into(),
            );
        }
        let mut transforms = Vec::new();
        // A GPU tone mapper replaces only the HDR step; deinterlacing stays on the CPU.
        let mut deinterlace = None;
        let mut lut3d_available = false;
        let mut placebo_available = false;
        if !receiver_copy && (deinterlace_needed || hdr) {
            let filters = self.available_filters().await?;
            lut3d_available = filters.contains("lut3d");
            placebo_available = filters.contains("libplacebo");
            if deinterlace_needed {
                let filter = if filters.contains("bwdif") {
                    "bwdif"
                } else if filters.contains("yadif") {
                    "yadif"
                } else {
                    return Err(
                        "Interlaced playback requires the bwdif or yadif FFmpeg filter".into(),
                    );
                };
                let deint = if automatic_deinterlace {
                    "interlaced"
                } else {
                    "all"
                };
                let filter =
                    format!("{filter}=mode=send_frame:parity=auto:deint={deint},setfield=prog");
                transforms.push(filter.clone());
                deinterlace = Some(filter);
            }
            if let Some(video) = picture.filter(|_| hdr) {
                if !["zscale", "tonemap", "sidedata"]
                    .iter()
                    .all(|name| filters.contains(*name))
                {
                    return Err("HDR10/HLG conversion requires FFmpeg zscale, tonemap and sidedata filters; select an SDR source".into());
                }
                transforms.push(hls::hdr_filter_for(video, width, height));
            }
        }
        if let Some(video) = picture.filter(|_| !hdr) {
            transforms.push(hls::scale_filter_for(video, width, height));
        }
        if rate_limited {
            tracing::info!(video_bit_rate, limit = hls::HLS_VOD_COPY_MAX_BIT_RATE,
                "High-rate VOD uses bounded encoding to fit the HLS cache");
        }
        // Copy audio independently at zero offset. After input-side seeking,
        // decoded audio is required to keep MPEGTS/WebVTT on the same clock.
        let copy_audio = !force_audio
            && probe.audio_policy_allows_copy(selected_input, &caps)
            && (position == 0.0 || seek_origin.is_some() || picture.is_none())
            && (probe.compatible_audio_stream(selected_input)
                || receiver_fmp4
                    && caps.receiver.as_ref().is_some_and(|receiver| {
                        probe.receiver_audio(
                            selected_input,
                            caps.direct_audio_codecs.as_deref().unwrap_or_default(),
                            receiver,
                        )
                    }));
        let remux = !encode_video && copy_audio;
        let has_audio = selected_input.is_some();
        let copy_aac_into_mp4 = copy_audio
            && selected_input.is_some_and(|audio| audio.codec_name.as_deref() == Some("aac"));
        let continuous_output = continuous && copy_video;
        let fmp4_hls = !shared_caption_ingest
            && (receiver_fmp4
                || ((!copy_video || hevc_copy || caps.stereo_aac)
                    && selected_subtitle.is_none()
                    && browser_fmp4));
        let demuxed_fmp4_hls = fmp4_hls
            && picture.is_some()
            && has_audio
            && !continuous_output
            && caps
                .receiver
                .as_ref()
                .is_some_and(|receiver| receiver.demuxed_audio);
        let require_audio_packets = caps.stereo_aac && has_audio;
        let independent_segments = caps.browser.is_some() || (receiver_hls_ts && !live);
        let demuxed_audio_meta = picture.filter(|_| demuxed_fmp4_hls).map(|video| {
            let audio_lang = selected_audio
                .as_ref()
                .map(|audio| {
                    if audio.language_status == "tagged_english" {
                        "eng".to_owned()
                    } else {
                        audio
                            .language
                            .as_deref()
                            .filter(|lang| {
                                (2..=3).contains(&lang.len())
                                    && lang.bytes().all(|b| b.is_ascii_lowercase())
                            })
                            .unwrap_or("und")
                            .to_owned()
                    }
                })
                .unwrap_or_else(|| "und".to_owned());
            let channels = if copy_audio {
                selected_input.and_then(|s| s.channels)
            } else {
                Some(2)
            };
            let (out_w, out_h) = if copy_video {
                (video.width, video.height)
            } else {
                (Some(width), Some(height))
            };
            hls::DemuxedAudioMeta {
                language: audio_lang,
                channels,
                width: out_w,
                height: out_h,
                video_codec: hls::rfc6381_video(video, hdr_kind, copy_video),
                video_range: hls::video_range(hdr_kind),
                audio_codec: hls::rfc6381_audio(if copy_audio {
                    selected_input.and_then(|stream| stream.codec_name.as_deref())
                } else {
                    Some("aac")
                }),
            }
        });
        let video_mode = if picture.is_none() {
            "none"
        } else if copy_video {
            "copy"
        } else {
            "encode"
        };
        let plan = OutputPlan {
            mode: if remux { "remux" } else { "transcode" }.into(),
            format: if continuous_output { "fmp4" } else { "hls" }.into(),
            video_mode: video_mode.into(),
            audio_mode: if !has_audio {
                "none"
            } else if copy_audio {
                "copy"
            } else {
                "encode"
            }
            .into(),
            video_codec: if encode_video {
                "h264".into()
            } else {
                picture
                    .and_then(|video| video.codec_name.clone())
                    .unwrap_or_default()
            },
            audio_codec: if !has_audio {
                None
            } else if copy_audio {
                selected_input.and_then(|s| s.codec_name.clone())
            } else {
                Some("aac".into())
            },
            width: if encode_video {
                width
            } else {
                picture.and_then(|video| video.width).unwrap_or(0)
            },
            height: if encode_video {
                height
            } else {
                picture.and_then(|video| video.height).unwrap_or(0)
            },
            audio_track: selected_audio.as_ref().map(|s| s.input_index),
            subtitle_track: selected_subtitle.as_ref().map(|s| s.input_index),
            position_micros: (position * 1_000_000.0).round() as u64,
            segmentation: format!(
                "{}:{}{}",
                if continuous_output {
                    "continuous"
                } else if demuxed_fmp4_hls {
                    "fmp4_demuxed"
                } else if fmp4_hls {
                    "fmp4"
                } else {
                    "mpegts"
                },
                if copy_video {
                    copied_segmentation(independent_segments, live, fmp4_hls)
                } else {
                    "keyframes"
                },
                if require_audio_packets {
                    ":audio_packets"
                } else {
                    ""
                },
            ),
            shareable: !continuous_output,
            shared_ingest: shared_scope.is_some(),
        };
        let hdr_transfer = hdr_transfer.map(str::to_owned);
        let sound_only = probe.sound_only;
        Ok(PreparedPlayback::new(Some(plan), async move {
            let _lifecycle = _lifecycle;
            permits.admit_output(&self.slots)?;
            let hdr_transfer = hdr_transfer.as_deref();
            let id = Uuid::new_v4().to_string();
            let capability = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
            // An absolute output path keeps relative config roots independent of FFmpeg's cwd.
            tokio::fs::create_dir_all(&self.config.root)
                .await
                .map_err(|_| "Media storage unavailable".to_owned())?;
            let root = tokio::fs::canonicalize(&self.config.root)
                .await
                .map_err(|_| "Media storage unavailable".to_owned())?;
            let dir = root.join(&id);
            let min_startup_target = if copy_video {
                HLS_COPIED_TARGET_DURATION
            } else {
                HLS_SEGMENT_SECONDS
            };
            let mut session = Session {
                caption_track: selected_subtitle
                    .as_ref()
                    .map(|subtitle| subtitle.input_index),
                ingest: None,
                stream: None,
                _source_probe: Some(cached_probe.clone()),
                sanitizer: sanitizer.clone(),
                direct: None,
                capability: capability.clone(),
                dir: dir.clone(),
                child: None,
                diagnostics: None,
                touched: Instant::now(),
                stable_target_duration: true,
                target_duration: copy_video.then_some(HLS_COPIED_TARGET_DURATION),
                audio_target_duration: copy_video.then_some(HLS_COPIED_TARGET_DURATION),
                fmp4_hls,
                vtt_target_duration: None,
                supervised_live: false,
                throttle: if live && copy_video {
                    Throttle::copied_live(demuxed_fmp4_hls)
                } else if live {
                    Throttle::default()
                } else if copy_video {
                    Throttle::copied_vod(demuxed_fmp4_hls)
                } else {
                    Throttle::on_demand()
                },
                permits,
                cleanup_tasks: self.cleanup_tasks.clone(),
                upstream: None,
                source_end: (!live).then(|| {
                    source_end::SourceEnd::new(source_end::Source {
                        url: validated.as_str().to_owned(),
                        headers: header_block.clone(),
                        sanitizer: sanitizer.clone(),
                        playlist: probe.playlist(),
                        sound_only,
                        origin: probe.start_time(),
                        position,
                        duration,
                    })
                }),
            };
            tokio::fs::create_dir(&dir)
                .await
                .map_err(|_| "Media storage unavailable".to_owned())?;
            if let Some(scope) = &shared_scope {
                session.ingest = Some(
                    match preopened_ingest.filter(|ingest| ingest.running() && !ingest.stalled()) {
                        Some(ingest) => ingest,
                        None => {
                            self.shared_ingest(
                                scope,
                                validated.as_str(),
                                &header_block,
                                probe.clone(),
                            )
                            .await?
                        }
                    },
                );
            } else if live {
                self.upstreams.settle_probe(validated.as_str()).await;
            }
            let accel = if encode_video {
                self.accel().await
            } else {
                hardware::Accel::default()
            };
            let deinterlace_mode = if interlaced {
                hardware::Deinterlace::Explicit
            } else if automatic_deinterlace {
                hardware::Deinterlace::Automatic
            } else {
                hardware::Deinterlace::None
            };
            let mut pipeline = match probe.picture()? {
                Some(video) => {
                    hardware::plan(copy_video, accel, video, hdr_transfer, deinterlace_mode)
                }
                None => hardware::Pipeline::Copy,
            };
            // The deployed QSV H.264 decoder can attach post-seek PTS to
            // earlier pictures (measured ~0.8 s against software decoding),
            // while AAC remains correctly timed. Keep GPU encoding, but use
            // the accurate software decoder for resumed H.264 transcodes.
            if position > 0.0
                && pipeline == hardware::Pipeline::QsvDecode
                && probe.video()?.codec_name.as_deref() == Some("h264")
            {
                pipeline = hardware::Pipeline::QsvEncode;
            }
            let tone_map = hardware::tone_map(accel.vaapi, hdr_transfer);
            let qsv_placebo = !accel.profile.legacy_uhd630()
                && (accel.qsv.placebo
                    || matches!(accel.profile, hardware::Profile::B50 | hardware::Profile::B50OpenCl));
            let software_lut_enabled =
                hdr && lut3d_available && self.bgra_cache_available().await;
            let use_lut = software_lut_enabled
                || match pipeline {
                    hardware::Pipeline::Vulkan | hardware::Pipeline::VulkanUpload => true,
                    hardware::Pipeline::QsvOpenCl | hardware::Pipeline::QsvDecode => {
                        if qsv_placebo {
                            placebo_available
                        } else if accel.profile.legacy_uhd630() || accel.qsv.bgra_cache {
                            lut3d_available
                        } else {
                            lut3d_available && hdr_transfer == Some("smpte2084")
                        }
                    }
                    _ => false,
                };
            let lut = if let Some(transfer) = hdr_transfer.filter(|_| use_lut) {
                hardware::ensure_mobius_lut(&root, transfer).await
            } else {
                None
            };
            let engine_started = Instant::now();
            loop {
                let mut cmd = Command::new(&self.config.ffmpeg);
                cmd.kill_on_drop(true)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                cmd.args([
                    "-hide_banner",
                    "-loglevel",
                    if continuous_output { "error" } else { "warning" },
                    "-nostdin",
                    "-y",
                ]);
                let shared_captions = session
                    .ingest
                    .as_ref()
                    .is_some_and(|ingest| ingest.captions.is_some());
                if shared_captions {
                    cmd.arg("-copyts");
                }
                if pipeline.vulkan() {
                    let device = self.vaapi_path().expect("validated device");
                    cmd.args(hardware::vulkan_device_args(device));
                    if pipeline == hardware::Pipeline::VulkanUpload {
                        cmd.args(["-threads", "12"]);
                    } else {
                        cmd.args(hardware::VULKAN_DECODE);
                    }
                } else if pipeline.vaapi() {
                    hardware::vaapi_device_args(
                        &mut cmd,
                        self.vaapi_path().expect("validated device"),
                        pipeline == hardware::Pipeline::VaapiDecode,
                    );
                } else if pipeline.accelerated() {
                    let device = self.qsv_device.as_ref().expect("validated device");
                    if pipeline == hardware::Pipeline::QsvOpenCl {
                        cmd.args(hardware::opencl_input(&format!("vaapi=va:{}", device.display())));
                    } else {
                        hardware::device_args(&mut cmd, device);
                        if pipeline == hardware::Pipeline::QsvDecode {
                            cmd.args(["-hwaccel", "qsv", "-hwaccel_output_format", "qsv"]);
                        }
                    }
                    if matches!(pipeline, hardware::Pipeline::QsvDecode | hardware::Pipeline::QsvOpenCl) {
                        // FFmpeg 5.x needs the explicit QSV decoder to keep frames on GPU.
                        let decoder = match probe.video()?.codec_name.as_deref() {
                            Some("hevc") => "hevc_qsv",
                            Some("av1") => "av1_qsv",
                            Some("vp9") => "vp9_qsv",
                            _ => "h264_qsv",
                        };
                        cmd.args(["-c:v", decoder]);
                    }
                }
                let input: std::ffi::OsString = if let Some(ingest) = &session.ingest {
                    contain_media_process(&mut cmd);
                    ingest.input().open(&mut cmd).to_owned()
                } else {
                    source_input(
                        &mut cmd,
                        validated.as_str(),
                        &header_block,
                        session.sanitizer.as_deref(),
                        if live {
                            Reconnect::Live
                        } else {
                            Reconnect::OnDemand
                        },
                    )
                    .into()
                };
                // Input is never paced to realtime. A live input already arrives in
                // realtime, and `-re` only withheld the upstream's initial burst (an
                // HLS source starts three segments behind its edge), which pinned
                // browsers to a one-segment buffer that stuttered on any jitter.
                // Jellyfin's M3U tuners, Threadfin and ErsatzTV read live input the
                // same way. On-demand encoding is paced by its viewer (`Throttle`).
                if position > 0.0 {
                    if copy_video {
                        // Keep copied video and decoded/re-encoded audio (or subtitles)
                        // anchored to the exact same demuxer keyframe. Default
                        // accurate_seek trims decoded audio up to `-ss` while copied
                        // video starts at the earlier cluster keyframe, leaving initial
                        // segments silent and desyncing audio by several seconds. Pass
                        // `requested_position` (the exact target measured by
                        // `copy_seek_position`) so FFmpeg lands on that same keyframe
                        // rather than jumping back an additional cluster.
                        cmd.arg("-noaccurate_seek")
                            .arg("-ss")
                            .arg(format!("{requested_position:.6}"));
                    } else {
                        cmd.arg("-ss").arg(format!("{position:.6}"));
                    }
                }
                if sound_only && !live {
                    cmd.args(["-readrate", SOUND_ONLY_READ_RATE]);
                }
                cmd.arg("-i").arg(input);
                if !sound_only {
                    cmd.args(["-map", "0:V:0"]);
                }
                if shared_captions && !fmp4_hls {
                    cmd.args(["-hls_segment_options", "mpegts_copyts=1"]);
                }
                if let Some(audio) = &selected_audio {
                    let index = match &session.ingest {
                        Some(ingest) => ingest.index(audio.input_index)?,
                        None => audio.input_index,
                    };
                    cmd.arg("-map").arg(format!("0:{index}"));
                }
                if let Some(subtitle) = selected_subtitle.as_ref().filter(|_| !shared_captions) {
                    cmd.arg("-map").arg(format!("0:{}", subtitle.input_index));
                    cmd.args(["-c:s", "webvtt", "-max_interleave_delta", "1000000"]);
                } else {
                    cmd.arg("-sn");
                }
                cmd.args(["-dn", "-map_metadata", "-1", "-map_chapters", "-1"]);
                if let Some(audio) = &selected_audio {
                    let language = normalize_audio_language(audio.language.as_deref().unwrap_or("und"));
                    cmd.arg("-metadata:s:a:0").arg(format!("language={language}"));
                }
                if copy_video {
                    cmd.args(["-c:v", "copy"]);
                    // Dolby Vision Profile 5 fMP4 must use the dvh1 sample entry.
                    if hdr_kind == HdrKind::DolbyVisionOnly && (continuous_output || fmp4_hls) {
                        cmd.args(["-tag:v", "dvh1"]);
                    } else if hevc_copy && (continuous_output || fmp4_hls) {
                        cmd.args(["-tag:v", "hvc1"]);
                    }
                } else if encode_video {
                    let gop = (HLS_SEGMENT_SECONDS * 30).to_string();
                    let force_key_frames = format!(
                "expr:gte(t,if(eq(n_forced,0),0,{HLS_INITIAL_SEGMENT_SECONDS}+(n_forced-1)*{HLS_SEGMENT_SECONDS}))"
            );
                    let filter = match pipeline {
                        hardware::Pipeline::Vulkan | hardware::Pipeline::VulkanUpload => hardware::vulkan_filter(
                            probe.video()?, width, height, lut.as_deref(),
                        ),
                        hardware::Pipeline::QsvOpenCl => hardware::opencl_scale(
                            probe.video()?, width, height,
                        ),
                        hardware::Pipeline::QsvDecode => {
                            if hdr {
                                hardware::qsv_hdr_filter(
                                    probe.video()?,
                                    width,
                                    height,
                                    hdr_transfer,
                                    lut.as_deref(),
                                    accel.qsv,
                                    accel.profile,
                                )
                            } else {
                                hardware::scale(
                                    probe.video()?,
                                    width,
                                    height,
                                    interlaced,
                                    !accel.profile.legacy_uhd630(),
                                )
                            }
                        }
                        hardware::Pipeline::QsvEncode => format!(
                            "{},format=nv12,hwupload=extra_hw_frames=64",
                            transforms.join(",")
                        ),
                        hardware::Pipeline::VaapiDecode | hardware::Pipeline::VaapiEncode => {
                            hardware::vaapi_filter(
                                pipeline,
                                tone_map,
                                probe.video()?,
                                width,
                                height,
                                deinterlace.as_deref(),
                                interlaced && accel.vaapi.deinterlace,
                                &transforms.join(","),
                            )
                        }
                        _ => {
                            if software_lut_enabled {
                                lut.as_deref()
                                    .and_then(|path| {
                                        hardware::software_hdr_lut_filter(
                                            probe.video().ok()?,
                                            width,
                                            height,
                                            deinterlace.as_deref(),
                                            path,
                                        )
                                    })
                                    .unwrap_or_else(|| transforms.join(","))
                            } else {
                                transforms.join(",")
                            }
                        }
                    };
                    let filter = if hdr && pipeline.accelerated() {
                        hardware::hdr_output_filter(filter)
                    } else {
                        filter
                    };
                    if pipeline == hardware::Pipeline::VulkanUpload {
                        cmd.args(["-filter_threads", "1", "-async_depth", "6"]);
                    } else if hdr || deinterlace_needed {
                        cmd.args(["-filter_threads", &cpu_filter_threads().to_string()]);
                    }
                    cmd.arg("-vf").arg(filter);
                    if hdr && !pipeline.accelerated() {
                        cmd.args([
                            "-color_primaries",
                            "bt709",
                            "-color_trc",
                            "bt709",
                            "-colorspace",
                            "bt709",
                            "-color_range",
                            "tv",
                        ]);
                    }
                    if pipeline.vulkan() {
                        cmd.args(vulkan_video_args(&gop, &force_key_frames));
                    } else if pipeline.vaapi() {
                        cmd.args(vaapi_video_args(&gop, &force_key_frames));
                    } else if pipeline.accelerated() {
                        let preset = if accel.profile.legacy_uhd630() {
                            "veryfast"
                        } else {
                            "medium"
                        };
                        cmd.args(qsv_video_args(&gop, &force_key_frames, preset));
                    } else {
                        // No `-tune zerolatency`: ultrafast already disables B-frames,
                        // lookahead and mbtree, so the tune mainly swapped frame threads
                        // for sliced threads. That saves a few frames of encoder delay,
                        // which segmented HLS never sees, and cost throughput (measured
                        // 10% on 4 threads with FFmpeg 5.1, 43% on 20) and efficiency.
                        cmd.args([
                            "-c:v",
                            "libx264",
                            "-preset",
                            "ultrafast",
                            "-profile:v",
                            "main",
                            "-level:v",
                            "4.0",
                            "-pix_fmt",
                            "yuv420p",
                            "-crf",
                            "23",
                            "-maxrate",
                            "5000k",
                            "-bufsize",
                            "10000k",
                            "-fpsmax",
                            "30",
                            "-g",
                            &gop,
                            "-keyint_min",
                            &gop,
                            "-sc_threshold",
                            "0",
                            "-flags",
                            "+cgop",
                            "-x264-params",
                            "open-gop=0",
                            "-forced-idr",
                            "1",
                            "-force_key_frames",
                            &force_key_frames,
                        ]);
                    }
                }
                if has_audio {
                    if copy_audio {
                        cmd.args(["-c:a", "copy"]);
                        if (fmp4_hls || continuous_output) && copy_aac_into_mp4 {
                            // Live MPEG-TS / local replay segments carry ADTS-framed AAC;
                            // FFmpeg's HLS fMP4 muxer requires explicit ADTS->ASC conversion
                            // (and passes already-ASC MP4/MKV AAC through untouched).
                            cmd.args(["-bsf:a", "aac_adtstoasc"]);
                        }
                        if sound_only {
                            cmd.args(["-copypriorss", "0"]);
                        }
                    } else {
                        cmd.args([
                            "-c:a", "aac", "-profile:a", "aac_low", "-b:a", "192k", "-ac", "2", "-ar", "48000",
                        ]);
                    }
                }
                if continuous && copy_video {
                    cmd.args([
                        "-f",
                        "mp4",
                        "-movflags",
                        "frag_keyframe+empty_moov+default_base_moof",
                        "-frag_duration",
                        "2000000",
                    ]);
                    cmd.args(["-progress", "pipe:2", "-stats_period", "0.1"])
                        .arg("pipe:1")
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped());
                    let mut child = cmd
                        .spawn()
                        .map_err(|_| "Playback engine unavailable".to_owned())?;
                    if let Some(ingest) = &session.ingest {
                        ingest.feed(&mut child, std::future::pending());
                    }
                    let output = child.stdout.take().ok_or("Media output unavailable")?;
                    let progress = child.stderr.take().ok_or("Media progress unavailable")?;
                    let viewer = if live {
                        fmp4::Viewer::Live { evict_after: None }
                    } else {
                        fmp4::Viewer::OnDemand
                    };
                    let stream = fmp4::Stream::new(
                        output,
                        progress,
                        position,
                        session.permits.clone(),
                        viewer,
                    );
                    session.child = Some(child);
                    session.upstream = session
                        .ingest
                        .is_none()
                        .then(|| self.upstreams.open(validated.as_str(), "output"));
                    session.stream = Some(stream.clone());
                    session.throttle = if live {
                        Throttle::default()
                    } else {
                        Throttle::on_demand()
                    };
                    stream.ready().await?;
                    let _ = tokio::fs::remove_dir(&dir).await;
                    session.dir = PathBuf::new();
                    self.sessions.lock().await.insert(id.clone(), session);
                    tracing::info!(
                        probe_ms,
                        engine_ready_ms = engine_started.elapsed().as_millis() as u64,
                        video_mode = "copy",
                        "Streaming fragmented MP4 ready"
                    );
                    return Ok(PlaybackResponse {
                        id: id.clone(),
                        url: format!("/media/{id}/{capability}/stream.mp4"),
                        format: "fmp4".into(),
                        mode: if remux { "remux" } else { "transcode" }.into(),
                        video_mode: "copy".into(),
                        audio_mode: if !has_audio {
                            "none"
                        } else if copy_audio {
                            "copy"
                        } else {
                            "encode"
                        }
                        .into(),
                        position,
                        live,
                        duration: duration.unwrap_or(0.0),
                        audio_tracks,
                        subtitle_tracks,
                        selected_audio,
                        selected_subtitle: None,
                        subtitles_supported: false,
                    });
                }
                if demuxed_fmp4_hls {
                    let audio_lang = demuxed_audio_meta
                        .as_ref()
                        .map(|meta| meta.language.as_str())
                        .unwrap_or("und");
                    if let Some(subtitle) = selected_subtitle.as_ref().filter(|_| !shared_captions)
                    {
                        let sub_lang = subtitle.language.as_deref().unwrap_or("und");
                        cmd.arg("-var_stream_map").arg(format!(
                            "a:0,agroup:aud,default:yes,language:{audio_lang},name:audio v:0,agroup:aud,s:0,sgroup:subs,language:{sub_lang},name:index"
                        ));
                    } else {
                        cmd.arg("-var_stream_map").arg(format!(
                            "a:0,agroup:aud,default:yes,language:{audio_lang},name:audio v:0,agroup:aud,name:index"
                        ));
                    }
                } else if let Some(subtitle) =
                    selected_subtitle.as_ref().filter(|_| !shared_captions)
                {
                    let language = subtitle.language.as_deref().unwrap_or("und");
                    let audio_map = if selected_audio.is_some() { "a:0," } else { "" };
                    // Keep AV and WebVTT on the same post-seek timestamp clock. Without
                    // copyts, the nested MPEGTS muxer adds a private offset absent from VTT.
                    if !fmp4_hls {
                        cmd.args(["-hls_segment_options", "mpegts_copyts=1"]);
                    }
                    cmd.arg("-var_stream_map")
                        .arg(format!(
                            "v:0,{audio_map}s:0,sgroup:subs,language:{language}"
                        ));
                }
                let selected_index = selected_audio.as_ref().map(|audio| audio.input_index);
                let initial_segment_seconds = hls::initial_segment_seconds(&probe, selected_index)
                    .max(
                        session
                            .ingest
                            .as_ref()
                            .map(|ingest| ingest.initial_segment_seconds(selected_index))
                            .unwrap_or(HLS_INITIAL_SEGMENT_SECONDS),
                    )
                    .to_string();
                let segment_seconds = HLS_SEGMENT_SECONDS.to_string();
                // Live readers may join anywhere, so live keeps a rolling
                // window. VOD readers start at segment zero: an on-demand
                // producer can finish faster than one throttle tick, and a
                // sliding window would publish a completed playlist with its
                // prefix missing. VOD lists everything it has produced; the
                // throttle bounds how far production runs ahead of the viewer
                // and reclaims watched prefix files itself.
                let list_size = if live {
                    (HLS_WINDOW_SECONDS / HLS_SEGMENT_SECONDS).to_string()
                } else {
                    "0".to_owned()
                };
                let delete_threshold = (HLS_DELETE_GRACE_SECONDS / HLS_SEGMENT_SECONDS).to_string();
                cmd.args([
                    "-max_muxing_queue_size",
                    "1024",
                    "-f",
                    "hls",
                    "-hls_init_time",
                    &initial_segment_seconds,
                ]);
                let hls_flags = if copy_video {
                    copied_hls_flags(live, independent_segments, fmp4_hls)
                } else if live {
                    "delete_segments+temp_file"
                } else {
                    "temp_file"
                };
                if fmp4_hls {
                    cmd.args([
                        "-hls_segment_type",
                        "fmp4",
                        "-hls_fmp4_init_filename",
                        if demuxed_fmp4_hls {
                            "init-%v.mp4"
                        } else {
                            "init.mp4"
                        },
                    ]);
                }
                cmd.args(["-hls_time", &segment_seconds, "-hls_list_size", &list_size]);
                if live {
                    cmd.args(["-hls_delete_threshold", &delete_threshold]);
                }
                cmd.args(["-hls_flags", hls_flags, "-hls_segment_filename"]);
                cmd.arg(dir.join(if demuxed_fmp4_hls {
                    "segment-%v-%09d.m4s"
                } else if fmp4_hls {
                    "segment-%09d.m4s"
                } else {
                    "segment-%09d.ts"
                }))
                .arg(dir.join(if demuxed_fmp4_hls {
                    "%v.m3u8"
                } else {
                    "index.m3u8"
                }));
                let mut output_changes = output_changes::OutputChanges::new(&dir);
                let mut child = cmd
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|_| "Playback engine unavailable".to_owned())?;
                if let Some(ingest) = &session.ingest {
                    ingest.feed(&mut child, std::future::pending());
                }
                session.diagnostics = failure::StderrTail::attach(&mut child);
                session.child = Some(child);
                session.upstream = session
                    .ingest
                    .is_none()
                    .then(|| self.upstreams.open(validated.as_str(), "output"));
                let started_wall_ns = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos() as u64;
                tracing::info!(
                    process_id = session.child.as_ref().and_then(|child| child.id()),
                    output_id = %id,
                    ingest_id = session.ingest.as_ref().and_then(|ingest| ingest.playlist.parent()?.file_name()?.to_str()),
                    started_wall_ns,
                    "Playback producer launched"
                );
                // Publish enough media for the reader's first playlist reload.
                let mut audio_readiness = require_audio_packets.then(hls::AudioReadiness::default);
                let ingest = session.ingest.clone();
                let source_ended = || ingest.as_ref().is_some_and(|ingest| ingest.ended());
                let ready = timeout(
                    Duration::from_secs(if pipeline.accelerated() { 12 } else { 30 }),
                    async {
                        loop {
                            hls::check_cache(&dir, None).await?;
                            if let Some(child) = session.child.as_mut() {
                                if let Ok(Some(status)) = child.try_wait() {
                                    if !status.success() {
                                        let reason = match session.diagnostics.as_mut() {
                                            Some(tail) => tail.reason().await,
                                            None => failure::classify(b""),
                                        };
                                        tracing::warn!(
                                            exit_code = ?status.code(),
                                            exit_meaning = failure::exit_meaning(status.code()),
                                            reason = reason.category,
                                            detail = %reason.detail,
                                            "Playback engine startup failed"
                                        );
                                        return Err(hls::CacheFailure::Other);
                                    }
                                    if source_ended() {
                                        return Err(hls::CacheFailure::Other);
                                    }
                                    if hls::output_ready(
                                        &dir,
                                        selected_subtitle.as_ref(),
                                        demuxed_audio_meta.as_ref(),
                                        shared_captions,
                                        audio_readiness.as_mut(),
                                    )
                                    .await {
                                        break;
                                    }
                                    return Err(hls::CacheFailure::Other);
                                }
                            }
                            if let Some(buffer) =
                                hls::startup_buffer(&dir, live, min_startup_target).await
                            {
                                let audio_buffered = !demuxed_fmp4_hls
                                    || hls::startup_buffer_for(
                                        &dir,
                                        "audio.m3u8",
                                        live,
                                        HLS_SEGMENT_SECONDS,
                                    )
                                    .await
                                    .is_some();
                                let playable = audio_buffered
                                    && hls::output_ready(
                                        &dir,
                                        selected_subtitle.as_ref(),
                                        demuxed_audio_meta.as_ref(),
                                        shared_captions,
                                        audio_readiness.as_mut(),
                                    )
                                    .await;
                                if playable {
                                    let epoch = std::time::UNIX_EPOCH;
                                    let published_wall_ns = buffer.published_at.and_then(|t| t.duration_since(epoch).ok()).map(|d| d.as_nanos() as u64);
                                    let detected_wall_ns = std::time::SystemTime::now().duration_since(epoch).ok().map(|d| d.as_nanos() as u64);
                                    tracing::info!(output_id=%id, published_wall_ns, detected_wall_ns, live, "Playback output detected");
                                    break;
                                }
                            }
                            if session.read_out().await {
                                return Err(hls::CacheFailure::Other);
                            }
                            output_changes.wait().await;
                        }
                        if copy_video {
                            hls::check_copied_hls(&dir, demuxed_fmp4_hls, None).await?;
                        }
                        Ok(())
                    },
                )
                .await
                .unwrap_or(Err(hls::CacheFailure::Other));
                if let Some(audio_readiness) = &audio_readiness {
                    audio_readiness.report(ready.is_ok());
                }
                if ready.is_ok() {
                    break;
                }
                if copy_video && ready == Err(hls::CacheFailure::SegmentLimit) {
                    session.cleanup().await;
                    return Err(MSG_COPIED_HLS_GOP_INCOMPATIBLE.into());
                }
                if source_ended() {
                    session.cleanup().await;
                    return Err("Could not inspect source video safely; try another stream".into());
                }
                if pipeline.vaapi() {
                    // Downgrade VAAPI process-wide: the startup probe passed but
                    // this real stream did not, so no later session pays the
                    // same failing pipeline first.
                    self.note_vaapi_failure();
                }
                if let Some(next) = pipeline.fallback(accel.qsv.encode) {
                    if let Some(mut child) = session.child.take() {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                    }
                    session.diagnostics.take();
                    session.upstream.take();
                    // A failed attempt may have emitted a partial playlist. Never reuse it.
                    tokio::fs::remove_dir_all(&dir)
                        .await
                        .map_err(|_| "Playback cleanup failed")?;
                    tokio::fs::create_dir(&dir)
                        .await
                        .map_err(|_| "Playback storage unavailable")?;
                    tracing::warn!(from = ?pipeline, to = ?next, "Retrying playback pipeline");
                    pipeline = next;
                    continue;
                }
                session.cleanup().await;
                return Err(
                    "Playback could not start; try forced transcoding or another stream".into(),
                );
            }
            let engine_ready_ms = engine_started.elapsed().as_millis() as u64;
            tracing::info!(
                probe_ms,
                engine_ready_ms,
                encoder = pipeline.encoder(),
                pipeline = ?pipeline,
                tone_map = ?if pipeline == hardware::Pipeline::QsvOpenCl {
                    Some(hardware::ToneMap::OpenCl)
                } else if pipeline.vulkan()
                    || (pipeline == hardware::Pipeline::QsvDecode && qsv_placebo && lut.is_some())
                {
                    Some(hardware::ToneMap::Placebo)
                } else if pipeline.vaapi() {
                    tone_map
                } else {
                    (hdr && encode_video).then_some(hardware::ToneMap::Software)
                },
                live,
                video_mode,
                audio_mode = if !has_audio {
                    "none"
                } else if copy_audio {
                    "copy"
                } else {
                    "encode"
                },
                "Playback preparation completed"
            );
            session.touched = Instant::now();
            self.sessions.lock().await.insert(id.clone(), session);
            Ok(PlaybackResponse {
                url: format!(
                    "/media/{id}/{capability}/{}",
                    if selected_subtitle.is_some() || demuxed_fmp4_hls {
                        "master.m3u8"
                    } else {
                        "index.m3u8"
                    }
                ),
                id,
                format: "hls".into(),
                mode: if remux { "remux" } else { "transcode" }.into(),
                video_mode: video_mode.into(),
                audio_mode: if !has_audio {
                    "none"
                } else if copy_audio {
                    "copy"
                } else {
                    "encode"
                }
                .into(),
                position,
                live,
                duration: duration.unwrap_or(0.0),
                audio_tracks,
                subtitles_supported: subtitle_tracks.iter().any(|track| track.supported),
                subtitle_tracks,
                selected_audio,
                selected_subtitle,
            })
        }))
    }
}
