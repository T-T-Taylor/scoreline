# Scoreline worker/api image. One image runs both binaries — `command:
# api` or `command: worker` picks the process.
#
# The heavy part is the pipeline's runtime: system FFmpeg (ffmpeg-next),
# pdfium (loaded at runtime), and the oemer OMR Python environment
# (Python 3.11 + onnxruntime 1.15.1, because newer ONNX runtime rejects
# oemer's 2022-era models). Lavapipe (Mesa software Vulkan) means
# falling-style renders also work on a GPU-less VPS.

# ---------------------------------------------------------------------------
# Stage 1 — builds the Rust workspace (release, just the service binaries)
# ---------------------------------------------------------------------------
FROM rust:1-bookworm AS builder
WORKDIR /src

# FFmpeg 9 and friends. pdfium is *not* installed here — it loads at
# runtime, and we fetch a known-good build in the runtime stage instead.
RUN apt-get update && apt-get install -y --no-install-recommends \
        pkg-config clang \
        libavcodec-dev libavformat-dev libavutil-dev libswscale-dev \
        libswresample-dev libavfilter-dev \
    && rm -rf /var/lib/apt/lists/*

# Cache the dependency build: copy manifests first, build once, then
# bring in the source.
COPY Cargo.toml Cargo.lock ./
COPY crates/core/Cargo.toml crates/core/
COPY crates/midi-input/Cargo.toml crates/midi-input/
COPY crates/audio-features/Cargo.toml crates/audio-features/
COPY crates/pdf-input/Cargo.toml crates/pdf-input/
COPY crates/alignment/Cargo.toml crates/alignment/
COPY crates/render/Cargo.toml crates/render/
COPY crates/video-io/Cargo.toml crates/video-io/
COPY crates/compositing/Cargo.toml crates/compositing/
COPY crates/sheet/Cargo.toml crates/sheet/
COPY crates/export/Cargo.toml crates/export/
COPY crates/feedback/Cargo.toml crates/feedback/
COPY crates/service/Cargo.toml crates/service/
# dummy lib.rs so the manifest-only build resolves
RUN mkdir -p crates/{core,midi-input,audio-features,pdf-input,alignment,render,video-io,compositing,sheet,export,feedback,service}/src \
    && for c in core midi-input audio-features pdf-input alignment render video-io compositing sheet export feedback service; do \
         echo "" > crates/$c/src/lib.rs; \
       done \
    && echo 'fn main() {}' > crates/service/src/main.rs \
    && cargo build --release -p scoreline-service >/dev/null 2>&1 || true

# Real source + full build.
COPY crates crates/
RUN rm -f crates/service/src/main.rs \
    && touch crates/service/src/lib.rs \
    && cargo build --release -p scoreline-service

# ---------------------------------------------------------------------------
# Stage 1b — builds the Svelte web app
# ---------------------------------------------------------------------------
FROM node:22-bookworm AS frontend
WORKDIR /ui
COPY frontend/package.json frontend/package-lock.json* ./
RUN npm install
COPY frontend/ ./
RUN npm run build

# ---------------------------------------------------------------------------
# Stage 2 — runtime
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends \
        ffmpeg \
        ca-certificates curl \
        libgl1 libegl1 \
        mesa-vulkan-drivers \
        python3.11 python3.11-venv python3-pip patchelf \
    && rm -rf /var/lib/apt/lists/*

# The oemer OMR environment (pinned exactly like the dev machine:
# onnxruntime 1.15.1, numpy < 2, then clear the stale execstack flag
# the 1.15.1 wheel ships).
RUN python3.11 -m venv /opt/omr \
    && /opt/omr/bin/pip install --no-cache-dir \
        oemer onnxruntime==1.15.1 "numpy<2" \
    && patchelf --clear-execstack \
        /opt/omr/lib/python3.11/site-packages/onnxruntime/capi/*.so

# pdfium, fetched into the runtime image at build time.
ARG PDFIUM_URL=https://github.com/bblanchon/pdfium-binaries/releases/latest/download/pdfium-linux-x64.tgz
ADD ${PDFIUM_URL} /tmp/pdfium.tgz
RUN mkdir -p /opt/pdfium && tar -xzf /tmp/pdfium.tgz -C /opt/pdfium && rm /tmp/pdfium.tgz

COPY --from=builder /src/target/release/api /usr/local/bin/api
COPY --from=builder /src/target/release/worker /usr/local/bin/worker
COPY --from=frontend /ui/dist /app/static

ENV SCORELINE_PDFIUM_LIB=/opt/pdfium/libpdfium.so \
    SCORELINE_DATA_DIR=/data \
    SCORELINE_STATIC_DIR=/app/static \
    PATH=/opt/omr/bin:$PATH

WORKDIR /data
VOLUME ["/data"]
CMD ["api"]