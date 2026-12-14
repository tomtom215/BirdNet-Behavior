#!/usr/bin/env bash
# Fetch a DuckDB extension this workspace pins, and refuse any other bytes.
#
#   tools/ci/fetch-duckdb-extension.sh <name> <platform> <output file>
#   tools/ci/fetch-duckdb-extension.sh --check     fetch and verify every pin
#
# The version and sha256 come from crates/birdnet-behavioral/extension_pins.rs,
# which also says how to move a pin. The files come from this repository's
# `duckdb-extensions` release and not from DuckDB's registries, which serve only
# their newest build under each engine version: when behavioral v0.12.0 replaced
# v0.11.0 there on 2026-12-14, a `main` nobody had touched stopped building.
#
# An asset's name holds the start of its sha256, so a build republished under the
# same version gets a name of its own and every older commit keeps its file.
#
# DUCKDB_EXTENSION_MIRROR replaces the release's URL (the tests use file://).
set -euo pipefail

mirror="${DUCKDB_EXTENSION_MIRROR:-https://github.com/tomtom215/BirdNet-Behavior/releases/download/duckdb-extensions}"
pins_rs="$(dirname "${BASH_SOURCE[0]}")/../../crates/birdnet-behavioral/extension_pins.rs"

# All work happens here; the output file appears only once its digest is right.
work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT

# Every row of PINS as "<name> <extension version> <platform> <sha256>".
pins() {
    awk -F'"' '
        /^pub const PINS/              { table = 1 }
        /^];/                          { table = 0 }
        !table                         { next }
        $1 ~ /^ *name: $/              { name = $2 }
        $1 ~ /^ *extension_version: $/ { version = $2 }
        $1 ~ /^ *platform: $/          { platform = $2 }
        $1 ~ /^ *sha256: $/            { print name, version, platform, $2 }
    ' "${pins_rs}"
}

sha256_of() {
    # macOS may have only shasum.
    if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}

# fetch <name> <version> <platform> <sha256>: leaves the verified file at ${work}/ext
fetch() {
    local url got
    local -a curl_opts=(-fsSL --retry 3 --retry-delay 2 --max-time 180)
    case "${mirror}" in
        https://*) curl_opts+=(--proto "=https" --proto-redir "=https" --tlsv1.2) ;;
    esac
    url="${mirror}/$1-$2-$3-${4:0:12}.duckdb_extension.gz"
    if ! curl "${curl_opts[@]}" -o "${work}/ext.gz" "${url}"; then
        echo "ERROR: could not fetch ${url}" >&2
        echo "If the pin is new, its file must be uploaded first: see extension_pins.rs." >&2
        return 1
    fi
    if ! gunzip -c "${work}/ext.gz" >"${work}/ext"; then
        echo "ERROR: ${url} is not a readable gzip file" >&2
        return 1
    fi
    got="$(sha256_of "${work}/ext")"
    if [ "${got}" != "$4" ]; then
        echo "ERROR: ${url} is not the pinned $1 $2 for $3" >&2
        echo "  expected sha256 $4" >&2
        echo "  actual   sha256 ${got}" >&2
        return 1
    fi
    echo "fetched $1 $2 for $3 (sha256 $4)"
}

if [ "$#" -eq 1 ] && [ "$1" = --check ]; then
    rows="$(pins)"
    [ -n "${rows}" ] || { echo "ERROR: read no pins from ${pins_rs}" >&2; exit 1; }
    bad=0
    while read -r name version platform sha256; do
        fetch "${name}" "${version}" "${platform}" "${sha256}" || bad=1
    done <<<"${rows}"
    exit "${bad}"
fi

[ "$#" -eq 3 ] || { echo "usage: $0 <name> <platform> <output file> | --check" >&2; exit 2; }
row="$(pins | awk -v name="$1" -v platform="$2" '$1 == name && $3 == platform')"
if [ "$(grep -c . <<<"${row}")" -ne 1 ]; then
    echo "ERROR: extension_pins.rs must pin exactly one $1 for $2; it has: ${row:-none}" >&2
    exit 1
fi
read -r name version platform sha256 <<<"${row}"
fetch "${name}" "${version}" "${platform}" "${sha256}"
mv "${work}/ext" "$3"
