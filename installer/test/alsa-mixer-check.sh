#!/usr/bin/env bash
# installer/test/alsa-mixer-check.sh — drive check_audio_mixer_capture() and
# list_audio_capture_devices() against captured amixer/arecord fixtures.
#
# Usage:  installer/test/alsa-mixer-check.sh
# Needs only bash + awk. Exit 0 = all pass.

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT
FAILED=0

pass() { printf '  PASS  %s\n' "$*"; }
fail() { printf '  FAIL  %s\n' "$*"; FAILED=1; }

mkfixture() { mkdir -p "${WORK}/fx"; cat > "${WORK}/fx/$1"; }

# Muted USB mic capture control ([off]) — common fresh Raspberry Pi OS pitfall.
mkfixture mixer_muted <<'EOF'
Simple mixer control 'Speaker',0
  Capabilities: pvolume pswitch pswitch-joined
  Playback channels: Front Left - Front Right
  Front Left: Playback 20 [54%] [-12.00dB] [on]
Simple mixer control 'Mic',0
  Capabilities: pvolume pvolume-joined cvolume cvolume-joined pswitch pswitch-joined cswitch cswitch-joined
  Playback channels: Mono
  Capture channels: Mono
  Limits: Playback 0 - 31 Capture 0 - 35
  Mono: Playback 0 [0%] [0.00dB] [off] Capture 24 [69%] [18.00dB] [off]
EOF

# Unmuted but at 0% capture gain.
mkfixture mixer_zero <<'EOF'
Simple mixer control 'Mic',0
  Capabilities: cvolume cvolume-joined cswitch cswitch-joined
  Capture channels: Mono
  Limits: Capture 0 - 35
  Mono: Capture 0 [0%] [0.00dB] [on]
EOF

# Real MOVO X1 MINI USB mic out-of-the-box capture (0..16 steps, 0% = -31 dB).
# Setting 80% on 0..16 quantizes to 13/16 = 81%, exceeding birdnet-core's
# CAP_PERCENT = 75% guard rail in `--doctor`; 70% lands at 11/16 = 69%.
mkfixture mixer_movo_zero <<'EOF'
Simple mixer control 'PCM',0
  Capabilities: pvolume pvolume-joined pswitch pswitch-joined
  Playback channels: Mono
  Limits: Playback 0 - 16
  Mono: Playback 5 [31%] [-21.32dB] [on]
Simple mixer control 'Mic',0
  Capabilities: cvolume cvolume-joined cswitch cswitch-joined
  Capture channels: Mono
  Limits: Capture 0 - 16
  Mono: Capture 0 [0%] [-31.00dB] [on]
EOF

# Healthy unmuted 70% capture control (at or below CAP_PERCENT=75%).
mkfixture mixer_healthy <<'EOF'
Simple mixer control 'Mic',0
  Capabilities: cvolume cvolume-joined cswitch cswitch-joined
  Capture channels: Mono
  Limits: Capture 0 - 35
  Mono: Capture 24 [69%] [14.00dB] [on]
EOF

# One muted capture control (Line) + one active capture control (Mic): healthy!
mkfixture mixer_mixed_ok <<'EOF'
Simple mixer control 'Line',0
  Capabilities: cvolume cswitch
  Capture channels: Front Left - Front Right
  Front Left: Capture 0 [0%] [off]
  Front Right: Capture 0 [0%] [off]
Simple mixer control 'Mic',0
  Capabilities: cvolume cswitch
  Capture channels: Mono
  Mono: Capture 28 [80%] [on]
EOF

# Playback-only mixer controls (e.g. USB mic with hardware gain knob, no ALSA capture control).
mkfixture mixer_no_cap <<'EOF'
Simple mixer control 'PCM',0
  Capabilities: pvolume pswitch
  Playback channels: Front Left - Front Right
  Front Left: Playback 0 [0%] [off]
EOF

# Mixed hardware listing to verify tier ordering (USB -> generic -> onboard/virtual).
mkfixture tiered_cards <<'EOF'
**** List of CAPTURE Hardware Devices ****
card 0: PCH [HDA Intel PCH], device 0: ALC256 Analog [ALC256 Analog]
card 1: Loopback [Loopback], device 0: Loopback PCM [Loopback PCM]
card 2: sndrpigooglevoi [Google voiceHAT], device 0: HiFi []
card 3: PRO [Comica_Traxshot PRO], device 0: USB Audio [USB Audio]
card 4: Device [USB Audio Device], device 0: USB Audio [USB Audio]
EOF

run_mixer() {
    local fixture="$1" spec="$2" sset_rc="${3:-0}"
    local bindir="${WORK}/bin.$$"
    mkdir -p "${bindir}"
    export MIXER_LOG="${WORK}/mixer_calls.$$"
    : > "${MIXER_LOG}"
    if [ "${fixture}" != "NONE" ]; then
        cat > "${bindir}/amixer" <<EOF
#!/usr/bin/env bash
printf 'amixer %s\n' "\$*" >> "${MIXER_LOG}"
case "\$*" in
  *scontents*) cat $(printf '%q' "${WORK}/fx/${fixture}") ;;
  *sset*) exit ${sset_rc} ;;
esac
EOF
        chmod +x "${bindir}/amixer"
        cat > "${bindir}/alsactl" <<EOF
#!/usr/bin/env bash
printf 'alsactl %s\n' "\$*" >> "${MIXER_LOG}"
exit 0
EOF
        chmod +x "${bindir}/alsactl"
    fi
    PATH="${bindir}:${PATH}" bash -c "
        set -u
        . '${REPO_ROOT}/installer/lib/10-config.sh'
        . '${REPO_ROOT}/installer/lib/20-log.sh'
        . '${REPO_ROOT}/installer/lib/30-platform.sh'
        . '${REPO_ROOT}/installer/lib/70-station.sh'
        set +e
        check_audio_mixer_capture '${spec}'
    " 2>&1
    rm -rf "${bindir}"
}

echo "=== check_audio_mixer_capture (auto-unmute + fallback) ==="

out_muted_auto="$(run_mixer mixer_muted 'plughw:CARD=Device,DEV=0' 0)"
calls_muted="$(cat "${WORK}/mixer_calls.$$")"
if grep -q "was muted — unmuted and set to 70%" <<<"${out_muted_auto}" \
    && grep -q "amixer -c Device -- sset Mic cap 70%" <<<"${calls_muted}" \
    && grep -q "alsactl store Device" <<<"${calls_muted}"; then
    pass "muted capture control auto-unmutes to CAP_PERCENT-safe 70% and persists via alsactl store"
else
    fail "muted capture control did not auto-unmute as expected: out=${out_muted_auto} calls=${calls_muted}"
fi

out_movo_auto="$(run_mixer mixer_movo_zero 'plughw:CARD=MINI,DEV=0' 0)"
calls_movo="$(cat "${WORK}/mixer_calls.$$")"
if grep -q "was 0% capture volume — unmuted and set to 70%" <<<"${out_movo_auto}" \
    && grep -q "amixer -c MINI -- sset Mic cap 70%" <<<"${calls_movo}" \
    && ! grep -q "80%" <<<"${calls_movo}"; then
    pass "MOVO X1 MINI (0..16) 0% default auto-raises to 70% (avoids 81% AboveCap in --doctor)"
else
    fail "MOVO X1 MINI auto-fix failed: out=${out_movo_auto} calls=${calls_movo}"
fi

out_muted="$(run_mixer mixer_muted 'plughw:CARD=Device,DEV=0' 1)"
if grep -q "appears to be muted" <<<"${out_muted}" \
    && grep -q "amixer -c Device -- sset 'Mic' cap 70%" <<<"${out_muted}" \
    && grep -q "alsactl store" <<<"${out_muted}"; then
    pass "muted capture control falls back to manual 70% amixer + alsactl store warning when sset fails"
else
    fail "muted capture fallback did not warn as expected: ${out_muted}"
fi

out_zero="$(run_mixer mixer_zero 'plughw:2,0' 1)"
if grep -q "0% capture volume" <<<"${out_zero}" \
    && grep -q "amixer -c 2 -- sset 'Mic' cap 70%" <<<"${out_zero}" \
    && grep -q "alsactl store" <<<"${out_zero}"; then
    pass "0% capture volume on positional index falls back to warning with card index and 70% cap"
else
    fail "0% capture volume fallback did not warn as expected: ${out_zero}"
fi

out_movo="$(run_mixer mixer_movo_zero 'plughw:CARD=MINI,DEV=0' 1)"
if grep -q "0% capture volume" <<<"${out_movo}" \
    && grep -q "amixer -c MINI -- sset 'Mic' cap 70%" <<<"${out_movo}" \
    && ! grep -q "80%" <<<"${out_movo}"; then
    pass "MOVO X1 MINI (0..16) 0% fallback warns with 70% (avoids 81% AboveCap in --doctor)"
else
    fail "MOVO X1 MINI fallback fixture failed: ${out_movo}"
fi

echo "=== detect_approximate_location ==="
geobin="${WORK}/bin.geo"
mkdir -p "${geobin}"
cat > "${geobin}/curl" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  *ipwho.is*) printf '{"success":true,"latitude":52.520008,"longitude":13.404954,"city":"Berlin","country":"Germany"}' ;;
  *) exit 1 ;;
esac
EOF
chmod +x "${geobin}/curl"
geo_out="$(PATH="${geobin}:${PATH}" bash -c "
    set -u
    . '${REPO_ROOT}/installer/lib/10-config.sh'
    . '${REPO_ROOT}/installer/lib/70-station.sh'
    detect_approximate_location
")"
if [ "${geo_out}" = $'52.5200\t13.4050\tBerlin, Germany' ]; then
    pass "detect_approximate_location parses ipwho.is coordinates and city/country"
else
    fail "detect_approximate_location ipwho.is mismatch: got '${geo_out}'"
fi

cat > "${geobin}/curl" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  *ipwho.is*) printf '{"success":false,"message":"rate limit"}' ;;
  *get.geojs.io*) printf '{"latitude":"48.1351","longitude":"11.5820","city":"Munich","country":"Germany"}' ;;
  *) exit 1 ;;
esac
EOF
chmod +x "${geobin}/curl"
geo_fb="$(PATH="${geobin}:${PATH}" bash -c "
    set -u
    . '${REPO_ROOT}/installer/lib/10-config.sh'
    . '${REPO_ROOT}/installer/lib/70-station.sh'
    detect_approximate_location
")"
if [ "${geo_fb}" = $'48.1351\t11.5820\tMunich, Germany' ]; then
    pass "detect_approximate_location falls back to get.geojs.io when ipwho.is fails"
else
    fail "detect_approximate_location fallback mismatch: got '${geo_fb}'"
fi

geo_off="$(PATH="${geobin}:${PATH}" BIRDNET_OFFLINE=1 bash -c "
    set -u
    . '${REPO_ROOT}/installer/lib/10-config.sh'
    . '${REPO_ROOT}/installer/lib/70-station.sh'
    detect_approximate_location
")"
if [ -z "${geo_off}" ]; then
    pass "detect_approximate_location stays silent when BIRDNET_OFFLINE=1"
else
    fail "detect_approximate_location ran despite BIRDNET_OFFLINE=1: '${geo_off}'"
fi

cat > "${geobin}/curl" <<'EOF'
#!/usr/bin/env bash
printf '{"success":true,"latitude":52.52,"longitude":13.40,"city":"Ber\033[31mlin","country":"Germany"}'
EOF
chmod +x "${geobin}/curl"
geo_ctrl="$(PATH="${geobin}:${PATH}" LC_NUMERIC=C bash -c "
    set -u
    . '${REPO_ROOT}/installer/lib/10-config.sh'
    . '${REPO_ROOT}/installer/lib/70-station.sh'
    detect_approximate_location
")"
if [ "${geo_ctrl}" = $'52.5200\t13.4000\tBer[31mlin, Germany' ]; then
    pass "detect_approximate_location strips control/ESC bytes from geo labels and emits dot decimals"
else
    fail "detect_approximate_location control-char scrub mismatch: got '$(printf '%q' "${geo_ctrl}")'"
fi

out_healthy="$(run_mixer mixer_healthy 'plughw:CARD=Device,DEV=0')"
if [ -z "${out_healthy}" ]; then
    pass "healthy 80% [on] capture control emits no warning"
else
    fail "healthy capture control unexpectedly warned: ${out_healthy}"
fi

out_mixed="$(run_mixer mixer_mixed_ok 'plughw:CARD=Device,DEV=0')"
if [ -z "${out_mixed}" ]; then
    pass "card with one active capture control and one muted Line input emits no warning"
else
    fail "mixed card with active Mic falsely warned: ${out_mixed}"
fi

out_nocap="$(run_mixer mixer_no_cap 'plughw:CARD=Device,DEV=0')"
if [ -z "${out_nocap}" ]; then
    pass "card with no ALSA capture controls (hardware gain only) emits no warning"
else
    fail "playback-only mixer falsely warned: ${out_nocap}"
fi

out_default="$(run_mixer mixer_muted 'default')"
if [ -z "${out_default}" ]; then
    pass "non-card ALSA spec ('default') is skipped cleanly"
else
    fail "non-card ALSA spec unexpectedly warned: ${out_default}"
fi

echo "=== list_audio_capture_devices tier ordering ==="
bindir="${WORK}/bin.list"
mkdir -p "${bindir}"
printf '#!/usr/bin/env bash\ncat %q\n' "${WORK}/fx/tiered_cards" > "${bindir}/arecord"
chmod +x "${bindir}/arecord"
ordered="$(PATH="${bindir}:${PATH}" bash -c "
    set -u
    . '${REPO_ROOT}/installer/lib/10-config.sh'
    . '${REPO_ROOT}/installer/lib/20-log.sh'
    . '${REPO_ROOT}/installer/lib/30-platform.sh'
    . '${REPO_ROOT}/installer/lib/70-station.sh'
    list_audio_capture_devices | awk -F '\t' '{ print \$1\":\"\$2 }'
")"
expected=$'0:plughw:CARD=PRO,DEV=0\n0:plughw:CARD=Device,DEV=0\n1:plughw:CARD=sndrpigooglevoi,DEV=0\n2:plughw:CARD=PCH,DEV=0\n2:plughw:CARD=Loopback,DEV=0'
if [ "${ordered}" = "${expected}" ]; then
    pass "USB mics (tier 0) -> HAT/generic (tier 1) -> PCH/Loopback (tier 2) in stable order"
else
    fail "tier ordering mismatch:\ngot:\n${ordered}\nexpected:\n${expected}"
fi

echo
[ "${FAILED}" = 0 ] && echo "alsa-mixer-check: ALL-PASS" || echo "alsa-mixer-check: FAILURES"
exit "${FAILED}"
