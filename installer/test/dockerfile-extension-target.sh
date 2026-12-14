#!/usr/bin/env bash
# installer/test/dockerfile-extension-target.sh — does a local image build
# embed the DuckDB extensions for the platform it is built for?
#
# The Dockerfile's builder stage fetches the `behavioral` DuckDB extension
# and embeds it, so the station loads it with no network. Its platform came
# from `ARG BEHAVIORAL_EXTENSION_TARGET` defaulting to `linux_amd64`. docker.yml
# passes the right value per arch, but a plain
# `docker compose build` on a Raspberry Pi did not — it embedded amd64 builds
# the arm64 engine cannot LOAD, and the "offline" image needed the network at
# first run after all.
#
# This evaluates the Dockerfile's own RUN — ARG defaults applied the way
# BuildKit applies them — with the fetch script and `cargo` stubbed, and checks
# which files it asks for on each platform.
#
# Usage: installer/test/dockerfile-extension-target.sh
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
DOCKERFILE="${REPO_ROOT}/Dockerfile"
FAILED=0
pass() { printf '  PASS  %s\n' "$*"; }
fail() { printf '  FAIL  %s\n' "$*"; FAILED=1; }

# The ARG defaults that RUN sees, as shell assignments.
args="$(sed -nE 's/^ARG ((BEHAVIORAL_EXTENSION_|BUILD_FEATURES)[A-Z_]*)=(.*)$/\1=\3/p' "${DOCKERFILE}")"

# The RUN that fetches the extensions: from its `set -eu; \` (tolerating BuildKit
# `--mount=...` flags between `RUN` and it) through the last line of the
# continuation, the `cargo build` that ends it. (Other RUNs also open with
# `set -eu;`; the one that names the fetch script is the one wanted.)
whole="$(awk '
    /^RUN / { in_run = 1; grab = 0; buf = "" }
    in_run && /^[[:space:]]*(RUN[[:space:]]+)?set -eu;[[:space:]]*\\$/ { grab = 1; buf = "" }
    grab {
        line = $0; cont = (line ~ /\\$/)
        sub(/[[:space:]]*\\$/, "", line); sub(/^RUN /, "", line)
        buf = buf line "\n"
        if (!cont) {
            grab = 0
            in_run = 0
            if (buf ~ /fetch-duckdb-extension\.sh/) { print buf; exit }
        }
    }
' "${DOCKERFILE}")"

if [ -z "${whole}" ]; then
    fail "could not find the extension-fetching RUN in the Dockerfile"
    exit 1
fi

# run_whole <BUILD_FEATURES> <BEHAVIORAL_EXTENSION_OPTIONAL> <fetch: ok|fail> [TARGETARCH] [explicit target]
# Runs the whole RUN with the fetch script and `cargo` stubbed, and prints what each
# was handed. Exit status is the RUN's own.
run_whole() {
    (
        eval "${args}"
        # Exported, as a build ARG reaches a RUN: the body under test reads them by
        # name through the `eval` below, which shellcheck cannot follow (SC2034).
        export BUILD_FEATURES="$1"
        export BEHAVIORAL_EXTENSION_OPTIONAL="$2"
        export TARGETARCH="${4-amd64}"
        if [ -n "${5:-}" ]; then export BEHAVIORAL_EXTENSION_TARGET="$5"; fi
        FETCH="$3"
        bash() { echo "fetch $2 $3"; [ "${FETCH}" = ok ]; }
        cargo() { echo "cargo $*"; echo "behavioral=${BIRDNET_BUNDLED_EXTENSION_FILE:-unset}"; }
        eval "${whole}"
    ) 2>&1
}

# expect_target <what> <wanted platform> <TARGETARCH> [explicit target]
# The behavioral extension, and nothing else, is asked for on the wanted platform.
expect_target() {
    local got
    got="$(run_whole analytics "" ok "$3" "${4:-}" | grep '^fetch ')"
    if [ "${got}" = "fetch behavioral $2" ]; then
        pass "$1 → $2"
    else
        fail "$1 asks for: ${got}"
    fi
}

echo "=== a build for arm64 embeds the arm64 extensions ==="
expect_target "arm64" linux_arm64 arm64

echo "=== counterpart: a build for amd64 still embeds the amd64 extensions ==="
expect_target "amd64" linux_amd64 amd64

echo "=== without BuildKit (no TARGETARCH) the stage's own architecture is used ==="
case "$(uname -m)" in x86_64) want=linux_amd64 ;; aarch64|arm64) want=linux_arm64 ;; *) want="linux_$(uname -m)" ;; esac
expect_target "no TARGETARCH on $(uname -m)" "${want}" ""

echo "=== counterpart: an explicit --build-arg (what docker.yml passes) wins ==="
expect_target "explicit linux_arm64" linux_arm64 amd64 linux_arm64

echo "=== a failed fetch fails an image that embeds (the default features) ==="
out="$(run_whole analytics "" fail)"; rc=$?
if [ "${rc}" -ne 0 ] && grep -q 'ERROR: behavioral extension NOT fetched' <<<"${out}" && ! grep -q '^cargo ' <<<"${out}"; then
    pass "exit ${rc}, says so, and never reaches cargo build"
else
    fail "a failed fetch with the default features exited ${rc}: ${out}"
fi

echo "=== counterpart: the opt-out builds anyway, and says what the image lacks ==="
out="$(run_whole analytics 1 fail)"; rc=$?
if [ "${rc}" -eq 0 ] && grep -q 'WARNING: behavioral extension NOT fetched' <<<"${out}" && grep -q 'behavioral=unset' <<<"${out}"; then
    pass "BEHAVIORAL_EXTENSION_OPTIONAL=1 -> exit 0, warning, nothing embedded"
else
    fail "the opt-out exited ${rc}: ${out}"
fi

echo "=== counterpart: a lean build embeds nothing, so a failed fetch is not an error ==="
out="$(run_whole "" "" fail)"; rc=$?
if [ "${rc}" -eq 0 ] && grep -q '^cargo build' <<<"${out}"; then
    pass "BUILD_FEATURES empty -> exit 0 and cargo build runs"
else
    fail "a lean build exited ${rc}: ${out}"
fi

echo "=== counterpart: when the fetch works, the behavioral file reaches cargo build ==="
out="$(run_whole analytics "" ok)"; rc=$?
if [ "${rc}" -eq 0 ] && grep -q 'behavioral=/tmp/behavioral.duckdb_extension' <<<"${out}"; then
    pass "exit 0, BIRDNET_BUNDLED_EXTENSION_FILE set"
else
    fail "a working fetch exited ${rc}: ${out}"
fi

if [ "${FAILED}" -ne 0 ]; then
    echo "dockerfile-extension-target: FAILED"
    exit 1
fi
echo "dockerfile-extension-target: all pass"
