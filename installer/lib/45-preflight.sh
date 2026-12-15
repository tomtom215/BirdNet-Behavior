# ---------------------------------------------------------------------------
# Pre-install checks and installation-state detection
#
# These run before any download or filesystem change so a doomed install fails
# fast with an actionable message instead of half-way through a model pull.
# ---------------------------------------------------------------------------

# Verify the tools the installer itself depends on are present. A hard-missing
# tool is fatal (we cannot continue); optional tools only degrade a feature.
check_required_tools() {
    local missing=()

    # A downloader is mandatory.
    command -v curl &>/dev/null || command -v wget &>/dev/null \
        || missing+=("curl or wget")

    local t
    for t in tar sha256sum install mkdir awk grep sed; do
        command -v "${t}" &>/dev/null || missing+=("${t}")
    done

    if [ "${#missing[@]}" -gt 0 ]; then
        error "Missing required tool(s): ${missing[*]}"
        fatal "Install the missing package(s) and re-run:  $(pkg_install_hint coreutils tar curl)"
    fi

    # systemd is the normal service manager, but the install can still lay down
    # the binary, config, and unit file without it (containers, chroots, an
    # air-gapped stage-then-boot flow). Degrade with a clear note rather than
    # hard-failing — install_service / maybe_start_service skip the systemctl
    # steps when has_systemd is false.
    if has_systemd; then
        success "systemd is running — the service will be enabled and started."
    else
        warn "systemd is not running here — the unit will be written but not enabled/started."
        warn "  On a systemd host: sudo systemctl daemon-reload && sudo systemctl enable --now birdnet-behavior"
    fi

    # Soft dependencies — note them but keep going.
    command -v getent  &>/dev/null || warn "getent not found — falling back to default data paths."
    command -v findmnt &>/dev/null || warn "findmnt not found — cannot confirm /tmp is tmpfs."
    # arecord(1) is not optional for a microphone station: it is the capture
    # backend the daemon spawns, and it is also what the ALSA auto-detect below
    # reads the card list from. Install it here — before onboarding — so the
    # detection has something to detect. ensure_capture_backend() re-checks it
    # once the RTSP/ALSA choice is settled; this earlier pass is what stops a
    # missing alsa-utils from silently yielding "no capture device found".
    if ! command -v arecord &>/dev/null; then
        info "arecord not found — installing alsa-utils for microphone capture…"
        pkg_install alsa-utils \
            || warn "Could not install alsa-utils ($(pkg_install_hint alsa-utils)) — microphone auto-detect will find nothing."
    fi
    # qrencode is optional: it lets the final summary print a scannable QR of the
    # dashboard URL so a phone can open it without anyone typing an IP. Best-effort
    # and silent — a missing QR helper must never fail or slow the install.
    if ! command -v qrencode &>/dev/null; then
        pkg_install qrencode || true
    fi
    success "Required tools present."
}

# Free megabytes on the filesystem backing PATH (walks up to the nearest
# existing ancestor, since the target dir may not exist yet). Prints a number.
free_mb_for_path() {
    local p="$1"
    while [ ! -d "${p}" ] && [ "${p}" != "/" ]; do
        p="$(dirname "${p}")"
    done
    df -Pk "${p}" 2>/dev/null | awk 'NR==2 {printf "%d", $4/1024}'
}

# Warn (don't fail) when the root partition looks unexpanded on an SD card or
# disk — a common fresh Raspberry Pi OS pitfall that leaves gigabytes of space
# unusable behind a tiny ~4 GB image rootfs. Pure sysfs + awk, zero extra deps.
# Optional arguments (for unit tests):
#   $1 = root device path (default: resolved from findmnt / /proc/mounts)
#   $2 = sysfs block root (default: /sys/class/block)
check_rootfs_expansion() {
    local root_dev="${1:-}"
    local sys_block="${2:-/sys/class/block}"

    if [ -z "${root_dev}" ]; then
        if command -v findmnt &>/dev/null; then
            root_dev="$(findmnt -n -o SOURCE / 2>/dev/null || true)"
        fi
        if [ -z "${root_dev}" ] && [ -r /proc/mounts ]; then
            root_dev="$(awk '$2 == "/" { print $1; exit }' /proc/mounts 2>/dev/null || true)"
        fi
    fi

    # Strip /dev/ and ignore virtual/container/device-mapper mounts.
    case "${root_dev}" in
        /dev/mmcblk*p[0-9]* | /dev/nvme*n*p[0-9]* | /dev/sd[a-z]*[0-9]* | /dev/vd[a-z]*[0-9]*)
            ;;
        *)
            return 0
            ;;
    esac

    local part="${root_dev#/dev/}"
    local parent=""
    case "${part}" in
        mmcblk*p[0-9]* | nvme*n*p[0-9]*) parent="${part%p[0-9]*}" ;;
        *)                               parent="${part%%[0-9]*}" ;;
    esac

    local part_size_file="${sys_block}/${parent}/${part}/size"
    local disk_size_file="${sys_block}/${parent}/size"
    [ -r "${part_size_file}" ] && [ -r "${disk_size_file}" ] || return 0

    local part_sectors disk_sectors
    part_sectors="$(cat "${part_size_file}" 2>/dev/null || true)"
    disk_sectors="$(cat "${disk_size_file}" 2>/dev/null || true)"
    case "${part_sectors}:${disk_sectors}" in
        *[!0-9:]* | :* | *:) return 0 ;;
    esac
    [ "${disk_sectors}" -gt 0 ] || return 0

    # Sum every sibling partition on the parent drive so multi-partition disks
    # (e.g. separate /home or swap on an NVMe) do not falsely report space used
    # by sibling partitions as unallocated. Fall back to root's own size if no
    # sibling size files are readable.
    local allocated_sectors=0 sibling_file sibling_sec
    for sibling_file in "${sys_block}/${parent}/${parent}"*/size; do
        [ -r "${sibling_file}" ] || continue
        sibling_sec="$(cat "${sibling_file}" 2>/dev/null || true)"
        case "${sibling_sec}" in
            '' | *[!0-9]*) continue ;;
        esac
        allocated_sectors=$((allocated_sectors + sibling_sec))
    done
    if [ "${allocated_sectors}" -lt "${part_sectors}" ]; then
        allocated_sectors="${part_sectors}"
    fi

    # Warn only when at least 2 GiB (4,194,304 x 512-byte sectors) AND at least
    # 25% of the underlying drive sits genuinely unallocated beyond all partitions.
    local report
    report="$(awk -v p="${part_sectors}" -v a="${allocated_sectors}" -v d="${disk_sectors}" 'BEGIN {
        gap = d - a
        if (gap >= 4194304 && gap * 4 >= d) {
            printf "%.1f %.1f %.1f", p * 512 / 1073741824, d * 512 / 1073741824, gap * 512 / 1073741824
        }
    }')"
    [ -n "${report}" ] || return 0

    local part_gb disk_gb gap_gb
    read -r part_gb disk_gb gap_gb <<<"${report}"
    warn "Root filesystem (${root_dev}) uses only ${part_gb} GiB of a ${disk_gb} GiB drive (${gap_gb} GiB unallocated)."
    if command -v raspi-config &>/dev/null; then
        warn "  On Raspberry Pi OS, expand the SD card so recordings have room to grow:"
        warn "    sudo raspi-config --expand-rootfs && sudo reboot"
    else
        warn "  Expand your root partition so recordings and the database have room to grow."
    fi
}

# Warn (don't fail) when the data filesystem is tight. Skipped when the model
# is already present, since that is the only large download.
check_disk_space() {
    if [ -f "${MODEL_DIR}/${MODEL_FILE}" ]; then
        return 0
    fi
    # An earlier installer's copy is adopted in place, which costs no space.
    if [ "${CLASSIFIER:-}" = "${CLASSIFIER_V3}" ] && [ -f "${MODEL_DIR}/${V3_LEGACY_MODEL_FILE}" ]; then
        return 0
    fi
    local free_mb
    free_mb="$(free_mb_for_path "${DATA_DIR}")"
    if [ -z "${free_mb}" ]; then
        warn "Could not determine free disk space for ${DATA_DIR}; continuing."
        return 0
    fi
    if [ "${free_mb}" -lt "${REQUIRED_FREE_MB}" ]; then
        warn "Only ${free_mb} MB free on the data filesystem (${DATA_DIR})."
        warn "The BirdNET model alone is ${MODEL_SIZE_HINT:-large}; free up space or the download may fail."
    else
        success "Disk space OK (${free_mb} MB free for ${DATA_DIR})."
    fi
}

# Guarantee one capture tool is on PATH, installing it when apt-get is
# available. $1 = command, $2 = package, $3 = what breaks without it.
#
# Returns 0 if the tool ends up present, 1 if the operator has to act. Both
# outcomes are reported; neither is fatal, because the rest of the install
# (binary, config, unit, model) is still worth completing.
ensure_capture_tool() {
    local tool="$1" pkg="$2" purpose="$3"

    if command -v "${tool}" &>/dev/null; then
        success "${tool} present — ${purpose} OK."
        return 0
    fi

    detect_pkg_mgr
    warn "${purpose} needs ${tool}(1), which is not installed (package: $(pkg_name_for "${pkg}"))."
    if [ -n "${PKG_MGR}" ]; then
        info "Installing $(pkg_name_for "${pkg}")…"
        if pkg_install "${pkg}"; then
            success "$(pkg_name_for "${pkg}") installed."
            return 0
        fi
        warn "Automatic install failed."
    fi
    warn "Install it, then restart the service:"
    if [ -n "${PKG_MGR}" ]; then
        # A real command, so the two halves can be chained and pasted as one.
        warn "  $(pkg_install_hint "${pkg}") && sudo systemctl restart birdnet-behavior"
    else
        # Prose, not a command — chaining it with && would produce something
        # that looks runnable and is not.
        warn "  $(pkg_install_hint "${pkg}")"
        warn "  then: sudo systemctl restart birdnet-behavior"
    fi
    return 1
}

# Make sure the capture backend this station will actually use is installed.
# Called by the install/repair flows AFTER the config is written/known, so the
# RTSP_URL / ALSA choice is settled.
#
# The daemon shells out to one of two tools (`audio::capture::manager`): ffmpeg
# for an RTSP source, arecord for a local microphone. Only ffmpeg used to be
# ensured here, on the reasoning that "an ALSA microphone needs no ffmpeg" —
# true, but it needs arecord, and nothing installed that either. Raspberry Pi OS
# ships alsa-utils so the gap stayed invisible; on a minimal Debian it produces
# a station that installs cleanly, starts cleanly, and records nothing, with the
# capture failure buried in the supervisor's restart loop.
ensure_capture_backend() {
    local rtsp=0
    if [ -n "${RTSP_URL_VALUE}" ]; then
        rtsp=1
    elif [ -f "${CONFIG_FILE}" ] \
        && grep -qE '^[[:space:]]*RTSP_URL[[:space:]]*=[[:space:]]*[^[:space:]#]' "${CONFIG_FILE}"; then
        rtsp=1
    fi

    # The `|| true` on both calls is load-bearing, not decoration: this script
    # runs under `set -e`, ensure_capture_tool returns non-zero when the
    # operator has to install the tool by hand, and without the guard that
    # would abort the whole install over a warning it has already printed.
    if [ "${rtsp}" = 1 ]; then
        ensure_capture_tool ffmpeg ffmpeg "RTSP capture" || true
        return 0
    fi

    ensure_capture_tool arecord alsa-utils "microphone capture" || true

    # A microphone station needs ffmpeg too — not to capture, but to *listen*.
    # `GET /stream`, behind the dashboard's Listen -> Live tab, shells out to
    # ffmpeg for every source kind including plain ALSA. Ensuring it only for
    # RTSP left the commonest station of all (Linux + USB mic) with a tab that
    # returned 500 on every request, an ENOENT buried in the journal, and a
    # `--doctor` that reported the station perfectly healthy because its own
    # ffmpeg check was gated on the same RTSP-only condition.
    #
    # Kept non-fatal: unlike the capture tool above, a station without this
    # still records and detects exactly as it should, so a failed package
    # install must not abort the run — it costs live listening, nothing more.
    ensure_capture_tool ffmpeg ffmpeg "live audio streaming (Listen -> Live)" || true
}

# Detect what — if anything — is already installed, into globals the rest of
# the script reads. Safe to call before require_root has run.
HAVE_BINARY=0
HAVE_SERVICE=0
HAVE_CONFIG=0
INSTALLED_VERSION=""
EXISTING_INSTALL=0

# An update or a repair keeps the station it finds. The service user comes
# from SUDO_USER on every run, so `sudo install.sh update` from a different
# account rewrote User=, ReadWritePaths= and --analytics-db onto that
# account's home, chowned the config to it, and left the kept config's
# DB_PATH naming the first home — hidden from the new user by the unit's
# ProtectHome, so the doctor failed the database directory and the station
# did not start. The existing unit's User= wins, and the home-based paths
# are derived from that user exactly as the first install derived them.
adopt_existing_service_user() {
    [ -f "${SERVICE_FILE}" ] || return 0
    local unit_user
    unit_user="$(grep -E '^User=' "${SERVICE_FILE}" 2>/dev/null | tail -1 | cut -d= -f2- || true)"
    [ -n "${unit_user}" ] && [ "${unit_user}" != "${SERVICE_USER}" ] || return 0
    if ! getent passwd "${unit_user}" >/dev/null 2>&1; then
        warn "The existing unit runs as '${unit_user}', which no longer exists — installing for '${SERVICE_USER}'."
        return 0
    fi
    warn "This station runs as '${unit_user}'; keeping that (the installer was run by '${SERVICE_USER}')."
    warn "To move it to another account: sudo bash install.sh uninstall, then install from that account."
    SERVICE_USER="${unit_user}"
    derive_home_paths
}

detect_existing_install() {
    HAVE_BINARY=0; HAVE_SERVICE=0; HAVE_CONFIG=0; INSTALLED_VERSION=""; EXISTING_INSTALL=0
    if [ -x "${INSTALL_DIR}/${BINARY_NAME}" ]; then
        HAVE_BINARY=1
        INSTALLED_VERSION="$("${INSTALL_DIR}/${BINARY_NAME}" --version 2>/dev/null | awk '{print $NF}' || true)"
    fi
    [ -f "${SERVICE_FILE}" ] && HAVE_SERVICE=1
    [ -f "${CONFIG_FILE}" ]  && HAVE_CONFIG=1
    if [ "${HAVE_BINARY}" = 1 ] || [ "${HAVE_SERVICE}" = 1 ]; then
        EXISTING_INSTALL=1
    fi
}

# BirdNET-Pi on this machine (OOB-03).
#
# BirdNET-Pi makes /etc/birdnet/birdnet.conf a link to ~/BirdNET-Pi/birdnet.conf
# — this installer's CONFIG_FILE. Taken as "a kept config", that file decided
# the classifier, skipped every station question and the admin password, and
# write_config then ran chmod (which follows a link), `sed -i` (which replaces
# the link with a copy) and `>>` (which appends to the target) on it: BirdNET-Pi's
# own settings file was changed by an install that never meant to touch it. And
# with BirdNET-Pi's recorder still enabled, both stations open one microphone.
#
# So the installer stops, before anything is downloaded or written, when
#   * the config file is a link (it is never written through one), or
#   * a BirdNET-Pi recorder or analyser is enabled to start at boot,
# and says what to do instead. Unit files left behind by a BirdNET-Pi whose
# services are disabled are only mentioned: the owner has already stopped it.
# Uninstall is never refused.
BIRDNET_PI_UNITS="birdnet_recording.service birdnet_analysis.service"
# Where enabled units' links live. One variable so the tests can point it at a
# sandbox.
SYSTEMD_UNIT_DIRS="${SYSTEMD_UNIT_DIRS:-/etc/systemd/system /usr/lib/systemd/system /lib/systemd/system}"

# Prints one line per piece of evidence; status 0 when there is something that
# must stop the install, 1 when there is nothing (a leftover unit file is
# printed with a "leftover:" prefix and does not, alone, stop it).
birdnet_pi_evidence() {
    local stop=1 unit dir target real_dir seen_dirs="|" enabled leftover
    local -a unit_dirs=()
    if [ -L "${CONFIG_FILE}" ]; then
        target="$(readlink -f "${CONFIG_FILE}" 2>/dev/null || readlink "${CONFIG_FILE}" 2>/dev/null || true)"
        echo "${CONFIG_FILE} is a link to ${target:-a missing file}"
        stop=0
    fi
    # Deduplicate symlinked unit directories (e.g. /lib -> /usr/lib on
    # usrmerge Debian/Raspberry Pi OS) so the same unit is never reported twice.
    for dir in ${SYSTEMD_UNIT_DIRS}; do
        real_dir="$(readlink -f "${dir}" 2>/dev/null || echo "${dir}")"
        case "${seen_dirs}" in
            *"|${real_dir}|"*) continue ;;
        esac
        seen_dirs="${seen_dirs}${real_dir}|"
        unit_dirs+=("${dir}")
    done
    if [ "${#unit_dirs[@]}" -gt 0 ]; then
        for unit in ${BIRDNET_PI_UNITS}; do
            enabled=""
            leftover=""
            for dir in "${unit_dirs[@]}"; do
                if [ -e "${dir}/multi-user.target.wants/${unit}" ] || [ -L "${dir}/multi-user.target.wants/${unit}" ]; then
                    enabled="${dir}/multi-user.target.wants/${unit}"
                    break
                fi
                if [ -z "${leftover}" ] && [ -e "${dir}/${unit}" ]; then
                    leftover="${dir}/${unit}"
                fi
            done
            if [ -n "${enabled}" ]; then
                echo "BirdNET-Pi's ${unit} is enabled (${enabled})"
                stop=0
            elif [ -n "${leftover}" ]; then
                echo "leftover: ${leftover} (not enabled)"
            fi
        done
    fi
    return "${stop}"
}

refuse_birdnet_pi_host() {
    [ "${SUBCOMMAND:-}" = "uninstall" ] && return 0
    local evidence line
    if evidence="$(birdnet_pi_evidence)"; then
        error "This machine has BirdNET-Pi on it, and installing over it would change BirdNET-Pi's files."
        while IFS= read -r line; do
            [ -n "${line}" ] && error "  - ${line#leftover: }"
        done <<<"${evidence}"
        error "Nothing has been downloaded or changed. To install BirdNet-Behavior here:"
        error "  1. Stop BirdNET-Pi and keep it from starting at boot:"
        error "       sudo systemctl disable --now ${BIRDNET_PI_UNITS}"
        if [ -L "${CONFIG_FILE}" ]; then
            error "  2. Move the link out of the way (BirdNET-Pi's own file stays where it is):"
            error "       sudo mv ${CONFIG_FILE} ${CONFIG_FILE}.birdnet-pi"
            error "  3. Run this installer again. To bring your BirdNET-Pi settings, history and"
        else
            error "  2. Run this installer again. To bring your BirdNET-Pi settings, history and"
        fi
        error "     recordings across afterwards, use Settings -> Data -> Import in the browser,"
        error "     which only reads BirdNET-Pi's files (docs: Migrating from BirdNET-Pi)."
        exit 1
    fi
    while IFS= read -r line; do
        case "${line}" in
            leftover:*) warn "BirdNET-Pi was installed here and is disabled: ${line#leftover: }." ;;
        esac
    done <<<"${evidence}"
    return 0
}

# One-line human summary of the detected install (for the menu / messages).
describe_existing_install() {
    local parts=()
    [ "${HAVE_BINARY}" = 1 ]  && parts+=("binary${INSTALLED_VERSION:+ v${INSTALLED_VERSION}}")
    [ "${HAVE_SERVICE}" = 1 ] && parts+=("service unit")
    [ "${HAVE_CONFIG}" = 1 ]  && parts+=("config")
    if [ "${#parts[@]}" -eq 0 ]; then
        echo "none"
        return
    fi
    local out="" p
    for p in "${parts[@]}"; do
        out="${out:+${out}, }${p}"
    done
    echo "${out}"
}
