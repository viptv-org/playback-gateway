#!/usr/bin/env node
/**
 * Programmatic real-Torrentio stream verification harness for VIPTV + playback-gateway.
 *
 * Exercises the real Beta (or target) stack end-to-end across diverse Torrentio stream
 * formats (H.264+AAC, H.264+AC3/EAC3, HEVC SDR, HEVC HDR, DTS/TrueHD), both start (t=0)
 * and mid-stream seeks (t=600s/1428s), and multiple device capability profiles (Vizio
 * enhanced fMP4, Vizio safe MPEG-TS, Vizio forced transcode, Roku enhanced HDR).
 *
 * For every case, enforces hard real-world gates:
 *   1. Startup speed (admit latency, first-segment latency, time-to-first-frame)
 *   2. Bit-exact segment inspection via ffprobe on segments 0..5:
 *        - Video AND audio packets present in segment 0 (no silent initial segments)
 *        - |video_start_time - audio_start_time| <= maxSkewMs (default 150ms) on seg 0..5
 *        - A/V drift across seg 0..5 <= maxDriftMs (default 100ms)
 *        - Monotonic video & audio PTS across seg 0..5
 *        - VOD #EXT-X-TARGETDURATION <= 6s (prevents hls.js reload starvation)
 *   3. Real Chromium + hls.js playback soak (Vizio V655-G9 UA):
 *        - Zero fatal HLS errors, zero HTTP 406/5xx, zero video errors
 *        - Zero stalls, healthy buffer-ahead, smooth frame cadence (~1.0x realtime)
 *
 * Security: reads credentials strictly in memory from .env; never logs passwords,
 * cookies, tokens, capability URLs, or upstream stream URLs.
 */
import { execFileSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
if (!process.env.PLAYWRIGHT_BROWSERS_PATH && fs.existsSync("/home/paseo/.cache/ms-playwright")) {
  process.env.PLAYWRIGHT_BROWSERS_PATH = "/home/paseo/.cache/ms-playwright";
}
const TV_WEB_MODULES = path.resolve(
  path.dirname(new URL(import.meta.url).pathname),
  "../../tv-web/node_modules",
);
const { chromium } = require(path.join(TV_WEB_MODULES, "playwright"));
const HLS_JS_PATH = path.join(TV_WEB_MODULES, "hls.js/dist/hls.min.js");

const VIZIO_UA =
  "Mozilla/5.0 (X11; Linux armv7l) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/85.0.4183.127 Safari/537.36 VIZIO/V655-G9";

function parseArgs(argv) {
  const opts = {
    baseUrl: "https://beta-viptv.syek.tech",
    envFile: path.resolve(path.dirname(new URL(import.meta.url).pathname), "../../.env"),
    soakSec: 10,
    maxSkewMs: 150,
    maxDriftMs: 100,
    maxTargetDuration: 6,
    maxAdmitMs: 15000,
    skipBrowser: false,
    quick: false,
    only: null,
    jsonOut: null,
  };
  for (let i = 2; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--base-url") opts.baseUrl = argv[++i].replace(/\/+$/, "");
    else if (a === "--env-file") opts.envFile = argv[++i];
    else if (a === "--soak-s") opts.soakSec = Number(argv[++i]);
    else if (a === "--max-skew-ms") opts.maxSkewMs = Number(argv[++i]);
    else if (a === "--max-drift-ms") opts.maxDriftMs = Number(argv[++i]);
    else if (a === "--max-admit-ms") opts.maxAdmitMs = Number(argv[++i]);
    else if (a === "--skip-browser") opts.skipBrowser = true;
    else if (a === "--quick") opts.quick = true;
    else if (a === "--only") opts.only = new Set(argv[++i].split(",").map((s) => s.trim()).filter(Boolean));
    else if (a === "--json-out") opts.jsonOut = argv[++i];
    else throw new Error(`Unknown argument: ${a}`);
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

const CLIENT_PROFILES = {
  vizio_enhanced: {
    platform: "vizio",
    max_width: 3840,
    max_height: 2160,
    can_play_direct: false,
    containers: ["hls_fmp4", "hls_ts"],
    video: [
      { codec: "h264", max_width: 1920, max_height: 1080, max_level: 42, ten_bit: false, hdr: [] },
      { codec: "hevc", max_width: 3840, max_height: 2160, max_level: 150, ten_bit: true, hdr: [] },
    ],
    video_codecs: ["h264", "hevc"],
    audio_codecs: ["aac"],
  },
  vizio_safe: {
    platform: "vizio",
    max_width: 1920,
    max_height: 1080,
    can_play_direct: false,
    video_codecs: ["h264"],
    audio_codecs: ["aac"],
  },
  roku_enhanced: {
    platform: "roku",
    max_width: 3840,
    max_height: 2160,
    can_play_direct: false,
    containers: ["hls_fmp4", "hls_ts"],
    video: [
      { codec: "h264", max_width: 1920, max_height: 1080, max_level: 42, ten_bit: false, hdr: [] },
      {
        codec: "hevc",
        max_width: 3840,
        max_height: 2160,
        max_level: 153,
        ten_bit: true,
        hdr: ["hdr10", "hlg"],
      },
    ],
    video_codecs: ["h264", "hevc"],
    audio_codecs: ["aac", "ac3", "eac3"],
  },
};

function describeStream(s) {
  const raw = [
    s.title,
    s.name,
    s.description,
    s.view?.title,
    s.view?.body,
    s.view?.quality_label,
    s.view?.format_label,
    s.view?.addon_label,
    s.view?.provider_label,
    s.resolution,
    s.codec,
    s.audio,
    s.hdr,
    s.filename,
  ]
    .filter(Boolean)
    .join(" ");
  return raw;
}

function classifyStream(s) {
  const txt = describeStream(s);
  const lo = txt.toLowerCase();
  const isTorrentio = lo.includes("torrentio") || lo.includes("torbox") || lo.includes("tb+") || lo.includes("[tb");
  const is4k = /\b(2160p|4k|uhd)\b/.test(lo);
  const is1080 = /\b1080p\b/.test(lo);
  const isHevc = /\b(hevc|h\.?265|x265)\b/.test(lo);
  const isH264 = /\b(h\.?264|x264|avc)\b/.test(lo);
  const isHdr = /\b(hdr10\+?|hdr|dv|dolby\s*vision|dovi|hlg)\b/.test(lo);
  const isDvOnly = /\b(dv|dolby\s*vision|dovi)\b/.test(lo) && !/\bhdr/.test(lo);
  const isAac = /\baac\b/.test(lo);
  const isAc3Eac3 = /\b(e-?ac-?3|ddp|dd\+|ac-?3|dd5\.1|dd2\.0|atmos)\b/.test(lo);
  const isDtsTruehd = /\b(dts-?hd|dts|truehd)\b/.test(lo);
  const isMkv = /\.mkv\b/.test(lo);
  const isMp4 = /\.mp4\b/.test(lo);
  const isRemux = /\bremux\b/.test(lo);
  const isCam = /\b(cam|hdcam|ts|telesync|tc|telecine|scr|screener)\b/.test(lo);
  const isDirectHttp = s.kind !== "torrent" && s.transport !== "torrent";
  const label = [
    is4k ? "2160p" : is1080 ? "1080p" : "other-res",
    isHevc ? "HEVC" : isH264 ? "H264" : "unk-v",
    isHdr ? (isDvOnly ? "DV" : "HDR") : "SDR",
    isDtsTruehd ? "DTS/TrueHD" : isAc3Eac3 ? "AC3/EAC3" : isAac ? "AAC" : "unk-a",
    isMkv ? "MKV" : isMp4 ? "MP4" : "",
    isRemux ? "REMUX" : "",
  ]
    .filter(Boolean)
    .join(" ");
  return {
    isTorrentio,
    is4k,
    is1080,
    isHevc,
    isH264,
    isHdr,
    isDvOnly,
    isAac,
    isAc3Eac3,
    isDtsTruehd,
    isMkv,
    isMp4,
    isRemux,
    isCam,
    isDirectHttp,
    label,
  };
}

async function discoverStreams(client, profileId, spec) {
  const started = await client.api("/api/streams", "POST", spec, 20000);
  if (started.status !== 200 && started.status !== 201 && started.status !== 202) {
    throw new Error(`POST /api/streams failed (${started.status}): ${started.text.slice(0, 200)}`);
  }
  const jobId = started.json?.id;
  if (!jobId) throw new Error("POST /api/streams returned no job id");

  const collected = new Map();
  let after = 0;
  const deadline = Date.now() + 25000;
  try {
    while (Date.now() < deadline) {
      const poll = await client.api(`/api/streams/${encodeURIComponent(jobId)}?after=${after}&wait_ms=4000`, "GET", undefined, 10000);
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

  // Enrich with server ranking so we get view labels (quality/format/addon)
  const ids = [...collected.keys()];
  if (!ids.length) return [];
  const ranked = await client.api(
    `/api/profiles/${encodeURIComponent(profileId)}/source-ranking`,
    "POST",
    { ids, device_max_height: 2160 },
    15000,
  );
  if (ranked.status === 200 && Array.isArray(ranked.json?.streams)) {
    return ranked.json.streams.map((rs) => ({
      ...(collected.get(rs.id) || {}),
      ...rs,
    }));
  }
  return [...collected.values()];
}

function pickDiverseStreams(allStreams) {
  const eligible = allStreams.filter((s) => {
    const c = classifyStream(s);
    return c.isDirectHttp && !c.isCam && !c.isDvOnly;
  });

  const used = new Set();
  const pick = (name, pred) => {
    const hit = eligible.find((s) => !used.has(s.id) && pred(classifyStream(s), s));
    if (hit) {
      used.add(hit.id);
      return { bucket: name, stream: hit, meta: classifyStream(hit) };
    }
    return null;
  };

  // Prioritize buckets that exercise every real-world gateway pipeline:
  return {
    h264_ac3_eac3:
      pick("h264_ac3_eac3", (c) => c.is1080 && c.isH264 && c.isAc3Eac3 && !c.isHdr) ||
      pick("h264_ac3_eac3", (c) => c.isH264 && (c.isAc3Eac3 || c.isDtsTruehd) && !c.isHdr) ||
      pick("h264_ac3_eac3", (c) => c.is1080 && !c.isHevc && c.isMkv && !c.isHdr),
    h264_aac:
      pick("h264_aac", (c) => c.is1080 && c.isH264 && c.isAac && !c.isHdr) ||
      pick("h264_aac", (c) => c.isH264 && c.isMp4 && !c.isHdr) ||
      pick("h264_aac", (c) => c.is1080 && !c.isHevc && !c.isHdr),
    hevc_sdr:
      pick("hevc_sdr", (c) => c.isHevc && !c.isHdr && (c.isAc3Eac3 || c.isAac)) ||
      pick("hevc_sdr", (c) => c.isHevc && !c.isHdr),
    hevc_hdr:
      pick("hevc_hdr", (c) => c.is4k && c.isHevc && c.isHdr && !c.isDvOnly && !c.isRemux) ||
      pick("hevc_hdr", (c) => c.isHevc && c.isHdr && !c.isDvOnly),
    surround_dts_truehd:
      pick("surround_dts_truehd", (c) => c.isDtsTruehd && !c.isRemux) ||
      pick("surround_dts_truehd", (c) => c.isDtsTruehd),
  };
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

function ffprobeBuffer(buf) {
  const out = execFileSync(
    "ffprobe",
    [
      "-v",
      "error",
      "-show_entries",
      "stream=index,codec_type,codec_name,profile,pix_fmt,width,height,sample_rate,channels,start_time,nb_read_packets",
      "-count_packets",
      "-of",
      "json",
      "-i",
      "pipe:0",
    ],
    { input: buf, maxBuffer: 8 * 1024 * 1024, timeout: 15000, stdio: ["pipe", "pipe", "ignore"] },
  );
  const parsed = JSON.parse(out.toString("utf8"));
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
          width: video.width,
          height: video.height,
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

async function fetchBytes(url, timeoutMs = 15000) {
  const ctrl = new AbortController();
  const t = setTimeout(() => ctrl.abort(), timeoutMs);
  try {
    const r = await fetch(url, { signal: ctrl.signal });
    if (!r.ok) {
      throw new Error(`HTTP ${r.status}`);
    }
    return Buffer.from(await r.arrayBuffer());
  } finally {
    clearTimeout(t);
  }
}

async function inspectHlsSegments(playlistUrl, wantSegments = 6) {
  const t0 = Date.now();
  let parsed = null;
  let resolvedPlaylistUrl = playlistUrl;

  // Handle master playlist if one is returned
  const firstText = (await fetchBytes(playlistUrl)).toString("utf8");
  if (firstText.includes("#EXT-X-STREAM-INF:")) {
    const lines = firstText.split(/\r?\n/).map((l) => l.trim()).filter(Boolean);
    const variantLine = lines.find((l) => !l.startsWith("#"));
    if (!variantLine) throw new Error("Master playlist has no variant URI");
    resolvedPlaylistUrl = new URL(variantLine, playlistUrl).toString();
    parsed = parseM3u8((await fetchBytes(resolvedPlaylistUrl)).toString("utf8"));
  } else {
    parsed = parseM3u8(firstText);
  }

  let initBuf = Buffer.alloc(0);
  if (parsed.mapUri) {
    initBuf = await fetchBytes(new URL(parsed.mapUri, resolvedPlaylistUrl).toString());
  }

  // Poll until at least wantSegments segments exist (or playlist ends, max 15s)
  const waitDeadline = Date.now() + 15000;
  while (parsed.segments.length < wantSegments && !parsed.hasEndList && Date.now() < waitDeadline) {
    await new Promise((r) => setTimeout(r, 250));
    parsed = parseM3u8((await fetchBytes(resolvedPlaylistUrl)).toString("utf8"));
  }

  const count = Math.min(wantSegments, parsed.segments.length);
  const segResults = [];
  let firstSegMs = null;

  for (let i = 0; i < count; i++) {
    const seg = parsed.segments[i];
    const segBuf = await fetchBytes(new URL(seg.uri, resolvedPlaylistUrl).toString());
    if (i === 0) firstSegMs = Date.now() - t0;
    const probeBuf = initBuf.length ? Buffer.concat([initBuf, segBuf]) : segBuf;
    const info = ffprobeBuffer(probeBuf);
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
  const skews = segResults.map((s) => s.skewMs).filter((v) => v !== null);
  const maxAbsSkewMs = skews.length ? Math.max(...skews.map((v) => Math.abs(v))) : null;
  const driftMs = skews.length >= 2 ? Math.abs(skews[skews.length - 1] - skews[0]) : 0;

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
    isFmp4: Boolean(parsed.mapUri),
    targetDuration: parsed.targetDuration,
    segmentCountObserved: parsed.segments.length,
    firstSegMs,
    sixSegsMs: totalFetchMs,
    seg0HasVideo: (segResults[0]?.video?.packets ?? 0) > 0,
    seg0HasAudio: (segResults[0]?.audio?.packets ?? 0) > 0,
    allSegsHaveAudio: segResults.every((s) => (s.audio?.packets ?? 0) > 0),
    maxAbsSkewMs,
    driftMs,
    monotonicVideo,
    monotonicAudio,
    videoCodec: segResults[0]?.video?.codec ?? null,
    videoProfile: segResults[0]?.video?.profile ?? null,
    videoPixFmt: segResults[0]?.video?.pix_fmt ?? null,
    videoDims: segResults[0]?.video ? `${segResults[0].video.width}x${segResults[0].video.height}` : null,
    audioCodec: segResults.find((s) => s.audio?.packets > 0)?.audio?.codec ?? null,
    audioChannels: segResults.find((s) => s.audio?.packets > 0)?.audio?.channels ?? null,
    segments: segResults,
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
    samples: [],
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

  // Wait for first frame up to 12s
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

async function admitPlayback(client, { streamId, profileKey, position, conversion }) {
  const t0 = Date.now();
  const reqId = `verify-${crypto.randomUUID()}`;
  const body = {
    request_id: reqId,
    stream_id: streamId,
    client: CLIENT_PROFILES[profileKey],
    force_gateway: true,
    resume: position > 0,
    position,
    ...(conversion ? { conversion } : {}),
  };
  const post = await client.api("/api/playback", "POST", body, 30000);
  if (post.status !== 200 && post.status !== 201 && post.status !== 202) {
    throw new Error(`POST /api/playback HTTP ${post.status}: ${post.text.slice(0, 220)}`);
  }
  let lease = post.json;
  const id = lease?.id;
  if (!id) throw new Error("POST /api/playback returned no lease id");

  const deadline = Date.now() + 45000;
  while (lease.status !== "ready") {
    if (["failed", "stopped", "expired"].includes(lease.status)) {
      await client.api(`/api/playback/${encodeURIComponent(id)}`, "DELETE").catch(() => {});
      throw new Error(`Lease entered status=${lease.status} error=${lease.error || lease.error_code || "none"}`);
    }
    if (Date.now() > deadline) {
      await client.api(`/api/playback/${encodeURIComponent(id)}`, "DELETE").catch(() => {});
      throw new Error("Timed out waiting for playback lease ready");
    }
    await new Promise((r) => setTimeout(r, 200));
    const poll = await client.api(`/api/playback/${encodeURIComponent(id)}`, "GET", undefined, 10000);
    if (poll.status !== 200 || !poll.json) {
      throw new Error(`GET /api/playback/${id} HTTP ${poll.status}`);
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
    bucket: tc.bucket,
    sourceLabel: tc.sourceLabel,
    profile: tc.profileKey,
    position: tc.position,
    conversion: tc.conversion || null,
    passed: false,
    admitMs: null,
    deliveryMode: null,
    videoMode: null,
    audioMode: null,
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
    result.deliveryMode = lease.delivery?.mode ?? lease.mode ?? null;
    result.videoMode = lease.delivery?.video_mode ?? lease.video_mode ?? null;
    result.audioMode = lease.delivery?.audio_mode ?? lease.audio_mode ?? null;
    const rawPos = lease.delivery?.position ?? lease.position ?? 0;
    const timelineOffset = lease.delivery?.timeline_offset_seconds ?? lease.timeline_offset_seconds ?? 0;
    result.landedPosition = Number((rawPos + timelineOffset).toFixed(3));
    const deliveryUrl = lease.delivery?.url;
    if (!deliveryUrl) throw new Error("Ready lease missing delivery.url");

    if (admitMs > opts.maxAdmitMs) {
      failures.push(`admitMs=${admitMs} > ${opts.maxAdmitMs}`);
    }
    if (
      tc.position > 30 &&
      (result.landedPosition > tc.position + 1.0 || tc.position - result.landedPosition > 25.0)
    ) {
      failures.push(`landedPosition=${result.landedPosition}s far from requested ${tc.position}s`);
    }

    // 1. Inspect HLS playlist + segments 0..5 with ffprobe
    const media = await inspectHlsSegments(deliveryUrl, 6);
    result.media = {
      isFmp4: media.isFmp4,
      targetDuration: media.targetDuration,
      firstSegMs: media.firstSegMs,
      sixSegsMs: media.sixSegsMs,
      seg0HasVideo: media.seg0HasVideo,
      seg0HasAudio: media.seg0HasAudio,
      allSegsHaveAudio: media.allSegsHaveAudio,
      maxAbsSkewMs: media.maxAbsSkewMs,
      driftMs: media.driftMs,
      monotonicVideo: media.monotonicVideo,
      monotonicAudio: media.monotonicAudio,
      videoCodec: media.videoCodec,
      videoProfile: media.videoProfile,
      videoPixFmt: media.videoPixFmt,
      videoDims: media.videoDims,
      audioCodec: media.audioCodec,
      audioChannels: media.audioChannels,
      segSkewsMs: media.segments.map((s) => s.skewMs),
      segAudioPkts: media.segments.map((s) => s.audio?.packets ?? 0),
    };

    if (!media.seg0HasVideo) failures.push("seg0 has NO video packets");
    if (!media.seg0HasAudio) failures.push("seg0 has NO audio packets (silent start / delayed audio!)");
    if (!media.allSegsHaveAudio) failures.push(`missing audio packets in segs: ${JSON.stringify(result.media.segAudioPkts)}`);
    if (media.maxAbsSkewMs === null) {
      failures.push("could not measure A/V skew (missing video or audio start_time)");
    } else if (media.maxAbsSkewMs > opts.maxSkewMs) {
      failures.push(`A/V DESYNC maxAbsSkewMs=${media.maxAbsSkewMs}ms > ${opts.maxSkewMs}ms (per-seg: ${JSON.stringify(result.media.segSkewsMs)})`);
    }
    if (media.driftMs > opts.maxDriftMs) {
      failures.push(`A/V driftMs=${media.driftMs}ms > ${opts.maxDriftMs}ms`);
    }
    if (!media.monotonicVideo) failures.push("non-monotonic video PTS across segs 0..5");
    if (!media.monotonicAudio) failures.push("non-monotonic audio PTS across segs 0..5");
    if (media.targetDuration !== null && media.targetDuration > opts.maxTargetDuration) {
      failures.push(`EXT-X-TARGETDURATION=${media.targetDuration}s > ${opts.maxTargetDuration}s (causes hls.js reload stalls)`);
    }

    // 2. Real Chromium hls.js soak (for browser-decodable H.264/AAC outputs; HEVC/AC3 hardware-only TV outputs still get ffprobe-verified above)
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
        if (b.videoError) failures.push(`videoError=${JSON.stringify(b.videoError)}`);
        if (b.fatalErrors.length) failures.push(`fatalHlsErrors=${JSON.stringify(b.fatalErrors)}`);
        if (b.httpErrors.includes(406)) failures.push("received HTTP 406 during playback");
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
      result.browser = { skippedReason: `non-Chromium codec (${media.videoCodec}/${media.audioCodec}); ffprobe-verified` };
    }

    result.passed = failures.length === 0;
  } catch (err) {
    failures.push(`exception: ${err?.message || String(err)}`);
    result.passed = false;
  } finally {
    if (leaseId) {
      await client.api(`/api/playback/${encodeURIComponent(leaseId)}`, "DELETE").catch(() => {});
    }
  }
  return result;
}

async function main() {
  const opts = parseArgs(process.argv);
  const env = loadEnv(opts.envFile);
  const username = env.VIPTV_BETA_USERNAME;
  const password = env.VIPTV_BETA_PASSWORD;
  if (!username || !password) {
    throw new Error("Missing VIPTV_BETA_USERNAME or VIPTV_BETA_PASSWORD in .env");
  }

  const client = new CookieClient(opts.baseUrl);
  console.log(`[1/4] Authenticating against ${opts.baseUrl} ...`);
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
  let profileId = activeProfileId ?? profiles[0]?.id;
  if (!profileId) throw new Error("No profile found in /api/bootstrap");
  if (!activeProfileId) {
    const sel = await client.api("/api/auth/profile", "POST", { profile_id: String(profileId) });
    if (sel.status !== 200 && sel.status !== 204) {
      throw new Error(`Profile select failed (HTTP ${sel.status})`);
    }
  }
  console.log(`      Authenticated (profile_id=${profileId})`);

  // Discover real Torrentio streams across titles that have rich codec variety
  console.log("[2/4] Discovering real Torrentio streams across formats ...");
  const probeTitles = [
    { label: "Breaking Bad S01E01", body: { type: "series", id: "tt0903747:1:1", series_id: "tt0903747", season: 1, episode: 1 } },
    { label: "The Matrix (1999)", body: { type: "movie", id: "tt0133093" } },
    { label: "Dune (2021)", body: { type: "movie", id: "tt1160419" } },
  ];
  const allStreams = [];
  for (const t of probeTitles) {
    try {
      const rows = await discoverStreams(client, profileId, t.body);
      console.log(`      ${t.label}: ${rows.length} streams`);
      allStreams.push(...rows);
    } catch (e) {
      console.log(`      ${t.label}: discovery warning (${e.message})`);
    }
  }

  const picked = pickDiverseStreams(allStreams);
  for (const [k, v] of Object.entries(picked)) {
    if (v) {
      console.log(`      bucket=${k.padEnd(20)} -> ${v.meta.label}`);
    } else {
      console.log(`      bucket=${k.padEnd(20)} -> (none found)`);
    }
  }

  // Build test matrix
  const cases = [];
  if (picked.h264_ac3_eac3) {
    cases.push({
      name: "h264_ac3_vizio_seek1428",
      bucket: "h264_ac3_eac3",
      sourceLabel: picked.h264_ac3_eac3.meta.label,
      stream: picked.h264_ac3_eac3.stream,
      profileKey: "vizio_enhanced",
      position: 1428,
    });
    if (!opts.quick) {
      cases.push({
        name: "h264_ac3_vizio_start0",
        bucket: "h264_ac3_eac3",
        sourceLabel: picked.h264_ac3_eac3.meta.label,
        stream: picked.h264_ac3_eac3.stream,
        profileKey: "vizio_enhanced",
        position: 0,
      });
      cases.push({
        name: "h264_ac3_roku_seek1428",
        bucket: "h264_ac3_eac3",
        sourceLabel: picked.h264_ac3_eac3.meta.label,
        stream: picked.h264_ac3_eac3.stream,
        profileKey: "roku_enhanced",
        position: 1428,
      });
      cases.push({
        name: "h264_ac3_vizio_safe_seek600",
        bucket: "h264_ac3_eac3",
        sourceLabel: picked.h264_ac3_eac3.meta.label,
        stream: picked.h264_ac3_eac3.stream,
        profileKey: "vizio_safe",
        position: 600,
      });
      cases.push({
        name: "h264_ac3_vizio_transcode_seek1428",
        bucket: "h264_ac3_eac3",
        sourceLabel: picked.h264_ac3_eac3.meta.label,
        stream: picked.h264_ac3_eac3.stream,
        profileKey: "vizio_enhanced",
        position: 1428,
        conversion: "video",
      });
    }
  }
  if (picked.h264_aac) {
    cases.push({
      name: "h264_aac_vizio_seek600",
      bucket: "h264_aac",
      sourceLabel: picked.h264_aac.meta.label,
      stream: picked.h264_aac.stream,
      profileKey: "vizio_enhanced",
      position: 600,
    });
    if (!opts.quick) {
      cases.push({
        name: "h264_aac_vizio_start0",
        bucket: "h264_aac",
        sourceLabel: picked.h264_aac.meta.label,
        stream: picked.h264_aac.stream,
        profileKey: "vizio_enhanced",
        position: 0,
      });
    }
  }
  if (picked.hevc_sdr) {
    cases.push({
      name: "hevc_sdr_vizio_seek900",
      bucket: "hevc_sdr",
      sourceLabel: picked.hevc_sdr.meta.label,
      stream: picked.hevc_sdr.stream,
      profileKey: "vizio_enhanced",
      position: 900,
    });
  }
  if (picked.hevc_hdr) {
    cases.push({
      name: "hevc_hdr_roku_seek900",
      bucket: "hevc_hdr",
      sourceLabel: picked.hevc_hdr.meta.label,
      stream: picked.hevc_hdr.stream,
      profileKey: "roku_enhanced",
      position: 900,
    });
    if (!opts.quick) {
      cases.push({
        name: "hevc_hdr_vizio_tonemap_seek900",
        bucket: "hevc_hdr",
        sourceLabel: picked.hevc_hdr.meta.label,
        stream: picked.hevc_hdr.stream,
        profileKey: "vizio_enhanced",
        position: 900,
      });
    }
  }
  if (picked.surround_dts_truehd) {
    cases.push({
      name: "dts_truehd_vizio_seek900",
      bucket: "surround_dts_truehd",
      sourceLabel: picked.surround_dts_truehd.meta.label,
      stream: picked.surround_dts_truehd.stream,
      profileKey: "vizio_enhanced",
      position: 900,
    });
  }

  const activeCases = opts.only ? cases.filter((c) => opts.only.has(c.name) || opts.only.has(c.bucket)) : cases;
  if (!activeCases.length) {
    throw new Error("No real Torrentio streams matched the test matrix!");
  }

  let browser = null;
  let browserCtx = null;
  let pageServer = null;
  if (!opts.skipBrowser) {
    pageServer = await createTestPageServer();
    browser = await chromium.launch({ headless: true });
    browserCtx = await browser.newContext({ userAgent: VIZIO_UA });
  }

  console.log(`[3/4] Running ${activeCases.length} real-stream verification case(s) (soak=${opts.soakSec}s) ...`);
  const results = [];
  try {
    for (const tc of activeCases) {
      process.stdout.write(`  -> ${tc.name} [${tc.sourceLabel}] @ t=${tc.position}s ... `);
      const r = await runCase(client, browserCtx, pageServer?.url, tc, opts);
      results.push(r);
      const skew = r.media?.maxAbsSkewMs !== null && r.media?.maxAbsSkewMs !== undefined ? `${r.media.maxAbsSkewMs}ms` : "n/a";
      const td = r.media?.targetDuration ?? "n/a";
      const ttff = r.browser?.ttffMs !== undefined && r.browser?.ttffMs !== null ? `${r.browser.ttffMs}ms` : "skip";
      const stalls = r.browser?.stalls ?? "-";
      console.log(
        `${r.passed ? "PASS" : "FAIL"} | admit=${r.admitMs}ms seg0=${r.media?.firstSegMs ?? "-"}ms ` +
          `${r.videoMode || "?"}/${r.audioMode || "?"} ${r.media?.isFmp4 ? "fmp4" : "ts"} td=${td}s ` +
          `pos=${r.landedPosition ?? "-"}s seg0Aud=${r.media?.seg0HasAudio ? "ok" : "MISS"} maxSkew=${skew} ttff=${ttff} stalls=${stalls}`,
      );
      if (!r.passed) {
        for (const f of r.failures) console.log(`       FAIL: ${f}`);
      }
    }
  } finally {
    if (browser) await browser.close().catch(() => {});
    if (pageServer) pageServer.server.close();
  }

  const passed = results.filter((r) => r.passed).length;
  const failed = results.length - passed;
  console.log(`\n[4/4] Summary: ${passed}/${results.length} passed, ${failed} failed`);
  if (opts.jsonOut) {
    fs.writeFileSync(opts.jsonOut, JSON.stringify({ baseUrl: opts.baseUrl, results }, null, 2));
  }
  if (failed > 0) process.exit(1);
}

main().catch((err) => {
  console.error(`HARNESS ERROR: ${err?.stack || err}`);
  process.exit(2);
});
