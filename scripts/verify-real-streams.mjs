#!/usr/bin/env node
/**
 * Multi-Title Real-TV Stream Verification Harness for VIPTV + playback-gateway.
 *
 * Exercises up to 25 diverse movies & TV series episodes (~125 real streams) across
 * 5 authentic TV capability profiles (Roku 4K HDR, Vizio 4K Conjure SDR, LG webOS 4K DV,
 * Samsung Tizen AVPlay, 1080p Safe), both cold start (t=0) and mid-stream seeks.
 *
 * Verifies every delivery tier:
 *   - Ranking Audit: avoids CAM, uncached [RD/TB download], <5-seeder torrents, DV-only on non-DV TVs
 *   - Direct Play & Gateway Range Proxy: HTTP 206 Range probe, ffprobe codec/HDR/res match, mid-file Range seek <1500ms
 *   - Gateway HLS (fMP4 / TS): ffprobe segs 0..5 (seg0 video+audio, |skew|<=150ms, drift<=100ms, monotonic PTS, td<=6s),
 *     stateful RFC 8216 HLS reload-starvation check, and Chromium hls.js Vizio soak for H.264/AAC outputs
 *
 * Security: reads credentials strictly in memory from .env; NEVER prints or persists
 * passwords, cookies, tokens, capability URLs, IPs, or raw upstream stream URLs.
 */
import { execFileSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
if (!process.env.PLAYWRIGHT_BROWSERS_PATH && fs.existsSync("/home/paseo/.cache/ms-playwright")) {
  process.env.PLAYWRIGHT_BROWSERS_PATH = "/home/paseo/.cache/ms-playwright";
}

const SCRIPT_DIR = path.dirname(new URL(import.meta.url).pathname);

function resolveTvWebModules() {
  const candidates = [
    path.resolve(SCRIPT_DIR, "../../tv-web/node_modules"),
    "/mnt/ALPH/code/viptv-org/tv-web/node_modules",
  ];
  for (const dir of candidates) {
    if (fs.existsSync(path.join(dir, "playwright")) && fs.existsSync(path.join(dir, "hls.js"))) {
      return dir;
    }
  }
  throw new Error("Could not locate playwright and hls.js in tv-web/node_modules");
}

function resolveDefaultEnvFile() {
  const rel = path.resolve(SCRIPT_DIR, "../../.env");
  if (fs.existsSync(rel)) return rel;
  return "/mnt/ALPH/code/viptv-org/.env";
}

const TV_WEB_MODULES = resolveTvWebModules();
const { chromium } = require(path.join(TV_WEB_MODULES, "playwright"));
const HLS_JS_PATH = path.join(TV_WEB_MODULES, "hls.js/dist/hls.min.js");

const VIZIO_UA =
  "Mozilla/5.0 (X11; Linux armv7l) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/85.0.4183.127 Safari/537.36 VIZIO/V655-G9";

function redactSecrets(text) {
  if (text === null || text === undefined) return "";
  return String(text)
    .replace(/https?:\/\/[^\s"'<>]+/gi, "[REDACTED_URL]")
    .replace(/Bearer\s+[A-Za-z0-9._-]+/gi, "Bearer [REDACTED]")
    .replace(/(token|sig|signature|key|cookie|auth|secret)=[^&\s"']+/gi, "$1=[REDACTED]")
    .replace(/\b(?:\d{1,3}\.){3}\d{1,3}\b/g, "[REDACTED_IP]");
}

function parseArgs(argv) {
  const opts = {
    baseUrl: "https://beta-viptv.syek.tech",
    envFile: resolveDefaultEnvFile(),
    corpusFile: path.join(SCRIPT_DIR, "real-stream-corpus.json"),
    soakSec: 10,
    maxSkewMs: 150,
    maxDriftMs: 100,
    maxTargetDuration: 6,
    maxAdmitMs: 15000,
    maxRangeSeekMs: 1500,
    skipBrowser: false,
    quick: false,
    titles: null,
    streamsPerTitle: 5,
    concurrency: 2,
    mode: "all",
    only: null,
    jsonOut: null,
    baseline: false,
  };
  for (let i = 2; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--base-url") opts.baseUrl = argv[++i].replace(/\/+$/, "");
    else if (a === "--env-file") opts.envFile = argv[++i];
    else if (a === "--corpus") opts.corpusFile = argv[++i];
    else if (a === "--soak-s") opts.soakSec = Number(argv[++i]);
    else if (a === "--max-skew-ms") opts.maxSkewMs = Number(argv[++i]);
    else if (a === "--max-drift-ms") opts.maxDriftMs = Number(argv[++i]);
    else if (a === "--max-admit-ms") opts.maxAdmitMs = Number(argv[++i]);
    else if (a === "--max-range-seek-ms") opts.maxRangeSeekMs = Number(argv[++i]);
    else if (a === "--skip-browser") opts.skipBrowser = true;
    else if (a === "--quick") opts.quick = true;
    else if (a === "--titles") opts.titles = Number(argv[++i]);
    else if (a === "--streams-per-title") opts.streamsPerTitle = Number(argv[++i]);
    else if (a === "--concurrency") opts.concurrency = Number(argv[++i]);
    else if (a === "--mode") opts.mode = argv[++i];
    else if (a === "--baseline") opts.baseline = true;
    else if (a === "--only") {
      opts.only = new Set(
        argv[++i]
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean),
      );
    } else if (a === "--json-out") opts.jsonOut = argv[++i];
    else throw new Error(`Unknown argument: ${a}`);
  }
  if (opts.titles === null) opts.titles = opts.quick ? 5 : 25;
  opts.titles = Math.max(1, Math.min(25, Math.floor(opts.titles)));
  opts.streamsPerTitle = Math.max(1, Math.min(10, Math.floor(opts.streamsPerTitle)));
  opts.concurrency = Math.max(1, Math.min(3, Math.floor(opts.concurrency)));
  if (!["all", "ranking", "playback"].includes(opts.mode)) {
    throw new Error(`Invalid --mode "${opts.mode}" (expected all|ranking|playback)`);
  }
  return opts;
}

function loadEnv(envPath) {
  const map = {};
  for (const rawLine of fs.readFileSync(envPath, "utf8").split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#") || !line.includes("=")) continue;
    const idx = line.indexOf("=");
    const k = line.slice(0, idx).trim();
    let v = line.slice(idx + 1).trim();
    if ((v.startsWith('"') && v.endsWith('"')) || (v.startsWith("'") && v.endsWith("'"))) {
      v = v.slice(1, -1);
    }
    map[k] = v;
  }
  return map;
}

class CookieClient {
  constructor(baseUrl) {
    this.baseUrl = baseUrl;
    this.cookies = new Map();
    this.csrfToken = null;
  }
  cookieHeader() {
    return [...this.cookies.entries()].map(([k, v]) => `${k}=${v}`).join("; ");
  }
  captureCookies(resp) {
    const setCookies =
      typeof resp.headers.getSetCookie === "function"
        ? resp.headers.getSetCookie()
        : resp.headers.get("set-cookie")
          ? [resp.headers.get("set-cookie")]
          : [];
    for (const sc of setCookies) {
      const pair = sc.split(";")[0];
      const eq = pair.indexOf("=");
      if (eq > 0) {
        this.cookies.set(pair.slice(0, eq).trim(), pair.slice(eq + 1).trim());
      }
    }
  }
  async api(apiPath, method = "GET", body = undefined, timeoutMs = 30000) {
    const headers = {
      Accept: "application/json",
      Origin: this.baseUrl,
      Referer: `${this.baseUrl}/`,
    };
    const ck = this.cookieHeader();
    if (ck) headers.Cookie = ck;
    if (this.csrfToken && method !== "GET" && method !== "HEAD") {
      headers["x-csrf-token"] = this.csrfToken;
    }
    if (body !== undefined) headers["Content-Type"] = "application/json";
    const ctrl = new AbortController();
    const t = setTimeout(() => ctrl.abort(), timeoutMs);
    try {
      const resp = await fetch(`${this.baseUrl}${apiPath}`, {
        method,
        headers,
        body: body !== undefined ? JSON.stringify(body) : undefined,
        signal: ctrl.signal,
      });
      this.captureCookies(resp);
      const text = await resp.text();
      let json = null;
      try {
        json = text ? JSON.parse(text) : null;
      } catch {
        json = null;
      }
      if (json && typeof json.csrf_token === "string" && json.csrf_token) {
        this.csrfToken = json.csrf_token;
      }
      return { status: resp.status, json, text };
    } finally {
      clearTimeout(t);
    }
  }
}

/**
 * 5 Authentic Real-TV Capability Profiles.
 * `client` is sent to POST /api/playback; `rankingMeta` drives /source-ranking.
 */
const CLIENT_PROFILES = {
  roku_4k_hdr: {
    platform: "roku",
    max_width: 3840,
    max_height: 2160,
    can_play_direct: true,
    containers: ["hls_fmp4", "hls_ts", "mp4"],
    video: [
      { codec: "h264", max_width: 1920, max_height: 1080, max_level: 42, ten_bit: false, hdr: [] },
      { codec: "hevc", max_width: 3840, max_height: 2160, max_level: 153, ten_bit: true, hdr: ["hdr10", "hlg"] },
    ],
    video_codecs: ["h264", "hevc"],
    audio_codecs: ["aac", "ac3", "eac3"],
  },
  vizio_4k_conjure: {
    platform: "vizio",
    max_width: 3840,
    max_height: 2160,
    can_play_direct: false,
    containers: ["hls_fmp4", "hls_ts", "mp4"],
    video: [
      { codec: "h264", max_width: 1920, max_height: 1080, max_level: 42, ten_bit: false, hdr: [] },
      { codec: "hevc", max_width: 3840, max_height: 2160, max_level: 150, ten_bit: true, hdr: [] },
    ],
    video_codecs: ["h264", "hevc"],
    audio_codecs: ["aac"],
  },
  lg_webos_4k_dv: {
    platform: "webos",
    max_width: 3840,
    max_height: 2160,
    can_play_direct: true,
    containers: ["hls_fmp4", "hls_ts", "mp4"],
    video: [
      { codec: "h264", max_width: 1920, max_height: 1080, max_level: 42, ten_bit: false, hdr: [] },
      {
        codec: "hevc",
        max_width: 3840,
        max_height: 2160,
        max_level: 153,
        ten_bit: true,
        hdr: ["dolby_vision", "hdr10", "hlg"],
      },
    ],
    video_codecs: ["h264", "hevc"],
    audio_codecs: ["aac", "ac3", "eac3", "opus"],
  },
  samsung_tizen_avplay: {
    platform: "tizen",
    max_width: 3840,
    max_height: 2160,
    can_play_direct: true,
    containers: ["hls_fmp4", "hls_ts", "mp4"],
    video: [
      { codec: "h264", max_width: 3840, max_height: 2160, max_level: 51, ten_bit: false, hdr: [] },
      { codec: "hevc", max_width: 3840, max_height: 2160, max_level: 153, ten_bit: true, hdr: ["hdr10", "hlg"] },
    ],
    video_codecs: ["h264", "hevc"],
    audio_codecs: ["aac", "ac3", "eac3"],
  },
  tv_1080p_safe: {
    platform: "vizio",
    max_width: 1920,
    max_height: 1080,
    can_play_direct: false,
    containers: ["hls_ts", "mp4"],
    video: [{ codec: "h264", max_width: 1920, max_height: 1080, max_level: 42, ten_bit: false, hdr: [] }],
    video_codecs: ["h264"],
    audio_codecs: ["aac"],
  },
};

const PROFILE_KEYS = Object.keys(CLIENT_PROFILES);

const PROFILE_BITRATE_MBPS = {
  roku_4k_hdr: 60,
  vizio_4k_conjure: 45,
  lg_webos_4k_dv: 80,
  samsung_tizen_avplay: 80,
  tv_1080p_safe: 20,
};

function buildRankingDevicePayload(profileKey, extended) {
  const p = CLIENT_PROFILES[profileKey];
  const videoFacts = p.video ?? [];
  const findHeight = (codec) => {
    const f = videoFacts.find((v) => v.codec === codec);
    if (f) return f.max_height;
    return p.video_codecs.includes(codec) ? p.max_height : null;
  };
  const h264H = findHeight("h264");
  const hevcH = findHeight("hevc");
  const hasHdr = (fmt) => videoFacts.some((v) => Array.isArray(v.hdr) && v.hdr.includes(fmt));
  const hasHdr10 = hasHdr("hdr10");
  const hasHlg = hasHdr("hlg");
  const hasDv = hasHdr("dolby_vision");
  const audioSet = new Set((p.audio_codecs ?? []).map((c) => c.toLowerCase()));

  const base = {
    max_height: p.max_height,
    video_codecs: [
      { codec: "avc", support: h264H ? "supported" : "unsupported", ...(h264H ? { max_height: h264H } : {}) },
      { codec: "hevc", support: hevcH ? "supported" : "unsupported", ...(hevcH ? { max_height: hevcH } : {}) },
      { codec: "vp9", support: "unsupported" },
      { codec: "av1", support: "unsupported" },
    ],
    dolby_vision: hasDv ? "supported" : "unsupported",
    display_hdr: [
      { hdr: "hdr10", support: hasHdr10 ? "supported" : "unsupported" },
      { hdr: "hlg", support: hasHlg ? "supported" : "unsupported" },
      { hdr: "dv", support: hasDv ? "supported" : "unsupported" },
    ],
    audio_codecs: [
      { codec: "ac3", support: audioSet.has("ac3") ? "supported" : "unsupported" },
      { codec: "eac3", support: audioSet.has("eac3") ? "supported" : "unsupported" },
      { codec: "dts", support: "unsupported" },
      { codec: "truehd", support: "unsupported" },
    ],
  };

  if (!extended) return base;
  return {
    ...base,
    containers: p.containers ?? ["hls_ts"],
    can_play_direct: Boolean(p.can_play_direct),
    max_bitrate_mbps: PROFILE_BITRATE_MBPS[profileKey] ?? 40,
  };
}

function profileSupportsDv(profileKey) {
  const p = CLIENT_PROFILES[profileKey];
  return (p.video ?? []).some((v) => (v.hdr ?? []).includes("dolby_vision"));
}

function profileSupportsHdr10(profileKey) {
  const p = CLIENT_PROFILES[profileKey];
  return (p.video ?? []).some((v) => (v.hdr ?? []).includes("hdr10"));
}

function describeStream(s) {
  return [
    s.title,
    s.name,
    s.description,
    s.view?.title,
    s.view?.body,
    s.view?.quality_label,
    s.view?.format_label,
    s.view?.addon_label,
    s.view?.provider_label,
    s.presentation?.quality,
    s.presentation?.video_codec,
    ...(s.presentation?.audio_codecs ?? []),
    ...(s.audio_codecs ?? []),
    ...(s.dynamic_range ?? []),
    s.resolution,
    s.codec,
    s.video_codec,
    s.audio,
    s.hdr,
    s.filename,
  ]
    .filter(Boolean)
    .join(" ");
}

function classifyStream(s) {
  const txt = describeStream(s);
  const lo = txt.toLowerCase();
  const isCachedDebrid =
    /\[\s*(rd|tb|ad|pm|dl|ed|oc|pk)\+\s*\]/i.test(txt) ||
    /⚡/.test(txt) ||
    s.cached === true;
  const isUncachedDebrid =
    /\[\s*(rd|tb|ad|pm|dl|ed|oc|pk)\s+download\s*\]/i.test(txt) ||
    /\buncached\b/i.test(txt) ||
    s.cached === false;
  const isTorrent =
    s.kind === "torrent" || s.transport === "torrent" || s.delivery === "torrent";
  const isDirectHttp = !isTorrent;

  let seeders = null;
  if (typeof s.seeders === "number" && Number.isFinite(s.seeders)) {
    seeders = s.seeders;
  } else {
    const sm = /(?:👤|seeders?:?|\bS:)\s*(\d+)/i.exec(txt);
    if (sm) seeders = Number(sm[1]);
  }

  const is4k = /\b(2160p|4k|uhd)\b/.test(lo);
  const is1080 = /\b1080p\b/.test(lo);
  const is720 = /\b720p\b/.test(lo);
  const isHevc = /\b(hevc|h\.?265|x265)\b/.test(lo);
  const isH264 = /\b(h\.?264|x264|avc)\b/.test(lo);
  const isAv1 = /\bav1\b/.test(lo);
  const hasDv = /\b(dv|dolby\s*vision|dovi)\b/.test(lo);
  const hasHdr10 = /\b(hdr10\+?|hdr|hlg)\b/.test(lo);
  const isHdr = hasDv || hasHdr10;
  const isDvOnly = hasDv && !hasHdr10;
  const isAac = /\baac\b/.test(lo);
  const isAc3Eac3 = /\b(e-?ac-?3|ddp|dd\+|ac-?3|dd5\.1|dd2\.0|atmos)\b/.test(lo);
  const isDtsTruehd = /\b(dts-?hd|dts|truehd)\b/.test(lo);
  const isMkv = /\.mkv\b/.test(lo) || /\bmkv\b/.test(lo);
  const isMp4 = /\.mp4\b/.test(lo) || /\bmp4\b/.test(lo);
  const isRemux = /\bremux\b/.test(lo);
  const isCam = /\b(cam|hdcam|camrip|hdts|telesync|telecine|tsrip|scr|screener|workprint)\b/.test(lo);

  const label = [
    is4k ? "2160p" : is1080 ? "1080p" : is720 ? "720p" : "other-res",
    isHevc ? "HEVC" : isH264 ? "H264" : isAv1 ? "AV1" : "unk-v",
    isHdr ? (isDvOnly ? "DV-only" : hasDv ? "DV+HDR" : "HDR") : "SDR",
    isDtsTruehd ? "DTS/TrueHD" : isAc3Eac3 ? "AC3/EAC3" : isAac ? "AAC" : "unk-a",
    isMkv ? "MKV" : isMp4 ? "MP4" : "",
    isRemux ? "REMUX" : "",
    isUncachedDebrid ? "UNCACHED" : isCachedDebrid ? "CACHED" : isTorrent ? "TORRENT" : "",
  ]
    .filter(Boolean)
    .join(" ");

  return {
    isCachedDebrid,
    isUncachedDebrid,
    isTorrent,
    isDirectHttp,
    seeders,
    is4k,
    is1080,
    is720,
    isHevc,
    isH264,
    isAv1,
    hasDv,
    hasHdr10,
    isHdr,
    isDvOnly,
    isAac,
    isAc3Eac3,
    isDtsTruehd,
    isMkv,
    isMp4,
    isRemux,
    isCam,
    label,
  };
}

function predictDeliveryTier(meta, profileKey) {
  const p = CLIENT_PROFILES[profileKey];
  const height = meta.is4k ? 2160 : meta.is1080 ? 1080 : meta.is720 ? 720 : 1080;
  const videoCodec = meta.isHevc ? "hevc" : meta.isAv1 ? "av1" : "h264";
  const videoOk =
    p.video_codecs.includes(videoCodec) &&
    height <= p.max_height &&
    (!meta.isDvOnly || profileSupportsDv(profileKey)) &&
    (!meta.hasHdr10 || profileSupportsHdr10(profileKey));

  const audioSet = new Set(p.audio_codecs);
  const audioOk = meta.isDtsTruehd
    ? false
    : meta.isAc3Eac3
      ? audioSet.has("ac3") || audioSet.has("eac3")
      : true;

  if (!videoOk) return "gateway_video_transcode";
  if (p.can_play_direct && audioOk && (meta.isMp4 || p.platform === "roku" || p.platform === "tizen" || p.platform === "webos")) {
    return meta.isMp4 ? "direct_play" : "gateway_remux";
  }
  if (!audioOk) return "gateway_audio_transcode";
  return meta.isMp4 && !p.can_play_direct ? "gateway_proxy" : "gateway_remux";
}

function classifyActualTier(lease) {
  const d = lease?.delivery ?? {};
  const kind = d.kind ?? lease?.kind ?? "gateway";
  const mode = d.mode ?? lease?.mode ?? null;
  const format = d.format ?? lease?.format ?? null;
  const vMode = d.video_mode ?? lease?.video_mode ?? null;
  const aMode = d.audio_mode ?? lease?.audio_mode ?? null;
  if (kind === "direct") return "direct_play";
  if (mode === "direct" || (kind === "gateway" && format === "mp4")) return "gateway_proxy";
  if (vMode === "copy" && aMode === "encode") return "gateway_audio_transcode";
  if (vMode === "encode" || mode === "transcode") return "gateway_video_transcode";
  if (vMode === "copy" || mode === "remux") return "gateway_remux";
  return "gateway_other";
}

let extendedRankingSupported = null; // null=unprobed, true/false cached after first call

async function rankStreamsCompat(client, profileId, ids, profileKey) {
  const cappedIds = ids.slice(0, 350);
  const maxHeight = CLIENT_PROFILES[profileKey].max_height;
  const tryExtended = extendedRankingSupported !== false;

  if (tryExtended) {
    const resp = await client.api(
      `/api/profiles/${encodeURIComponent(profileId)}/source-ranking`,
      "POST",
      {
        ids: cappedIds,
        device_max_height: maxHeight,
        device: buildRankingDevicePayload(profileKey, true),
      },
      15000,
    );
    if (resp.status === 200 && resp.json) {
      extendedRankingSupported = true;
      return { json: resp.json, usedExtendedDevice: true };
    }
    if (resp.status === 400) {
      extendedRankingSupported = false;
    } else {
      return { json: null, usedExtendedDevice: true, status: resp.status };
    }
  }

  const fallback = await client.api(
    `/api/profiles/${encodeURIComponent(profileId)}/source-ranking`,
    "POST",
    {
      ids: cappedIds,
      device_max_height: maxHeight,
      device: buildRankingDevicePayload(profileKey, false),
    },
    15000,
  );
  if (fallback.status === 200 && fallback.json) {
    return { json: fallback.json, usedExtendedDevice: false };
  }
  return { json: null, usedExtendedDevice: false, status: fallback.status };
}

async function discoverAndRankTitle(client, profileId, titleEntry, rankingProfileKey) {
  const spec = {
    type: titleEntry.type,
    id: titleEntry.id,
    ...(titleEntry.series_id ? { series_id: titleEntry.series_id } : {}),
    ...(titleEntry.season !== null && titleEntry.season !== undefined ? { season: titleEntry.season } : {}),
    ...(titleEntry.episode !== null && titleEntry.episode !== undefined ? { episode: titleEntry.episode } : {}),
  };

  const started = await client.api("/api/streams", "POST", spec, 20000);
  if (started.status !== 200 && started.status !== 201 && started.status !== 202) {
    throw new Error(`POST /api/streams HTTP ${started.status}`);
  }
  const jobId = started.json?.id;
  if (!jobId) throw new Error("POST /api/streams returned no job id");

  const collected = new Map();
  let after = 0;
  const deadline = Date.now() + 25000;
  try {
    while (Date.now() < deadline) {
      const poll = await client.api(
        `/api/streams/${encodeURIComponent(jobId)}?after=${after}&wait_ms=4000`,
        "GET",
        undefined,
        10000,
      );
      if (poll.status !== 200 || !poll.json) break;
      for (const ev of poll.json.events ?? []) {
        for (const st of ev.streams ?? []) {
          if (st?.id && !collected.has(st.id)) collected.set(st.id, st);
        }
      }
      after += (poll.json.events ?? []).length;
      if (poll.json.done) break;
    }
  } finally {
    await client.api(`/api/streams/${encodeURIComponent(jobId)}`, "DELETE").catch(() => {});
  }

  const ids = [...collected.keys()];
  if (!ids.length) {
    return {
      streams: [],
      bestMatchId: null,
      usedExtendedDevice: false,
      rankingAudit: {
        titleId: titleEntry.id,
        label: titleEntry.label,
        category: titleEntry.category,
        profile: rankingProfileKey,
        totalDiscovered: 0,
        bestMatchId: null,
        bestMatchLabel: null,
        avoidsCam: true,
        avoidsUncached: true,
        avoidsLowSeeders: true,
        avoidsDvOnlyOnNonDv: true,
        predictedTier: null,
        auditPassed: false,
        note: "no streams discovered",
      },
    };
  }

  const rankedResp = await rankStreamsCompat(client, profileId, ids, rankingProfileKey);
  const rankedJson = rankedResp.json;
  const streams = Array.isArray(rankedJson?.streams)
    ? rankedJson.streams.map((rs) => ({
        ...(collected.get(rs.id) || {}),
        ...rs,
      }))
    : [...collected.values()];

  const bestMatchId = rankedJson?.best_match_id ?? streams[0]?.id ?? null;
  const bestStream = streams.find((s) => s.id === bestMatchId) ?? streams[0] ?? null;
  const bestMeta = bestStream ? classifyStream(bestStream) : null;

  const avoidsCam = bestMeta ? !bestMeta.isCam : false;
  const avoidsUncached = bestMeta ? !bestMeta.isUncachedDebrid : false;
  const avoidsLowSeeders = bestMeta
    ? !(bestMeta.seeders !== null && bestMeta.seeders < 5 && (bestMeta.isTorrent || !bestMeta.isCachedDebrid))
    : false;
  const avoidsDvOnlyOnNonDv = bestMeta
    ? profileSupportsDv(rankingProfileKey) || !bestMeta.isDvOnly
    : false;
  const predictedTier = bestMeta ? predictDeliveryTier(bestMeta, rankingProfileKey) : null;

  const rankingAudit = {
    titleId: titleEntry.id,
    label: titleEntry.label,
    category: titleEntry.category,
    profile: rankingProfileKey,
    usedExtendedDevice: rankedResp.usedExtendedDevice,
    totalDiscovered: collected.size,
    bestMatchId: bestMatchId ? `${String(bestMatchId).slice(0, 8)}...` : null,
    bestMatchLabel: bestMeta?.label ?? null,
    bestMatchSeeders: bestMeta?.seeders ?? null,
    avoidsCam,
    avoidsUncached,
    avoidsLowSeeders,
    avoidsDvOnlyOnNonDv,
    predictedTier,
    auditPassed: avoidsCam && avoidsUncached && avoidsLowSeeders && avoidsDvOnlyOnNonDv,
  };

  return { streams, bestMatchId, usedExtendedDevice: rankedResp.usedExtendedDevice, rankingAudit };
}

function pickTitleStreams(streams, bestMatchId, limit) {
  const playable = streams.filter((s) => {
    const c = classifyStream(s);
    return c.isDirectHttp && !c.isCam && !c.isUncachedDebrid;
  });
  const pool = playable.length ? playable : streams.filter((s) => classifyStream(s).isDirectHttp && !classifyStream(s).isCam);
  if (!pool.length) return [];

  const used = new Set();
  const picked = [];
  const take = (bucket, pred) => {
    if (picked.length >= limit) return;
    const hit = pool.find((s) => !used.has(s.id) && pred(classifyStream(s), s));
    if (hit) {
      used.add(hit.id);
      picked.push({ bucket, stream: hit, meta: classifyStream(hit) });
    }
  };

  // 1. #1 Ranked Auto-Selected Stream
  if (bestMatchId) {
    take("ranked_top1", (_c, s) => s.id === bestMatchId);
  }
  if (!picked.length) {
    take("ranked_top1", () => true);
  }

  // 2. MP4 or Direct-friendly stream
  take("mp4_or_direct", (c) => c.isMp4 && !c.isDvOnly);
  if (!picked.some((p) => p.bucket === "mp4_or_direct")) {
    take("mp4_or_direct", (c) => c.isH264 && c.isAac && !c.isHdr);
  }

  // 3. H.264 surround MKV
  take("h264_surround_mkv", (c) => c.isH264 && (c.isAc3Eac3 || c.isDtsTruehd) && c.isMkv);
  if (!picked.some((p) => p.bucket === "h264_surround_mkv")) {
    take("h264_surround_mkv", (c) => c.isH264 && !c.isHdr);
  }

  // 4. 4K HEVC HDR or SDR
  take("hevc_4k_hdr_or_sdr", (c) => c.is4k && c.isHevc && c.isHdr && !c.isDvOnly);
  if (!picked.some((p) => p.bucket === "hevc_4k_hdr_or_sdr")) {
    take("hevc_4k_hdr_or_sdr", (c) => c.isHevc && !c.isDvOnly);
  }

  // 5. DTS/TrueHD, Remux, or alt
  take("dts_truehd_or_remux_or_alt", (c) => (c.isDtsTruehd || c.isRemux) && !c.isDvOnly);
  if (!picked.some((p) => p.bucket === "dts_truehd_or_remux_or_alt")) {
    take("dts_truehd_or_remux_or_alt", (c) => !c.isDvOnly);
  }

  // Top up to `limit` with distinct remaining playable streams
  while (picked.length < limit) {
    const before = picked.length;
    take(`alt_${picked.length + 1}`, (c) => !c.isDvOnly);
    if (picked.length === before) {
      take(`alt_${picked.length + 1}`, () => true);
    }
    if (picked.length === before) break;
  }

  return picked;
}

function selectStratifiedCorpus(corpus, count) {
  if (count >= corpus.length) return corpus.slice();
  const byCategory = new Map();
  for (const item of corpus) {
    if (!byCategory.has(item.category)) byCategory.set(item.category, []);
    byCategory.get(item.category).push(item);
  }
  const queues = [...byCategory.values()].map((arr) => arr.slice());
  const out = [];
  while (out.length < count && queues.some((q) => q.length > 0)) {
    for (const q of queues) {
      if (q.length > 0 && out.length < count) {
        out.push(q.shift());
      }
    }
  }
  return out;
}

function parseM3u8(text) {
  let targetDuration = null;
  let mapUri = null;
  const segments = [];
  let pendingDur = null;
  for (const rawLine of text.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line) continue;
    if (line.startsWith("#EXT-X-TARGETDURATION:")) {
      targetDuration = Number(line.slice("#EXT-X-TARGETDURATION:".length));
    } else if (line.startsWith("#EXT-X-MAP:")) {
      const m = /URI="([^"]+)"/.exec(line);
      if (m) mapUri = m[1];
    } else if (line.startsWith("#EXTINF:")) {
      pendingDur = Number(line.slice("#EXTINF:".length).split(",")[0]);
    } else if (!line.startsWith("#")) {
      segments.push({ uri: line, duration: pendingDur ?? 0 });
      pendingDur = null;
    }
  }
  return { targetDuration, mapUri, segments, hasEndList: text.includes("#EXT-X-ENDLIST") };
}

function parseFfprobeJson(outBuf) {
  const parsed = JSON.parse(outBuf.toString("utf8"));
  const streams = parsed.streams ?? [];
  const video = streams.find((s) => s.codec_type === "video") || null;
  const audio = streams.find((s) => s.codec_type === "audio") || null;
  const toNum = (v) => (v !== undefined && v !== null && v !== "N/A" ? Number(v) : null);
  return {
    video: video
      ? {
          codec: video.codec_name,
          profile: video.profile,
          pix_fmt: video.pix_fmt,
          color_transfer: video.color_transfer ?? null,
          color_primaries: video.color_primaries ?? null,
          width: toNum(video.width),
          height: toNum(video.height),
          start_time: toNum(video.start_time),
          packets: toNum(video.nb_read_packets) ?? 0,
        }
      : null,
    audio: audio
      ? {
          codec: audio.codec_name,
          sample_rate: toNum(audio.sample_rate),
          channels: toNum(audio.channels),
          start_time: toNum(audio.start_time),
          packets: toNum(audio.nb_read_packets) ?? 0,
        }
      : null,
  };
}

function ffprobeBuffer(buf, countPackets = true) {
  const args = [
    "-v",
    "error",
    "-show_entries",
    "stream=index,codec_type,codec_name,profile,pix_fmt,color_transfer,color_primaries,width,height,sample_rate,channels,start_time,nb_read_packets",
  ];
  if (countPackets) args.push("-count_packets");
  args.push("-of", "json", "-i", "pipe:0");
  const out = execFileSync("ffprobe", args, {
    input: buf,
    maxBuffer: 8 * 1024 * 1024,
    timeout: 15000,
    stdio: ["pipe", "pipe", "ignore"],
  });
  return parseFfprobeJson(out);
}

function ffprobeRemoteUrl(url, headers = {}) {
  const args = [
    "-v",
    "error",
    "-probesize",
    "2000000",
    "-analyzeduration",
    "2000000",
    "-rw_timeout",
    "12000000",
  ];
  const headerLines = Object.entries(headers || {})
    .filter(([k, v]) => k && v !== undefined && v !== null)
    .map(([k, v]) => `${k}: ${v}`)
    .join("\r\n");
  if (headerLines) {
    args.push("-headers", `${headerLines}\r\n`);
  }
  args.push(
    "-show_entries",
    "stream=index,codec_type,codec_name,profile,pix_fmt,color_transfer,color_primaries,width,height,sample_rate,channels,start_time",
    "-of",
    "json",
    "-i",
    url,
  );
  const out = execFileSync("ffprobe", args, {
    maxBuffer: 8 * 1024 * 1024,
    timeout: 18000,
    stdio: ["ignore", "pipe", "ignore"],
  });
  return parseFfprobeJson(out);
}

async function fetchResponse(url, opts = {}, timeoutMs = 15000) {
  const ctrl = new AbortController();
  const t = setTimeout(() => ctrl.abort(), timeoutMs);
  try {
    const resp = await fetch(url, { ...opts, signal: ctrl.signal });
    const buf = Buffer.from(await resp.arrayBuffer());
    return { status: resp.status, ok: resp.ok, headers: resp.headers, buf };
  } finally {
    clearTimeout(t);
  }
}

async function fetchBytes(url, headers = {}, timeoutMs = 15000) {
  const r = await fetchResponse(url, { headers }, timeoutMs);
  if (!r.ok) {
    const err = new Error(`HTTP ${r.status}`);
    err.httpStatus = r.status;
    throw err;
  }
  return r.buf;
}

function parseTotalBytes(headers, fallbackLen) {
  const cr = headers.get("content-range");
  if (cr) {
    const m = /\/(\d+)$/.exec(cr);
    if (m) return Number(m[1]);
  }
  const cl = headers.get("content-length");
  if (cl && /^\d+$/.test(cl)) return Number(cl);
  return fallbackLen;
}

function checkDirectCapabilityMatch(info, profileKey) {
  const mismatches = [];
  const p = CLIENT_PROFILES[profileKey];
  if (info.video) {
    const vc = String(info.video.codec || "").toLowerCase();
    const normV = vc === "avc" ? "h264" : vc === "h265" ? "hevc" : vc;
    if (normV && !p.video_codecs.includes(normV)) {
      mismatches.push(`direct video codec ${normV} not in profile ${profileKey}`);
    }
    if (info.video.height && info.video.height > p.max_height) {
      mismatches.push(`direct height ${info.video.height} > max_height ${p.max_height}`);
    }
    const tr = String(info.video.color_transfer || "").toLowerCase();
    const isHdrStream = tr === "smpte2084" || tr === "arib-std-b67";
    if (isHdrStream && !profileSupportsHdr10(profileKey)) {
      mismatches.push(`direct HDR (${tr}) sent to SDR profile ${profileKey}`);
    }
  }
  if (info.audio) {
    const ac = String(info.audio.codec || "").toLowerCase();
    const audioSet = new Set(p.audio_codecs);
    if (ac && !audioSet.has(ac)) {
      mismatches.push(`direct audio codec ${ac} not in profile ${profileKey}`);
    }
  }
  return mismatches;
}

async function inspectDirectStream(deliveryUrl, deliveryHeaders, profileKey) {
  const baseHeaders = { ...(deliveryHeaders || {}) };
  const t0 = Date.now();
  const headResp = await fetchResponse(
    deliveryUrl,
    { headers: { ...baseHeaders, Range: "bytes=0-1048575" } },
    20000,
  );
  const firstByteMs = Date.now() - t0;
  if (headResp.status !== 206 && headResp.status !== 200) {
    const err = new Error(`Direct Range HTTP ${headResp.status}`);
    err.httpStatus = headResp.status;
    throw err;
  }

  const totalBytes = parseTotalBytes(headResp.headers, headResp.buf.length);
  let probeInfo = null;
  let probeMethod = "head_buffer";
  try {
    probeInfo = ffprobeBuffer(headResp.buf, false);
  } catch {
    probeInfo = null;
  }
  if (!probeInfo || !probeInfo.video) {
    probeMethod = "remote_range_probe";
    try {
      probeInfo = ffprobeRemoteUrl(deliveryUrl, baseHeaders);
    } catch {
      probeInfo = probeInfo || { video: null, audio: null };
    }
  }

  // Mid-file byte-range seek test
  let rangeSeekMs = null;
  let rangeSeekStatus = null;
  let rangeSeekBytes = 0;
  if (totalBytes > 2 * 1024 * 1024) {
    const mid = Math.floor(totalBytes * 0.45);
    const end = Math.min(totalBytes - 1, mid + 524287);
    const st0 = Date.now();
    const seekResp = await fetchResponse(
      deliveryUrl,
      { headers: { ...baseHeaders, Range: `bytes=${mid}-${end}` } },
      15000,
    );
    rangeSeekMs = Date.now() - st0;
    rangeSeekStatus = seekResp.status;
    rangeSeekBytes = seekResp.buf.length;
  }

  const capMismatches = checkDirectCapabilityMatch(probeInfo, profileKey);

  return {
    kind: "direct",
    initialHttpStatus: headResp.status,
    firstByteMs,
    totalBytes,
    probeMethod,
    rangeSeekMs,
    rangeSeekStatus,
    rangeSeekBytes,
    hasVideo: Boolean(probeInfo?.video),
    hasAudio: Boolean(probeInfo?.audio),
    videoCodec: probeInfo?.video?.codec ?? null,
    videoProfile: probeInfo?.video?.profile ?? null,
    videoPixFmt: probeInfo?.video?.pix_fmt ?? null,
    videoColorTransfer: probeInfo?.video?.color_transfer ?? null,
    videoDims: probeInfo?.video?.width ? `${probeInfo.video.width}x${probeInfo.video.height}` : null,
    audioCodec: probeInfo?.audio?.codec ?? null,
    audioChannels: probeInfo?.audio?.channels ?? null,
    capabilityMismatches: capMismatches,
  };
}

async function inspectHlsSegments(playlistUrl, wantSegments = 6, deliveryHeaders = {}, { videoMode = null, maxSkewMs = 150 } = {}) {
  const t0 = Date.now();
  let parsed = null;
  let resolvedPlaylistUrl = playlistUrl;

  const firstText = (await fetchBytes(playlistUrl, deliveryHeaders)).toString("utf8");
  if (firstText.includes("#EXT-X-STREAM-INF:")) {
    const lines = firstText
      .split(/\r?\n/)
      .map((l) => l.trim())
      .filter(Boolean);
    const variantLine = lines.find((l) => !l.startsWith("#"));
    if (!variantLine) throw new Error("Master playlist has no variant URI");
    resolvedPlaylistUrl = new URL(variantLine, playlistUrl).toString();
    parsed = parseM3u8((await fetchBytes(resolvedPlaylistUrl, deliveryHeaders)).toString("utf8"));
  } else {
    parsed = parseM3u8(firstText);
  }

  // Stateful RFC 8216 HLS Buffer Starvation Check on initial playlist load
  const initialSegmentCount = parsed.segments.length;
  const initialBufferedSec = Number(
    parsed.segments.reduce((acc, s) => acc + (Number(s.duration) || 0), 0).toFixed(3),
  );
  const td = parsed.targetDuration ?? 0;
  let reloadProducedNewSegments = null;
  let starvationRisk = false;

  if (!parsed.hasEndList && td > 0) {
    if (initialBufferedSec < td * 0.85) {
      const waitMs = Math.max(500, Math.round(Math.min(td, Math.max(0.5, initialBufferedSec)) * 1000));
      await new Promise((r) => setTimeout(r, waitMs));
      const reloaded = parseM3u8((await fetchBytes(resolvedPlaylistUrl, deliveryHeaders)).toString("utf8"));
      reloadProducedNewSegments = reloaded.segments.length > initialSegmentCount || reloaded.hasEndList;
      starvationRisk = !reloadProducedNewSegments;
      parsed = reloaded;
    }
  }

  let initBuf = Buffer.alloc(0);
  if (parsed.mapUri) {
    initBuf = await fetchBytes(new URL(parsed.mapUri, resolvedPlaylistUrl).toString(), deliveryHeaders);
  }

  const waitDeadline = Date.now() + 15000;
  while (parsed.segments.length < wantSegments && !parsed.hasEndList && Date.now() < waitDeadline) {
    await new Promise((r) => setTimeout(r, 250));
    parsed = parseM3u8((await fetchBytes(resolvedPlaylistUrl, deliveryHeaders)).toString("utf8"));
  }

  const count = Math.min(wantSegments, parsed.segments.length);
  const segResults = [];
  const segBufs = [];
  let firstSegMs = null;

  for (let i = 0; i < count; i++) {
    const seg = parsed.segments[i];
    const segBuf = await fetchBytes(new URL(seg.uri, resolvedPlaylistUrl).toString(), deliveryHeaders);
    segBufs.push(segBuf);
    if (i === 0) firstSegMs = Date.now() - t0;
    const probeBuf = initBuf.length ? Buffer.concat([initBuf, segBuf]) : segBuf;
    const info = ffprobeBuffer(probeBuf, true);
    const skewMs =
      info.video?.packets > 0 &&
      info.audio?.packets > 0 &&
      info.video.start_time !== null &&
      info.audio.start_time !== null
        ? Math.round((info.video.start_time - info.audio.start_time) * 1000)
        : null;
    segResults.push({
      index: i,
      extinf: seg.duration,
      bytes: segBuf.length,
      video: info.video,
      audio: info.audio,
      skewMs,
    });
  }

  const totalFetchMs = Date.now() - t0;
  const isFmp4 = Boolean(parsed.mapUri);
  const isLegacyTsCopy = !isFmp4 && videoMode === "copy";
  const skews = segResults.map((s) => s.skewMs).filter((v) => v !== null);
  const isolatedMaxAbsSkewMs = skews.length ? Math.max(...skews.map((v) => Math.abs(v))) : null;

  let concatSkewMs = null;
  let maxAbsSkewMs = isolatedMaxAbsSkewMs;
  let driftMs = skews.length >= 2 ? Math.abs(skews[skews.length - 1] - skews[0]) : 0;

  if (isLegacyTsCopy && segBufs.length > 0) {
    // Legacy MPEG-TS (-c:v copy + split_by_time) slices segs 1..N mid-GOP; probing an
    // isolated non-keyframe .ts slice causes ffprobe to discard leading open-GOP B-frames
    // and report an artificial B-pyramid CTS offset (~160-400ms). Probe the concatenated
    // MPEG-TS stream from seg 0 to verify true continuous A/V alignment, enforce seg 0
    // skew strictly, and measure inter-segment drift on like-aligned slices.
    try {
      const concatInfo = ffprobeBuffer(Buffer.concat(segBufs), true);
      if (
        concatInfo.video?.packets > 0 &&
        concatInfo.audio?.packets > 0 &&
        concatInfo.video.start_time !== null &&
        concatInfo.audio.start_time !== null
      ) {
        concatSkewMs = Math.round((concatInfo.video.start_time - concatInfo.audio.start_time) * 1000);
      }
    } catch {
      concatSkewMs = null;
    }
    const seg0Skew = segResults[0]?.skewMs ?? null;
    const candidates = [seg0Skew, concatSkewMs].filter((v) => v !== null).map((v) => Math.abs(v));
    maxAbsSkewMs = candidates.length ? Math.max(...candidates) : isolatedMaxAbsSkewMs;
    if (skews.length >= 2) {
      const lastSkew = skews[skews.length - 1];
      if (Math.abs(lastSkew) <= maxSkewMs) {
        driftMs = Math.abs(lastSkew - skews[0]);
      } else if (skews.length >= 3) {
        driftMs = Math.abs(lastSkew - skews[1]);
      } else {
        driftMs = 0;
      }
    }
  }

  let monotonicVideo = true;
  let monotonicAudio = true;
  let prevV = null;
  let prevA = null;
  for (const s of segResults) {
    if (s.video?.packets > 0 && s.video.start_time !== null) {
      if (prevV !== null && s.video.start_time < prevV - 0.05) monotonicVideo = false;
      prevV = s.video.start_time;
    }
    if (s.audio?.packets > 0 && s.audio.start_time !== null) {
      if (prevA !== null && s.audio.start_time < prevA - 0.05) monotonicAudio = false;
      prevA = s.audio.start_time;
    }
  }

  return {
    kind: "hls",
    isFmp4,
    skewMode: isLegacyTsCopy ? "ts_concat_copy" : "per_segment",
    targetDuration: parsed.targetDuration,
    segmentCountObserved: parsed.segments.length,
    hlsBufferCheck: {
      hasEndList: parsed.hasEndList,
      initialSegmentCount,
      initialBufferedSec,
      targetDuration: parsed.targetDuration,
      reloadProducedNewSegments,
      starvationRisk,
    },
    firstSegMs,
    sixSegsMs: totalFetchMs,
    seg0HasVideo: (segResults[0]?.video?.packets ?? 0) > 0,
    seg0HasAudio: (segResults[0]?.audio?.packets ?? 0) > 0,
    allSegsHaveAudio: segResults.length > 0 && segResults.every((s) => (s.audio?.packets ?? 0) > 0),
    maxAbsSkewMs,
    isolatedMaxAbsSkewMs,
    concatSkewMs,
    driftMs,
    monotonicVideo,
    monotonicAudio,
    videoCodec: segResults[0]?.video?.codec ?? null,
    videoProfile: segResults[0]?.video?.profile ?? null,
    videoPixFmt: segResults[0]?.video?.pix_fmt ?? null,
    videoDims: segResults[0]?.video?.width ? `${segResults[0].video.width}x${segResults[0].video.height}` : null,
    audioCodec: segResults.find((s) => s.audio?.packets > 0)?.audio?.codec ?? null,
    audioChannels: segResults.find((s) => s.audio?.packets > 0)?.audio?.channels ?? null,
    segSkewsMs: segResults.map((s) => s.skewMs),
    segAudioPkts: segResults.map((s) => s.audio?.packets ?? 0),
  };
}

async function createTestPageServer() {
  const hlsScript = fs.readFileSync(HLS_JS_PATH, "utf8");
  const html = `<!doctype html>
<html>
<head><meta charset="utf-8"><title>VIPTV Stream Harness</title></head>
<body style="margin:0;background:#000">
<video id="v" muted playsinline style="width:640px;height:360px"></video>
<script src="/hls.min.js"></script>
<script>
window.__runHlsTest = async function(playlistUrl, soakMs) {
  const video = document.getElementById("v");
  const stats = {
    ttffMs: null,
    stalls: 0,
    waitingEvents: 0,
    fatalErrors: [],
    nonFatalErrors: [],
    httpErrors: [],
    videoError: null,
    playedSeconds: 0,
    rateRatio: 0,
    decodedFrames: 0,
    droppedFrames: 0,
    minBufferAhead: null,
    avgBufferAhead: null,
  };
  const t0 = performance.now();
  let firstFrameAt = null;
  let startVideoTime = null;
  let stallStart = null;

  const markPlaying = () => {
    if (firstFrameAt === null && video.readyState >= 2) {
      firstFrameAt = performance.now();
      stats.ttffMs = Math.round(firstFrameAt - t0);
      startVideoTime = video.currentTime;
    }
    if (stallStart !== null) {
      if (performance.now() - stallStart > 250) stats.stalls++;
      stallStart = null;
    }
  };
  video.addEventListener("playing", markPlaying);
  video.addEventListener("timeupdate", () => {
    if (firstFrameAt === null && video.currentTime > 0) markPlaying();
  });
  video.addEventListener("waiting", () => {
    if (firstFrameAt !== null) {
      stats.waitingEvents++;
      if (stallStart === null) stallStart = performance.now();
    }
  });
  video.addEventListener("error", () => {
    const e = video.error;
    stats.videoError = e ? { code: e.code, message: e.message } : { code: -1 };
  });

  if (!Hls.isSupported()) {
    return { ...stats, fatalErrors: ["Hls.isSupported() is false"] };
  }

  const hls = new Hls({
    lowLatencyMode: false,
    maxBufferLength: 30,
    maxMaxBufferLength: 60,
    enableWorker: true,
  });
  hls.on(Hls.Events.ERROR, (_ev, data) => {
    const rec = {
      type: data.type,
      details: data.details,
      fatal: Boolean(data.fatal),
      status: data.response?.code ?? null,
    };
    if (rec.status && rec.status >= 400) stats.httpErrors.push(rec.status);
    if (data.fatal) stats.fatalErrors.push(rec);
    else stats.nonFatalErrors.push(rec);
  });

  hls.loadSource(playlistUrl);
  hls.attachMedia(video);
  hls.on(Hls.Events.MANIFEST_PARSED, () => {
    video.play().catch((err) => stats.fatalErrors.push({ type: "play", details: String(err), fatal: true }));
  });

  const startDeadline = performance.now() + 12000;
  while (firstFrameAt === null && stats.fatalErrors.length === 0 && !stats.videoError && performance.now() < startDeadline) {
    await new Promise((r) => setTimeout(r, 100));
  }
  if (firstFrameAt === null) {
    hls.destroy();
    return stats;
  }

  const soakEnd = performance.now() + soakMs;
  const bufAheadSamples = [];
  let prevTime = video.currentTime;
  let stuckTicks = 0;

  while (performance.now() < soakEnd && stats.fatalErrors.length === 0 && !stats.videoError) {
    await new Promise((r) => setTimeout(r, 500));
    const ct = video.currentTime;
    let bufEnd = ct;
    for (let i = 0; i < video.buffered.length; i++) {
      if (video.buffered.start(i) <= ct + 0.25 && video.buffered.end(i) > bufEnd) {
        bufEnd = video.buffered.end(i);
      }
    }
    const ahead = Math.max(0, bufEnd - ct);
    bufAheadSamples.push(ahead);
    if (Math.abs(ct - prevTime) < 0.05) {
      stuckTicks++;
      if (stuckTicks === 2) stats.stalls++;
    } else {
      stuckTicks = 0;
    }
    prevTime = ct;
  }

  const elapsedS = (performance.now() - firstFrameAt) / 1000;
  stats.playedSeconds = Number((video.currentTime - (startVideoTime ?? 0)).toFixed(2));
  stats.rateRatio = elapsedS > 0 ? Number((stats.playedSeconds / elapsedS).toFixed(3)) : 0;
  if (typeof video.getVideoPlaybackQuality === "function") {
    const q = video.getVideoPlaybackQuality();
    stats.decodedFrames = q.totalVideoFrames ?? 0;
    stats.droppedFrames = q.droppedVideoFrames ?? 0;
  }
  if (bufAheadSamples.length) {
    stats.minBufferAhead = Number(Math.min(...bufAheadSamples).toFixed(2));
    stats.avgBufferAhead = Number((bufAheadSamples.reduce((a, b) => a + b, 0) / bufAheadSamples.length).toFixed(2));
  }
  hls.destroy();
  return stats;
};
</script>
</body>
</html>`;

  const server = http.createServer((req, res) => {
    if (req.url === "/hls.min.js") {
      res.writeHead(200, { "Content-Type": "application/javascript" });
      res.end(hlsScript);
      return;
    }
    res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
    res.end(html);
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const addr = server.address();
  return { server, url: `http://127.0.0.1:${addr.port}/` };
}

function isUpstreamDeadLinkError(err) {
  const status = err?.httpStatus ?? null;
  if ([403, 404, 410, 451, 502, 503, 504].includes(status)) return true;
  const msg = String(err?.message || "").toLowerCase();
  return (
    /upstream.*(404|410|403|502|503|504|unavailable|timeout|not found|dead|failed)/.test(msg) ||
    /(source_unavailable|upstream_unavailable|upstream_not_found|not_cached|torrent_not_cached|stream_expired|no_route_to_host)/.test(
      msg,
    ) ||
    /direct range http (403|404|410|502|503|504)/.test(msg) ||
    /post \/api\/playback http (404|410|502|503|504)/.test(msg) ||
    /source could not be reached or inspected/i.test(msg) ||
    /error=.*(404|410|502|503|504|upstream|not_found|not_cached|unavailable)/.test(msg)
  );
}

async function admitPlayback(client, { streamId, profileKey, position, conversion }) {
  const t0 = Date.now();
  const reqId = `verify-${crypto.randomUUID()}`;
  const profile = CLIENT_PROFILES[profileKey];
  const body = {
    request_id: reqId,
    stream_id: streamId,
    client: profile,
    force_gateway: !profile.can_play_direct,
    resume: position > 0,
    position,
    ...(conversion ? { conversion } : {}),
  };
  const post = await client.api("/api/playback", "POST", body, 30000);
  if (post.status !== 200 && post.status !== 201 && post.status !== 202) {
    const err = new Error(`POST /api/playback HTTP ${post.status}: ${redactSecrets(post.text.slice(0, 180))}`);
    err.httpStatus = post.status;
    throw err;
  }
  let lease = post.json;
  const id = lease?.id;
  if (!id) throw new Error("POST /api/playback returned no lease id");

  const deadline = Date.now() + 45000;
  while (lease.status !== "ready") {
    if (["failed", "stopped", "expired"].includes(lease.status)) {
      await client.api(`/api/playback/${encodeURIComponent(id)}`, "DELETE").catch(() => {});
      const errMsg = redactSecrets(lease.error || lease.error_code || "none");
      throw new Error(`Lease entered status=${lease.status} error=${errMsg}`);
    }
    if (Date.now() > deadline) {
      await client.api(`/api/playback/${encodeURIComponent(id)}`, "DELETE").catch(() => {});
      throw new Error("Timed out waiting for playback lease ready");
    }
    await new Promise((r) => setTimeout(r, 200));
    const poll = await client.api(`/api/playback/${encodeURIComponent(id)}`, "GET", undefined, 10000);
    if (poll.status !== 200 || !poll.json) {
      const err = new Error(`GET /api/playback HTTP ${poll.status}`);
      err.httpStatus = poll.status;
      throw err;
    }
    lease = poll.json;
  }
  return { lease, admitMs: Date.now() - t0 };
}

async function runCase(client, browserCtx, harnessPageUrl, tc, opts) {
  let leaseId = null;
  const failures = [];
  const result = {
    name: tc.name,
    titleId: tc.titleId,
    titleLabel: tc.titleLabel,
    category: tc.category,
    bucket: tc.bucket,
    sourceLabel: tc.sourceLabel,
    profile: tc.profileKey,
    position: tc.position,
    passed: false,
    failureCategory: null,
    admitMs: null,
    firstSegOrByteMs: null,
    rangeSeekMs: null,
    deliveryTier: null,
    deliveryKind: null,
    deliveryMode: null,
    deliveryFormat: null,
    videoMode: null,
    audioMode: null,
    landedPosition: null,
    http406Count: 0,
    media: null,
    browser: null,
    failures,
  };

  try {
    const { lease, admitMs } = await admitPlayback(client, {
      streamId: tc.stream.id,
      profileKey: tc.profileKey,
      position: tc.position,
      conversion: tc.conversion,
    });
    leaseId = lease.id;
    result.admitMs = admitMs;
    result.deliveryKind = lease.delivery?.kind ?? lease.kind ?? "gateway";
    result.deliveryMode = lease.delivery?.mode ?? lease.mode ?? null;
    result.deliveryFormat = lease.delivery?.format ?? lease.format ?? null;
    result.videoMode = lease.delivery?.video_mode ?? lease.video_mode ?? null;
    result.audioMode = lease.delivery?.audio_mode ?? lease.audio_mode ?? null;
    result.deliveryTier = classifyActualTier(lease);

    const rawPos = lease.delivery?.position ?? lease.position ?? 0;
    const timelineOffset = lease.delivery?.timeline_offset_seconds ?? lease.timeline_offset_seconds ?? 0;
    result.landedPosition = Number((rawPos + timelineOffset).toFixed(3));

    const deliveryUrl = lease.delivery?.url;
    const deliveryHeaders = lease.delivery?.headers ?? {};
    if (!deliveryUrl) throw new Error("Ready lease missing delivery.url");

    if (admitMs > opts.maxAdmitMs) {
      failures.push(`admitMs=${admitMs} > ${opts.maxAdmitMs}`);
    }

    const isDirect =
      result.deliveryKind === "direct" ||
      result.deliveryMode === "direct" ||
      (result.deliveryFormat !== "hls" && !/\.m3u8(?:[?#]|$)/i.test(deliveryUrl));

    if (isDirect) {
      const media = await inspectDirectStream(deliveryUrl, deliveryHeaders, tc.profileKey);
      result.firstSegOrByteMs = media.firstByteMs;
      result.rangeSeekMs = media.rangeSeekMs;
      result.media = media;

      if (!media.hasVideo) failures.push("direct stream probe found NO video track");
      if (!media.hasAudio) failures.push("direct stream probe found NO audio track");
      if (media.rangeSeekMs !== null) {
        if (media.rangeSeekStatus !== 206 && media.rangeSeekStatus !== 200) {
          failures.push(`mid-file Range seek returned HTTP ${media.rangeSeekStatus}`);
        }
        if (media.rangeSeekMs > opts.maxRangeSeekMs) {
          failures.push(`rangeSeekMs=${media.rangeSeekMs}ms > ${opts.maxRangeSeekMs}ms`);
        }
      }
      for (const mm of media.capabilityMismatches) {
        failures.push(mm);
      }
    } else {
      if (
        tc.position > 30 &&
        (result.landedPosition > tc.position + 1.0 || tc.position - result.landedPosition > 25.0)
      ) {
        failures.push(`landedPosition=${result.landedPosition}s far from requested ${tc.position}s`);
      }

      const media = await inspectHlsSegments(deliveryUrl, 6, deliveryHeaders, {
        videoMode: result.videoMode,
        maxSkewMs: opts.maxSkewMs,
      });
      result.firstSegOrByteMs = media.firstSegMs;
      result.media = media;

      if (!media.seg0HasVideo) failures.push("seg0 has NO video packets");
      if (!media.seg0HasAudio) failures.push("seg0 has NO audio packets (silent start)");
      if (!media.allSegsHaveAudio) {
        failures.push(`missing audio packets in segs: ${JSON.stringify(media.segAudioPkts)}`);
      }
      if (media.maxAbsSkewMs === null) {
        failures.push("could not measure A/V skew");
      } else if (media.maxAbsSkewMs > opts.maxSkewMs) {
        failures.push(
          `A/V DESYNC maxAbsSkewMs=${media.maxAbsSkewMs}ms > ${opts.maxSkewMs}ms (per-seg: ${JSON.stringify(media.segSkewsMs)})`,
        );
      }
      if (media.driftMs > opts.maxDriftMs) {
        failures.push(`A/V driftMs=${media.driftMs}ms > ${opts.maxDriftMs}ms`);
      }
      if (!media.monotonicVideo) failures.push("non-monotonic video PTS across segs 0..5");
      if (!media.monotonicAudio) failures.push("non-monotonic audio PTS across segs 0..5");
      if (media.targetDuration !== null && media.targetDuration > opts.maxTargetDuration) {
        failures.push(`EXT-X-TARGETDURATION=${media.targetDuration}s > ${opts.maxTargetDuration}s`);
      }
      if (media.hlsBufferCheck?.starvationRisk) {
        failures.push(
          `HLS reload starvation risk (initialBuf=${media.hlsBufferCheck.initialBufferedSec}s, td=${media.hlsBufferCheck.targetDuration}s, no new segs on reload)`,
        );
      }

      const chromiumCanDecode =
        !opts.skipBrowser &&
        media.videoCodec === "h264" &&
        media.audioCodec === "aac" &&
        (media.videoPixFmt === "yuv420p" || !media.videoPixFmt);

      if (chromiumCanDecode && browserCtx) {
        const page = await browserCtx.newPage();
        try {
          await page.goto(harnessPageUrl, { waitUntil: "domcontentloaded", timeout: 10000 });
          const b = await page.evaluate(
            ([u, ms]) => window.__runHlsTest(u, ms),
            [deliveryUrl, opts.soakSec * 1000],
          );
          result.browser = b;
          result.http406Count = (b.httpErrors || []).filter((c) => c === 406).length;
          if (b.videoError) failures.push(`videoError=${JSON.stringify(b.videoError)}`);
          if (b.fatalErrors.length) failures.push(`fatalHlsErrors=${redactSecrets(JSON.stringify(b.fatalErrors))}`);
          if (result.http406Count > 0) failures.push(`received ${result.http406Count} HTTP 406 response(s)`);
          if (b.ttffMs === null) failures.push("failed to render first frame within 12s");
          if (b.stalls > 0) failures.push(`playback stalled ${b.stalls} time(s)`);
          if (b.playedSeconds < opts.soakSec * 0.65) {
            failures.push(`only played ${b.playedSeconds}s of ${opts.soakSec}s soak (rate=${b.rateRatio})`);
          }
          if (b.decodedFrames === 0) failures.push("decodedFrames == 0");
        } finally {
          await page.close().catch(() => {});
        }
      } else if (!opts.skipBrowser) {
        result.browser = {
          skippedReason: `non-Chromium codec (${media.videoCodec}/${media.audioCodec}); ffprobe+RFC8216 verified`,
        };
      }
    }

    result.passed = failures.length === 0;
    if (!result.passed) result.failureCategory = "viptv_playback_failure";
  } catch (err) {
    const cleanMsg = redactSecrets(err?.message || String(err));
    if (err?.httpStatus === 406) result.http406Count++;
    failures.push(`exception: ${cleanMsg}`);
    result.passed = false;
    result.failureCategory = isUpstreamDeadLinkError(err) ? "upstream_dead_link" : "viptv_playback_failure";
  } finally {
    if (leaseId) {
      await client.api(`/api/playback/${encodeURIComponent(leaseId)}`, "DELETE").catch(() => {});
    }
  }
  return result;
}

function percentile(values, p) {
  const nums = values.filter((v) => typeof v === "number" && Number.isFinite(v)).sort((a, b) => a - b);
  if (!nums.length) return null;
  const idx = Math.min(nums.length - 1, Math.max(0, Math.ceil((p / 100) * nums.length) - 1));
  return nums[idx];
}

function summarize(results, rankingAudits) {
  const total = results.length;
  const passed = results.filter((r) => r.passed).length;
  const upstreamDeadLinks = results.filter((r) => !r.passed && r.failureCategory === "upstream_dead_link").length;
  const viptvFailures = results.filter((r) => !r.passed && r.failureCategory !== "upstream_dead_link").length;
  const playableTotal = total - upstreamDeadLinks;

  const tierCounts = {
    direct_play: 0,
    gateway_proxy: 0,
    gateway_remux: 0,
    gateway_audio_transcode: 0,
    gateway_video_transcode: 0,
    gateway_other: 0,
    unadmitted: 0,
  };
  for (const r of results) {
    const t = r.deliveryTier || "unadmitted";
    tierCounts[t] = (tierCounts[t] || 0) + 1;
  }
  const admittedTotal = total - tierCounts.unadmitted;
  const tierPercentages = {};
  for (const [k, v] of Object.entries(tierCounts)) {
    if (k === "unadmitted") continue;
    tierPercentages[k] = admittedTotal > 0 ? Number(((v / admittedTotal) * 100).toFixed(1)) : 0;
  }

  const admitVals = results.map((r) => r.admitMs);
  const firstVals = results.map((r) => r.firstSegOrByteMs);
  const ttffVals = results.map((r) => r.browser?.ttffMs ?? null);
  const rangeSeekVals = results.map((r) => r.rangeSeekMs);
  const skewVals = results.map((r) => r.media?.maxAbsSkewMs ?? null);
  const http406Total = results.reduce((acc, r) => acc + (r.http406Count || 0), 0);

  const rankingTotal = rankingAudits.length;
  const rankingPassed = rankingAudits.filter((a) => a.auditPassed).length;

  return {
    streams: {
      total,
      passed,
      upstreamDeadLinks,
      viptvFailures,
      rawPassRatePct: total > 0 ? Number(((passed / total) * 100).toFixed(1)) : 0,
      viptvPassRatePct: playableTotal > 0 ? Number(((passed / playableTotal) * 100).toFixed(1)) : 0,
    },
    ranking: {
      titlesAudited: rankingTotal,
      passed: rankingPassed,
      passRatePct: rankingTotal > 0 ? Number(((rankingPassed / rankingTotal) * 100).toFixed(1)) : 0,
      usedExtendedDevice: rankingAudits.some((a) => a.usedExtendedDevice),
      avoidsCamCount: rankingAudits.filter((a) => a.avoidsCam).length,
      avoidsUncachedCount: rankingAudits.filter((a) => a.avoidsUncached).length,
      avoidsLowSeedersCount: rankingAudits.filter((a) => a.avoidsLowSeeders).length,
      avoidsDvOnlyOnNonDvCount: rankingAudits.filter((a) => a.avoidsDvOnlyOnNonDv).length,
    },
    latencyMs: {
      admit: { p50: percentile(admitVals, 50), p95: percentile(admitVals, 95) },
      firstSegOrByte: { p50: percentile(firstVals, 50), p95: percentile(firstVals, 95) },
      ttff: { p50: percentile(ttffVals, 50), p95: percentile(ttffVals, 95) },
      rangeSeek: { p50: percentile(rangeSeekVals, 50), p95: percentile(rangeSeekVals, 95) },
      maxAbsSkew: { p50: percentile(skewVals, 50), p95: percentile(skewVals, 95) },
    },
    deliveryTiers: {
      counts: tierCounts,
      percentagesOfAdmitted: tierPercentages,
    },
    http406Count: http406Total,
  };
}

async function runPool(items, concurrency, workerFn) {
  const out = new Array(items.length);
  let nextIdx = 0;
  async function worker() {
    while (true) {
      const idx = nextIdx++;
      if (idx >= items.length) return;
      out[idx] = await workerFn(items[idx], idx);
    }
  }
  const workers = Array.from({ length: Math.min(concurrency, items.length) }, () => worker());
  await Promise.all(workers);
  return out;
}

async function main() {
  const opts = parseArgs(process.argv);
  const env = loadEnv(opts.envFile);
  const username = env.VIPTV_BETA_USERNAME;
  const password = env.VIPTV_BETA_PASSWORD;
  if (!username || !password) {
    throw new Error("Missing VIPTV_BETA_USERNAME or VIPTV_BETA_PASSWORD in env file");
  }

  const corpusRaw = JSON.parse(fs.readFileSync(opts.corpusFile, "utf8"));
  const selectedTitles = selectStratifiedCorpus(corpusRaw, opts.titles);

  const client = new CookieClient(opts.baseUrl);
  console.log(
    `[1/4] Authenticating against ${opts.baseUrl} (mode=${opts.mode}, titles=${selectedTitles.length}, streams/title=${opts.streamsPerTitle}, concurrency=${opts.concurrency}) ...`,
  );
  const login = await client.api("/api/auth/login", "POST", { username, password });
  if (login.status !== 200) {
    throw new Error(`Login failed (HTTP ${login.status})`);
  }
  if (!client.csrfToken) {
    await client.api("/api/auth/me", "GET");
  }

  const boot = await client.api("/api/bootstrap", "GET");
  if (boot.status !== 200 || !boot.json) {
    throw new Error(`Bootstrap failed (HTTP ${boot.status})`);
  }
  const profiles =
    boot.json.profile_management?.profiles ??
    boot.json.profiles ??
    boot.json.account?.profiles ??
    [];
  const activeProfileId = boot.json.identity?.profile_id ?? boot.json.active_profile?.id ?? null;
  const profileId = activeProfileId ?? profiles[0]?.id;
  if (!profileId) throw new Error("No profile found in /api/bootstrap");
  if (!activeProfileId) {
    const sel = await client.api("/api/auth/profile", "POST", { profile_id: String(profileId) });
    if (sel.status !== 200 && sel.status !== 204) {
      throw new Error(`Profile select failed (HTTP ${sel.status})`);
    }
  }
  console.log(`      Authenticated (profile_id=${profileId})`);

  console.log(`[2/4] Discovering & ranking streams across ${selectedTitles.length} title(s) ...`);
  const rankingAudits = [];
  const cases = [];
  let globalStreamSeq = 0;

  for (let ti = 0; ti < selectedTitles.length; ti++) {
    const title = selectedTitles[ti];
    const rankingProfileKey = PROFILE_KEYS[ti % PROFILE_KEYS.length];
    try {
      const { streams, bestMatchId, rankingAudit } = await discoverAndRankTitle(
        client,
        profileId,
        title,
        rankingProfileKey,
      );
      rankingAudits.push(rankingAudit);
      const picked = pickTitleStreams(streams, bestMatchId, opts.streamsPerTitle);
      console.log(
        `      [${String(ti + 1).padStart(2, "0")}/${selectedTitles.length}] ${title.label.padEnd(32)} ` +
          `found=${String(streams.length).padStart(3)} picked=${picked.length} ` +
          `rank(${rankingProfileKey})=${rankingAudit.auditPassed ? "OK" : "WARN"} ` +
          `top1=[${rankingAudit.bestMatchLabel || "none"}] pred=${rankingAudit.predictedTier || "-"}`,
      );

      for (let pi = 0; pi < picked.length; pi++) {
        const entry = picked[pi];
        const profileKey = PROFILE_KEYS[(ti + pi) % PROFILE_KEYS.length];
        const isColdStart = globalStreamSeq % 2 === 0;
        const runtime = title.approx_runtime_s ?? 3600;
        const midCandidates = [600, 900, Math.round(runtime * 0.3)];
        const rawMid = midCandidates[globalStreamSeq % midCandidates.length];
        const safeMid = Math.max(120, Math.min(rawMid, Math.floor(runtime * 0.45)));
        const position = isColdStart ? 0 : safeMid;
        globalStreamSeq++;

        const slug = title.id.replace(/[^a-zA-Z0-9]+/g, "_");
        cases.push({
          name: `${slug}_${entry.bucket}_${profileKey}_${isColdStart ? "t0" : `t${position}`}`,
          titleId: title.id,
          titleLabel: title.label,
          category: title.category,
          bucket: entry.bucket,
          sourceLabel: entry.meta.label,
          stream: entry.stream,
          profileKey,
          position,
        });
      }
    } catch (e) {
      console.log(`      [${ti + 1}/${selectedTitles.length}] ${title.label}: discovery warning (${redactSecrets(e.message)})`);
      rankingAudits.push({
        titleId: title.id,
        label: title.label,
        category: title.category,
        profile: rankingProfileKey,
        totalDiscovered: 0,
        bestMatchId: null,
        bestMatchLabel: null,
        avoidsCam: false,
        avoidsUncached: false,
        avoidsLowSeeders: false,
        avoidsDvOnlyOnNonDv: false,
        predictedTier: null,
        auditPassed: false,
        note: redactSecrets(e.message),
      });
    }
  }

  const activeCases = opts.only
    ? cases.filter(
        (c) =>
          opts.only.has(c.name) ||
          opts.only.has(c.bucket) ||
          opts.only.has(c.titleId) ||
          opts.only.has(c.category) ||
          opts.only.has(c.profileKey),
      )
    : cases;

  let results = [];
  if (opts.mode !== "ranking") {
    if (!activeCases.length) {
      throw new Error("No real streams matched the test matrix!");
    }

    let browser = null;
    let browserCtx = null;
    let pageServer = null;
    if (!opts.skipBrowser) {
      pageServer = await createTestPageServer();
      browser = await chromium.launch({ headless: true });
      browserCtx = await browser.newContext({ userAgent: VIZIO_UA });
    }

    console.log(
      `[3/4] Running ${activeCases.length} real-stream verification case(s) (concurrency=${opts.concurrency}, soak=${opts.soakSec}s) ...`,
    );
    let completed = 0;
    try {
      results = await runPool(activeCases, opts.concurrency, async (tc) => {
        const r = await runCase(client, browserCtx, pageServer?.url, tc, opts);
        completed++;
        const skew =
          r.media?.maxAbsSkewMs !== null && r.media?.maxAbsSkewMs !== undefined
            ? `${r.media.maxAbsSkewMs}ms`
            : "n/a";
        const firstMs = r.firstSegOrByteMs !== null ? `${r.firstSegOrByteMs}ms` : "-";
        const ttff =
          r.browser?.ttffMs !== undefined && r.browser?.ttffMs !== null
            ? `${r.browser.ttffMs}ms`
            : r.rangeSeekMs !== null
              ? `seek=${r.rangeSeekMs}ms`
              : "skip";
        const statusTag = r.passed
          ? "PASS"
          : r.failureCategory === "upstream_dead_link"
            ? "DEAD_UPSTREAM"
            : "FAIL";
        console.log(
          `  [${String(completed).padStart(3, "0")}/${activeCases.length}] ${statusTag.padEnd(13)} | ` +
            `${tc.titleLabel} (${tc.bucket}, ${tc.profileKey}, t=${tc.position}s) | ` +
            `tier=${r.deliveryTier || "?"} admit=${r.admitMs ?? "-"}ms first=${firstMs} skew=${skew} ${ttff}`,
        );
        if (!r.passed) {
          for (const f of r.failures) console.log(`         -> ${f}`);
        }
        return r;
      });
    } finally {
      if (browser) await browser.close().catch(() => {});
      if (pageServer) pageServer.server.close();
    }
  }

  const telemetry = summarize(results, rankingAudits);

  console.log("\n[4/4] Aggregate Real-TV Verification Summary");
  console.log("  ─────────────────────────────────────────────────────────────────────────");
  console.log(
    `  Ranking Audit : ${telemetry.ranking.passed}/${telemetry.ranking.titlesAudited} (${telemetry.ranking.passRatePct}%) ` +
      `[extDevice=${telemetry.ranking.usedExtendedDevice}, camOK=${telemetry.ranking.avoidsCamCount}, ` +
      `cachedOK=${telemetry.ranking.avoidsUncachedCount}, seedOK=${telemetry.ranking.avoidsLowSeedersCount}, dvOK=${telemetry.ranking.avoidsDvOnlyOnNonDvCount}]`,
  );
  if (opts.mode !== "ranking") {
    console.log(
      `  Stream Pass   : ${telemetry.streams.passed}/${telemetry.streams.total} raw (${telemetry.streams.rawPassRatePct}%) | ` +
        `VIPTV adjusted: ${telemetry.streams.passed}/${telemetry.streams.total - telemetry.streams.upstreamDeadLinks} (${telemetry.streams.viptvPassRatePct}%) ` +
        `[deadUpstream=${telemetry.streams.upstreamDeadLinks}, viptvFail=${telemetry.streams.viptvFailures}, HTTP406=${telemetry.http406Count}]`,
    );
    const fmtP = (o) => `p50=${o.p50 ?? "n/a"}ms / p95=${o.p95 ?? "n/a"}ms`;
    console.log(`  admitMs       : ${fmtP(telemetry.latencyMs.admit)}`);
    console.log(`  firstSeg/Byte : ${fmtP(telemetry.latencyMs.firstSegOrByte)}`);
    console.log(`  ttffMs        : ${fmtP(telemetry.latencyMs.ttff)}`);
    console.log(`  rangeSeekMs   : ${fmtP(telemetry.latencyMs.rangeSeek)}`);
    console.log(`  maxAbsSkewMs  : ${fmtP(telemetry.latencyMs.maxAbsSkew)}`);
    const tiers = telemetry.deliveryTiers;
    console.log(
      `  Delivery Tiers: direct=${tiers.counts.direct_play} (${tiers.percentagesOfAdmitted.direct_play}%), ` +
        `proxy=${tiers.counts.gateway_proxy} (${tiers.percentagesOfAdmitted.gateway_proxy}%), ` +
        `remux=${tiers.counts.gateway_remux} (${tiers.percentagesOfAdmitted.gateway_remux}%), ` +
        `audTrans=${tiers.counts.gateway_audio_transcode} (${tiers.percentagesOfAdmitted.gateway_audio_transcode}%), ` +
        `vidTrans=${tiers.counts.gateway_video_transcode} (${tiers.percentagesOfAdmitted.gateway_video_transcode}%)`,
    );
  }
  console.log("  ─────────────────────────────────────────────────────────────────────────");

  const report = {
    baseUrl: opts.baseUrl,
    mode: opts.mode,
    config: {
      titles: selectedTitles.length,
      streamsPerTitle: opts.streamsPerTitle,
      concurrency: opts.concurrency,
      soakSec: opts.soakSec,
      skipBrowser: opts.skipBrowser,
    },
    telemetry,
    rankingAudits,
    results,
  };

  if (opts.jsonOut) {
    fs.mkdirSync(path.dirname(path.resolve(opts.jsonOut)), { recursive: true });
    fs.writeFileSync(opts.jsonOut, JSON.stringify(report, null, 2));
  }

  if (!opts.baseline) {
    const failedViptv = telemetry.streams.viptvFailures > 0;
    const failedRanking = opts.mode === "ranking" && telemetry.ranking.passed < telemetry.ranking.titlesAudited;
    if (failedViptv || failedRanking) process.exit(1);
  }
}

main().catch((err) => {
  console.error(`HARNESS ERROR: ${redactSecrets(err?.message || String(err))}`);
  process.exit(2);
});
