# SPDX-License-Identifier: GPL-2.0-only
# Qualification only; uses the binaries from an explicitly selected local image.
ARG GATEWAY_IMAGE
FROM golang:1.25-trixie AS torrent-build
WORKDIR /src
COPY torrent-runtime .
RUN mkdir /out \
    && go test -c -p 1 -o /out/torrent-qualification . \
    && printf '#!/bin/sh\nexec env TORRENT_OWNED_WORKER=1 /fixtures/torrent-qualification -test.run "^TestGatewayQualificationWorker$"\n' > /out/torrent-worker \
    && printf '#!/bin/sh\nexec /fixtures/torrent-qualification -test.run "^TestGatewayQualificationSeeder$"\n' > /out/torrent-seeder \
    && chmod 0755 /out/torrent-worker /out/torrent-seeder

FROM rust:1.98-trixie AS fixture-build
WORKDIR /src
COPY . .
ENV CARGO_BUILD_JOBS=1
RUN cargo test --locked -p playback-gateway --lib --no-run \
    && mkdir /out \
    && executable="$(find target/debug/deps -maxdepth 1 -type f -executable -name 'playback_gateway-*')" \
    && test "$(printf '%s\n' "$executable" | wc -l)" -eq 1 \
    && cp "$executable" /out/gateway-lib-fixture

FROM ${GATEWAY_IMAGE}
COPY --from=torrent-build /out /fixtures
COPY --from=fixture-build /out /fixtures
# Compile-time fixture asset paths point here; only generated test media is copied.
# The compiled path starts at /src/control/../engine, so its parent must exist.
USER 0:0
RUN mkdir -p /src/control
USER 10001:10001
COPY engine/assets/rar-media /src/engine/assets/rar-media
ENV PLAYBACK_TEST_FFMPEG=/opt/ffmpeg/bin/ffmpeg \
    PLAYBACK_TEST_FFPROBE=/opt/ffmpeg/bin/ffprobe \
    TORRENT_WORKER=/fixtures/torrent-worker \
    TORRENT_TEST_SEEDER=/fixtures/torrent-seeder
ENTRYPOINT ["/fixtures/gateway-lib-fixture"]
