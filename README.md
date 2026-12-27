# Playback gateway

Independent HTTP(S) media delivery service under development. The engine supports
passthrough, remuxing and transcoding; product identity and catalogs stay outside
this repository. See PROVENANCE.md for the original tested engine source.

## Implementation status

The opt-in gateway torrent path now uses the shared Go runtime, with the same
immutable engine revision shipped to Android and desktop. It retains the existing
FFmpeg planner, output sharing and independently authorized viewer delivery.
See [gateway integration](docs/GATEWAY_TORRENT_RUNTIME.md),
[qualification](torrent-runtime/QUALIFICATION.md) and
[deferred performance](docs/TORRENT_PERFORMANCE_FOLLOWUP.md).
The opt-in [startup v2 control routes](docs/TORRENT_STARTUP_V2.md) preserve the
watchdog until a scoped decoder acknowledgement; v1 remains compatible.
Physical-device qualification and production rollout remain separate.

The standalone service, scoped control/media API and Docker image are implemented
and locally tested. Do not deploy it publicly until the remaining acceptance
work in SPEC.md is complete. Existing VIPTV deployments still use their
old engine until explicit backend/client cutover.

The control API uses an environment bootstrap API_KEY to issue revocable scoped
keys. Integration keys authorize namespaces and quotas, not application profiles.
Viewer credentials are separately scoped to playback sessions. See the control
crate's types/tests for the executable v1 boundary.

The engine now separates inspected output preparation from worker startup. The
control worker bridge reserves the engine's normalized plan, shares compatible
jobs, authorizes media resources per viewer, and retains admission through
cancelled-process cleanup. Real HTTP live fixtures verify five compatible
viewers share one active upstream connection; distinct namespaces stay isolated.

Eligible live HLS outputs now share an independent FFmpeg ingest even when their
normalized output plans differ. The ingest copies inspected H.264/HEVC/MPEG-2 video and
AAC/MP2/MP3/AC3/EAC3 audio to a private rolling HLS replay; output readers have
only local-file protocols enabled. HTTP(S) MPEG-TS and HLS sources use the same
ingest seam, retaining upstream egress checks for every child resource. Late
outputs start from retained keyframe segments, with verified source-to-replay
track indices. Releasing or failing one output preserves the other outputs.

Verified FFV1 video or FLAC audio selects private Matroska segments with a rolling
M3U8 index instead of TS. The gateway joins those segments into one Matroska
stream on each output's stdin. This is a tested internal adapter, not public
Matroska HLS: client HLS output remains TS/fMP4. Gateway-owned eviction retains
12 listed segments, three old segments for active readers and an open new file.
See [live format qualification](docs/LIVE_SHARING_FORMATS.md).
See [progressive live delivery qualification](docs/PROGRESSIVE_QUALIFICATION.md).

Linux SubRip subtitle inputs now use the private Matroska adapter and bounded
decoded cue carryover. Long overlapping cues survive original-segment eviction,
including when captions are enabled only by a late output. Source track identity
stays absolute; selected WebVTT stream index is zero within its separate rendition.
See [shared subtitle qualification](docs/SHARED_SUBTITLES.md).

Sources containing unqualified subtitle formats or other video/audio codecs
retain their existing independent execution paths. They are not yet
qualified for cross-output single-ingest. Progressive live delivery is a
same-container lossless remux of the shared replay for a narrow supported subset
only (live MPEG-TS, and live Matroska with a Matroska replay); see [progressive live delivery](API_V1.md#progressive-live-delivery). Different fallback output plans reserve
separate physical input slots; identical plans still share their existing job.
VOD seek origins remain distinct. The
replay has 12 retained segments plus deletion grace, a 20-second first-segment deadline
and an operator replay watchdog (LIVE_REPLAY_MAX_BYTES, default 256 MiB). The
supplied Compose deployment independently bounds media allocation with a nested
256 MiB tmpfs and /tmp with 64 MiB, preserving credentials on the parent volume.
See [bounded media](docs/BOUNDED_MEDIA.md) for scope, tuning and upgrade handling.
See [bounded sustained 4K copy qualification](docs/CBR4K_QUALIFICATION.md) for
the configured CBR workload, exact byte/progress evidence and its limitations.
The sampled watchdog can overshoot; it is not the filesystem bound. See
VALIDATION.md for the qualification checks and their limits.

## Transport policy

### Opt-in torrent and archive inputs

`TORRENT_ENABLED=true` enables public BitTorrent v1 magnets and HTTP(S) `.torrent`
inputs. It defaults to false. When enabled, startup opens the supervised Go
worker. If that fails, the gateway runs without torrents: it logs the reason once
per outage, answers torrents with `503 torrent_worker_unavailable` and tries again
at the next one. Set `TORRENT_WORKER` for a local build; the Docker image includes
the pinned Linux x86_64 executable and dependency notices.

Torrent acquisition uses public UDP/HTTP(S) trackers, DHT, PEX and TCP/uTP through
unmodified anacrolix/torrent. Caller tracker hints are preserved. Private trackers,
webseeds, alternate source/peer parameters and automatic router mapping are
outside this release. HTTP metainfo and direct HTTP RAR remain behind the vetted
egress proxy. Native clients acquire locally and do not use this gateway route.

Inputs must be VOD. `input.file_index` selects a torrent file; otherwise the
largest file wins, with stable index ties. Optional `trackers`, `archive_index`
and `expected_file_size` preserve discovery and resolved selection constraints.
The selected length may exceed device storage. Stored, unencrypted RAR/RAR5,
including multipart archives, maps member offsets to verified torrent pieces;
compressed/encrypted entries are specifically refused.

`TORRENT_CACHE_MAX_BYTES` remains the aggregate gateway input cache budget,
default 2 GiB and minimum 256 MiB. The runtime uses piece-addressed storage,
counts incomplete writes and records, and retains verified pieces across
stop/restart. It keeps 512 MiB of the disk free; with less than that, the worker
doesn't open (`torrent_cache_disk_full` in the log). When the disk fills up while
a torrent plays, the worker tries again every second and fails the torrent after
20 seconds, with the same word in the log. The runtime directory is
`DATA_DIR/torrent-cache/shared-runtime-v2`, with exclusive worker ownership.
`TORRENT_PIECE_CACHE_BYTES` and `TORRENT_LISTEN_PORT` are legacy comparison
settings and do not configure the shared Go transport. Output spooling has its
own independent limits; use the operator filesystem mounts described in
[bounded media](docs/BOUNDED_MEDIA.md).

Preparation has a 120-second torrent budget and the runtime's 60-second
meaningful-progress limit. Private authority renews while preparation is active;
viewer leases renew while an authenticated create request opens the output.
Existing HTTP startup limits remain unchanged. Source metadata acquisition is
serialized per source identity, allowing unrelated torrents to proceed concurrently.
The final output closes its private handle; retirement retains admission until
owned cleanup settles. A stuck worker is terminated, and recovery revalidates cache.

The gateway production dependency graph excludes rqbit. Engine-neutral input
descriptors, HTTP archive reservations and tracked Range tasks do not enable its
transport feature. The old engine/facade remains behind the explicit engine
`torrent` feature for native v1 compatibility, development comparison and rollback
qualification. Workspace tests enable it to preserve inherited comparison tests.
See [legacy facade](ffi/README.md), [comparison ledger](docs/TORRENT_QUALIFICATION.md)
and [native v1 policy](docs/NATIVE_NETWORK_POLICY.md).

IPTV inputs can use **HTTP or HTTPS**. Public gateway control and media endpoints
must sit behind HTTPS ingress. The gateway can fetch plain HTTP upstream while
serving HTTPS to clients; the provider hop remains unencrypted. Private/reserved
upstream addresses are denied, including redirects and child resource fetches.
The loopback exceptions used in fixtures are not compiled into production.

FFmpeg/ffprobe must use GnuTLS and enable TLS verification by default. This
protects HTTPS inputs and HTTPS children of HTTP playlists without breaking
ordinary HTTP inputs. Startup rejects unqualified binaries. The Docker image
builds signed FFmpeg 9.0.2 sources with GnuTLS, x264, zimg, VAAPI and oneVPL.

Network inputs use FFmpeg's finite HTTP range requests: 1 MiB during initial
probing and 8 MiB during subsequent reading. This supports file origins that
reject open-ended ranges, while retaining FFmpeg's seek and continuation logic.
Engine warnings record bounded failure categories and recognized HTTP status
codes; dependency transport logs and arbitrary environment filters are disabled
to keep source credentials out of service logs.

## Local service

Set a unique `API_KEY` of at least 32 characters in an ignored `.env`, then run
`docker compose up --build`. The compose file binds only `127.0.0.1:8090`; adding
public HTTPS ingress is an operator action, not automatic deployment. The image
runs as UID/GID 10001 with a read-only root and dedicated writable data volume.
Do not share that data directory between instances. An OS-held lock prevents a
second instance from cleaning or changing another instance's media.

For a native development run, use `cargo run --locked -p playback-gateway` with
`API_KEY` set. Defaults: `DATA_DIR=data`, `BIND_ADDRESS=127.0.0.1:8090`,
`MAX_OUTPUTS=8`, `FFMPEG_PATH=/usr/bin/ffmpeg`, `FFPROBE_PATH=/usr/bin/ffprobe`.
Port 0 in `BIND_ADDRESS` takes a free port; the start line names the opened address.
Optional `MAX_VIDEO_ENCODES` (1–128, unset is unlimited) caps concurrent video
encodes across all keys; `MEDIA_ORIGINS` limits media CORS to the listed origins
(`null` opts in to opaque origins).
An existing data directory must be private to its owner. Optional `QSV_DEVICE`
and `VAAPI_DEVICE` select render nodes; a container operator must also map the
specific device and grant the container user the appropriate device-group access.

Pre-Xe Intel Quick Sync requires a compatible hardware runtime in addition to
oneVPL. The optional [Intel legacy profile](docs/INTEL_QUICK_SYNC.md) packages and
checks that runtime without changing the default generic image.

`/health` reports `503 unhealthy` when the configured FFmpeg or ffprobe rejects a
media option the gateway passes; `/ready` reflects startup checks, that media
option check and the reaper. SIGTERM and Ctrl-C stop accepting requests, drain
in-flight requests and stop workers; during the startup checks they end the
gateway at once.
HTTP draining has a five-second grace bound so an unread response cannot defer
worker shutdown indefinitely. Linux media children also terminate with their
creating parent thread after abrupt owner death; other host platforms are not
crash-qualified. See [container qualification](docs/CONTAINER_QUALIFICATION.md).
Reverse-proxy access logs must redact `/media` capability paths. Never log
Authorization headers, request bodies or session response bodies.

See [API_V1.md](API_V1.md) for the independent API contract.

Run `cargo test --locked --workspace`; GitHub Actions runs it on every pull request
and on `main`. Real FFmpeg/hardware tests are opt-in, don't run there and are not
certified by mocked process tests. Generated media belongs in a dedicated volume.
No source credentials, databases or screenshots belong in this repository.


## HDR hardware profiles

See [hardware acceleration](docs/HARDWARE_ACCELERATION.md) for the unified
Intel Gen12+ (Core i5-12500 / UHD 770, N100/N150, Arc, Core Ultra) and AMD
Radeon / Ryzen APU GPU image (`scripts/build-gpu-image.sh`, `compose.gpu.yaml`)
and [Intel Quick Sync](docs/INTEL_QUICK_SYNC.md) for legacy Gen8–11 (UHD 630).

Set `QSV_DEVICE` on Intel or `VAAPI_DEVICE` on AMD; startup probing detects
bounded VBR encoding, per-codec hardware decoding (`h264`, `hevc`, `vp9`,
`av1`), zero-copy HDR tone mapping (`QsvOpenCl` on Intel Gen12+/Arc, DRM-derived
Vulkan Video + `libplacebo` on AMD RDNA 2/3/4), and GPU deinterlacing without
requiring model-specific profile names. Legacy `QSV_PROFILE=b50`,
`QSV_PROFILE=uhd630`, `VAAPI_PROFILE=rx7900xt`, and
`VAAPI_PROFILE=rx7900xt-throughput` remain supported as aliases.

Use `VAAPI_PROFILE=throughput` on AMD hosts with sufficient CPU and upload
bandwidth to decode HEVC HDR on 12 CPU threads while keeping Vulkan Mobius LUT
processing and `h264_vulkan` encoding on the GPU. Set `VAAPI_PROFILE=vaapi` to
force VAAPI + `libplacebo` instead of Vulkan Video.

Qualify PQ and HLG on a mapped Radeon with host FFmpeg including libx265:

```sh
PLAYBACK_TEST_VAAPI_DEVICE=/dev/dri/renderD128 \
PLAYBACK_TEST_FFMPEG=/usr/bin/ffmpeg PLAYBACK_TEST_FFPROBE=/usr/bin/ffprobe \
cargo test --locked -p playback-engine --features torrent --lib \
  real_vaapi_hdr10_session -- --ignored --nocapture
```
