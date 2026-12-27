use super::*;

#[derive(Clone, Deserialize)]
pub(super) struct Probe {
    pub(super) streams: Vec<ProbeStream>,
    #[serde(default)]
    pub(super) format: serde_json::Value,
    /// The source needs the loopback HLS normalizer for refused segment names,
    /// image disguises or protected headers that must stay out of FFmpeg.
    /// Every later reader starts its own sanitizer; the probe never carries
    /// one, because probe copies outlive the reader that needed it.
    #[serde(skip)]
    pub(super) disguised_hls: bool,
    #[serde(skip)]
    pub(super) sound_only: bool,
}
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct ProbeSideData {
    pub(super) side_data_type: Option<String>,
    pub(super) dv_profile: Option<u8>,
    pub(super) dv_bl_signal_compatibility_id: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HdrKind {
    Sdr,
    Hdr10,
    Hlg,
    DolbyVisionOnly,
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct ProbeStream {
    pub(super) index: Option<u32>,
    pub(super) disposition: Option<ProbeDisposition>,
    #[serde(default)]
    pub(super) tags: HashMap<String, String>,
    pub(super) codec_type: Option<String>,
    pub(super) codec_name: Option<String>,
    pub(super) codec_tag: Option<String>,
    pub(super) start_time: Option<String>,
    pub(super) duration: Option<String>,
    #[serde(skip)]
    pub(super) audio_frame_decoded: bool,
    #[serde(default)]
    pub(super) bit_rate: serde_json::Value,
    pub(super) width: Option<u32>,
    pub(super) height: Option<u32>,
    pub(super) pix_fmt: Option<String>,
    pub(super) sample_aspect_ratio: Option<String>,
    pub(super) profile: Option<String>,
    #[serde(default, deserialize_with = "probe_level")]
    pub(super) level: Option<u32>,
    pub(super) channels: Option<u32>,
    pub(super) sample_rate: Option<String>,
    pub(super) avg_frame_rate: Option<String>,
    pub(super) r_frame_rate: Option<String>,
    pub(super) color_transfer: Option<String>,
    pub(super) field_order: Option<String>,
    #[serde(default)]
    pub(super) side_data_list: Vec<ProbeSideData>,
}
/// ffprobe prints `level` as a signed integer and uses -99 for "unknown", which
/// every embedded cover picture reports. Reading it as unsigned failed the whole
/// probe for any file with cover art; the reduced retry then lacked profile and
/// level, so copyable video was re-encoded after two full source inspections.
fn probe_level<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<u32>, D::Error> {
    Ok(Option::<i64>::deserialize(value)?.and_then(|level| u32::try_from(level).ok()))
}

/// The highest H.264 level this engine passes through. Modern browser H.264
/// decoders cover level 5.1, and the envelope's dimension, frame-rate, profile,
/// pix-fmt, interlace and SDR gates bound the actual decode load, so a level
/// tag alone never forces a re-encode of otherwise compatible video.
pub(super) const H264_COPY_LEVEL: u32 = 51;

pub(super) const H264_BASELINE_COPY_LEVEL: u32 = 41;

pub(super) fn conservative_frame_rate(rate: Option<&str>) -> bool {
    frame_rate_within(rate, 60)
}
pub(super) fn frame_rate_within(rate: Option<&str>, maximum: u32) -> bool {
    let Some((numerator, denominator)) = rate.and_then(|r| r.split_once('/')) else {
        return false;
    };
    if ![numerator, denominator]
        .iter()
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    let (Ok(numerator), Ok(denominator)) = (numerator.parse::<u64>(), denominator.parse::<u64>())
    else {
        return false;
    };
    numerator > 0
        && denominator > 0
        && u128::from(numerator) <= u128::from(denominator) * u128::from(maximum)
}

impl ProbeStream {
    /// A real video track: ffprobe also lists embedded cover art (MKV
    /// attachments, MP4 `covr`) as video, flagged as an attached picture.
    pub(super) fn is_video(&self) -> bool {
        self.codec_type.as_deref() == Some("video")
            && !self
                .disposition
                .as_ref()
                .is_some_and(|disposition| disposition.attached_pic == 1)
    }
    pub(super) fn text_subtitle(&self) -> bool {
        self.codec_type.as_deref() == Some("subtitle")
            && matches!(
                self.codec_name.as_deref(),
                Some("subrip" | "ass" | "ssa" | "webvtt" | "mov_text" | "text")
            )
    }
    pub(super) fn selectable(&self) -> bool {
        if self.codec_type.as_deref() == Some("subtitle") {
            self.text_subtitle()
        } else {
            self.codec_type.as_deref() == Some("audio")
        }
    }
    pub(super) fn language(&self) -> Option<String> {
        self.tags
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("language"))
            .map(|(_, v)| v.trim().to_ascii_lowercase())
            .filter(|v| {
                (2..=3).contains(&v.len())
                    && v.bytes().all(|b| b.is_ascii_alphabetic())
                    && v != "und"
                    && v != "zxx"
                    && v != "mul"
            })
    }
    pub(super) fn title_tag(&self) -> Option<&str> {
        self.tags
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("title"))
            .map(|(_, value)| value.as_str())
    }
    pub(super) fn signs_only(&self) -> bool {
        self.disposition.as_ref().is_some_and(|d| d.forced == 1)
            || self.title_tag().is_some_and(signs_only_name)
    }
    fn is_default(&self) -> bool {
        self.disposition.as_ref().is_some_and(|d| d.default == 1)
    }
    pub(super) fn language_status(&self) -> &'static str {
        match self.language().as_deref() {
            Some("en" | "eng") => "tagged_english",
            Some(_) => "tagged_non_english",
            None => "unknown",
        }
    }
}

pub(super) fn signs_only_name(name: &str) -> bool {
    let name = name.to_lowercase();
    let words: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let has = |set: &[&str]| words.iter().any(|word| set.contains(word));
    let chars: Vec<char> = name.chars().collect();
    let s_and_s = chars.windows(3).enumerate().any(|(at, window)| {
        window == ['s', '&', 's']
            && (at == 0 || !chars[at - 1].is_alphanumeric())
            && chars.get(at + 3).is_none_or(|next| !next.is_alphanumeric())
    });
    (s_and_s || has(&["sign", "signs", "song", "songs", "forced"]))
        && !has(&["full", "dialogue", "dialog"])
}

pub(super) fn normalize_audio_language(language: &str) -> &str {
    let language = language.split('-').next().unwrap_or(language);
    match language {
        "en" | "eng" => "eng",
        "ja" | "jpn" => "jpn",
        "es" | "spa" => "spa",
        "it" | "ita" => "ita",
        "fr" | "fra" | "fre" => "fra",
        "de" | "deu" | "ger" => "deu",
        "pt" | "por" => "por",
        "ko" | "kor" => "kor",
        "zh" | "zho" | "chi" => "zho",
        "hi" | "hin" => "hin",
        "ar" | "ara" => "ara",
        _ => language,
    }
}

impl Probe {
    pub(super) fn tracks(&self, kind: &str) -> Vec<MediaTrack> {
        self.streams
            .iter()
            .filter(|s| s.codec_type.as_deref() == Some(kind))
            .filter_map(|s| s.index.filter(|i| *i <= 65535).map(|index| (s, index)))
            .take(32)
            .map(|(s, input_index)| MediaTrack {
                input_index,
                codec: s
                    .codec_name
                    .as_ref()
                    .filter(|c| {
                        c.len() <= 32 && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    })
                    .cloned(),
                language: s.language(),
                language_status: s.language_status().into(),
                title: format!("{kind} track {input_index}"),
                channels: s
                    .channels
                    .filter(|channels| kind == "audio" && (1..=64).contains(channels)),
                disposition: s.disposition.as_ref().map(ProbeDisposition::public),
                selected: false,
                supported: s.selectable(),
                selectable: s.selectable(),
            })
            .collect()
    }
    pub(super) fn titled_tracks(
        &self,
        kind: &str,
        url: &str,
        headers: &HashMap<String, String>,
    ) -> Vec<MediaTrack> {
        let mut tracks = self.tracks(kind);
        for track in &mut tracks {
            if let Some(title) = self
                .streams
                .iter()
                .find(|s| s.index == Some(track.input_index))
                .and_then(ProbeStream::title_tag)
            {
                let title = crate::source_display_text(title, 128, url, headers);
                if !title.is_empty() {
                    track.title = title;
                }
            }
        }
        tracks
    }
    pub(super) fn select_subtitle(
        &self,
        index: Option<u32>,
    ) -> Result<Option<&ProbeStream>, String> {
        let Some(index) = index else {
            return Ok(None);
        };
        let stream = self
            .streams
            .iter()
            .filter(|s| s.codec_type.as_deref() == Some("subtitle"))
            .filter(|s| s.index.is_some_and(|i| i <= 65535))
            .take(32)
            .find(|s| s.index == Some(index))
            .ok_or("Requested input subtitle track is unavailable")?;
        if !stream.text_subtitle() {
            return Err(
                "Requested subtitle track uses an unsupported bitmap or non-text codec".into(),
            );
        }
        Ok(Some(stream))
    }
    pub(super) fn preferred_subtitle_index(
        &self,
        selection: &TrackSelection,
        audio: Option<&ProbeStream>,
    ) -> Option<u32> {
        let language = normalize_audio_language(selection.preferred_subtitle_language.as_deref()?);
        let dub_signs = selection.subtitle_mode == Some(SubtitleMode::Foreign) && {
            let audio_language = audio.and_then(ProbeStream::language)?;
            let preferred_audio = selection
                .preferred_audio_language
                .as_deref()
                .unwrap_or("en");
            normalize_audio_language(&audio_language) == normalize_audio_language(preferred_audio)
        };
        self.streams
            .iter()
            .filter(|s| s.codec_type.as_deref() == Some("subtitle"))
            .filter(|s| s.index.is_some_and(|i| i <= 65535))
            .take(32)
            .filter(|s| s.text_subtitle() && s.signs_only() == dub_signs)
            .filter(|s| {
                s.language()
                    .is_some_and(|actual| normalize_audio_language(&actual) == language)
            })
            .min_by_key(|s| (!s.is_default(), s.index))
            .and_then(|s| s.index)
    }
    pub(super) fn select_audio(
        &self,
        selection: &TrackSelection,
    ) -> Result<Option<&ProbeStream>, String> {
        let audio = self
            .streams
            .iter()
            .filter(|stream| stream.codec_type.as_deref() == Some("audio"));
        let indexed = |stream: &&ProbeStream| stream.index.is_some_and(|index| index <= 65535);
        if let Some(index) = selection.audio_track_index {
            return audio
                .filter(indexed)
                .take(32)
                .find(|stream| stream.index == Some(index))
                .map(Some)
                .ok_or_else(|| "Requested input audio track is unavailable".into());
        }
        if let Some(index) = selection.required_audio_index {
            // Count every input audio stream before checking whether it is usable.
            // Filtering first would shift the provider's ordinal to another language.
            return audio
                .take(32)
                .nth(index as usize)
                .filter(indexed)
                .map(Some)
                .ok_or_else(|| "Required source audio track is unavailable".into());
        }
        if let Some(language) = selection.audio_language.as_deref() {
            let language = normalize_audio_language(language);
            let chosen = audio
                .take(32)
                .filter(|stream| {
                    stream
                        .language()
                        .is_some_and(|actual| normalize_audio_language(&actual) == language)
                })
                .min_by_key(|stream| {
                    let d = stream.disposition.as_ref();
                    (
                        d.is_some_and(|d| {
                            d.comment == 1 || d.visual_impaired == 1 || d.hearing_impaired == 1
                        }),
                        !d.is_some_and(|d| d.default == 1),
                        stream.index,
                    )
                });
            return chosen.filter(indexed).map(Some).ok_or_else(|| {
                "Preferred audio language is unavailable; choose a source or audio track".into()
            });
        }
        let selected = audio.take(32).min_by_key(|stream| {
            let disposition = stream.disposition.as_ref();
            let alternate = disposition.is_some_and(|value| {
                value.comment == 1 || value.visual_impaired == 1 || value.hearing_impaired == 1
            });
            (
                alternate,
                !stream.language().is_some_and(|actual| {
                    normalize_audio_language(&actual)
                        == normalize_audio_language(
                            selection
                                .preferred_audio_language
                                .as_deref()
                                .unwrap_or("en"),
                        )
                }),
                !disposition.is_some_and(|value| value.default == 1),
                stream.index.unwrap_or(u32::MAX),
            )
        });
        if selected.is_some_and(|stream| !indexed(&stream)) {
            return Err("Source audio track could not be inspected safely".into());
        }
        Ok(selected)
    }
    /// An HLS source whose every stream is a still-image codec and which has
    /// no audio: a segment with an image disguise prefix that FFmpeg
    /// typefound as the image instead of the media behind it.
    pub(super) fn image_only_hls(&self) -> bool {
        self.playlist()
            && !self.streams.is_empty()
            && self.streams.iter().all(|stream| {
                stream.codec_type.as_deref() == Some("video")
                    && matches!(
                        stream.codec_name.as_deref(),
                        Some("mjpeg" | "png" | "apng" | "gif" | "bmp" | "webp")
                    )
            })
    }
    pub(super) fn video(&self) -> Result<&ProbeStream, String> {
        self.streams
            .iter()
            .find(|s| s.is_video())
            .ok_or_else(|| "Source has no supported video stream".to_owned())
    }
    pub(super) fn picture(&self) -> Result<Option<&ProbeStream>, String> {
        if self.sound_only {
            return Ok(None);
        }
        self.video().map(Some)
    }
    pub(super) fn interlaced(&self) -> bool {
        self.video().is_ok_and(|video| {
            matches!(
                video.field_order.as_deref(),
                Some("tt" | "bb" | "tb" | "bt")
            )
        })
    }
    /// MPEG-2/VC-1 can report field order only on decoded frames. Avoid a second
    /// network probe: let FFmpeg's conditional deinterlacer inspect those flags
    /// when an encode is already required. Explicit progressive metadata wins.
    pub(super) fn frame_interlace_detection_needed(&self) -> bool {
        self.video().is_ok_and(|video| {
            matches!(video.codec_name.as_deref(), Some("mpeg2video" | "vc1"))
                && matches!(video.field_order.as_deref(), None | Some("unknown"))
        })
    }
    pub(super) fn ensure_supported(&self) -> Result<(), String> {
        self.hdr_transfer().map(|_| ())
    }
    /// PQ or HLG transfer characteristics mean HDR no matter how complete the
    /// colour tagging is: tone-mapping handles missing primaries or matrix.
    /// Mislabeled encodes are common (bt2020 primaries or mastering-display
    /// side data on an SDR transfer), so partial HDR/wide-gamut evidence
    /// without PQ/HLG reads as SDR instead of refusing a playable source.
    /// Dolby Vision and other dynamic-HDR metadata decode as their base layer:
    /// FFmpeg drops the RPU and the transfer characteristics alone decide, so
    /// no metadata refuses playback.
    pub(super) fn hdr_transfer(&self) -> Result<Option<&str>, String> {
        Ok(self
            .picture()?
            .and_then(|video| video.color_transfer.as_deref())
            .filter(|transfer| matches!(*transfer, "smpte2084" | "arib-std-b67")))
    }
    pub(super) fn hdr_kind(&self) -> Result<HdrKind, String> {
        let Some(video) = self.picture()? else {
            return Ok(HdrKind::Sdr);
        };
        let dovi = video.side_data_list.iter().find(|item| {
            item.side_data_type
                .as_deref()
                .is_some_and(|kind| kind.eq_ignore_ascii_case("DOVI configuration record"))
        });
        if dovi.is_some_and(|item| item.dv_profile == Some(5)) {
            return Ok(HdrKind::DolbyVisionOnly);
        }
        if video.color_transfer.as_deref() == Some("smpte2084")
            || dovi.is_some_and(|item| item.dv_bl_signal_compatibility_id == Some(1))
        {
            return Ok(HdrKind::Hdr10);
        }
        if video.color_transfer.as_deref() == Some("arib-std-b67")
            || dovi.is_some_and(|item| item.dv_bl_signal_compatibility_id == Some(4))
        {
            return Ok(HdrKind::Hlg);
        }
        Ok(HdrKind::Sdr)
    }
    pub(super) fn dolby_vision_profile(&self) -> Option<u8> {
        self.video()
            .ok()?
            .side_data_list
            .iter()
            .find(|item| {
                item.side_data_type
                    .as_deref()
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("DOVI configuration record"))
            })?
            .dv_profile
    }
    pub(super) fn duration(&self) -> Option<f64> {
        let v = &self.format["duration"];
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            .filter(|d| d.is_finite() && *d > 0.0 && *d <= 604800.0)
    }
    pub(super) fn start_time(&self) -> f64 {
        self.format["start_time"]
            .as_str()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
    }
    pub(super) fn playlist(&self) -> bool {
        self.format["format_name"]
            .as_str()
            .is_some_and(|names| names.split(',').any(|name| name == "hls"))
    }
    /// Prefer the selected video rate. Matroska often reports it as a BPS
    /// tag instead of bit_rate; container facts provide a conservative fallback.
    pub(super) fn video_bit_rate(&self) -> Option<u64> {
        let positive = |value: &serde_json::Value| {
            value.as_u64()
                .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
                .filter(|rate| *rate > 0)
        };
        let video = self.video().ok()?;
        std::iter::once(positive(&video.bit_rate))
            .chain(video.tags.iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case("bps") || key.to_ascii_lowercase().starts_with("bps-"))
                .map(|(_, value)| value.trim().parse::<u64>().ok().filter(|rate| *rate > 0)))
            .flatten()
            .max()
            .or_else(|| positive(&self.format["bit_rate"]))
            .or_else(|| {
                let size = positive(&self.format["size"])?;
                let duration = self.duration()?;
                Some((size as f64 * 8.0 / duration).ceil().min(u64::MAX as f64) as u64)
            })
    }
    #[cfg(test)]
    pub(super) fn compatible(&self, width: u32, height: u32) -> bool {
        self.compatible_audio(
            width,
            height,
            self.streams
                .iter()
                .find(|s| s.codec_type.as_deref() == Some("audio")),
        )
    }
    #[cfg(test)]
    pub(super) fn compatible_audio(
        &self,
        width: u32,
        height: u32,
        audio: Option<&ProbeStream>,
    ) -> bool {
        self.compatible_video(width, height, H264_COPY_LEVEL) && self.compatible_audio_stream(audio)
    }
    pub(super) fn compatible_video(&self, width: u32, height: u32, max_h264_level: u32) -> bool {
        if self.interlaced() || !matches!(self.hdr_kind(), Ok(HdrKind::Sdr)) {
            return false;
        }
        let Ok(video) = self.video() else {
            return false;
        };
        let level_ok = match video.level {
            Some(level) if level > 0 => level <= max_h264_level,
            _ => {
                video.width.is_some_and(|w| w <= 1920) && video.height.is_some_and(|h| h <= 1080)
            }
        };
        video.codec_name.as_deref() == Some("h264")
            && video.pix_fmt.as_deref() == Some("yuv420p")
            && matches!(
                video.profile.as_deref(),
                Some("Constrained Baseline" | "Baseline" | "Main" | "High")
            )
            && level_ok
            && conservative_frame_rate(video.avg_frame_rate.as_deref())
            && conservative_frame_rate(video.r_frame_rate.as_deref())
            && video
                .width
                .is_some_and(|w| w >= 2 && w <= width && w % 2 == 0)
            && video
                .height
                .is_some_and(|h| h >= 2 && h <= height && h % 2 == 0)
    }
    pub(super) fn receiver_h264(&self, receiver: &Receiver, width: u32, height: u32) -> bool {
        let Some(limit) = receiver.video_limit("h264", width, height) else {
            return false;
        };
        let max_level = limit
            .max_level
            .unwrap_or(H264_BASELINE_COPY_LEVEL)
            .min(H264_COPY_LEVEL);
        self.compatible_video(limit.max_width, limit.max_height, max_level)
    }
    pub(super) fn h264_copy_allowed(&self, caps: &Capabilities, width: u32, height: u32) -> bool {
        match &caps.receiver {
            Some(receiver) => {
                (!caps.requires_verified_receiver_video()
                    || self.video().is_ok_and(|video| video.level.is_some_and(|level| level > 0)))
                    && self.receiver_h264(receiver, width, height)
            }
            None => self.compatible_video(width, height, H264_COPY_LEVEL),
        }
    }
    pub(super) fn receiver_video(
        &self,
        receiver: &Receiver,
        declared: &[String],
        width: u32,
        height: u32,
    ) -> bool {
        let (Ok(video), Ok(hdr_kind)) = (self.video(), self.hdr_kind()) else {
            return false;
        };
        let Some(codec) = video.codec_name.as_deref() else {
            return false;
        };
        let Some(limit) = receiver.video_limit(codec, width, height) else {
            return false;
        };
        if receiver.demuxed_audio {
            if matches!(codec, "vp9" | "av1") {
                return false;
            }
            if self.dolby_vision_profile() == Some(7) {
                return false;
            }
        }
        let hdr_ok = match hdr_kind {
            HdrKind::Sdr => true,
            HdrKind::Hdr10 => limit.hdr10 || limit.dolby_vision,
            HdrKind::Hlg => limit.hlg,
            HdrKind::DolbyVisionOnly => limit.dolby_vision,
        };
        let level_ok = match video.level {
            Some(level) if level > 0 => limit.max_level.is_none_or(|max_level| level <= max_level),
            _ if receiver.hls_ts_only && limit.max_level.is_some() => false,
            _ if codec == "hevc" => {
                video.width.is_some_and(|w| w <= 1920)
                    && video.height.is_some_and(|h| h <= 1080)
            }
            _ => limit
                .max_level
                .is_none_or(|max_level| video.level.is_some_and(|l| l > 0 && l <= max_level)),
        };
        let ten_bit = video.pix_fmt.as_deref() == Some("yuv420p10le");
        let profile = match codec {
            "hevc" => matches!(video.profile.as_deref(), Some("Main" | "Main 10")),
            "vp9" => matches!(video.profile.as_deref(), Some("Profile 0" | "Profile 2")),
            "av1" => video.profile.as_deref() == Some("Main"),
            _ => false,
        };
        profile
            && !self.interlaced()
            && hdr_ok
            && level_ok
            && (video.pix_fmt.as_deref() == Some("yuv420p") || ten_bit && limit.ten_bit)
            && direct_gate::declared_codec(declared, Some(codec))
            && conservative_frame_rate(video.avg_frame_rate.as_deref())
            && conservative_frame_rate(video.r_frame_rate.as_deref())
            && video
                .width
                .is_some_and(|w| w >= 2 && w <= limit.max_width && w % 2 == 0)
            && video
                .height
                .is_some_and(|h| h >= 2 && h <= limit.max_height && h % 2 == 0)
    }
    pub(super) fn receiver_audio(
        &self,
        audio: Option<&ProbeStream>,
        declared: &[String],
        receiver: &Receiver,
    ) -> bool {
        audio.is_some_and(|stream| {
            let channels = match stream.codec_name.as_deref() {
                Some("ac3") => 6,
                Some("eac3") => receiver.eac3_channels.unwrap_or(6).clamp(1, 8),
                _ => return false,
            };
            direct_gate::declared_codec(declared, stream.codec_name.as_deref())
                && stream
                    .channels
                    .is_some_and(|count| count > 0 && count <= channels)
        })
    }
    pub(super) fn compatible_audio_stream(&self, audio: Option<&ProbeStream>) -> bool {
        audio.is_none_or(|stream| {
            stream.codec_name.as_deref() == Some("aac")
                && stream.profile.as_deref() == Some("LC")
                && stream
                    .channels
                    .is_some_and(|channels| channels > 0 && channels <= 2)
        })
    }
    pub(super) fn audio_policy_allows_copy(
        &self,
        audio: Option<&ProbeStream>,
        caps: &Capabilities,
    ) -> bool {
        !caps.stereo_aac
            || self.compatible_audio_stream(audio)
                && audio.is_none_or(|stream| {
                    matches!(stream.sample_rate.as_deref(), Some("32000" | "44100" | "48000"))
                })
    }

    pub(super) fn audio_ends_before(&self, audio: &ProbeStream, position: f64) -> bool {
        let parse_time =
            |seconds: Option<&str>| seconds?.parse::<f64>().ok().filter(|n| n.is_finite());
        let Some(duration) = parse_time(audio.duration.as_deref()).filter(|n| *n > 0.0) else {
            return false;
        };
        let audio_start = parse_time(audio.start_time.as_deref()).unwrap_or(0.0);
        let origin = parse_time(self.format["start_time"].as_str()).unwrap_or(0.0);
        position + origin >= audio_start + duration
    }
}
