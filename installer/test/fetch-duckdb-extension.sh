#!/usr/bin/env bash
# installer/test/fetch-duckdb-extension.sh — does the extension fetch hand a
# build the pinned bytes, and nothing else?
#
# tools/ci/fetch-duckdb-extension.sh is run as it ships, from a copy of the tree
# that holds only it and a small pin table, against a file:// mirror.
#
# Usage: installer/test/fetch-duckdb-extension.sh
# Needs only bash, coreutils, awk, gzip and curl. Exit 0 = all pass.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
FAILED=0
pass() { printf '  PASS  %s\n' "$*"; }
fail() { printf '  FAIL  %s\n' "$*"; FAILED=1; }

SANDBOX="$(mktemp -d)"
trap 'rm -rf "${SANDBOX}"' EXIT
mkdir -p "${SANDBOX}/tools/ci" "${SANDBOX}/crates/birdnet-behavioral" "${SANDBOX}/mirror"
cp "${REPO_ROOT}/tools/ci/fetch-duckdb-extension.sh" "${SANDBOX}/tools/ci/"
PINS_RS="${SANDBOX}/crates/birdnet-behavioral/extension_pins.rs"
OUT="${SANDBOX}/out"
export DUCKDB_EXTENSION_MIRROR="file://${SANDBOX}/mirror"

# pin <name> <platform> <content>: a row of the table, and its file on the mirror.
pin() {
    local sha
    sha="$(printf '%s' "$3" | sha256sum | cut -d' ' -f1)"
    cat >>"${PINS_RS}" <<ROW
    Pin {
        name: "$1",
        extension_version: "v1.0.0",
        version_target: "v1.2.0",
        platform: "$2",
        sha256: "${sha}",
    },
ROW
    ASSET="${SANDBOX}/mirror/$1-v1.0.0-$2-${sha:0:12}.duckdb_extension.gz"
    printf '%s' "$3" | gzip -c >"${ASSET}"
}
echo 'pub const PINS: &[Pin] = &[' >"${PINS_RS}"
pin icu linux_amd64 "icu for amd64"
pin behavioral linux_arm64 "behavioral for arm64"
pin behavioral linux_amd64 "behavioral for amd64"
echo '];' >>"${PINS_RS}"

run() { bash "${SANDBOX}/tools/ci/fetch-duckdb-extension.sh" "$@" 2>&1; }

# refused <what> <expected text>: the fetch fails, says why and leaves no file.
refused() {
    local out rc
    out="$(run behavioral linux_amd64 "${OUT}")"; rc=$?
    if [ "${rc}" -ne 0 ] && grep -qF "$2" <<<"${out}" && [ ! -e "${OUT}" ]; then
        pass "$1 is refused, and no file is left behind"
    else
        fail "$1: exit ${rc}, output file $([ -e "${OUT}" ] && echo present || echo absent): ${out}"
    fi
    if run --check >/dev/null; then fail "--check passes with $1"; else pass "--check fails with $1"; fi
}

echo "=== the pinned file is fetched, for the platform asked for ==="
out="$(run behavioral linux_amd64 "${OUT}")"; rc=$?
if [ "${rc}" -eq 0 ] && [ "$(cat "${OUT}")" = "behavioral for amd64" ]; then
    pass "exit 0 and the pinned bytes"
else
    fail "exit ${rc}: ${out}"
fi
rm -f "${OUT}"
if [ "$(run --check | grep -c '^fetched ')" -eq 3 ]; then pass "--check fetches all three pins"; else fail "--check: $(run --check)"; fi

echo "=== a build nothing pins is refused ==="
out="$(run icu linux_arm64 "${OUT}")"; rc=$?
if [ "${rc}" -ne 0 ] && [ ! -e "${OUT}" ]; then pass "icu for linux_arm64: exit ${rc}"; else fail "exit ${rc}: ${out}"; fi

echo "=== wrong bytes under the right name are refused ==="
printf 'behavioral for amd65' | gzip -c >"${ASSET}"
refused "a file with other bytes" "is not the pinned behavioral v1.0.0 for linux_amd64"

echo "=== so is a file that is not there ==="
rm -f "${ASSET}"
refused "a missing file" "could not fetch"

echo "=== https mirrors enforce https-only and TLS 1.2+ ==="
mkdir -p "${SANDBOX}/bin"
ARGS_LOG="${SANDBOX}/curl-args.txt"
cat >"${SANDBOX}/bin/curl" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$@" >"${STUB_ARGS_LOG}"
out=""
url=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) out="$2"; shift 2 ;;
        *) url="$1"; shift ;;
    esac
done
cp "${STUB_MIRROR}/$(basename "${url}")" "${out}"
STUB
chmod +x "${SANDBOX}/bin/curl"
out="$(PATH="${SANDBOX}/bin:${PATH}" \
    STUB_ARGS_LOG="${ARGS_LOG}" \
    STUB_MIRROR="${SANDBOX}/mirror" \
    DUCKDB_EXTENSION_MIRROR="https://example.invalid/duckdb-extensions" \
    run icu linux_amd64 "${OUT}")"; rc=$?
args_flat="$(tr '\n' ' ' <"${ARGS_LOG}" 2>/dev/null || true)"
if [ "${rc}" -eq 0 ] \
    && grep -q -- '--proto =https' <<<"${args_flat}" \
    && grep -q -- '--proto-redir =https' <<<"${args_flat}" \
    && grep -q -- '--tlsv1.2' <<<"${args_flat}"; then
    pass "https mirror passes --proto =https --proto-redir =https --tlsv1.2"
else
    fail "https mirror flags missing (exit ${rc}): args='${args_flat}' out='${out}'"
fi
rm -f "${OUT}"

if [ "${FAILED}" -ne 0 ]; then
    echo "fetch-duckdb-extension: FAILED"
    exit 1
fi
echo "fetch-duckdb-extension: all pass"
