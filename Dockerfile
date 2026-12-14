# syntax=docker/dockerfile:1.9
# =============================================================================
# BirdNet-Behavior — Multi-stage Docker build
#
# This Dockerfile builds a single architecture at a time.  Multi-architecture
# manifests are assembled by the CI workflow (.github/workflows/docker.yml)
# which runs this build natively on both amd64 and arm64 runners.  Building
# natively avoids QEMU emulation, which is slow (30-45 min) and unreliable
# for release builds using LTO + codegen-units=1 (emulated linker OOMs on
# standard GitHub-hosted runners).
#
# Base images are named in the two `FROM` lines below, each pinned to a manifest
# digest (the tag says what it is for; the digest is what is fetched). They used
# to be `ARG`s interpolated into `FROM`, which let a build-arg change the
# compiler or the distribution but kept the pin out of Dependabot's sight and
# off the digest. Bump a base by changing its line; Dependabot's `docker`
# ecosystem does it weekly.
#
# Build arguments:
#   BUILD_FEATURES    Comma-separated Cargo features (default: "analytics")
#                     DuckDB behavioral analytics is built in by default, to
#                     match the release binaries. Pass BUILD_FEATURES="" for a
#                     leaner image without it.
#                     ⚠  analytics adds ~7 min of C++ compilation on first
#                        build because libduckdb is statically bundled.
#                     Add `profiling` (BUILD_FEATURES="analytics,profiling")
#                     for CPU profiles at /admin/debug/pprof/profile.
#
# Quick start:
#   docker build -t birdnet-behavior .                          # with analytics
#   docker build -t birdnet-behavior --build-arg BUILD_FEATURES="" .   # lean
# =============================================================================

# Debian 13 "trixie" is required here, not "bookworm": the pre-built
# ONNX Runtime binaries that the `ort` crate downloads link against
# glibc ≥ 2.38 (they use the C23 `__isoc23_strtol` / `strtoll` / `strtoull`
# family) and a libstdc++ from GCC ≥ 13 (they reference `__cxa_call_terminate`).
# Debian bookworm ships glibc 2.36 and GCC 12, so those symbols are missing
# and the final `cargo build` link step aborts with "undefined reference".
# Trixie ships glibc 2.41 and GCC 14, which matches what pyke builds against.
#
# The builder is Rust 1.99, the MSRV (`rust-version` in Cargo.toml), on purpose:
# the image compiles with the oldest compiler the project promises to support.
# Dependabot is told not to move it (see .github/dependabot.yml).

# -----------------------------------------------------------------------------
# Stage 1 — cargo-chef base
#
# cargo-chef produces a deterministic "recipe" of workspace dependencies that
# can be compiled in a separate, cache-friendly layer.  Only the recipe.json
# file is copied into the cook stage, so the dependency layer is invalidated
# solely when Cargo.lock or manifest files change — not on every source edit.
# -----------------------------------------------------------------------------
FROM rust:1.99-slim-trixie@sha256:f6c4a35d21dbb3c89d7a8d056c193e94fc09037f2b58dd858b09c39a47dd02d7 AS chef
WORKDIR /build
# cargo-chef is pinned to the 0.1 minor series for reproducibility.  The
# --locked flag forces cargo to honour the bundled Cargo.lock from the
# cargo-chef crate, which prevents transitive-dependency drift between builds.
RUN cargo install cargo-chef --locked --version 0.1.78

# -----------------------------------------------------------------------------
# Stage 2 — planner
#
# Reads the full workspace and emits recipe.json.  This stage is cheap: it
# does not compile anything, it only walks the manifest tree.
# -----------------------------------------------------------------------------
FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# -----------------------------------------------------------------------------
# Stage 3 — builder
#
# Installs native build dependencies, cooks the cargo-chef recipe (dependency
# compile, cached layer), then compiles the application binary.
#
# System build-time dependencies:
#   cmake + g++     — required by the bundled libduckdb build (analytics)
#   libasound2-dev  — ALSA headers for the audio capture pipeline
#   pkg-config      — locates system libraries during build-script execution
#   curl + certs    — fetch the behavioral extension embedded below. NOT
#                     redundant with the runtime stage's curl: stages do not
#                     share packages, and without it here the fetch exits 127
#                     ("command not found"), silently takes the fallback
#                     branch, and every image ships with no embedded
#                     extension — which is exactly what happened, undetected,
#                     until docker.yml started asserting the offline load.
# -----------------------------------------------------------------------------
FROM chef AS builder
# Analytics (bundled DuckDB) is compiled in by default, matching the release
# binaries. Override with --build-arg BUILD_FEATURES="" for a leaner image.
ARG BUILD_FEATURES="analytics"

# Release profile overrides for the Docker build.  The default workspace
# profile uses `lto = true` + `codegen-units = 1` which produces the
# fastest possible runtime binary, at the cost of ~5 GB of linker RAM
# per invocation.  GitHub-hosted runners — especially `ubuntu-24.04-arm`
# with 8 GB — OOM the rust-lld linker under those settings, so we
# scale them down here:
#
#   * CARGO_PROFILE_RELEASE_LTO=off
#       Disables cross-crate LTO.  Runtime overhead is typically
#       <5% for this workload and link memory drops dramatically.
#   * CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
#       Lets rustc split code-gen into 16 parallel units, further
#       reducing peak memory and taking better advantage of runners
#       with multiple cores.
#   * CARGO_INCREMENTAL=0
#       Incremental caches bloat the target dir without helping a
#       release-only Docker build.
#
# These overrides are Docker-only — the statically-linked native
# binaries produced by .github/workflows/release.yml still use the
# full fat-LTO profile for maximum runtime performance.
ENV CARGO_PROFILE_RELEASE_LTO=off \
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold" \
    CARGO_TERM_COLOR=never \
    CARGO_INCREMENTAL=0 \
    RUST_BACKTRACE=1

# hadolint ignore=DL3008
RUN --mount=type=cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,target=/var/lib/apt,sharing=locked \
    apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        cmake \
        curl \
        g++ \
        imagemagick \
        libasound2-dev \
        mold \
        pkg-config \
        pngquant

# Cook dependencies — this layer is only invalidated when Cargo.lock or a
# workspace manifest changes.  Cook the entire workspace so every
# dependency is pre-compiled; the final `cargo build --bin` below will
# reuse the warm artefacts without rebuilding anything.
COPY --from=planner /build/recipe.json recipe.json
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/root/.cache/ort.pyke.io,sharing=locked \
    set -eu; \
    if [ -n "${BUILD_FEATURES}" ]; then \
        cargo chef cook --release --recipe-path recipe.json \
            --features "${BUILD_FEATURES}"; \
    else \
        cargo chef cook --release --recipe-path recipe.json; \
    fi

# Compile the application itself.  Dependencies are already warm from the
# previous layer, so this step only compiles workspace crates + the binary.
# `--verbose` is deliberate: it keeps rustc command lines in the CI log
# so link-level failures can be diagnosed without a second build.
COPY . .
# Optionally fetch the matching `behavioral` DuckDB community extension and
# embed it into the binary via build.rs, so the released station loads the
# extension out of the box without needing network at first run. The DuckDB
# version is the one libduckdb-sys bundles (kept in sync with the duckdb crate
# pin in Cargo.toml). If the download fails the build fails, unless
# BEHAVIORAL_EXTENSION_OPTIONAL is set (below); with it, the variable stays
# unset and the image falls back to the runtime LOAD / INSTALL FROM community
# path.
# MUST equal the DuckDB version libduckdb-sys bundles — the `duckdb = "~1.20001"`
# pin in the root Cargo.toml, where `20001` encodes DuckDB 2.0.1. Both registries
# publish per engine version, and ICU (a C++ extension) loads only into the exact
# version it was built for; `allow_extensions_metadata_mismatch` does not bypass
# that. `behavioral` (v0.10.1 to v0.12.0) is a stable-C-API build that would load into other
# engines too, but it is only published under the paths of engines it was built
# for, so this path still has to name the bundled engine.
#
# This was `v1.5.3` from the day it was written until 2026-08-08, while the
# engine moved to 1.5.5 in b35d4f5. `ci.yml` and `release.yml` were updated;
# this was not. The v1.5.3 URL still returns 200, so the download *succeeded*
# and the wrong bytes were embedded silently — the fallback branch below never
# fired. Symptom: offline `LOAD behavioral` failed on exactly the air-gapped
# stations the embedding exists to serve, while networked ones masked it by
# installing from the community registry instead.
#
# Two gates now stand behind this line, so it cannot rot again silently:
# `crates/birdnet-behavioral/build.rs` refuses to embed bytes whose footer it
# cannot parse and records what they target, and `docker.yml` boots the built
# image with networking disabled and asserts the extension loads.
ARG BEHAVIORAL_EXTENSION_DUCKDB_VERSION="v2.0.1"
# The platform whose extension builds are embedded. Empty by default, so it is
# derived from the platform this stage builds for: BuildKit sets TARGETARCH
# (amd64 / arm64 — DuckDB's linux_amd64 / linux_arm64), and without BuildKit
# the stage's own `uname -m` is that platform. It used to default to
# linux_amd64, so a local `docker compose build` on a Pi embedded amd64
# extensions the arm64 engine cannot LOAD, and the "offline" image needed the
# network at first run after all. docker.yml still passes it explicitly.
ARG TARGETARCH
ARG BEHAVIORAL_EXTENSION_TARGET=""
# A build that embeds the extensions (the default `analytics` feature) fails
# when it cannot fetch them, rather than producing an image that needs the
# network at first run — the 0.13.1 fault. Set this to 1 to build anyway, e.g.
# where the registries are unreachable; the image then has no offline analytics.
# Whatever *is* fetched must match the sha256 in
# `crates/birdnet-behavioral/extension_pins.rs`, or `cargo build` refuses it.
ARG BEHAVIORAL_EXTENSION_OPTIONAL=""
# The final build is `--locked`: Cargo.lock is what ships (and what cargo-deny
# graded), so a lock that disagrees with a manifest fails the build instead of
# being rewritten. `cargo chef cook` above is not, because it builds a skeleton
# whose manifests are not the real ones.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/root/.cache/ort.pyke.io,sharing=locked \
    set -eu; \
    ext_target="${BEHAVIORAL_EXTENSION_TARGET}"; \
    if [ -z "$ext_target" ]; then \
        arch="${TARGETARCH:-}"; \
        if [ -z "$arch" ]; then \
            case "$(uname -m)" in \
                x86_64) arch=amd64 ;; \
                aarch64|arm64) arch=arm64 ;; \
                *) arch="$(uname -m)" ;; \
            esac; \
        fi; \
        ext_target="linux_${arch}"; \
    fi; \
    echo "embedding DuckDB extensions for ${ext_target}"; \
    url="https://community-extensions.duckdb.org/${BEHAVIORAL_EXTENSION_DUCKDB_VERSION}/${ext_target}/behavioral.duckdb_extension.gz"; \
    must_embed=""; \
    case ",${BUILD_FEATURES}," in *,analytics,*) [ -n "${BEHAVIORAL_EXTENSION_OPTIONAL}" ] || must_embed=1 ;; esac; \
    if curl -fsSL --retry 3 --retry-delay 2 --max-time 30 -o /tmp/behavioral.duckdb_extension.gz "$url"; then \
        gunzip -f /tmp/behavioral.duckdb_extension.gz; \
        echo "embedding behavioral extension from $url"; \
        export BIRDNET_BUNDLED_EXTENSION_FILE=/tmp/behavioral.duckdb_extension; \
    elif [ -n "$must_embed" ]; then \
        echo "ERROR: behavioral extension NOT fetched ($url). This image would have no offline analytics. Retry, or pass --build-arg BEHAVIORAL_EXTENSION_OPTIONAL=1 to build without it."; \
        exit 1; \
    else \
        echo "WARNING: behavioral extension NOT fetched ($url) — this image has no offline analytics; docker.yml asserts against exactly this"; \
    fi; \
    icu_url="https://extensions.duckdb.org/${BEHAVIORAL_EXTENSION_DUCKDB_VERSION}/${ext_target}/icu.duckdb_extension.gz"; \
    if curl -fsSL --retry 3 --retry-delay 2 --max-time 120 -o /tmp/icu.duckdb_extension.gz "$icu_url"; then \
        gunzip -f /tmp/icu.duckdb_extension.gz; \
        echo "embedding icu extension from $icu_url"; \
        export BIRDNET_BUNDLED_ICU_FILE=/tmp/icu.duckdb_extension; \
    elif [ -n "$must_embed" ]; then \
        echo "ERROR: icu extension NOT fetched ($icu_url). CURRENT_DATE lives in ICU, so this image's date-ranged dashboard queries would depend on a run-time install. Retry, or pass --build-arg BEHAVIORAL_EXTENSION_OPTIONAL=1 to build without it."; \
        exit 1; \
    else \
        echo "WARNING: icu extension NOT fetched ($icu_url) — CURRENT_DATE lives in ICU, so every date-ranged dashboard query in this image depends on DuckDB being able to autoinstall it at run time"; \
    fi; \
    if [ -n "${BUILD_FEATURES}" ]; then \
        cargo build --release --locked --verbose --bin birdnet-behavior --features "${BUILD_FEATURES}"; \
    else \
        cargo build --release --locked --verbose --bin birdnet-behavior; \
    fi

# Stage the release binary for the runtime image.
#
# Despite the `copy-dylibs` feature being enabled on the `ort` crate,
# `ort-sys` 2.0.0-rc.14 ships only `libonnxruntime.a` (a static archive)
# inside its pyke-hosted dfbin tarball — there is no `libonnxruntime.so`.
# rustc therefore static-links ONNX Runtime directly into the
# birdnet-behavior binary, and the only dynamic runtime dependencies left
# are libstdc++ and libgcc_s (from the system C++ runtime), which are
# installed in the runtime stage below.  Nothing extra to carry over.
RUN install -D -m 0755 target/release/birdnet-behavior \
        /staging/usr/local/bin/birdnet-behavior

# The licence notices the binary's third-party code requires travel with it:
# the binary statically links packages and libraries whose licences (MIT, BSD,
# Apache-2.0, MPL-2.0, the SIL OFL for the fonts) ask for exactly that.
# `supply-chain.yml` fails when THIRD_PARTY_LICENSES.txt is stale.
RUN install -d /staging/usr/share/doc/birdnet-behavior \
    && install -m 0644 LICENSE LICENSE-UPSTREAM NOTICE THIRD_PARTY_LICENSES.txt \
        /staging/usr/share/doc/birdnet-behavior/

# Stage the operator manual the binary serves at /help/*. build.rs rendered the
# mdBook into docs/book/_generated/html during the cargo build above. Downscale
# only this baked-in copy of the screenshots (the committed source — and thus
# the GitHub Pages site — stays full-res), then stage it; the runtime stage
# points BNB_HELP_DIR here. `test -d` fails the build loudly if the render is
# ever missing, so a docs regression can't silently ship a help-less image. The
# downscale itself is best-effort (|| true) — a tooling hiccup must not fail the
# release build, it just leaves those images at full size.
RUN set -eu; \
    test -d docs/book/_generated/html; \
    find docs/book/_generated/html/images -type f -name '*.png' -print0 \
        | xargs -0 -r mogrify -resize '1000x>' -strip || true; \
    find docs/book/_generated/html/images -type f -name '*.png' -print0 \
        | xargs -0 -r pngquant --force --skip-if-larger --quality=65-90 --ext .png || true; \
    install -d /staging/usr/local/share/birdnet-behavior; \
    cp -a docs/book/_generated/html /staging/usr/local/share/birdnet-behavior/help

# -----------------------------------------------------------------------------
# Stage 4 — runtime
#
# Minimal Debian image that contains only the birdnet-behavior binary, its
# shared library dependencies, and a tiny entrypoint script.  Runs as a
# dedicated non-root user with `audio` group membership for ALSA device
# access.
#
# Runtime dependencies:
#   libasound2t64    — ALSA userspace library (audio capture).  On Debian
#                      trixie the package was renamed from `libasound2`
#                      to `libasound2t64` as part of the 64-bit time_t ABI
#                      transition.
#   libstdc++6       — C++ runtime.  The statically-linked ONNX Runtime
#                      still depends on libstdc++.so.6 at load time.
#   libgcc-s1        — libgcc_s.so.1 for unwind/EH support.
#   ca-certificates  — TLS trust store for BirdWeather, Wikipedia, etc.
#   curl             — the HEALTHCHECK below. (Every model is installed by the
#                      binary itself, `birdnet-behavior --install-model`.)
#   tini             — PID 1 init, reaps zombies and forwards signals.
# -----------------------------------------------------------------------------
FROM debian:trixie-slim@sha256:a29215f6a35e51e22adffa17f89e9d2ef06214e64a2bad10d765c46aea49f11f AS runtime

# Re-declare the global ARG so it is in scope for the ENV / LABEL
# instructions below.  ARGs declared before the first FROM are only
# visible inside a stage if re-declared with another ARG instruction.
ARG BUILD_FEATURES="analytics"

# Environment knobs
# BNB_HELP_DIR points the /help/* ServeDir at the operator manual staged from
# the builder (see the "Stage the operator manual" step). Without it the binary
# would look for docs/book/_generated/html relative to WORKDIR (/data), which
# the image doesn't carry, so /help/* would 404.
ENV BIRDNET_LISTEN=0.0.0.0:8502 \
    BIRDNET_MODEL_DIR=/data/model \
    BNB_HELP_DIR=/usr/local/share/birdnet-behavior/help

# Install runtime packages and create a non-root user in a single layer so
# the image stays small and layer metadata is tidy.
#
# ## Why the capture tools are here, and why the image was broken without them
#
# The daemon does NOT capture audio in-process. It shells out — `arecord` for
# every ALSA microphone, `ffmpeg` for RTSP / PipeWire / Listen->Live, and
# `ffmpeg` or `sox` for clip conversion. `libasound2t64` is only the shared
# library; `arecord` lives in `alsa-utils`, and neither `ffmpeg` nor `sox` is
# in a Debian base image.
#
# So this stage used to build a container that starts, serves the whole
# dashboard, passes its own HEALTHCHECK (which asks only whether SQLite opens)
# — and records nothing, while `docker-compose.alsa.yml` ships alongside it as
# the documented USB-microphone path and `docs/book/getting-started/docker.md`
# documents `BIRDNET_RTSP_URL`.
#
# `install.sh` (lines 716-754) already carries this exact lesson for the
# bare-metal path: "Only ffmpeg used to be ensured here, on the reasoning that
# 'an ALSA microphone needs no ffmpeg' — [Raspberry Pi OS] ships alsa-utils so
# the gap stayed invisible; on a minimal Debian it produces [the failure]."
# `debian:*-slim` is a minimal Debian.
#
# `procps` is here for `kill(1)`: the admin Restart button SIGTERMs its own pid
# and lets the supervisor bring it back, and the call site discards the exit
# status, so without `kill` the button silently does nothing.
#
# These packages cost image size — `ffmpeg` in particular pulls a large
# codec/AV dependency tree. That is the price of the image being able to do the
# thing the image is for. Two gates hold the line now:
# `tests/container_can_run_what_the_daemon_spawns.rs` cross-checks this list
# against every `Command::new` in the workspace, and `docker.yml` resolves each
# binary inside the built image.
# hadolint ignore=DL3008
RUN --mount=type=cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,target=/var/lib/apt,sharing=locked \
    rm -f /etc/apt/apt.conf.d/docker-clean \
    && apt-get update \
    && apt-get install -y --no-install-recommends \
        alsa-utils \
        ca-certificates \
        curl \
        ffmpeg \
        libasound2t64 \
        libgcc-s1 \
        libstdc++6 \
        openssh-client \
        procps \
        rsync \
        sox \
        tini \
        tzdata \
    && groupadd --system --gid 10001 birdnet \
    && useradd  --system --uid 10001 --gid birdnet \
                --groups audio \
                --home-dir /data --no-create-home \
                --shell /usr/sbin/nologin birdnet

# Copy the built binary from the builder stage.  ONNX Runtime is
# statically linked into it, so there is no separate libonnxruntime.so
# to carry over.
COPY --from=builder /staging/ /

# Entrypoint (model install through the binary + exec), plus the blank-environment scrubber it
# sources first. Kept as its own file so `scripts/check-compose-startup.sh`
# exercises the same code the image runs rather than a copy of it.
COPY --chmod=0755 docker/strip-blank-env.sh /usr/local/bin/strip-blank-env.sh
COPY --chmod=0755 docker/entrypoint.sh /usr/local/bin/entrypoint.sh

# Persistent data layout under /data:
#   /data/model        — classifier ONNX model + labels + occurrence filter,
#                        each with its `.verified` record (installed by the
#                        binary on first run: BirdNET V2.4 by default)
#   /data/recordings   — audio segments captured by the detection pipeline
#   /data/cache        — Wikipedia species image cache
#   /data/BirdNet-Behavior/birds.db — SQLite detections database
#                                      ($HOME/BirdNet-Behavior; HOME=/data)
#   /data/analytics.db — DuckDB analytics, where compose points
#                        BIRDNET_ANALYTICS_DB; a bare `docker run` without it
#                        puts birds.duckdb beside birds.db
RUN mkdir -p /data/model /data/recordings /data/cache \
    && chown -R birdnet:birdnet /data

VOLUME ["/data"]
WORKDIR /data

# Web UI default port (override via BIRDNET_LISTEN).
EXPOSE 8502/tcp

# Container health check — the strict health endpoint, which answers 503 when
# the station is not identifying birds (its detector failed, stopped or has no
# classifier: a model that did not download, a damaged file; MDL-03), and for
# everything else that endpoint grades: a database that is not serving, a data
# volume that loses writes or is critically full, the detection deadman's
# silence, a classifier failing every window, a start the boot journal says
# lost something.
# The plain /api/v2/health answered 200 for a station that had recorded
# nothing since it started, so `docker ps` said "healthy" over it. Docker does
# not restart a container for being unhealthy (a restart policy acts on the
# process exiting); the status is what the owner and their monitor read.
# Where something does restart unhealthy containers, a restart runs this
# image's entrypoint, which installs a missing or damaged model again.
#
# start-period is 15 min because a first-run model install can be slow: the
# binary installs the default BirdNET V2.4 (~85 MB with its range filter), or the
# BirdNET+ V3.0 preview's model (~541 MB) from this project's release or Zenodo.
# Failing health checks inside the start-period window are not counted against
# the retry budget, so a slow first-run download cannot cause the container to
# be marked unhealthy or restarted mid-download.  Later starts re-hash the
# models already on the volume (seconds for V2.4, longer for V3.0's 541 MB) and
# download nothing, so this window has no steady-state cost.
HEALTHCHECK --interval=30s --timeout=5s --start-period=15m --retries=3 \
    CMD sh -c 'scheme=http; extra=""; \
        if [ -n "${BIRDNET_TLS_MODE:-}" ] && [ "${BIRDNET_TLS_MODE}" != "off" ]; then \
            scheme=https; extra="-k"; \
        fi; \
        curl --fail --silent --show-error --max-time 4 $extra \
             "${scheme}://127.0.0.1:${BIRDNET_LISTEN##*:}/api/v2/health?strict=1"' \
        || exit 1

USER birdnet:birdnet

# tini handles PID 1 duties (signal forwarding, zombie reaping) so the Rust
# process gets SIGTERM cleanly for graceful shutdown.
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/entrypoint.sh"]

# OCI image metadata.  CI injects build-time labels via
# docker/metadata-action, but the static ones live here so they are present
# on every build, not only CI-driven ones.
LABEL org.opencontainers.image.title="BirdNet-Behavior" \
      org.opencontainers.image.description="Real-time acoustic bird classification with DuckDB behavioral analytics" \
      org.opencontainers.image.source="https://github.com/tomtom215/BirdNet-Behavior" \
      org.opencontainers.image.licenses="CC-BY-NC-SA-4.0" \
      org.opencontainers.image.base.name="docker.io/library/debian:trixie-slim" \
      io.birdnet-behavior.build-features="${BUILD_FEATURES}"
