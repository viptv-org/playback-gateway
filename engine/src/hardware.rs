//! Optional GPU acceleration: Intel Quick Sync, and VAAPI (Intel iHD, AMD
//! radeonsi and other Mesa drivers). A real encode probe, not encoder-name
//! presence, establishes access; unsupported inputs retry on CPU under the
//! same reservation.
use super::*;

/// A 1.8 KB HEVC Main 10 HDR10 bitstream: 128x128, two frames, BT.2020/PQ
/// with mastering-display and content-light SEI. FFmpeg 5.1's tonemap_vaapi
/// refuses frames without mastering metadata, so only a real HDR10 frame
/// proves a tone-mapping path. Generated with:
/// `ffmpeg -f lavfi -i "testsrc2=size=128x128:rate=24,format=yuv420p10le,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv" -frames:v 2 -c:v libx265 -preset ultrafast -x265-params "profile=main10:hdr10=1:repeat-headers=1:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,50):max-cll=1000,400:keyint=24:info=0:qp=40" -f hevc hdr10-probe.hevc`
const HDR10_PROBE: &[u8] = include_bytes!("../assets/hdr10-probe.hevc");
const PROBE_H264: &[u8] = include_bytes!("../assets/probe-h264.h264");
const PROBE_HEVC8: &[u8] = include_bytes!("../assets/probe-hevc8.hevc");
const PROBE_VP9_8: &[u8] = include_bytes!("../assets/probe-vp9-8.ivf");
const PROBE_VP9_10: &[u8] = include_bytes!("../assets/probe-vp9-10.ivf");
const PROBE_AV1_8: &[u8] = include_bytes!("../assets/probe-av1-8.ivf");
const PROBE_AV1_10: &[u8] = include_bytes!("../assets/probe-av1-10.ivf");
const PQ_MOBIUS_LUT: &[u8] = include_bytes!("../assets/pq-mobius-33.cube");
const PQ_MOBIUS_LUT_NAME: &str = "pq-mobius-33.cube";

/// Intel VPP HDR10 -> BT.709. The brightness lift before tone mapping is
/// Jellyfin's default (VppTonemappingBrightness = 16): without it the iHD
/// curve renders measurably darker than the software mobius path.
const VPP_TONEMAP: &str = "procamp_vaapi=b=16,tonemap_vaapi=format=nv12:t=bt709:m=bt709:p=bt709";

/// Tag converted frames without encoder color options requesting software format negotiation.
pub(super) fn hdr_output_filter(filter: String) -> String {
    format!("{filter},setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709,sidedata=mode=delete")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pipeline {
    Copy,
    QsvDecode,
    QsvOpenCl,
    Vulkan,
    VulkanUpload,
    QsvEncode,
    /// VAAPI decode, scale (and HDR10 tone mapping) and H.264 encode: decoded
    /// frames never leave the GPU.
    VaapiDecode,
    /// Software decode and CPU filters, then GPU tone mapping (when HDR) and
    /// VAAPI H.264 encode.
    VaapiEncode,
    Software,
}
impl Pipeline {
    pub(super) fn encoder(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Vulkan | Self::VulkanUpload => "h264_vulkan",
            Self::QsvOpenCl | Self::QsvDecode | Self::QsvEncode => "h264_qsv",
            Self::VaapiDecode | Self::VaapiEncode => "h264_vaapi",
            Self::Software => "libx264",
        }
    }
    /// The retry ladder for a failed pipeline. With Quick Sync proven, a
    /// failing VAAPI pipeline moves straight to Quick Sync: hosts where VAAPI
    /// passes its startup probe but fails on real streams (measured on Intel
    /// UHD 630 + iHD) then pay one bounded retry, never the historical
    /// VaapiDecode -> VaapiEncode -> QsvEncode walk with a below-realtime CPU
    /// final rung. Without Quick Sync the historical ladder is kept.
    pub(super) fn fallback(self, qsv_available: bool) -> Option<Self> {
        match self {
            Self::QsvOpenCl => Some(Self::QsvDecode),
            Self::VulkanUpload => Some(Self::Vulkan),
            Self::Vulkan => Some(Self::VaapiEncode),
            Self::QsvDecode => Some(Self::QsvEncode),
            Self::VaapiDecode | Self::VaapiEncode if qsv_available => Some(Self::QsvDecode),
            Self::VaapiDecode => Some(Self::VaapiEncode),
            Self::QsvEncode | Self::VaapiEncode => Some(Self::Software),
            _ => None,
        }
    }
    pub(super) fn accelerated(self) -> bool {
        matches!(
            self,
            Self::Vulkan
                | Self::VulkanUpload
                | Self::QsvOpenCl
                | Self::QsvDecode
                | Self::QsvEncode
                | Self::VaapiDecode
                | Self::VaapiEncode
        )
    }
    pub(super) fn vulkan(self) -> bool {
        matches!(self, Self::Vulkan | Self::VulkanUpload)
    }
    pub(super) fn vaapi(self) -> bool {
        matches!(self, Self::VaapiDecode | Self::VaapiEncode)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct DecodeCaps {
    pub(super) h264: bool,
    pub(super) hevc_8: bool,
    pub(super) hevc_10: bool,
    pub(super) vp9_8: bool,
    pub(super) vp9_10: bool,
    pub(super) av1_8: bool,
    pub(super) av1_10: bool,
}

impl DecodeCaps {
    pub(super) const fn baseline() -> Self {
        Self {
            h264: true,
            hevc_8: true,
            hevc_10: true,
            vp9_8: false,
            vp9_10: false,
            av1_8: false,
            av1_10: false,
        }
    }

    pub(super) const fn extended() -> Self {
        Self {
            h264: true,
            hevc_8: true,
            hevc_10: true,
            vp9_8: true,
            vp9_10: true,
            av1_8: true,
            av1_10: true,
        }
    }

    pub(super) fn supports(self, codec: Option<&str>, pix_fmt: Option<&str>) -> bool {
        match (codec, pix_fmt) {
            (Some("h264"), Some("yuv420p")) => self.h264,
            (Some("hevc"), Some("yuv420p")) => self.hevc_8,
            (Some("hevc"), Some("yuv420p10le")) => self.hevc_10,
            (Some("vp9"), Some("yuv420p")) => self.vp9_8,
            (Some("vp9"), Some("yuv420p10le")) => self.vp9_10,
            (Some("av1"), Some("yuv420p")) => self.av1_8,
            (Some("av1"), Some("yuv420p10le")) => self.av1_10,
            _ => false,
        }
    }

    pub(super) fn summary(self) -> String {
        let mut names = Vec::new();
        for (supported, label) in [
            (self.h264, "h264"),
            (self.hevc_8, "hevc8"),
            (self.hevc_10, "hevc10"),
            (self.vp9_8, "vp9-8"),
            (self.vp9_10, "vp9-10"),
            (self.av1_8, "av1-8"),
            (self.av1_10, "av1-10"),
        ] {
            if supported {
                names.push(label);
            }
        }
        if names.is_empty() {
            "none".into()
        } else {
            names.join(",")
        }
    }
}

/// What the Quick Sync device proved at startup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Qsv {
    pub(super) encode: bool,
    pub(super) decode: DecodeCaps,
    pub(super) opencl: bool,
    pub(super) placebo: bool,
    pub(super) bgra_cache: bool,
    pub(super) deinterlace: bool,
}

impl Qsv {
    #[cfg(test)]
    pub(super) const fn baseline() -> Self {
        Self {
            encode: true,
            decode: DecodeCaps::baseline(),
            opencl: false,
            placebo: false,
            bgra_cache: false,
            deinterlace: false,
        }
    }
}

/// What the VAAPI device proved at startup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Vaapi {
    /// H.264 encoding for every transcode (only on an explicit VAAPI device).
    pub(super) encode: bool,
    pub(super) decode: DecodeCaps,
    /// HDR10 tone mapping on the VPP (Intel iHD; Mesa drivers lack it).
    pub(super) tonemap: bool,
    /// HDR tone mapping on Vulkan through libplacebo, for drivers without VPP
    /// tone mapping such as AMD radeonsi.
    pub(super) placebo: bool,
    /// DRM-derived Vulkan Video HDR HEVC decode + libplacebo + h264_vulkan VBR.
    pub(super) vulkan_hevc: bool,
    /// DRM-derived Vulkan Video HDR AV1 decode + libplacebo + h264_vulkan VBR.
    pub(super) vulkan_av1: bool,
    /// Hardware motion-adaptive deinterlacing via deinterlace_vaapi.
    pub(super) deinterlace: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Profile {
    #[default]
    Generic,
    B50,
    B50OpenCl,
    Uhd630,
    Uhd630Cache,
    Radeon,
    RadeonThroughput,
    VaapiOnly,
}

impl Profile {
    pub(super) fn legacy_uhd630(self) -> bool {
        matches!(self, Self::Uhd630 | Self::Uhd630Cache)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Accel {
    pub(super) qsv: Qsv,
    pub(super) profile: Profile,
    pub(super) vaapi: Vaapi,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Deinterlace {
    None,
    Explicit,
    Automatic,
}

/// How HDR pictures become SDR on a VAAPI pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ToneMap {
    Vpp,
    Placebo,
    OpenCl,
    Software,
}

/// FFmpeg 5.1's tonemap_vaapi converts HDR10 (PQ) only; HLG keeps a CPU or
/// Vulkan tone mapper.
pub(super) fn tone_map(vaapi: Vaapi, hdr: Option<&str>) -> Option<ToneMap> {
    let transfer = hdr?;
    Some(if vaapi.tonemap && transfer == "smpte2084" {
        ToneMap::Vpp
    } else if vaapi.placebo {
        ToneMap::Placebo
    } else {
        ToneMap::Software
    })
}

fn hardware_decodable(
    video: &ProbeStream,
    deinterlace: Deinterlace,
    decode: DecodeCaps,
    hw_deinterlace: bool,
) -> bool {
    let deinterlace_ok = match deinterlace {
        Deinterlace::None => true,
        Deinterlace::Explicit => hw_deinterlace,
        Deinterlace::Automatic => false,
    };
    deinterlace_ok
        && decode.supports(video.codec_name.as_deref(), video.pix_fmt.as_deref())
        && video.width.is_some_and(|w| w > 0 && w <= 4096)
        && video.height.is_some_and(|h| h > 0 && h <= 2304)
        && video
            .sample_aspect_ratio
            .as_deref()
            .is_none_or(|sar| sar == "1:1" || sar == "N/A")
}

/// `hdr` is the source transfer (PQ or HLG) when it needs tone mapping.
pub(super) fn plan(
    copy: bool,
    accel: Accel,
    video: &ProbeStream,
    hdr: Option<&str>,
    deinterlace: Deinterlace,
) -> Pipeline {
    if copy {
        return Pipeline::Copy;
    }
    let vulkan_enabled = accel.vaapi.encode
        && !accel.qsv.encode
        && accel.profile != Profile::VaapiOnly
        && (accel.vaapi.vulkan_hevc
            || accel.vaapi.vulkan_av1
            || matches!(accel.profile, Profile::Radeon | Profile::RadeonThroughput));
    let qsv_decode = if accel.qsv.encode {
        if matches!(accel.profile, Profile::B50 | Profile::B50OpenCl) {
            DecodeCaps::extended()
        } else {
            accel.qsv.decode
        }
    } else {
        DecodeCaps::default()
    };
    let vaapi_decode = if matches!(accel.profile, Profile::Radeon | Profile::RadeonThroughput)
        && accel.vaapi.decode == DecodeCaps::default()
    {
        DecodeCaps::extended()
    } else {
        accel.vaapi.decode
    };
    let qsv_decodable = accel.qsv.encode
        && hardware_decodable(
            video,
            deinterlace,
            qsv_decode,
            hdr.is_none() && accel.qsv.deinterlace && !accel.profile.legacy_uhd630(),
        );
    let qsv_opencl = accel.qsv.encode
        && !accel.profile.legacy_uhd630()
        && (accel.qsv.opencl || accel.profile == Profile::B50OpenCl);
    if qsv_opencl
        && qsv_decodable
        && hdr.is_some()
        && video.pix_fmt.as_deref() == Some("yuv420p10le")
    {
        return Pipeline::QsvOpenCl;
    }
    let vaapi_decodable = hardware_decodable(
        video,
        deinterlace,
        vaapi_decode,
        hdr.is_none() && accel.vaapi.deinterlace,
    );
    let vulkan_hdr_codec = match video.codec_name.as_deref() {
        Some("hevc") => {
            accel.vaapi.vulkan_hevc
                || matches!(accel.profile, Profile::Radeon | Profile::RadeonThroughput)
        }
        Some("av1") => {
            accel.vaapi.vulkan_av1
                || matches!(accel.profile, Profile::Radeon | Profile::RadeonThroughput)
        }
        _ => false,
    };
    let vulkan_decodable = hardware_decodable(video, deinterlace, vaapi_decode, false);
    if vulkan_enabled
        && (accel.vaapi.placebo || accel.vaapi.vulkan_hevc || accel.vaapi.vulkan_av1)
        && vulkan_decodable
        && hdr.is_some()
        && vulkan_hdr_codec
    {
        if accel.profile == Profile::RadeonThroughput && video.codec_name.as_deref() == Some("hevc")
        {
            return Pipeline::VulkanUpload;
        }
        return Pipeline::Vulkan;
    }
    if hdr.is_some() {
        match tone_map(accel.vaapi, hdr) {
            Some(ToneMap::Vpp) if vaapi_decodable && !accel.qsv.encode => {
                return Pipeline::VaapiDecode
            }
            Some(ToneMap::Vpp) if !accel.qsv.encode => return Pipeline::VaapiEncode,
            Some(ToneMap::Placebo) if !accel.qsv.encode && accel.vaapi.encode => {
                return Pipeline::VaapiEncode
            }
            _ => {}
        }
        return if accel.qsv.encode {
            if qsv_decodable {
                Pipeline::QsvDecode
            } else {
                Pipeline::QsvEncode
            }
        } else if accel.vaapi.encode {
            Pipeline::VaapiEncode
        } else {
            Pipeline::Software
        };
    }
    if accel.qsv.encode {
        return if qsv_decodable {
            Pipeline::QsvDecode
        } else {
            Pipeline::QsvEncode
        };
    }
    if accel.vaapi.encode {
        return if vaapi_decodable {
            Pipeline::VaapiDecode
        } else {
            Pipeline::VaapiEncode
        };
    }
    Pipeline::Software
}

pub(super) fn opencl_input(device: &str) -> [&str; 12] {
    [
        "-init_hw_device",
        device,
        "-init_hw_device",
        "qsv=viptv@va",
        "-filter_hw_device",
        "viptv",
        "-hwaccel",
        "qsv",
        "-hwaccel_device",
        "viptv",
        "-hwaccel_output_format",
        "qsv",
    ]
}

pub(super) fn opencl_filter(w: u32, h: u32) -> String {
    format!("vpp_qsv=w={w}:h={h}:format=p010le:scale_mode=low_power,hwmap=derive_device=opencl:mode=read,tonemap_opencl=viptv_lut=1:format=nv12:t=bt709:m=bt709:p=bt709:r=tv,hwmap=derive_device=qsv:mode=write:reverse=1:extra_hw_frames=32,format=qsv")
}

pub(super) async fn opencl_usable(ffmpeg: &std::path::Path, device: &std::path::Path) -> bool {
    if !valid_device(device) {
        return false;
    }
    let init = format!("vaapi=va:{}", device.display());
    let filter = hdr_output_filter(opencl_filter(128, 128));
    let mut args = opencl_input(&init).to_vec();
    args.extend([
        "-abort_on",
        "empty_output",
        "-c:v",
        "hevc_qsv",
        "-f",
        "hevc",
        "-i",
        "pipe:0",
        "-vf",
        &filter,
        "-c:v",
        "h264_qsv",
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
        "-bf",
        "0",
        "-f",
        "null",
        "-",
    ]);
    probe(ffmpeg, &args, Some(HDR10_PROBE)).await
}

async fn qsv_placebo_usable(ffmpeg: &std::path::Path, device: &std::path::Path) -> bool {
    if !valid_device(device) {
        return false;
    }
    let init = format!("qsv=viptv,child_device={}", device.display());
    let filter = hdr_output_filter(
        "vpp_qsv=w=128:h=128:format=p010le:scale_mode=low_power,hwdownload,format=p010le,libplacebo=w=128:h=128:format=nv12:tonemapping=bt.2390:range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709:peak_detect=0,setsar=1,hwupload=extra_hw_frames=32"
            .into(),
    );
    probe(
        ffmpeg,
        &[
            "-init_hw_device",
            &init,
            "-filter_hw_device",
            "viptv",
            "-hwaccel",
            "qsv",
            "-hwaccel_output_format",
            "qsv",
            "-abort_on",
            "empty_output",
            "-c:v",
            "hevc_qsv",
            "-f",
            "hevc",
            "-i",
            "pipe:0",
            "-vf",
            &filter,
            "-c:v",
            "h264_qsv",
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
            "-bf",
            "0",
            "-f",
            "null",
            "-",
        ],
        Some(HDR10_PROBE),
    )
    .await
}

async fn qsv_deinterlace_usable(ffmpeg: &std::path::Path, device: &std::path::Path) -> bool {
    if !valid_device(device) {
        return false;
    }
    let init = format!("qsv=viptv,child_device={}", device.display());
    probe(
        ffmpeg,
        &[
            "-init_hw_device",
            &init,
            "-filter_hw_device",
            "viptv",
            "-hwaccel",
            "qsv",
            "-hwaccel_output_format",
            "qsv",
            "-abort_on",
            "empty_output",
            "-c:v",
            "h264_qsv",
            "-f",
            "h264",
            "-i",
            "pipe:0",
            "-vf",
            "vpp_qsv=deinterlace=2:w=64:h=64:format=nv12",
            "-c:v",
            "h264_qsv",
            "-preset",
            "veryfast",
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
            "-bf",
            "0",
            "-f",
            "null",
            "-",
        ],
        Some(PROBE_H264),
    )
    .await
}

async fn qsv_decode_probe(
    ffmpeg: &std::path::Path,
    device: &std::path::Path,
    decoder: &str,
    demuxer: &str,
    sample: &'static [u8],
) -> bool {
    let init = format!("qsv=viptv,child_device={}", device.display());
    probe(
        ffmpeg,
        &[
            "-init_hw_device",
            &init,
            "-filter_hw_device",
            "viptv",
            "-hwaccel",
            "qsv",
            "-hwaccel_output_format",
            "qsv",
            "-abort_on",
            "empty_output",
            "-c:v",
            decoder,
            "-f",
            demuxer,
            "-i",
            "pipe:0",
            "-vf",
            "vpp_qsv=w=64:h=64:format=nv12",
            "-f",
            "null",
            "-",
        ],
        Some(sample),
    )
    .await
}

async fn qsv_decode_caps(ffmpeg: &std::path::Path, device: &std::path::Path) -> DecodeCaps {
    let (h264, hevc_8, hevc_10, vp9_8, vp9_10, av1_8, av1_10) = tokio::join!(
        qsv_decode_probe(ffmpeg, device, "h264_qsv", "h264", PROBE_H264),
        qsv_decode_probe(ffmpeg, device, "hevc_qsv", "hevc", PROBE_HEVC8),
        qsv_decode_probe(ffmpeg, device, "hevc_qsv", "hevc", HDR10_PROBE),
        qsv_decode_probe(ffmpeg, device, "vp9_qsv", "ivf", PROBE_VP9_8),
        qsv_decode_probe(ffmpeg, device, "vp9_qsv", "ivf", PROBE_VP9_10),
        qsv_decode_probe(ffmpeg, device, "av1_qsv", "ivf", PROBE_AV1_8),
        qsv_decode_probe(ffmpeg, device, "av1_qsv", "ivf", PROBE_AV1_10),
    );
    DecodeCaps {
        h264,
        hevc_8,
        hevc_10,
        vp9_8,
        vp9_10,
        av1_8,
        av1_10,
    }
}

pub(super) async fn bgra_cache_usable(ffmpeg: &std::path::Path) -> bool {
    probe(
        ffmpeg,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=size=16x16:duration=0.1",
            "-vf",
            "format=bgra,lut3d=bgra_cache=1",
            "-frames:v",
            "1",
            "-f",
            "null",
            "-",
        ],
        None,
    )
    .await
}

pub(super) fn opencl_scale(video: &ProbeStream, width: u32, height: u32) -> String {
    let (w, h) = fit(video, width, height);
    opencl_filter(w, h)
}

pub(super) fn device_args(cmd: &mut Command, device: &std::path::Path) {
    cmd.arg("-init_hw_device")
        .arg(format!("qsv=viptv,child_device={}", device.display()))
        .args(["-filter_hw_device", "viptv"]);
}

pub(super) async fn ensure_mobius_lut(root: &std::path::Path, transfer: &str) -> Option<PathBuf> {
    let (name, data): (&str, &[u8]) = match transfer {
        "smpte2084" => (PQ_MOBIUS_LUT_NAME, PQ_MOBIUS_LUT),
        "arib-std-b67" => (
            "hlg-mobius-33.cube",
            include_bytes!("../assets/hlg-mobius-33.cube"),
        ),
        _ => return None,
    };
    let dir = root.join(".luts");
    tokio::fs::create_dir_all(&dir).await.ok()?;
    let path = dir.join(name);
    if tokio::fs::metadata(&path)
        .await
        .ok()
        .is_some_and(|meta| meta.len() == data.len() as u64)
        && tokio::fs::read(&path).await.ok().as_deref() == Some(data)
    {
        return Some(path);
    }
    let tmp = dir.join(format!("{name}.{}.tmp", Uuid::new_v4()));
    if tokio::fs::write(&tmp, data).await.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
        return None;
    }
    if tokio::fs::rename(&tmp, &path).await.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
        return None;
    }
    Some(path)
}

fn escape_filter_path(path: &std::path::Path) -> Option<String> {
    let raw = path.to_str()?;
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => escaped.push_str(r"\\"),
            ':' => escaped.push_str(r"\:"),
            '\'' => escaped.push_str(r"'\\\''"),
            _ => escaped.push(ch),
        }
    }
    Some(escaped)
}

pub(super) fn vulkan_device_args(device: &std::path::Path) -> [String; 6] {
    [
        "-init_hw_device".into(),
        format!("drm=dr:{}", device.display()),
        "-init_hw_device".into(),
        "vulkan=viptv@dr".into(),
        "-filter_hw_device".into(),
        "viptv".into(),
    ]
}
pub(super) const VULKAN_DECODE: &[&str] = &[
    "-hwaccel",
    "vulkan",
    "-hwaccel_device",
    "viptv",
    "-hwaccel_output_format",
    "vulkan",
];

async fn vulkan_hdr_usable(
    ffmpeg: &std::path::Path,
    device: &std::path::Path,
    demuxer: &str,
    sample: &'static [u8],
) -> bool {
    if !valid_device(device) {
        return false;
    }
    let dev = vulkan_device_args(device);
    let mut args: Vec<&str> = dev.iter().map(String::as_str).collect();
    args.extend_from_slice(VULKAN_DECODE);
    args.extend([
        "-f",
        demuxer,
        "-i",
        "pipe:0",
        "-vf",
        "libplacebo=format=nv12:tonemapping=bt.2390:color_trc=bt709:color_primaries=bt709:colorspace=bt709",
        "-c:v",
        "h264_vulkan",
        "-profile:v",
        "main",
        "-level:v",
        "4",
        "-rc_mode",
        "vbr",
        "-b:v",
        "4000k",
        "-maxrate",
        "5000k",
        "-bufsize",
        "10000k",
        "-bf",
        "0",
        "-f",
        "null",
        "-",
    ]);
    probe(ffmpeg, &args, Some(sample)).await
}

fn placebo_lut(w: u32, h: u32, escaped: &str) -> String {
    // The LUT does both transfers, so suppress libplacebo's automatic second tone map.
    format!("setparams=color_trc=bt709:color_primaries=bt709,sidedata=mode=delete,libplacebo=w={w}:h={h}:format=nv12:lut='{escaped}':lut_type=normalized:range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709:peak_detect=0,setsar=1")
}

pub(super) fn vulkan_filter(
    video: &ProbeStream,
    width: u32,
    height: u32,
    lut: Option<&std::path::Path>,
) -> String {
    let (w, h) = fit(video, width, height);
    match lut.and_then(escape_filter_path) {
        Some(path) => placebo_lut(w,h,&path),
        None => format!("libplacebo=w={w}:h={h}:format=nv12:tonemapping=bt.2390:range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709,setsar=1"),
    }
}

pub(super) fn software_hdr_lut_filter(
    video: &ProbeStream,
    width: u32,
    height: u32,
    deinterlace: Option<&str>,
    lut_path: &std::path::Path,
) -> Option<String> {
    let escaped = escape_filter_path(lut_path)?;
    let size = hls::scale_size_for(video, width, height);
    let before = deinterlace
        .map(|filter| format!("{filter},"))
        .unwrap_or_default();
    Some(format!(
        "{before}scale={size}:flags=fast_bilinear:in_color_matrix=bt2020:in_range=auto:out_range=pc,format=bgra,lut3d=file='{escaped}':interp=tetrahedral:bgra_cache=1,sidedata=mode=delete,setsar=1,scale=flags=fast_bilinear:in_range=pc:out_range=tv:out_color_matrix=bt709,format=yuv420p,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709"
    ))
}

pub(super) fn qsv_hdr_filter(
    video: &ProbeStream,
    width: u32,
    height: u32,
    hdr_transfer: Option<&str>,
    lut_path: Option<&std::path::Path>,
    qsv: Qsv,
    profile: Profile,
) -> String {
    let (w, h) = fit(video, width, height);
    let format = if video.pix_fmt.as_deref() == Some("yuv420p10le") {
        "p010le"
    } else {
        "nv12"
    };
    let use_placebo =
        !profile.legacy_uhd630() && (qsv.placebo || matches!(profile, Profile::B50 | Profile::B50OpenCl));
    let use_cache = profile == Profile::Uhd630Cache || qsv.bgra_cache;
    let lut_allowed = hdr_transfer == Some("smpte2084")
        || (hdr_transfer == Some("arib-std-b67")
            && (use_placebo || profile.legacy_uhd630() || qsv.bgra_cache));
    if lut_allowed {
        if let Some(escaped) = lut_path.and_then(escape_filter_path) {
            let scaled = format!(
                "vpp_qsv=w={w}:h={h}:format={format}:scale_mode=low_power,hwdownload,format={format}"
            );
            if use_placebo {
                return format!(
                    "{scaled},{},hwupload=extra_hw_frames=64",
                    placebo_lut(w, h, &escaped)
                );
            }
            let cache = if use_cache { ":bgra_cache=1" } else { "" };
            if profile.legacy_uhd630() && hdr_transfer == Some("smpte2084") {
                return format!(
                    "vpp_qsv=w={w}:h={h}:format=bgra:scale_mode=low_power,hwdownload,format=bgra,lut3d=file='{escaped}':interp=tetrahedral{cache},sidedata=mode=delete,setsar=1,hwupload=extra_hw_frames=64,vpp_qsv=format=nv12:out_color_matrix=bt709:out_color_primaries=bt709:out_color_transfer=bt709:out_range=tv"
                );
            }
            return format!(
                "{scaled},scale=flags=fast_bilinear:in_color_matrix=bt2020:in_range=auto:out_range=pc,format=bgra,lut3d=file='{escaped}':interp=tetrahedral{cache},sidedata=mode=delete,setsar=1,scale=flags=fast_bilinear:in_range=pc:out_range=tv:out_color_matrix=bt709,format=nv12,hwupload=extra_hw_frames=64"
            );
        }
    }
    format!(
        "vpp_qsv=w={w}:h={h}:format={format}:scale_mode=low_power,hwdownload,format={format},zscale=transfer=linear:npl=100:primaries=bt709:dither=none,format=gbrpf32le,tonemap=tonemap=mobius:desat=2,zscale=transfer=bt709:matrix=bt709:range=limited:dither=ordered,format=nv12,sidedata=mode=delete,setsar=1,hwupload=extra_hw_frames=64"
    )
}

pub(super) fn vaapi_device_args(cmd: &mut Command, device: &std::path::Path, decode: bool) {
    cmd.arg("-init_hw_device")
        .arg(format!("vaapi=viptv:{}", device.display()))
        .args(["-filter_hw_device", "viptv"]);
    if decode {
        cmd.args([
            "-hwaccel",
            "vaapi",
            "-hwaccel_device",
            "viptv",
            "-hwaccel_output_format",
            "vaapi",
        ]);
    }
}

/// Fit inside the output envelope without upscaling, rounded down to even.
fn fit(video: &ProbeStream, width: u32, height: u32) -> (u32, u32) {
    let iw = video.width.unwrap_or(width).max(2);
    let ih = video.height.unwrap_or(height).max(2);
    let ratio = (width as f64 / iw as f64)
        .min(height as f64 / ih as f64)
        .min(1.0);
    (
        ((iw as f64 * ratio) as u32 / 2 * 2).max(2),
        ((ih as f64 * ratio) as u32 / 2 * 2).max(2),
    )
}

pub(super) fn scale(
    video: &ProbeStream,
    width: u32,
    height: u32,
    deinterlace: bool,
    hq: bool,
) -> String {
    let (w, h) = fit(video, width, height);
    let deint = if deinterlace { "deinterlace=2:" } else { "" };
    let mode = if hq { ":scale_mode=hq" } else { "" };
    // scale_qsv exposes padded green rows for cropped heights (e.g. 804) on
    // the deployed Intel/FFmpeg 5.x stack. VPP preserves the visible crop.
    format!("vpp_qsv={deint}w={w}:h={h}:format=nv12{mode}")
}

/// The -vf chain for a VAAPI pipeline. `deinterlace` is the CPU deinterlacer
/// when needed; `software` is the complete CPU chain the software pipeline
/// would run (deinterlace, then HDR conversion or scaling).
pub(super) fn vaapi_filter(
    pipeline: Pipeline,
    tone_map: Option<ToneMap>,
    video: &ProbeStream,
    width: u32,
    height: u32,
    deinterlace: Option<&str>,
    hw_deinterlace: bool,
    software: &str,
) -> String {
    let (w, h) = fit(video, width, height);
    let scale = format!(
        "scale_vaapi=w={w}:h={h}:format=nv12{}",
        if tone_map == Some(ToneMap::Vpp) {
            ":out_range=tv"
        } else {
            ""
        }
    );
    let before = deinterlace
        .map(|filter| format!("{filter},"))
        .unwrap_or_default();
    match (pipeline, tone_map) {
        // The planner only keeps HDR frames on the GPU for VPP tone mapping.
        (Pipeline::VaapiDecode, Some(_)) => format!("{VPP_TONEMAP},{scale}"),
        (Pipeline::VaapiDecode, None) if hw_deinterlace => {
            format!("deinterlace_vaapi=mode=motion_adaptive,{scale}")
        }
        (Pipeline::VaapiDecode, None) => scale,
        (_, Some(ToneMap::Vpp)) => format!("{before}format=p010le,hwupload,{VPP_TONEMAP},{scale}"),
        (_, Some(ToneMap::Placebo)) => format!(
            "{before}libplacebo=w={w}:h={h}:format=nv12:tonemapping=bt.2390:range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709,setsar=1,hwupload"
        ),
        _ => format!("{software},format=nv12,hwupload"),
    }
}

/// Operator configuration only; no arbitrary FFmpeg device-expression injection.
fn valid_device(device: &std::path::Path) -> bool {
    device.to_str().is_some_and(|p| {
        p.starts_with("/dev/dri/renderD")
            && p.len() > 16
            && p[16..].bytes().all(|b| b.is_ascii_digit())
    })
}

/// Run one bounded FFmpeg capability check, optionally fed a sample on stdin.
async fn probe(ffmpeg: &std::path::Path, args: &[&str], input: Option<&'static [u8]>) -> bool {
    use tokio::io::AsyncWriteExt;
    let mut cmd = Command::new(ffmpeg);
    crate::contain_media_process(&mut cmd);
    cmd.kill_on_drop(true)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .args(["-hide_banner", "-loglevel", "error"])
        .args(args);
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let stdin = child.stdin.take();
    let result = timeout(Duration::from_secs(10), async {
        if let (Some(mut stdin), Some(bytes)) = (stdin, input) {
            // A failing filter may exit before reading everything.
            let _ = stdin.write_all(bytes).await;
        }
        child.wait().await
    })
    .await;
    if matches!(result, Ok(Ok(status)) if status.success()) {
        return true;
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
    false
}

pub(super) async fn usable(ffmpeg: &std::path::Path, device: &std::path::Path) -> bool {
    if !valid_device(device) {
        return false;
    }
    let init = format!("qsv=viptv,child_device={}", device.display());
    probe(
        ffmpeg,
        &[
            "-nostdin",
            "-init_hw_device",
            &init,
            "-filter_hw_device",
            "viptv",
            "-f",
            "lavfi",
            "-i",
            "color=size=128x128:rate=30",
            "-vf",
            "format=nv12,hwupload=extra_hw_frames=32",
            "-c:v",
            "h264_qsv",
            "-preset",
            "veryfast",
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
            "-frames:v",
            "2",
            "-f",
            "null",
            "-",
        ],
        None,
    )
    .await
}

pub(super) async fn qsv(ffmpeg: &std::path::Path, device: &std::path::Path) -> Qsv {
    if !usable(ffmpeg, device).await {
        return Qsv::default();
    }
    let (decode, opencl, placebo, bgra_cache, deinterlace) = tokio::join!(
        qsv_decode_caps(ffmpeg, device),
        opencl_usable(ffmpeg, device),
        qsv_placebo_usable(ffmpeg, device),
        bgra_cache_usable(ffmpeg),
        qsv_deinterlace_usable(ffmpeg, device),
    );
    Qsv {
        encode: true,
        decode,
        opencl,
        placebo,
        bgra_cache,
        deinterlace,
    }
}

async fn vaapi_decode_probe(
    ffmpeg: &std::path::Path,
    device: &std::path::Path,
    demuxer: &str,
    sample: &'static [u8],
) -> bool {
    let init = format!("vaapi=viptv:{}", device.display());
    probe(
        ffmpeg,
        &[
            "-init_hw_device",
            &init,
            "-filter_hw_device",
            "viptv",
            "-hwaccel",
            "vaapi",
            "-hwaccel_device",
            "viptv",
            "-hwaccel_output_format",
            "vaapi",
            "-abort_on",
            "empty_output",
            "-f",
            demuxer,
            "-i",
            "pipe:0",
            "-vf",
            "scale_vaapi=w=64:h=64:format=nv12",
            "-f",
            "null",
            "-",
        ],
        Some(sample),
    )
    .await
}

async fn vaapi_decode_caps(ffmpeg: &std::path::Path, device: &std::path::Path) -> DecodeCaps {
    let (h264, hevc_8, hevc_10, vp9_8, vp9_10, av1_8, av1_10) = tokio::join!(
        vaapi_decode_probe(ffmpeg, device, "h264", PROBE_H264),
        vaapi_decode_probe(ffmpeg, device, "hevc", PROBE_HEVC8),
        vaapi_decode_probe(ffmpeg, device, "hevc", HDR10_PROBE),
        vaapi_decode_probe(ffmpeg, device, "ivf", PROBE_VP9_8),
        vaapi_decode_probe(ffmpeg, device, "ivf", PROBE_VP9_10),
        vaapi_decode_probe(ffmpeg, device, "ivf", PROBE_AV1_8),
        vaapi_decode_probe(ffmpeg, device, "ivf", PROBE_AV1_10),
    );
    DecodeCaps {
        h264,
        hevc_8,
        hevc_10,
        vp9_8,
        vp9_10,
        av1_8,
        av1_10,
    }
}

async fn vaapi_deinterlace_usable(ffmpeg: &std::path::Path, device: &std::path::Path) -> bool {
    let init = format!("vaapi=viptv:{}", device.display());
    probe(
        ffmpeg,
        &[
            "-init_hw_device",
            &init,
            "-filter_hw_device",
            "viptv",
            "-hwaccel",
            "vaapi",
            "-hwaccel_device",
            "viptv",
            "-hwaccel_output_format",
            "vaapi",
            "-abort_on",
            "empty_output",
            "-f",
            "h264",
            "-i",
            "pipe:0",
            "-vf",
            "deinterlace_vaapi=mode=motion_adaptive,scale_vaapi=w=64:h=64:format=nv12",
            "-c:v",
            "h264_vaapi",
            "-profile:v",
            "main",
            "-level:v",
            "4",
            "-rc_mode",
            "VBR",
            "-b:v",
            "4000k",
            "-maxrate",
            "5000k",
            "-bufsize",
            "10000k",
            "-bf",
            "0",
            "-f",
            "null",
            "-",
        ],
        Some(PROBE_H264),
    )
    .await
}

/// Probe exactly the filter chains `vaapi_filter` builds, on a real HDR10
/// frame. `encode` asks for general VAAPI transcoding (explicit VAAPI device);
/// a Quick Sync device is only checked for HDR tone mapping.
pub(super) async fn vaapi(
    ffmpeg: &std::path::Path,
    device: &std::path::Path,
    encode: bool,
) -> Vaapi {
    if !valid_device(device) {
        return Vaapi::default();
    }
    let init = format!("vaapi=viptv:{}", device.display());
    let device_args = ["-init_hw_device", &init, "-filter_hw_device", "viptv"];
    let hdr10 = |filter: String| {
        let mut args: Vec<String> = device_args.iter().map(|arg| arg.to_string()).collect();
        args.extend(
            [
                "-f",
                "hevc",
                "-i",
                "pipe:0",
                "-vf",
                &filter,
                "-c:v",
                "h264_vaapi",
                "-profile:v",
                "main",
                "-level:v",
                "4",
                "-rc_mode",
                "VBR",
                "-b:v",
                "4000k",
                "-maxrate",
                "5000k",
                "-bufsize",
                "10000k",
                "-bf",
                "0",
                "-f",
                "null",
                "-",
            ]
            .map(str::to_owned),
        );
        args
    };
    let encode = encode && {
        let mut args = vec!["-nostdin"];
        args.extend(device_args);
        args.extend([
            "-f",
            "lavfi",
            "-i",
            "color=size=128x128:rate=30",
            "-vf",
            "format=nv12,hwupload",
            "-c:v",
            "h264_vaapi",
            "-profile:v",
            "main",
            "-level:v",
            "4",
            "-rc_mode",
            "VBR",
            "-b:v",
            "4000k",
            "-maxrate",
            "5000k",
            "-bufsize",
            "10000k",
            "-bf",
            "0",
            "-frames:v",
            "2",
            "-f",
            "null",
            "-",
        ]);
        probe(ffmpeg, &args, None).await
    };
    let vpp = hdr10(hdr_output_filter(format!(
        "format=p010le,hwupload,{VPP_TONEMAP}"
    )));
    let tonemap = probe(
        ffmpeg,
        &vpp.iter().map(String::as_str).collect::<Vec<_>>(),
        Some(HDR10_PROBE),
    )
    .await;
    if !encode {
        return Vaapi {
            encode: false,
            tonemap,
            ..Default::default()
        };
    }
    let placebo_args = hdr10(hdr_output_filter(
        "libplacebo=format=nv12:tonemapping=bt.2390:range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709,hwupload".into(),
    ));
    let (decode, placebo, vulkan_hevc, vulkan_av1, deinterlace) = tokio::join!(
        vaapi_decode_caps(ffmpeg, device),
        async {
            !tonemap
                && probe(
                    ffmpeg,
                    &placebo_args.iter().map(String::as_str).collect::<Vec<_>>(),
                    Some(HDR10_PROBE),
                )
                .await
        },
        vulkan_hdr_usable(ffmpeg, device, "hevc", HDR10_PROBE),
        vulkan_hdr_usable(ffmpeg, device, "ivf", PROBE_AV1_10),
        vaapi_deinterlace_usable(ffmpeg, device),
    );
    Vaapi {
        encode,
        decode,
        tonemap,
        placebo,
        vulkan_hevc,
        vulkan_av1,
        deinterlace,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn stream(value: serde_json::Value) -> ProbeStream {
        serde_json::from_value(value).unwrap()
    }
    const QSV: Accel = Accel {
        qsv: Qsv::baseline(),
        profile: Profile::Generic,
        vaapi: Vaapi {
            encode: false,
            decode: DecodeCaps::baseline(),
            tonemap: false,
            placebo: false,
            vulkan_hevc: false,
            vulkan_av1: false,
            deinterlace: false,
        },
    };

    #[test]
    fn radeon_hdr_keeps_video_on_device_and_retries_through_vaapi() {
        let accel = Accel {
            profile: Profile::Generic,
            vaapi: Vaapi {
                encode: true,
                decode: DecodeCaps::extended(),
                placebo: true,
                tonemap: false,
                vulkan_hevc: true,
                vulkan_av1: true,
                deinterlace: false,
            },
            ..Default::default()
        };
        assert_eq!(
            vulkan_device_args(std::path::Path::new("/dev/dri/renderD129")),
            [
                "-init_hw_device",
                "drm=dr:/dev/dri/renderD129",
                "-init_hw_device",
                "vulkan=viptv@dr",
                "-filter_hw_device",
                "viptv",
            ]
        );
        let video = stream(
            serde_json::json!({"codec_name":"hevc","pix_fmt":"yuv420p10le","width":3840,"height":2160}),
        );
        let av1 = stream(
            serde_json::json!({"codec_name":"av1","pix_fmt":"yuv420p10le","width":3840,"height":2160}),
        );
        for hdr in [Some("smpte2084"), Some("arib-std-b67")] {
            assert_eq!(plan(true, accel, &video, hdr, Deinterlace::None), Pipeline::Copy);
            assert_eq!(
                plan(false, accel, &video, hdr, Deinterlace::Explicit),
                Pipeline::VaapiEncode
            );
            let pipeline = plan(false, accel, &video, hdr, Deinterlace::None);
            assert_eq!(pipeline.encoder(), "h264_vulkan");
            assert_eq!(
                plan(false, accel, &av1, hdr, Deinterlace::None),
                Pipeline::Vulkan
            );
            let fast = Accel {
                profile: Profile::RadeonThroughput,
                ..accel
            };
            let upload = plan(false, fast, &video, hdr, Deinterlace::None);
            assert_eq!(upload, Pipeline::VulkanUpload);
            assert_eq!(
                plan(false, fast, &av1, hdr, Deinterlace::None),
                Pipeline::Vulkan
            );
            assert_eq!(upload.fallback(false), Some(Pipeline::Vulkan));
            assert_eq!(pipeline.fallback(false), Some(Pipeline::VaapiEncode));
            let vaapi_only = Accel {
                profile: Profile::VaapiOnly,
                ..accel
            };
            assert_eq!(
                plan(false, vaapi_only, &video, hdr, Deinterlace::None),
                Pipeline::VaapiEncode
            );
        }
        assert_eq!(
            plan(false, accel, &video, None, Deinterlace::None),
            Pipeline::VaapiDecode
        );
        assert_eq!(
            plan(false, accel, &av1, None, Deinterlace::None),
            Pipeline::VaapiDecode
        );
    }

    #[tokio::test]
    async fn hlg_uses_its_own_curve_on_qualified_profiles() {
        let root = tempfile::tempdir().unwrap();
        let lut = ensure_mobius_lut(root.path(), "arib-std-b67")
            .await
            .unwrap();
        assert_ne!(tokio::fs::read(&lut).await.unwrap(), PQ_MOBIUS_LUT);
        let video = stream(
            serde_json::json!({"codec_name":"hevc","pix_fmt":"yuv420p10le","width":3840,"height":2160}),
        );
        for (profile, expected) in [
            (Profile::B50, "libplacebo="),
            (Profile::Uhd630, "lut3d="),
            (Profile::Generic, "zscale="),
        ] {
            let filter = qsv_hdr_filter(
                &video,
                1920,
                1080,
                Some("arib-std-b67"),
                Some(&lut),
                Qsv::baseline(),
                profile,
            );
            assert!(filter.contains(expected));
            assert!(!filter.contains("pq-mobius"));
            assert_eq!(filter.contains("hlg-mobius"), profile != Profile::Generic);
        }
    }

    #[test]
    fn native_paths_require_verified_profiles_and_retain_gpu_retries() {
        let mut accel = Accel {
            profile: Profile::B50OpenCl,
            ..QSV
        };
        let video = stream(
            serde_json::json!({"codec_name":"hevc","pix_fmt":"yuv420p10le","width":3840,"height":2160}),
        );
        for transfer in ["smpte2084", "arib-std-b67"] {
            let hdr = Some(transfer);
            assert_eq!(plan(true, accel, &video, hdr, Deinterlace::None), Pipeline::Copy);
            assert_eq!(
                plan(false, accel, &video, hdr, Deinterlace::Explicit),
                Pipeline::QsvEncode
            );
            let path = plan(false, accel, &video, hdr, Deinterlace::None);
            assert_eq!(path, Pipeline::QsvOpenCl);
            assert_eq!(path.fallback(true), Some(Pipeline::QsvDecode));
            let filter = opencl_filter(1920, 1080);
            assert!(filter.contains("viptv_lut=1"));
            assert!(!filter.contains("hwdownload"));
            assert!(!filter.contains("hwupload"));
        }
        assert_eq!(
            plan(false, accel, &video, None, Deinterlace::None),
            Pipeline::QsvDecode
        );
        accel.profile = Profile::B50;
        assert_eq!(
            plan(false, accel, &video, Some("smpte2084"), Deinterlace::None),
            Pipeline::QsvDecode
        );
        let lut = Some(std::path::Path::new("/tmp/curve.cube"));
        for (profile, cache) in [(Profile::Uhd630, false), (Profile::Uhd630Cache, true)] {
            let vf = qsv_hdr_filter(
                &video,
                1920,
                1080,
                Some("smpte2084"),
                lut,
                Qsv::baseline(),
                profile,
            );
            assert_eq!(vf.contains("bgra_cache=1"), cache);
            let hlg = qsv_hdr_filter(
                &video,
                1920,
                1080,
                Some("arib-std-b67"),
                lut,
                Qsv::baseline(),
                profile,
            );
            assert_eq!(hlg.contains("bgra_cache=1"), cache);
        }
    }

    #[test]
    fn gen12_uhd770_auto_configures_from_probed_capabilities_without_profile() {
        let uhd770 = Accel {
            qsv: Qsv {
                encode: true,
                decode: DecodeCaps::extended(),
                opencl: true,
                placebo: true,
                bgra_cache: true,
                deinterlace: true,
            },
            profile: Profile::Generic,
            vaapi: Vaapi::default(),
        };
        for codec in ["hevc", "av1", "vp9"] {
            let hdr10 = stream(
                serde_json::json!({"codec_name":codec,"pix_fmt":"yuv420p10le","width":3840,"height":1606}),
            );
            for hdr in [Some("smpte2084"), Some("arib-std-b67")] {
                assert_eq!(
                    plan(false, uhd770, &hdr10, hdr, Deinterlace::None),
                    Pipeline::QsvOpenCl
                );
            }
            assert_eq!(
                plan(false, uhd770, &hdr10, None, Deinterlace::None),
                Pipeline::QsvDecode
            );
        }
        let interlaced_h264 = stream(
            serde_json::json!({"codec_name":"h264","pix_fmt":"yuv420p","width":1920,"height":1080}),
        );
        assert_eq!(
            plan(false, uhd770, &interlaced_h264, None, Deinterlace::Explicit),
            Pipeline::QsvDecode
        );
        assert_eq!(
            plan(false, uhd770, &interlaced_h264, None, Deinterlace::Automatic),
            Pipeline::QsvEncode
        );
        assert_eq!(
            scale(&interlaced_h264, 1920, 1080, true, true),
            "vpp_qsv=deinterlace=2:w=1920:h=1080:format=nv12:scale_mode=hq"
        );
        let lut = std::path::Path::new("/tmp/pq-mobius-33.cube");
        let fallback_hdr = qsv_hdr_filter(
            &stream(serde_json::json!({"codec_name":"hevc","pix_fmt":"yuv420p10le","width":3840,"height":1600})),
            1920,
            1080,
            Some("smpte2084"),
            Some(lut),
            uhd770.qsv,
            Profile::Generic,
        );
        assert!(fallback_hdr.contains("libplacebo="));
        assert!(!fallback_hdr.contains("vpp_qsv=format=nv12"));
    }

    #[test]
    fn per_codec_decode_probes_protect_skylake_and_unlock_uhd630_vp9() {
        let skylake = Accel {
            qsv: Qsv {
                encode: true,
                decode: DecodeCaps {
                    h264: true,
                    hevc_8: true,
                    hevc_10: false,
                    ..Default::default()
                },
                ..Default::default()
            },
            profile: Profile::Generic,
            vaapi: Vaapi::default(),
        };
        let hevc8 = stream(
            serde_json::json!({"codec_name":"hevc","pix_fmt":"yuv420p","width":1920,"height":1080}),
        );
        let hevc10 = stream(
            serde_json::json!({"codec_name":"hevc","pix_fmt":"yuv420p10le","width":3840,"height":2160}),
        );
        assert_eq!(
            plan(false, skylake, &hevc8, None, Deinterlace::None),
            Pipeline::QsvDecode
        );
        assert_eq!(
            plan(false, skylake, &hevc10, None, Deinterlace::None),
            Pipeline::QsvEncode
        );
        let uhd630 = Accel {
            qsv: Qsv {
                encode: true,
                decode: DecodeCaps {
                    h264: true,
                    hevc_8: true,
                    hevc_10: true,
                    vp9_8: true,
                    vp9_10: true,
                    av1_8: false,
                    av1_10: false,
                },
                bgra_cache: true,
                ..Default::default()
            },
            profile: Profile::Uhd630Cache,
            vaapi: Vaapi::default(),
        };
        let vp9 = stream(
            serde_json::json!({"codec_name":"vp9","pix_fmt":"yuv420p10le","width":3840,"height":2160}),
        );
        let av1 = stream(
            serde_json::json!({"codec_name":"av1","pix_fmt":"yuv420p10le","width":3840,"height":2160}),
        );
        assert_eq!(
            plan(false, uhd630, &vp9, None, Deinterlace::None),
            Pipeline::QsvDecode
        );
        assert_eq!(
            plan(false, uhd630, &av1, None, Deinterlace::None),
            Pipeline::QsvEncode
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn qsv_startup_probe_requires_bounded_vbr_and_discovers_capabilities() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let reject_vbr = root.path().join("no-huc-ffmpeg");
        std::fs::write(
            &reject_vbr,
            "#!/bin/sh\ncase \"$*\" in *\"-maxrate 5000k\"*) exit 1 ;; esac\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&reject_vbr, std::fs::Permissions::from_mode(0o700)).unwrap();
        let missing_huc = qsv(&reject_vbr, std::path::Path::new("/dev/dri/renderD128")).await;
        assert!(!missing_huc.encode, "CQP-only host must fail bounded VBR startup probe");

        let gen12_mock = root.path().join("gen12-ffmpeg");
        std::fs::write(
            &gen12_mock,
            "#!/bin/sh\ncase \"$*\" in *\"-c:v vp9_qsv\"*) exit 1 ;; esac\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&gen12_mock, std::fs::Permissions::from_mode(0o700)).unwrap();
        let probed = qsv(&gen12_mock, std::path::Path::new("/dev/dri/renderD128")).await;
        assert!(probed.encode);
        assert!(probed.opencl);
        assert!(probed.placebo);
        assert!(probed.bgra_cache);
        assert!(probed.deinterlace);
        assert!(probed.decode.h264 && probed.decode.hevc_10 && probed.decode.av1_10);
        assert!(!probed.decode.vp9_8 && !probed.decode.vp9_10);
    }

    #[test]
    fn b50_extended_decode_is_opt_in_and_keeps_fallbacks() {
        let b50 = Accel {
            profile: Profile::B50,
            ..QSV
        };
        for codec in ["av1", "vp9"] {
            for pixel in ["yuv420p", "yuv420p10le"] {
                let video = stream(
                    serde_json::json!({"codec_name":codec,"pix_fmt":pixel,"width":3840,"height":2160}),
                );
                for hdr in [None, Some("smpte2084"), Some("arib-std-b67")] {
                    assert_eq!(
                        plan(false, b50, &video, hdr, Deinterlace::None),
                        Pipeline::QsvDecode
                    );
                    assert_eq!(
                        plan(true, b50, &video, hdr, Deinterlace::None),
                        Pipeline::Copy
                    );
                    assert_eq!(
                        plan(false, QSV, &video, hdr, Deinterlace::None),
                        Pipeline::QsvEncode
                    );
                    assert_eq!(
                        plan(false, b50, &video, hdr, Deinterlace::Explicit),
                        Pipeline::QsvEncode
                    );
                    assert_eq!(
                        plan(false, Accel::default(), &video, hdr, Deinterlace::None),
                        Pipeline::Software
                    );
                }
            }
        }
    }

    #[test]
    fn qsv_hdr_uses_lut3d_for_pq_and_prescaled_zscale_for_hlg_or_fallback() {
        let video_10bit = stream(
            serde_json::json!({"codec_name":"hevc","pix_fmt":"yuv420p10le","width":3840,"height":1600}),
        );
        let lut = std::path::Path::new("/tmp/a:b'c\\d/pq-mobius-33.cube");
        let uhd630_pq = qsv_hdr_filter(
            &video_10bit,
            1920,
            1080,
            Some("smpte2084"),
            Some(lut),
            Qsv::baseline(),
            Profile::Uhd630,
        );
        assert_eq!(
            uhd630_pq,
            r"vpp_qsv=w=1920:h=800:format=bgra:scale_mode=low_power,hwdownload,format=bgra,lut3d=file='/tmp/a\:b'\\\''c\\d/pq-mobius-33.cube':interp=tetrahedral,sidedata=mode=delete,setsar=1,hwupload=extra_hw_frames=64,vpp_qsv=format=nv12:out_color_matrix=bt709:out_color_primaries=bt709:out_color_transfer=bt709:out_range=tv"
        );
        let generic_pq = qsv_hdr_filter(
            &video_10bit,
            1920,
            1080,
            Some("smpte2084"),
            Some(lut),
            Qsv::baseline(),
            Profile::Generic,
        );
        assert!(generic_pq.contains("scale=flags=fast_bilinear:in_range=pc:out_range=tv:out_color_matrix=bt709,format=nv12,hwupload=extra_hw_frames=64"));
        assert!(!generic_pq.contains("vpp_qsv=format=nv12"));
        assert_eq!(generic_pq.matches("hwdownload").count(), 1);
        assert_eq!(generic_pq.matches("hwupload").count(), 1);

        let b50 = qsv_hdr_filter(
            &video_10bit,
            1920,
            1080,
            Some("smpte2084"),
            Some(lut),
            Qsv::baseline(),
            Profile::B50,
        );
        assert!(b50.starts_with(
            "vpp_qsv=w=1920:h=800:format=p010le:scale_mode=low_power,hwdownload,format=p010le,"
        ));
        assert!(b50.contains("libplacebo="));
        assert!(b50.contains(":lut_type=normalized:"));
        assert!(b50.ends_with("hwupload=extra_hw_frames=64"));
        assert!(!b50.contains("bgra"));
        let without_lut = qsv_hdr_filter(
            &video_10bit,
            1920,
            1080,
            Some("smpte2084"),
            None,
            Qsv::baseline(),
            Profile::B50,
        );
        assert!(without_lut.contains("tonemap=tonemap=mobius"));

        let hlg = qsv_hdr_filter(
            &video_10bit,
            1920,
            1080,
            Some("arib-std-b67"),
            Some(lut),
            Qsv::baseline(),
            Profile::Generic,
        );
        assert_eq!(
            hlg,
            "vpp_qsv=w=1920:h=800:format=p010le:scale_mode=low_power,hwdownload,format=p010le,zscale=transfer=linear:npl=100:primaries=bt709:dither=none,format=gbrpf32le,tonemap=tonemap=mobius:desat=2,zscale=transfer=bt709:matrix=bt709:range=limited:dither=ordered,format=nv12,sidedata=mode=delete,setsar=1,hwupload=extra_hw_frames=64"
        );

        for (pix_fmt, download) in [("yuv420p10le", "p010le"), ("yuv420p", "nv12")] {
            let video = stream(
                serde_json::json!({"codec_name":"hevc","pix_fmt":pix_fmt,"width":3840,"height":2160}),
            );
            let filter = qsv_hdr_filter(
                &video,
                1920,
                1080,
                Some("smpte2084"),
                None,
                Qsv::baseline(),
                Profile::Generic,
            );
            assert_eq!(
                filter,
                format!("vpp_qsv=w=1920:h=1080:format={download}:scale_mode=low_power,hwdownload,format={download},zscale=transfer=linear:npl=100:primaries=bt709:dither=none,format=gbrpf32le,tonemap=tonemap=mobius:desat=2,zscale=transfer=bt709:matrix=bt709:range=limited:dither=ordered,format=nv12,sidedata=mode=delete,setsar=1,hwupload=extra_hw_frames=64")
            );
            assert_eq!(filter.matches("hwdownload").count(), 1);
            assert_eq!(filter.matches("hwupload").count(), 1);
        }
    }

    #[tokio::test]
    async fn pq_mobius_lut_materializes_atomically_and_repairs_corruption() {
        let root = tempfile::tempdir().unwrap();
        let path = ensure_mobius_lut(root.path(), "smpte2084").await.unwrap();
        assert_eq!(path, root.path().join(".luts").join("pq-mobius-33.cube"));
        assert_eq!(tokio::fs::read(&path).await.unwrap(), PQ_MOBIUS_LUT);
        let digest: String = Sha256::digest(PQ_MOBIUS_LUT)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            digest,
            "8473f182d50b792f5f9301de41e1872717f2ff69f9436faf16b3169959a60af5"
        );
        tokio::fs::write(&path, b"corrupted").await.unwrap();
        let repaired = ensure_mobius_lut(root.path(), "smpte2084").await.unwrap();
        assert_eq!(repaired, path);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), PQ_MOBIUS_LUT);
    }
    #[test]
    fn hardware_never_overrides_copy_and_preserves_complex_filters() {
        let video = stream(
            serde_json::json!({"codec_name":"hevc","pix_fmt":"yuv420p10le","width":3840,"height":2160,"sample_aspect_ratio":"1:1"}),
        );
        assert_eq!(plan(true, QSV, &video, None, Deinterlace::None), Pipeline::Copy);
        assert_eq!(
            plan(false, Accel::default(), &video, None, Deinterlace::None),
            Pipeline::Software
        );
        assert_eq!(
            plan(false, QSV, &video, None, Deinterlace::None),
            Pipeline::QsvDecode
        );
        assert_eq!(
            plan(false, QSV, &video, Some("smpte2084"), Deinterlace::None),
            Pipeline::QsvDecode
        );
        assert_eq!(
            plan(false, QSV, &video, None, Deinterlace::Explicit),
            Pipeline::QsvEncode
        );
        assert_eq!(
            scale(&video, 1920, 1080, false, false),
            "vpp_qsv=w=1920:h=1080:format=nv12"
        );
        assert_eq!(
            scale(&video, 1920, 1080, false, true),
            "vpp_qsv=w=1920:h=1080:format=nv12:scale_mode=hq"
        );
        assert_eq!(
            Pipeline::QsvDecode
                .fallback(true)
                .and_then(|next| next.fallback(true)),
            Some(Pipeline::Software)
        );
        assert_eq!(Pipeline::Software.fallback(true), None);
        assert_eq!(
            Pipeline::VaapiEncode.fallback(false),
            Some(Pipeline::Software)
        );
        assert_eq!(
            Pipeline::VaapiEncode.fallback(true),
            Some(Pipeline::QsvDecode),
            "a failing VAAPI pipeline retries on Quick Sync decode first"
        );
        assert_eq!(
            Pipeline::QsvDecode
                .fallback(true)
                .and_then(|next| next.fallback(true)),
            Some(Pipeline::Software)
        );
    }

    /// Production is Quick Sync plus the same device's VPP: SDR keeps the
    /// measured QSV path, HDR10 also plans on Quick Sync (VPP tone mapping is
    /// only trusted when Quick Sync is absent — a VAAPI device whose startup
    /// probe lies would otherwise drag every HDR start through a failing
    /// pipeline), and HLG (unsupported by FFmpeg 5.1's tonemap_vaapi) stays on
    /// the CPU chain between QSV decode and encode.
    #[test]
    fn quick_sync_hosts_decode_hdr_in_hardware_and_preserve_tone_mapping() {
        let accel = Accel {
            qsv: Qsv::baseline(),
            profile: Profile::Generic,
            vaapi: Vaapi {
                encode: false,
                decode: DecodeCaps::baseline(),
                tonemap: true,
                placebo: false,
                ..Default::default()
            },
        };
        let hevc = stream(
            serde_json::json!({"codec_name":"hevc","pix_fmt":"yuv420p10le","width":3840,"height":1600,"sample_aspect_ratio":"1:1"}),
        );
        let av1 = stream(
            serde_json::json!({"codec_name":"av1","pix_fmt":"yuv420p10le","width":3840,"height":1600}),
        );
        assert_eq!(
            plan(false, accel, &hevc, None, Deinterlace::None),
            Pipeline::QsvDecode
        );
        assert_eq!(
            plan(false, accel, &hevc, Some("smpte2084"), Deinterlace::None),
            Pipeline::QsvDecode,
            "HDR never plans on VAAPI while Quick Sync is proven"
        );
        // Undecodable on the GPU (AV1 on Gen 9.5) or interlaced: CPU decode.
        assert_eq!(
            plan(false, accel, &av1, Some("smpte2084"), Deinterlace::None),
            Pipeline::QsvEncode
        );
        assert_eq!(
            plan(false, accel, &hevc, Some("smpte2084"), Deinterlace::Explicit),
            Pipeline::QsvEncode
        );
        assert_eq!(
            plan(false, accel, &hevc, Some("arib-std-b67"), Deinterlace::None),
            Pipeline::QsvDecode
        );
        assert_eq!(
            tone_map(accel.vaapi, Some("arib-std-b67")),
            Some(ToneMap::Software)
        );
        assert_eq!(
            Pipeline::VaapiDecode
                .fallback(true)
                .and_then(|next| next.fallback(true))
                .and_then(|next| next.fallback(true)),
            Some(Pipeline::Software),
            "a failing GPU tone mapper ends on the proven software path"
        );
        // A sole-VAAPI host (no Quick Sync) still plans HDR10 on the VPP.
        let vaapi_only = Accel {
            qsv: Qsv::default(),
            profile: Profile::Generic,
            vaapi: Vaapi {
                encode: true,
                decode: DecodeCaps::baseline(),
                tonemap: true,
                placebo: false,
                ..Default::default()
            },
        };
        assert_eq!(
            plan(false, vaapi_only, &hevc, Some("smpte2084"), Deinterlace::None),
            Pipeline::VaapiDecode
        );
        let filter = vaapi_filter(
            Pipeline::VaapiDecode,
            tone_map(vaapi_only.vaapi, Some("smpte2084")),
            &hevc,
            1920,
            1080,
            None,
            false,
            "unused",
        );
        assert_eq!(
            filter,
            "procamp_vaapi=b=16,tonemap_vaapi=format=nv12:t=bt709:m=bt709:p=bt709,scale_vaapi=w=1920:h=800:format=nv12:out_range=tv"
        );
        let uploaded = vaapi_filter(
            Pipeline::VaapiEncode,
            Some(ToneMap::Vpp),
            &hevc,
            1920,
            1080,
            Some("bwdif=mode=send_frame:parity=auto:deint=all,setfield=prog"),
            false,
            "unused",
        );
        assert!(uploaded.starts_with("bwdif=mode=send_frame:parity=auto:deint=all,setfield=prog,format=p010le,hwupload,procamp_vaapi"));
        assert_eq!(Pipeline::VaapiDecode.encoder(), "h264_vaapi");
        assert!(Pipeline::VaapiEncode.accelerated());
    }

    /// An AMD (Mesa) VAAPI device: everything transcodes on the GPU, HDR is
    /// tone mapped by libplacebo after a CPU decode, and without any GPU tone
    /// mapper the CPU chain is uploaded for the GPU encoder.
    #[test]
    fn vaapi_hosts_transcode_on_the_gpu_with_vulkan_tone_mapping() {
        let accel = Accel {
            qsv: Qsv::default(),
            profile: Profile::Generic,
            vaapi: Vaapi {
                encode: true,
                decode: DecodeCaps::baseline(),
                tonemap: false,
                placebo: true,
                vulkan_hevc: false,
                vulkan_av1: false,
                deinterlace: true,
            },
        };
        let h264 = stream(
            serde_json::json!({"codec_name":"h264","pix_fmt":"yuv420p","width":1920,"height":804,"sample_aspect_ratio":"1:1"}),
        );
        let anamorphic = stream(
            serde_json::json!({"codec_name":"h264","pix_fmt":"yuv420p","width":720,"height":576,"sample_aspect_ratio":"16:15"}),
        );
        let hevc = stream(
            serde_json::json!({"codec_name":"hevc","pix_fmt":"yuv420p10le","width":3840,"height":2160}),
        );
        assert_eq!(
            plan(false, accel, &h264, None, Deinterlace::None),
            Pipeline::VaapiDecode
        );
        assert_eq!(
            plan(false, accel, &h264, None, Deinterlace::Explicit),
            Pipeline::VaapiDecode
        );
        assert_eq!(
            plan(false, accel, &h264, None, Deinterlace::Automatic),
            Pipeline::VaapiEncode
        );
        assert_eq!(
            plan(false, accel, &anamorphic, None, Deinterlace::None),
            Pipeline::VaapiEncode
        );
        assert_eq!(
            plan(false, accel, &hevc, Some("smpte2084"), Deinterlace::None),
            Pipeline::VaapiEncode
        );
        assert_eq!(
            plan(false, accel, &hevc, Some("arib-std-b67"), Deinterlace::None),
            Pipeline::VaapiEncode,
            "libplacebo also converts HLG"
        );
        assert_eq!(
            vaapi_filter(
                Pipeline::VaapiDecode,
                None,
                &h264,
                1920,
                1080,
                None,
                false,
                "unused"
            ),
            "scale_vaapi=w=1920:h=804:format=nv12"
        );
        assert_eq!(
            vaapi_filter(
                Pipeline::VaapiDecode,
                None,
                &h264,
                1920,
                1080,
                None,
                true,
                "unused"
            ),
            "deinterlace_vaapi=mode=motion_adaptive,scale_vaapi=w=1920:h=804:format=nv12"
        );
        let placebo = vaapi_filter(
            Pipeline::VaapiEncode,
            tone_map(accel.vaapi, Some("smpte2084")),
            &hevc,
            1920,
            1080,
            None,
            false,
            "unused",
        );
        assert!(placebo.starts_with("libplacebo=w=1920:h=1080:format=nv12:tonemapping=bt.2390"));
        assert!(placebo.ends_with(",setsar=1,hwupload"));
        let software = "zscale=transfer=linear:npl=100,format=yuv420p";
        assert_eq!(
            vaapi_filter(
                Pipeline::VaapiEncode,
                tone_map(
                    Vaapi {
                        encode: true,
                        decode: DecodeCaps::baseline(),
                        tonemap: false,
                        placebo: false,
                        ..Default::default()
                    },
                    Some("smpte2084")
                ),
                &hevc,
                1920,
                1080,
                None,
                false,
                software,
            ),
            format!("{software},format=nv12,hwupload")
        );
        assert_eq!(
            plan(
                false,
                Accel {
                    qsv: Qsv::default(),
                    profile: Profile::Generic,
                    vaapi: Vaapi {
                        encode: true,
                        decode: DecodeCaps::baseline(),
                        tonemap: false,
                        placebo: false,
                        ..Default::default()
                    }
                },
                &hevc,
                Some("smpte2084"),
                Deinterlace::None
            ),
            Pipeline::VaapiEncode
        );
        assert_eq!(tone_map(accel.vaapi, None), None);
    }

    #[test]
    fn software_hdr_lut_filter_handles_square_anamorphic_and_deinterlace() {
        let lut = std::path::Path::new("/tmp/pq-mobius-33.cube");
        let square = stream(
            serde_json::json!({"codec_name":"hevc","pix_fmt":"yuv420p10le","width":3840,"height":2160,"sample_aspect_ratio":"1:1"}),
        );
        let filter = software_hdr_lut_filter(&square, 1920, 1080, None, lut).unwrap();
        assert!(filter.starts_with("scale=w='min(iw,1920)':h='min(ih,1080)'"));
        assert!(filter.contains("lut3d=file='/tmp/pq-mobius-33.cube':interp=tetrahedral:bgra_cache=1"));
        assert!(filter.contains("sidedata=mode=delete,setsar=1"));
        assert!(filter.ends_with("format=yuv420p,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709"));

        let anamorphic = stream(
            serde_json::json!({"codec_name":"hevc","pix_fmt":"yuv420p10le","width":1440,"height":1080,"sample_aspect_ratio":"4:3"}),
        );
        let deint = software_hdr_lut_filter(
            &anamorphic,
            1920,
            1080,
            Some("bwdif=mode=send_frame:parity=auto:deint=all,setfield=prog"),
            lut,
        )
        .unwrap();
        assert!(deint.starts_with("bwdif=mode=send_frame:parity=auto:deint=all,setfield=prog,scale=w='trunc(min(iw*sar,"));
        assert!(deint.contains(":bgra_cache=1"));
    }

    #[test]
    fn only_render_nodes_are_accepted_as_devices() {
        for good in ["/dev/dri/renderD128", "/dev/dri/renderD129"] {
            assert!(valid_device(std::path::Path::new(good)), "{good}");
        }
        for bad in [
            "/dev/dri/renderD",
            "/dev/dri/card0",
            "/dev/dri/renderD128,driver=iHD",
            "vaapi=x:/dev/dri/renderD128",
        ] {
            assert!(!valid_device(std::path::Path::new(bad)), "{bad}");
        }
    }

    /// The embedded sample really is HDR10 with the metadata tonemap_vaapi needs.
    #[test]
    fn embedded_probe_is_an_hevc_hdr10_bitstream() {
        for sample in [
            HDR10_PROBE,
            PROBE_H264,
            PROBE_HEVC8,
            PROBE_VP9_8,
            PROBE_VP9_10,
            PROBE_AV1_8,
            PROBE_AV1_10,
        ] {
            assert!(!sample.is_empty() && sample.len() < 4096);
        }
        assert!(HDR10_PROBE.starts_with(&[0, 0, 0, 1]));
        // HEVC SEI prefix NAL (type 39) carrying mastering display (137) and
        // content light level (144) payloads.
        let sei = HDR10_PROBE
            .windows(6)
            .filter(|w| w[..4] == [0, 0, 1, 0x4e] && w[4] == 1)
            .count();
        assert!(sei > 0, "no SEI prefix NAL");
        assert!(HDR10_PROBE.windows(2).any(|w| w == [137, 24]));
        assert!(HDR10_PROBE.windows(2).any(|w| w == [144, 4]));
    }
}
