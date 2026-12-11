use super::*;

/// Formats a WebCodecs client can demux itself, mapped to their file extension.
pub(super) fn direct_file_extension(format: &str) -> Option<&'static str> {
    // Exactly the WebCodecs demuxer's (mediabunny's) format set: ISOBMFF/QTFF,
    // Matroska/WebM, MPEG-TS, Ogg, ADTS, FLAC, WAVE and MP3. FLV, AVI, ASF and
    // plain MPEG are deliberately absent: this client cannot demux them, so
    // serving those files wholesale fails late with a confusing
    // unsupported-format error after several fallback restarts. A missing entry
    // is not a decode failure, only a lost direct path to managed delivery.
    for (name, extension) in [
        ("mp4", "mp4"),
        ("mov", "mov"),
        ("m4v", "m4v"),
        ("matroska", "mkv"),
        ("webm", "webm"),
        ("mpegts", "ts"),
        ("ogg", "ogg"),
        ("adts", "aac"),
        ("flac", "flac"),
        ("wav", "wav"),
        ("mp3", "mp3"),
    ] {
        if format.split(',').any(|f| f == name) {
            return Some(extension);
        }
    }
    None
}

/// ffprobe's codec name against the codec identifiers a WebCodecs client reports.
pub(super) fn declared_codec(declared: &[String], codec: Option<&str>) -> bool {
    let Some(codec) = codec else {
        return false;
    };
    declared.iter().any(|name| {
        let normalized = name.trim().to_ascii_lowercase();
        let normalized = normalized.as_str();
        match normalized {
            "avc" | "h264" => codec == "h264",
            "hevc" | "h265" => codec == "hevc",
            "aac" | "mp4a" => codec == "aac",
            "dts" => codec == "dts",
            other => codec == other || codec.starts_with(other),
        }
    })
}

/// The original file may be served when the client reads the container and every
/// codec in it, and the picture is one this path can hand over unmodified.
/// The original-container path for a WebCodecs client. This client demuxes the
/// file itself and its decoders handle HDR and wide-gamut sources, so unlike the
/// native envelope it is not restricted by transfer characteristics or primaries.
/// Interlacing is still excluded because the demuxer feeds a progressive decoder.
fn direct_file_format(
    probe: &Probe,
    caps: &Capabilities,
    audio: Option<&ProbeStream>,
) -> Option<&'static str> {
    if caps.direct_files != Some(true)
        || probe.streams.iter().filter(|s| s.is_video()).count() != 1
        || probe.interlaced()
    {
        return None;
    }
    let video = probe.video().ok()?;
    let extension = direct_file_extension(probe.format.get("format_name")?.as_str()?)?;
    let width = caps.max_width;
    let height = caps.max_height;
    let fits =
        |value: Option<u32>, limit: u32| value.is_some_and(|v| v >= 2 && v <= limit && v % 2 == 0);
    if !fits(video.width, width) || !fits(video.height, height) {
        return None;
    }
    let video_codecs = caps.direct_video_codecs.as_deref().unwrap_or_default();
    if !declared_codec(video_codecs, video.codec_name.as_deref()) {
        return None;
    }
    let audio_codecs = caps.direct_audio_codecs.as_deref().unwrap_or_default();
    if audio.is_some_and(|stream| !declared_codec(audio_codecs, stream.codec_name.as_deref())) {
        return None;
    }
    Some(extension)
}

pub(super) fn direct_format(
    probe: &Probe,
    caps: &Capabilities,
    audio: Option<&ProbeStream>,
    selection: &TrackSelection,
) -> Option<&'static str> {
    // Chosen or preferred embedded subtitles need the managed WebVTT rendition:
    // NativeMp4 hands over the untouched file and would silently drop an active
    // embedded `mov_text` track.
    if selection.required_audio_index.is_some()
        || selection.subtitle_track_index.is_some()
        || probe.preferred_subtitle_index(selection).is_some()
    {
        return None;
    }
    // A WebCodecs client reads the original container itself, so it is not bound
    // by the native envelope's single-audio-stream or AAC-only rules.
    if let Some(extension) = direct_file_format(probe, caps, audio) {
        return Some(extension);
    }
    let first_audio = probe
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("audio"));
    let audio_count = probe
        .streams
        .iter()
        .filter(|s| s.codec_type.as_deref() == Some("audio"))
        .count();
    let multi_audio_blocked = audio_count > 1
        && !(selection.audio_track_index.is_none()
            && audio.is_some_and(|selected| {
                first_audio.is_some_and(|first| {
                    std::ptr::eq(first, selected)
                        || first.index.is_some() && first.index == selected.index
                }) && !selected.disposition.as_ref().is_some_and(|d| {
                    d.comment == 1 || d.hearing_impaired == 1 || d.visual_impaired == 1
                })
            }));
    let hls_audio_ok = probe.compatible_audio_stream(audio);
    let mp4_multichannel_aac_ok = caps.direct_mp4 == Some(true)
        && (caps.aac
            || caps
                .direct_audio_codecs
                .as_deref()
                .is_some_and(|list| declared_codec(list, Some("aac"))))
        && audio.is_some_and(|stream| {
            stream.codec_name.as_deref() == Some("aac")
                && matches!(stream.profile.as_deref(), Some("LC") | None)
                && stream.channels.is_some_and(|channels| match caps.receiver {
                    // Receivers (Roku) only guarantee stereo AAC in NativeMp4;
                    // multichannel must route through managed audio downmix.
                    Some(_) => (1..=2).contains(&channels),
                    None => (1..=6).contains(&channels),
                })
        });
    let mp4_audio_ok = hls_audio_ok
        || mp4_multichannel_aac_ok
        || caps.receiver.as_ref().is_some_and(|receiver| {
            probe.receiver_audio(
                audio,
                caps.direct_audio_codecs.as_deref().unwrap_or_default(),
                receiver,
            )
        });
    if multi_audio_blocked
        || probe.streams.iter().filter(|s| s.is_video()).count() != 1
        || (!hls_audio_ok && !mp4_audio_ok)
    {
        return None;
    }
    if let (Some(audio), Some(language)) = (audio, selection.preferred_audio_language.as_deref()) {
        // A known different language still remains manually playable, but do not
        // advertise a preferred-language native match without track evidence.
        if audio.language().is_some_and(|actual| {
            normalize_audio_language(&actual) != normalize_audio_language(language)
        }) {
            return None;
        }
    }
    let video = probe.video().ok()?;
    let (h264_limit, hevc_limit) = match &caps.receiver {
        Some(receiver) => (
            receiver.video_limit("h264", caps.max_width, caps.max_height),
            receiver.video_limit("hevc", caps.max_width, caps.max_height),
        ),
        None => (
            Some(types::VideoLimit {
                max_width: caps.max_width,
                max_height: caps.max_height,
                max_level: Some(H264_BASELINE_COPY_LEVEL),
                ten_bit: false,
                hdr10: false,
                hlg: false,
                dolby_vision: false,
            }),
            Some(types::VideoLimit {
                max_width: caps.max_width,
                max_height: caps.max_height,
                max_level: None,
                ten_bit: false,
                hdr10: false,
                hlg: false,
                dolby_vision: false,
            }),
        ),
    };
    let h264 = h264_limit.is_some_and(|limit| {
        let max_level = limit
            .max_level
            .unwrap_or(H264_COPY_LEVEL)
            .min(H264_COPY_LEVEL);
        probe.compatible_video(limit.max_width, limit.max_height, max_level)
    });
    let hevc = hevc_limit.is_some_and(|limit| {
        let max_level = limit.max_level.unwrap_or(150).min(150);
        caps.hevc
            && caps.hevc_sdr
            && video.codec_name.as_deref() == Some("hevc")
            && video.profile.as_deref() == Some("Main")
            && video.pix_fmt.as_deref() == Some("yuv420p")
            && video.level.is_some_and(|l| l > 0 && l <= max_level)
            && video
                .width
                .is_some_and(|w| w >= 2 && w <= limit.max_width && w % 2 == 0)
            && video
                .height
                .is_some_and(|h| h >= 2 && h <= limit.max_height && h % 2 == 0)
            && conservative_frame_rate(video.avg_frame_rate.as_deref())
            && conservative_frame_rate(video.r_frame_rate.as_deref())
            && !probe.interlaced()
            && matches!(probe.hdr_kind(), Ok(HdrKind::Sdr))
    });
    let receiver_mp4 = caps.receiver.as_ref().is_some_and(|receiver| {
        probe.receiver_video(
            receiver,
            caps.direct_video_codecs.as_deref().unwrap_or_default(),
            caps.max_width,
            caps.max_height,
        )
    });
    if !h264 && !hevc && !receiver_mp4 {
        return None;
    }
    let format = probe.format.get("format_name")?.as_str()?;
    if format.split(',').any(|f| f == "hls") {
        (hls_audio_ok
            && caps.direct_hls.unwrap_or(true)
            && (h264 || (hevc && caps.receiver.is_none())))
        .then_some("hls")
    } else if format.split(',').any(|f| f == "mp4") {
        (mp4_audio_ok && caps.direct_mp4.unwrap_or(true)).then_some("mp4")
    } else if format.split(',').any(|f| f == "mov") {
        // QuickTime-only containers are not NativeMp4; a client that declared
        // `mp4` support does not also imply `mov`. Managed HLS remuxes them.
        None
    } else {
        None
    }
}
