# Playback API v1

The backend is an integration, not a privileged in-process consumer. Neither
product account/profile IDs nor provider-specific catalog logic appear here.
All public traffic to this API must use HTTPS. Inputs independently support HTTP
and HTTPS. URLs and required upstream headers are confidential.

## Torrent and archive inputs

When `/v1/capabilities` reports `torrent: true`, `input.url` additionally accepts
a BitTorrent v1 `magnet:?xt=urn:btih:...` URI, an HTTP(S) `.torrent` URL, or a
direct HTTP(S) stored `.rar` URL. The runtime opt-in is `TORRENT_ENABLED=true`;
disabled requests return `422 unsupported_output` without source I/O. `torrent`
reports the opt-in: while the torrent worker can't open, for example on a full
disk, torrents return `503 torrent_worker_unavailable` and the next one tries again.
These inputs require `live: false`; `live: true` returns `422 unsupported_output`.
Optional `input.file_index` (0–65535) selects a torrent payload entry. It is
invalid on ordinary HTTP media/archive inputs. Without it, selection chooses
the largest recognized media/archive payload. Missing/unsupported selections
return `422 unsupported_output`.

Magnets allow one v1 hash and optional display name/tracker parameters. They
refuse source-provided peers, alternate sources and embedded credentials.
Trackers are not contacted; private tracker torrents and webseed metainfo are
unsupported. DHT/peer traffic is the documented opt-in transport-policy exception.
Metainfo and direct archive fetches retain vetted DNS/redirect/egress rules.
Headers apply to those HTTP fetches; magnets require empty headers.

Ready responses additionally include `input_file: {"index":0,"name":"clip.mkv",
"size":123456}` for the selected playable file. Archive metadata describes the
selected member. Only its basename/size/index are returned, never an infohash,
peer list, cache path or private loopback capability. Namespaces, key quotas,
idempotency, viewer leases and media authorization retain their existing rules.
Pending source preparations count toward admission before network activity;
cancellation retains their charge until owned work settles.

Stored RAR members support byte ranges across ordered volumes with no spool
copy. Compressed torrent members must finish bounded, verified extraction before
playback, then support seeking within the completed spool. Partial-progress seek,
encrypted archives and direct compressed HTTP RAR are unsupported. Capacity
refusal is `429 torrent_cache_capacity`; preparation timeout is `504
startup_timeout`; preparation/processing failures are redacted `502` errors.
Outputs continue through the existing FFmpeg planner; public raw torrent/archive
bytes are not served. Native torrent byte delivery is a separate local
[Kotlin facade](ffi/README.md).

## Credentials

`Authorization: Bearer <API_KEY>` authorizes only bootstrap key management:

- `POST /v1/keys`: label, namespaces, scopes, quotas and optional Unix expiry;
  returns a random integration secret once (`201`).
- `GET /v1/keys`: redacted key records; no secrets.
- `DELETE /v1/keys/:id`: idempotent revocation (`204`) and viewer release.

Integration scopes are `capabilities`, `create`, `read`, `renew`, `release`.
Namespaces are exact-match strings. Quotas have `inputs`, `outputs`, `viewers`.
Integration secrets authenticate control requests only. Viewer media credentials
authenticate one viewer's resources only; they cannot access control routes.

## Session lifecycle

`POST /v1/sessions` requires a valid `Idempotency-Key` (1–128 letters, digits,
hyphens or underscores) and a JSON body shaped as follows:

```json
{
  "namespace": "example",
  "input": {
    "url": "http://media.example.test/live.ts",
    "headers": {},
    "live": true
  },
  "output": {
    "protocol": "hls",
    "conversion": "auto",
    "video_codecs": ["h264"],
    "audio_codecs": ["aac"],
    "max_width": 3840,
    "max_height": 2160,
    "audio_track": null,
    "subtitle_track": null,
    "audio_language": null,
    "preferred_audio_language": null,
    "preferred_subtitle_language": null,
    "subtitles_off": false
  },
  "position_seconds": 0
}
```

`conversion` is `auto` (default), `audio`, `video`, or `audio_video`. It explicitly
requests which media components must be encoded; automatic mode retains the
copy/remux-first planner. These are closed choices, never arbitrary FFmpeg
arguments. Track indices are absolute input indices bounded to 65535. Optional
language tags are at most 35 ASCII alphanumeric/hyphen characters. Explicit track
selection and language preferences are passed to the inspected engine planner.
`subtitles_off` cannot be combined with a subtitle index or preferred subtitle
language.

`audio_policy` is optional. `"stereo_aac"` requires inspection of the selected
source track before original delivery or audio copy: AAC-LC, one or two channels,
and a known 32, 44.1 or 48 kHz sample rate. Other selected audio is encoded to
AAC-LC stereo at 48 kHz while compatible video is copied. AC-3/E-AC-3 are converted
because this output has no simultaneous AAC fallback. Sources with multiple
audio tracks use managed delivery so the receiver gets the selected stream.
Original delivery also requires a decoded audio frame from the existing source
inspection. For an original MP4 candidate, the frame sample is bounded to the
first 48 demuxed packets. Managed HLS checks up to eight of the published startup
segments for audio packets. MPEG-TS reads at most 32 MiB across those segments.
A track starting within this window preserves its original timestamps. Startup
fails if no audio arrives within the window and startup deadline. Explicit
audio-only conversion requires a selected audio track and, when the source has
video, copyable video at the requested position. Video-only inputs remain
video-only. Inspection and
required-track failures fail preparation. Progressive delivery only accepts
automatic conversion without an audio policy. Use HLS for `stereo_aac`.
Omitting the policy preserves codec-based planning. Clients check
`/v1/capabilities` for `"stereo_aac": true` before sending the policy. On older
gateways, request HLS with AAC and `conversion: "audio"` (or `"audio_video"` when
video conversion is also required).

A source with sound and no picture, on demand or live, is delivered as HLS with
its sound only: `video_mode` is `"none"`, `video_codec` is empty and `width` and
`height` are 0. Cover pictures and chapter pictures are not video. Its copied
sound starts at the requested position, not at a keyframe. `conversion` `video`
plans it like `auto`, `audio_video` like `audio`; `progressive` is refused. Text
tracks inside it are not offered in this output.
`video_mode` and `audio_mode` are never both `"none"`. A source that may have a
picture FFmpeg can't read is not sound only and fails preparation as before: an
unidentified stream, MPEG-TS private data of an unknown kind, MPEG-TS sound whose
stream type isn't one for sound, or an HLS playlist that names a picture.

A preferred subtitle language picks a text track in that language, the default
one first, skipping signs-only tracks (forced, or titled signs/songs/forced
without full/dialogue). Optional `subtitle_mode` is `always` (default) or
`foreign`: with `foreign`, when the selected audio's language equals
`preferred_audio_language` (English when absent), the signs-only track in the
subtitle language is picked instead, and none when the file has none or the
audio language is unknown.

Each entry of `audio_tracks` / `subtitle_tracks` has a `title` (the file's
title tag, else `"audio track N"` / `"subtitle track N"`); audio entries also
carry `channels` when the probe reports it.

`receiver` (optional, `{"ten_bit": bool, "hdr": bool, "video": [{"codec": str, "max_width": u32?, "max_height": u32, "ten_bit": bool, "hdr": bool, "max_level": u32?}]}`)
describes a TV or cast receiver. Its `video_codecs`/`audio_codecs`
are the receiver's decoders (`h264`, `hevc`, `vp9`, `av1`; `aac`, `ac3`,
`eac3`), `max_width`/`max_height` its largest picture, and `protocol` is `hls`
or `native_mp4`. When `video` is non-empty, each source codec is checked against
its own entry (omitting `max_width` derives 16:9 width from `max_height`) and
unlisted codecs are not copied; when `video` is omitted or empty, top-level
`max_width`/`max_height`/`ten_bit`/`hdr` apply to every declared codec. H.264
`max_level` is expressed in tenths, for example `41` for level 4.1. Managed
output defaults to fMP4 HLS, and every subtitle stays a WebVTT rendition:

| Source | Plan |
|---|---|
| H.264, or HEVC/VP9/AV1 the receiver declares within that codec's size, bit depth (`ten_bit`) and HDR (`hdr`) | Video copied (remux) |
| Anything else (MPEG-2, HEVC 10-bit without `ten_bit`, HDR without `hdr`, over codec size) | Video encoded to H.264 at H.264's max size (capped at 1080p) |
| AAC LC stereo; AC-3 (≤ 6 ch) or E-AC-3 (≤ 8 ch) the receiver declares | Audio copied |
| DTS, TrueHD, multichannel AAC, undeclared AC-3/E-AC-3, MP2 | Audio encoded to AAC stereo |
| Original MP4/HLS with H.264 and AAC within H.264's max size | Original delivery, as for browsers; original HEVC HLS is never handed to a receiver |

A resumed on-demand copy starts at the preceding keyframe and reports it as
`position`. Live receivers read the shared ingest; a live receiver with a
selected subtitle uses MPEG-TS, so its video is copied only when it is H.264.
`hdr` requires `ten_bit` (both top-level and per entry), duplicate codecs in
`video` are rejected, and `progressive` is refused for receivers. Normalized output plans, including chosen tracks and conversion modes,
still determine worker sharing; request preferences cannot merge incompatible
outputs. Use matching control clients/gateway builds for these new fields.

Gateways advertising `receiver_hls_ts: true` in `/v1/capabilities` accept
`output.receiver.hls_ts_only: true` for receivers that require MPEG-TS HLS.
The field defaults to false and is omitted when false. It cannot be combined
with `receiver.demuxed_audio: true`. Original MP4 remains eligible when requested
with `native_mp4` and verified compatible. HLS uses managed MPEG-TS with H.264
and AAC, and WebVTT for selected text subtitles. The receiver's H.264 envelope
still governs original, copied, and encoded video. TS-only receivers and
receivers using `stereo_aac` require a verified H.264 profile and level for
original delivery or video copy. MPEG-TS copy at a nonzero VOD position
requires a verified keyframe within six seconds before the requested position.
If copying is impossible, automatic mode can encode video and audio-only
conversion returns `unsupported_output`.

Managed HLS with copied video (on-demand and live) advertises a fixed six-second target
for video and separate audio. If startup produces a longer target or a segment
over 32 MiB, `auto` tries one H.264 encode on the same input within the original
startup deadline. The requested position, track selection, receiver limits and
encoder quota still apply. The ready viewer reports the actual output modes.

If a copy exceeds either limit after publication, its viewers fail with
`compatible_delivery_required`. A GET or HEAD with the original media capability
returns HTTP 406 until release, expiry or key revocation. To continue, open a
new session at the current playback position (or `0` for live) with `conversion` set to `video`.
The gateway remembers up to 1,024 rejected copy plans for five minutes so a
fresh automatic request for the same plan skips the copy.

This is a schema example, not a playable public URL. Live `progressive` is
accepted only for the supported subset described in
[progressive live delivery](#progressive-live-delivery), which also states the
on-demand behavior; every other live `progressive` request fails with
`unsupported_output`, with no silent switch to HLS. Dimensions represent decoder capabilities,
not a product quality preference. Track indices are absolute input indices.
Live sessions start at zero. Source URLs cannot contain embedded userinfo or
fragments. At most 32 upstream headers, with 4096 bytes per value, are accepted;
transport-control headers and ambiguous duplicate names are rejected.

Nonempty declared headers are confidential provider authority. For ordinary HTTP
media the gateway mediates them through an owned loopback byte capability;
FFprobe and FFmpeg receive no source headers or original URL. Every range request
validates status, exact Content-Range and body length behind vetted egress, and
cross-origin redirects drop every declared header. Header-bearing media currently
requires nonlive byte-range support and a recognized binary signature (MP4,
Matroska/WebM, MPEG-TS, Ogg, FLAC, MP3/ADTS, AVI/WAVE). Playlists, other containers,
live sources and nonranged bodies fail closed; required headers are never silently
ignored. Torrent/metainfo and RAR headers retain their existing vetted resolver.
The relay is independent of TORRENT_ENABLED, shared only for the exact namespace
and input identity, and revoked when its final output owner closes. Its private
capability suffix and size are transport details; HTTP responses do not invent an
input_file name, selected file index or file metadata.


The response contains `id` (viewer ID), `job_id`, `status`, `expires_at`,
`error_code`, `renew_after_seconds`, and `playback` when ready. Playback contains
the viewer-scoped relative media URL and format/track metadata, never an upstream
URL, engine capability or integration key. A ready response is `201`; joining an
already-starting worker can return `202`. HTTP starts retain a 30-second preparation budget. Torrent starts have a
120-second budget and renew their viewer lease while the authenticated create
request remains active. The private runtime separately enforces 60 seconds
without meaningful startup progress.
Repeating an identical idempotency key reuses the viewer and its media URL;
changing the body under that key returns `409`.

- `GET /v1/sessions/:id` reads authorized state and the same media URL.
- `POST /v1/sessions/:id/renew` renews a live viewer lease; no body is required.
- `DELETE /v1/sessions/:id` releases that viewer (`204`), not the shared job.
- `GET /v1/capabilities` reports protocol version, supported delivery transports,
  own namespaces, operation scopes and configured quota limits. Integrators can
  validate key permissions without creating a playback session.
  The available object reports remaining inputs/outputs/viewers for that key;
  output availability also respects the engine's global worker admission. These
  are advisory snapshots, not reservations. Stopping jobs remain charged until
  teardown; a compatible viewer may reuse an existing job despite no room for
  a new input/output.
  `subtitle_mode: true` means `output.subtitle_mode` is accepted; send it only
  to gateways that report it.

Leases last 60 seconds; renew every 20. Media reads do not renew leases. Shared
on-demand workers have 15 seconds of zero-viewer grace; a live worker stops as
soon as its last viewer leaves, and an idle live worker of another source stops
before a new live source is opened. Startup and cleanup retain quota until
workers stop. Expired/released sessions cannot be revived by renewal.
Eligible live replay outputs share one input across differing normalized plans.
A live ingest that loses its upstream (clean end of response, error or no new
segment for 10 seconds, longer for long-GOP sources) reconnects in place up to
five times with backoff; its replay continues the previous sequence and
timestamps, so outputs see no jump backwards. An HLS channel that closed its
playlist is read on from the first part it did not list before; while there is
none, the attempt counts as failed, and after three of those a start that has
nothing to play yet fails. A playlist that is closed from the start (a recording)
is read at its own pace, six seconds ahead; an output of its first 15 seconds
begins at its beginning, a later one near the place it has reached. After a break
it goes on at the part it had reached; parts that are gone for good are left out.
Once a channel has ended, its replay stays for up to 30 seconds until every
output has read it.
A new viewer never joins a live
ingest or output that stopped advancing: it is replaced by a fresh one.
Independent fallback or VOD output pipelines each consume an input reservation;
viewers joining an identical existing job do not reserve another input. This
accounting does not promise universal single-ingest for every source/transport.

### Deferred prepared viewer

When `GET /v1/capabilities` reports `prepared_viewer: true`, `POST /v1/sessions`
accepts an opt-in `"deferred": true`. It validates the request and records it,
then returns `201` with `status: "prepared"`, a viewer `id`, a renewable
`expires_at` and no `playback`; it makes no upstream connection and reserves no
input, output or provider connection yet. `POST /v1/sessions/:id/renew` and
`DELETE /v1/sessions/:id` behave exactly as for starting viewers.

`POST /v1/sessions/:id/activate` adopts that viewer at handoff: it reserves the
input/output, inspects the source, plans the output and starts ingest then,
returning `200` when ready or `202` while still starting. Provider connection
accounting begins at activation, not preparation. An expired, released or
failed preparation frees its lease immediately and cannot be activated.
Idempotent retries of a `deferred` create reuse the same prepared viewer;
changing the body under the same key still returns `409`.

Header-free disguised HLS inputs (segments named or typed as images/stylesheets, or with
an image/CSS prefix before the media) need no integration change: the engine
reads them through a private loopback sanitizer that applies the input's
headers and egress route itself. A disguised input whose segments are on
another origin behind an egress proxy is refused at inspection.

### Progressive live delivery

Decision recorded 2026-09-30 (playback-gateway#1), extended to Matroska on
2026-10-02 (playback-gateway#11): original progressive
delivery is a same-container lossless remux, not byte-identical forwarding.

- **Supported subset.** `input.live` is `true`; the input container is
  MPEG-TS whose private replay is MPEG-TS (delivered as MPEG-TS, `video/mp2t`,
  `stream.ts`), or Matroska whose private replay is Matroska (FFV1 video, FLAC
  audio or text subtitles; delivered as Matroska, `video/x-matroska`,
  `stream.mkv`); the video and the selected audio codecs are inside the private
  replay set and in the request's `video_codecs`/`audio_codecs`; the picture is
  progressive and within `max_width`/`max_height`; `conversion` is `auto`; and
  no subtitle track or preferred subtitle language is requested. Live HLS, MP4
  and other inputs, mismatched container families (for example H264/AAC in
  Matroska, whose replay is MPEG-TS, or an MPEG-TS input whose replay would be
  Matroska), and any live request needing an encode fail at request time with
  `unsupported_output`, before any ingest, reader or reservation starts.
  On-demand `progressive` requests are outside this contract: they keep the
  pre-existing original-file transport when the original container and codecs
  are compatible, and otherwise fail with `unsupported_output`.
- **Execution.** Compatible viewers in one namespace with the same source and
  headers share one authenticated upstream ingest, the same one shared HLS
  outputs use. Each viewer gets its own job: a copy-only FFmpeg reader of the
  private replay that can open only gateway-generated local files. An MPEG-TS
  reader reads the private playlist. A Matroska reader opens nothing but its
  own stdin: the gateway follows the private Matroska playlist and writes one
  continuous Matroska stream to it (the EBML header, an unknown-size Segment,
  Info and Tracks once, then only the Clusters of each listed segment in
  order), because the private segments are complete Matroska files that a
  single demuxer cannot read back to back. The output
  carries the first video and the one selected audio track (or none);
  metadata, chapters, data and subtitle streams are dropped. No packet is
  re-encoded.
- **Join and seek.** A reader starts at the second-newest listed replay segment,
  at a segment boundary, which is a keyframe, and writes fresh container headers.
  A Matroska reader that falls so far behind that a segment it has not read was
  evicted fails rather than skip media.
  There are no byte ranges (`Accept-Ranges: none`), no seeking and no content
  length. Each viewer's media URL can be opened once with `GET` (`HEAD` is
  answered without consuming it). A second `GET` on the same viewer fails, so
  reconnecting requires a new viewer session.
- **Bounds.** Each reader has a bounded in-memory channel (32 chunks of 64 KiB).
  A reader that leaves it full for 20 seconds, including a viewer that never
  opens its URL, is evicted: its stream ends with an error and its job fails
  with `processing_failed`. The shared replay keeps its own time and byte
  window and deletes segments regardless of reader position, so a slow or
  stalled reader never retains shared storage or delays another viewer.
- **Termination.** A live progressive body never ends cleanly. When its job
  fails (storage exhaustion, eviction, ingest or reader failure), is released
  or expires, or its reader stops for any reason, the gateway aborts the
  chunked response without a terminating chunk (the connection is reset), so a
  client sees a transport error, never an apparently complete stream. A
  client must treat any end of a live progressive body as a failure and start
  a new viewer session to continue.
- **Lifecycle.** Each viewer has its own media token, lease, expiry and release.
  A closed client connection ends that viewer's reader. Releasing or expiring a
  viewer stops only its reader. When the last reader
  of an input is torn down, the ingest is cancelled, its process reaped and its
  storage removed; reservations are released only after that teardown.
- **Quotas.** Every progressive viewer uses one output reservation. All outputs
  of one live input, progressive or HLS, use one input reservation.

### Shared live text subtitles

Subtitle metadata keeps the absolute source `input_index`. A selected HLS
subtitle is a separate WebVTT rendition: `output_index` and
`output_stream_index` are both zero within that rendition, never native player
track IDs or indices in the AV segment. This corrects the earlier combined-map
stream index; clients must resolve native tracks through their player.

The Linux shared replay adapter qualifies SubRip alongside
the eligible AV codecs listed in `docs/LIVE_SHARING_FORMATS.md`. All eligible
caption tracks are retained even when the first output disables subtitles.
Compatible viewers and differing HLS output plans share one input. Caption
selection remains part of the output plan; release, expiry and credentials
remain viewer scoped.

Decoded WebVTT preserves cue intervals and overlapping cues across replay
eviction, with stable cue IDs in dependent segments. Styling follows the
existing conversion to plain WebVTT. Live control position remains zero; seeking
here means a player seeking within currently retained HLS segments, not a new
control API rewind origin. A reader outside retained media can fail.

Caption blocks are bounded at 32 KiB and the shared cue cache at 1 MiB/8192 cues;
completed cues retain 180 seconds of reader grace, while still-active cues remain
until their end. Overflow or invalid caption timing fails the affected ingest
safely, rather than silently dropping captions. The supported Docker media
tmpfs bound also remains required. ASS/SSA/WebVTT, bitmap, DVB/PGS/teletext, mov_text/text,
unqualified codecs and non-Linux subtitle replay keep the independent path.
These are qualification boundaries, not a universal subtitle-format promise.

## Media and errors

Returned `/media/<viewer>/<capability>/<file>` URLs authorize `GET`/`HEAD` for
playlists, dependent segments, initialization data and other engine resources.
Child references remain under that viewer URL. Release, expiry and integration
key revocation deny subsequent requests. Media CORS permits GET/HEAD and Range
without cookies, allowing browsers to consume their private capability URL. With
`MEDIA_ORIGINS` set (comma-separated exact origins such as the cast receiver's
`https://viptv.example`), only those origins are answered, including the
`OPTIONS` preflight; unset, any origin is. A literal `null` entry opts in to
opaque origins such as packaged TV apps.
All API/media responses use `Cache-Control: no-store` and `Referrer-Policy:
no-referrer`; do not place capability URLs in logs or analytics.

Errors use `{"error":{"code":"..."}}`, never raw subprocess/provider output.
Invalid requests are `400`, invalid credentials `401`, missing operation scope
`403`, unknown/foreign session IDs `404`, expired renewal `410`, incompatible
output `422`, and key quota exhaustion `429`. A viewer holding too many
unread in-flight media responses is refused `429 media_capacity` until its
responses complete or drop.

An identical HTTP on-demand request from the same key can reuse a ready
output without another source probe. A new output may reclaim an idle
on-demand job with no viewers. Key quotas can only reclaim that key's jobs.
Global limits prefer jobs from the same key. Slots remain charged through
teardown. When no suitable slot is available the gateway returns `429` with
`input_capacity`, `output_capacity` (`MAX_OUTPUTS`) or `encoder_capacity`
(`MAX_VIDEO_ENCODES`). Joining an existing output uses no new encoder.

An on-demand source that drops its connection or answers 500, 502, 504 or
520-524 is asked again at the byte reached for up to 26 seconds, and playback
goes on from there. A source without range support is not taken up again.

A live playlist never gets an end tag and a live continuous body never ends
cleanly. When the channel's source or its output ends, the session fails with
`processing_failed`; start a new viewer session to go on at the live edge. A
channel that is passed through keeps its last pieces for 20 seconds, in case it
goes on, before the session fails. Only a playlist that was already closed when
the session started is passed through with its end tag, as a recording.

An on-demand playlist gets its end tag only when the source was read to its end.
When a job stops short of the listed length, or its source had network trouble
and lists none or one that playback has passed, the gateway reads the source
once more behind the place reached. If the source goes on there or does not
answer, it was cut: what was made stays readable without an end tag, no further
viewer joins the job, and once its viewers have played it out the session fails
with `source_unavailable`. A new session for the same source starts a new job at
the requested place.

A start at or past the listed length is looked up in the source before it is
refused. If the source goes on there, the session starts and its delivery says
`"duration": 0`, which means unknown. So do later ones while the gateway still
remembers what it read about that source.

Startup timeout is `504`. Worker
and source preparation failures currently use safe generic `502` codes. More
specific upstream failure classification remains an acceptance item.

`/health` returns `200 {"status":"ok"}` or `503 {"status":"unhealthy"}` when
the configured media binaries reject an option the gateway passes. `/ready`
returns `503 not_ready` until startup checks pass. `/health` and `/ready` expose
no source, credential or job information. HTTPS
ingress, pending-inspection admission hardening and multi-output input sharing
are deployment acceptance requirements, not implied by a successful health check.

## Shared torrent input fields

Torrent VOD inputs accept `file_index` (otherwise largest file), `archive_index`
(stored-RAR member; otherwise largest member), `expected_file_size` (positive
outer torrent-file length, requiring explicit `file_index`) and up to 32 public
UDP/HTTP(S) `trackers`. Existing input bodies remain valid. File/member indices
are bounded to 65535; exact sizes are bounded to JavaScript's safe integer range.
These fields participate in source identity; they cannot merge incompatible
selection constraints. Native v1 negotiation is a separate backend contract.
Compressed/encrypted/missing archive errors and startup phase failures remain
closed codes; no source URL, private runtime token or decoder stderr is returned.

`GET /v1/preparations/:idempotency_key` reports `{ "stage": null | string }`
while that key's torrent create request is active. Only its integration key
and namespace with read scope can observe it. Stages are `finding_peers`,
`fetching_metadata`, `opening_archive` and `buffering`; no private source,
capability, byte count or authority is returned. Missing/retired requests return
404. Observing progress never renews a viewer or private runtime lease.
Existing session responses and protocol negotiation remain unchanged.

`DELETE /v1/preparations/:idempotency_key` cancels an owned torrent preparation
using release scope. With JSON `{ "namespace": "..." }`, it also records a
bounded 180-second cancellation tombstone so cancellation can precede admission.
The integration key and namespace must match; another key cannot cancel that
input. Active create waits unwind, and admission stays charged until real owned
IO/worker cleanup settles. A cancelled create returns
`source_preparation_cancelled`. Completed viewer release remains the session
DELETE route. Legacy gateways without preparation cancellation retain their
late-viewer reconciliation behavior in compatible backend consumers.


### Native MP4 preference

The additive `native_mp4` output protocol prefers gateway-owned, seekable original
MP4 only after FFprobe verifies conservative H264/AAC (or no audio), compatible
dimensions/tracks, progressive SDR video and exact ranged delivery. It returns
`format: "mp4"`, `mode: "direct"`, and the requested native start seek position,
with full source duration. Provider URLs/headers remain private and every viewer
retains scoped media authorization. Nonlive ordinary HTTP inputs only are
accepted; other containers/codecs/track preferences fall back internally to
ordinary managed HLS before reserving a viewer/output. HLS keeps its applied
source-cut clock. Capabilities explicitly advertise `native_mp4`; integrators
must retain HLS when this preference is absent or the source does not qualify.


Owned HTTP media range readers align fetches to 1 MiB chunks and coalesce
concurrent overlapping reads. Each source retains at most four chunk entries;
active reads remain independently owned and bounded by the private loopback
listener's connection limit. Source closure still waits for active readers.
After initial redirect validation, ranges reuse only the final vetted recipient
and its effective headers (all provider headers already stripped if any hop
changed origin). Every network fetch still traverses ordinary egress policy and
validates exact range, source size and body length. A stale/failed recipient is
refreshed through the original URL with original headers applied only there.

## External viewer captions

The additive `external_captions:["srt"]` capability and authenticated viewer-caption upload provide leased SRT sidecars without upstream URLs or application credentials. See [viewer-scoped external captions](docs/EXTERNAL_CAPTIONS.md) for the exact payload, timestamp rebasing, bounds and lifecycle. Existing embedded track selection remains available.
