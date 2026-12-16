#!/usr/bin/env bash
# =============================================================================
#  install.sh — GENERATED FILE. DO NOT EDIT.
#
#  This file is assembled from installer/lib/*.sh by installer/build.sh.
#  To change the installer, edit the relevant module under installer/lib/ and
#  run `installer/build.sh`. CI verifies this file stays in sync.
# =============================================================================

# ===== installer/lib/00-usage.sh =====
# install.sh — BirdNet-Behavior installer for Raspberry Pi and x86_64 Linux
#
# Usage (Linux / Raspberry Pi — installs a systemd service, so it needs root):
#   curl --proto '=https' --tlsv1.2 -fsSL https://github.com/tomtom215/BirdNet-Behavior/releases/latest/download/install.sh | sudo bash
#   # pin a specific version (the `-s --` passes the args through to the script):
#   curl --proto '=https' --tlsv1.2 -fsSL https://github.com/tomtom215/BirdNet-Behavior/releases/latest/download/install.sh | sudo bash -s -- --version 0.5.1
#   # from a saved copy:
#   sudo bash install.sh [--version 0.5.1]
#   # choose the classifier of a NEW install (default: BirdNET+ V3.0.1):
#   sudo bash install.sh --classifier birdnet-v24
#
# When an existing install is detected the script offers update / repair /
# reinstall / uninstall. You can also pick one explicitly:
#   sudo bash install.sh update       # swap in the latest binary, keep settings
#   sudo bash install.sh repair       # fix dirs/permissions + rewrite the unit
#   sudo bash install.sh reinstall    # re-download and rewrite everything
#   sudo bash install.sh uninstall    # remove the software, keep data
#
# Do NOT use `sudo bash <(curl ...)`: process substitution hands bash a file
# descriptor owned by your user, and sudo closes it crossing to root, so the
# script disappears ("/dev/fd/63: No such file or directory"). Use the pipe.
#
# macOS (Apple Silicon) sets up a per-user launchd agent instead — run without sudo.
#
# What this script does on a fresh install:
#   1. Pre-flight checks (architecture, glibc, required tools, free disk)
#   2. Downloads + checksum-verifies the pre-built binary from GitHub Releases
#   3. Creates configuration, data, and recording directories
#   4. Installs a hardened systemd service unit (birdnet-behavior.service)
#   5. Optionally prompts for ALSA device / RTSP URL / location
#   6. Post-install validation (binary, unit, directories, doctor, port)
#
# Every step is idempotent — re-running the script is always safe.
#
# Offline / air-gapped install (no internet on the target):
#   BIRDNET_BINARY_TARBALL=/path/to/birdnet-behavior-<ver>-<target>.tar.gz \
#     BIRDNET_LOCAL_MODEL=/path/to/birdnet-v3.onnx sudo -E bash install.sh
#   Installs the binary from a tarball you already downloaded (skips the GitHub
#   fetch + checksum round-trip — you vouch for the local file), and the
#   classifier from a model file you already downloaded, which IS checked: it
#   must have the sha256 and size this release pins, exactly as a download must.
#   BIRDNET_SKIP_MODEL=1 instead skips the model altogether (~202 MB for BirdNET+
#   V3.0.1 + Geomodel V4.0, ~85 MB for BirdNET V2.4): place the files in <data>/models and
#   restart afterwards.
#
# Exit status: 0 installed; 75 installed but the classifier could not be
# installed, so the station is NOT detecting (the summary says how to fix it);
# anything else, the install stopped.
#
# Environment overrides (all optional):
#   BIRDNET_BINARY_TARBALL=PATH  install the binary from a local tarball (offline)
#   BIRDNET_SKIP_MODEL=1         do not download the model (stage it out-of-band)
#   BIRDNET_LOCAL_MODEL=PATH     install the classifier from this file, as --local-model
#   BIRDNET_MODEL_RETRY_WAITS="30 90"  seconds between attempts at the model download
#   BIRDNET_CLASSIFIER=ID        birdnet-v3 (default) or birdnet-v24, as --classifier
#                                (the flag wins; an existing station keeps its own)
#   BIRDNET_NONINTERACTIVE=1     never prompt; take env/config/defaults
#   BIRDNET_LISTEN=HOST:PORT     dashboard bind address (default 0.0.0.0:8502)
#   BIRDNET_SKIP_GLIBC_CHECK=1   bypass the glibc floor check (built from source)
#
# Without systemd (a container, chroot, or staged image) the script still lays
# down the binary, config, and unit file, then tells you how to enable it on a
# real host — it does not abort.
#
# Requirements: curl or wget, tar, sha256sum (systemd recommended, not required)

# ===== installer/lib/10-config.sh =====
# ---------------------------------------------------------------------------
# Global configuration and shared state
# ---------------------------------------------------------------------------
set -euo pipefail

REPO="tomtom215/BirdNet-Behavior"
BINARY_NAME="birdnet-behavior"
INSTALL_DIR="/usr/local/bin"
# Rendered operator manual (mdBook), bundled in the release tarball and served
# at /help/* via BNB_HELP_DIR. A read-only system path so the sandboxed service
# (ProtectSystem=strict) can read it without any ReadWritePaths grant.
HELP_DIR="/usr/local/share/birdnet-behavior/help"
CONFIG_DIR="/etc/birdnet"
CONFIG_FILE="${CONFIG_DIR}/birdnet.conf"
# Default data dir. NOTE: under sudo $HOME is usually /root, so require_root
# re-derives this and the paths below from the service user's real home.
DATA_DIR="${HOME}/BirdNet-Behavior"
RECS_DIR="${DATA_DIR}/recordings"
STREAM_DIR="/tmp/birdnet-stream"
IMAGE_CACHE_DIR="${DATA_DIR}/image_cache"
MODEL_DIR="${DATA_DIR}/models"
DB_PATH="${DATA_DIR}/birds.db"
SERVICE_FILE="/etc/systemd/system/birdnet-behavior.service"
SERVICE_NAME="birdnet-behavior.service"
# The journald drop-in installed beside the unit (OB-15 / PS-19 / OP-5): a
# persistent, bounded journal, so a reboot does not erase the evidence of
# what caused it and the journal cannot fill the card.
JOURNALD_DROPIN="/etc/systemd/journald.conf.d/birdnet-behavior.conf"
SERVICE_USER="${SUDO_USER:-${USER:-$(id -un)}}"
# Bind to all interfaces by default so the dashboard is reachable on the LAN out
# of the box (a localhost-only default left non-technical users staring at
# "connection refused"). Safe because only the /admin panel is gated by a
# password — viewing is open — and a fresh install auto-generates that admin
# password. Override with BIRDNET_LISTEN=, the config file, or the prompt;
# restrict to this host with 127.0.0.1:8502.
LISTEN_ADDR="${BIRDNET_LISTEN:-0.0.0.0:8502}"

# Interactive onboarding state. INTERACTIVE is decided in main(); the *_VALUE
# vars hold answers from prompt_station_settings and are baked into the config
# by write_config (empty = keep the commented example in place).
INTERACTIVE=0
ALSA_CARD_VALUE=""
RTSP_URL_VALUE=""
LATITUDE_VALUE=""
LONGITUDE_VALUE=""
CADDY_USER_VALUE=""
CADDY_PWD_VALUE=""
# Set by ensure_admin_password when it auto-generates one, so print_summary can
# show it to the operator exactly once.
GENERATED_ADMIN_PASSWORD=""

# What main() is doing — purely for user-facing messages (install/update/
# repair/reinstall). Set by main()/the subcommand dispatch.
MODE="install"

# Selected action. "" means "decide from args + whether an install exists".
SUBCOMMAND=""

# Minimum glibc the prebuilt binaries link against (pyke's ONNX Runtime needs
# glibc >= 2.38; Ubuntu 24.04, where we build, ships 2.39). Set
# BIRDNET_SKIP_GLIBC_CHECK=1 to bypass (e.g. you built from source).
REQUIRED_GLIBC="2.39"

# Rough free-space floor for a fresh install: the model download + binary + DB
# headroom. Below this we warn (model download would otherwise fail mid-way
# with a less obvious error). It depends on the classifier, so
# select_classifier (52-classifier.sh) sets it: 600 for BirdNET V2.4 and 750
# for BirdNET+ V3.0.1 (~174 MB model + 8 MB labels + 19 MB geomodel, plus the
# binary's 512 MiB free-space margin in model_catalog.rs). V2.4's is not about
# its ~85 MB of files: the binary refuses unless the model's size PLUS that
# 512 MiB margin is free (564 MiB for the 54 MB model).
REQUIRED_FREE_MB=750

# Set to 1 by main() when an already-running service is stopped for an upgrade,
# so we know to restart it afterwards rather than leave it down.
SERVICE_WAS_RUNNING=0

# ---------------------------------------------------------------------------
# Classifiers
#
# Two are supported. `--classifier` (or BIRDNET_CLASSIFIER) picks one for a new
# install; select_classifier in 52-classifier.sh copies the chosen one's names
# into the unprefixed CLASSIFIER / MODEL_FILE / LABELS_FILE / FILTER_ID that the
# rest of the installer reads.
#
#   birdnet-v3   BirdNET+ V3.0.1 Global 12K + Geomodel V4.0. THE DEFAULT.
#                3.0 s windows at 32 kHz, calibrated probabilities, 11 725
#                classes, Apache-2.0.
#   birdnet-v24  BirdNET V2.4 + its range (occurrence) filter v2. Opt-in.
#                The network BirdNET-Pi and birdnet-go run, so a station that
#                needs strict BirdNET-Pi parity agrees with them about what it
#                heard (docs/book/guides/parity.md says what was measured).
#
# A classifier and its occurrence filter are a pair and are never mixed: the
# V2.4 range filter is indexed like the V2.4 labels (by position) and means
# nothing to another network; the geomodel is matched by name through its own
# label file.
#
# Every model file is installed by the binary, not by this script (MDL-09):
# `birdnet-behavior --install-model <id>` for each of the four ids below. The
# digests, the sizes, the origins (this project's release first, then the
# publisher's), the retries, the resume and the timeouts all live in
# crates/birdnet-integrations/src/model_catalog.rs, and the binary verifies
# every file against them and renames it into place only when it matches.
# Nothing about the bytes is pinned here — no digest, no URL, no size — so there
# is no second copy to go stale. What IS here is the names the binary gives the
# files, so the config can point at them, and the names this installer used to
# give the V3.0 files itself, so an existing station's config can be moved onto
# the new names (the binary adopts a verified file under an old name in place,
# without downloading it again). installer/test/model-pins-match-catalogue.sh
# holds every name to the catalogue, and fails if a digest or a URL of any
# catalogue file appears in this file or in the container's entrypoint.
# ---------------------------------------------------------------------------
CLASSIFIER_V24="birdnet-v24"
CLASSIFIER_V3="birdnet-v3"
DEFAULT_CLASSIFIER="${CLASSIFIER_V3}"

# What the operator asked for (--classifier, else BIRDNET_CLASSIFIER); empty
# means "no preference". resolve_classifier turns it, together with whatever
# is already installed, into CLASSIFIER.
CLASSIFIER_REQUEST="${BIRDNET_CLASSIFIER:-}"

# BirdNET V2.4 (opt-in for BirdNET-Pi parity): FP32 ONNX (~54 MB), labels the binary carries
# (BirdNET-Pi's English names on V2.4's class order — the file birdnet-go
# publishes names 460 of 6 522 classes differently, which would split a species
# in two the day a BirdNET-Pi history is imported), and the range filter v2
# (~30 MB).
V24_MODEL_ID="birdnet-v24"
V24_RANGE_ID="birdnet-v24-range-v2"
V24_MODEL_FILE="birdnet-v24.onnx"
V24_LABELS_FILE="birdnet-v24_labels.txt"
V24_RANGE_FILE="birdnet-v24-range-v2.onnx"

# BirdNET+ V3.0.1 Global 12K (the default for new installs): FP16 ONNX (~174 MB,
# Apache-2.0, 3.0 s windows at 32 kHz) + labels, and BirdNET+ Geomodel V4.0
# (~19 MB, Apache-2.0, 17 612 species joined deterministically by birdnet_id).
V3_MODEL_ID="birdnet-v3"
V3_GEOMODEL_ID="birdnet-v3-geomodel"
V3_MODEL_FILE="birdnet-v3.onnx"
V3_LABELS_FILE="birdnet-v3_labels.csv"
GEOMODEL_FILE="birdnet-v3-geomodel.onnx"
GEOMODEL_LABELS_FILE="birdnet-v3-geomodel_labels.txt"
# Upstream filenames adopted in place by `--install-model` when already present.
V3_LEGACY_MODEL_FILE="BirdNET+_V3.0_Global_12K_FP16.onnx"
V3_LEGACY_LABELS_FILE="BirdNET+_V3.0_Global_12K_Labels.csv"
GEOMODEL_LEGACY_FILE="BirdNET+_Geomodel_V4.0_Global_17K_FP16.onnx"
GEOMODEL_LEGACY_LABELS_FILE="BirdNET+_Geomodel_V4.0_Global_17K_Labels.txt"

# ---------------------------------------------------------------------------
# When the classifier cannot be installed (OOB-20; decision 7 of 2026-11-25).
#
# A failed classifier download used to be `fatal` before the config and the
# service existed, leaving a binary and nothing else. Now the binary retries a
# bounded number of times, and if it still fails the install FINISHES — the
# config, the unit, the dashboard — and says loudly, last thing on the screen,
# that the station is not detecting and how to install the model. The run then
# exits with EXIT_NO_CLASSIFIER, so a script can tell "installed, not
# detecting" from success (0) and from a run that stopped (1, or any other
# status a failing command gives under `set -e`). 75 is sysexits' EX_TEMPFAIL:
# "a temporary failure; try again later", which is exactly the remedy.
#
#   BIRDNET_MODEL_RETRY_WAITS  seconds to wait before each further round of a
#                              model's origins, space separated: "30 90" is
#                              three rounds over two minutes. "" is one round.
#                              Read by the binary, which does the retrying for
#                              every model (each round resumes what the last
#                              one received); tests set "0 0".
#   BIRDNET_LOCAL_MODEL        (or --local-model PATH) install the classifier
#                              from a file already on this machine instead of
#                              downloading it. The binary checks it against the
#                              same sha256 and size as a download and refuses a
#                              file that does not match. For an offline install.
# BIRDNET_SKIP_MODEL=1 is not a failure: the operator asked for it, and it
# still exits 0.
# ---------------------------------------------------------------------------
EXIT_NO_CLASSIFIER=75
MODEL_RETRY_WAITS="${BIRDNET_MODEL_RETRY_WAITS-30 90}"
LOCAL_MODEL="${BIRDNET_LOCAL_MODEL:-}"
# Set by classifier_not_installed (55-model.sh); read by the summary and by the
# exit status of install and repair.
CLASSIFIER_MISSING=0
CLASSIFIER_MISSING_WHY=""

# What the rest of the installer reads: the SELECTED classifier's files. Empty
# until select_classifier runs (52-classifier.sh runs it with the default as
# soon as it is loaded, and main re-runs it once it knows better).
CLASSIFIER=""
CLASSIFIER_NAME=""
MODEL_FILE=""
LABELS_FILE=""
FILTER_ID=""
MODEL_SIZE_HINT=""
# One line the final summary prints under "Classifier:", set by resolve_classifier.
CLASSIFIER_SUMMARY=""

# Colour codes (used only when stdout is a terminal)
if [ -t 1 ]; then
    RED='\033[0;31m'
    GREEN='\033[0;32m'
    YELLOW='\033[1;33m'
    BLUE='\033[0;34m'
    BOLD='\033[1m'
    RESET='\033[0m'
else
    RED='' GREEN='' YELLOW='' BLUE='' BOLD='' RESET=''
fi

# ===== installer/lib/20-log.sh =====
# ---------------------------------------------------------------------------
# Logging and interactive prompt helpers
# ---------------------------------------------------------------------------

# All logging goes to stderr so that stdout is reserved for a function's return
# value. resolve_version/detect_arch return via `echo`, and callers capture them
# with $(...) — a log line on stdout would be swallowed into the value (e.g. a
# version of "[INFO] Querying…\n0.5.1", which then corrupts the download URL).
info()    { echo -e "${BLUE}[INFO]${RESET}  $*" >&2; }
success() { echo -e "${GREEN}[OK]${RESET}    $*" >&2; }
warn()    { echo -e "${YELLOW}[WARN]${RESET}  $*" >&2; }
error()   { echo -e "${RED}[ERROR]${RESET} $*" >&2; }
fatal()   { error "$*"; exit 1; }

# A deliberately LOUD, boxed warning for opt-in bypass flags (BIRDNET_SKIP_*).
# Like the helpers above it writes to stderr — stdout stays reserved for a
# function's captured return value — but it draws an ASCII `!!' box so it stands
# out from the routine stream of [WARN] lines and, crucially, survives the
# non-TTY case where the colour codes are stripped to empty strings
# (10-config.sh): in an automated/piped install a lone [WARN] is easy to miss,
# and these bypasses fail later with a cryptic downstream error. Each argument
# is rendered as one line inside the box.
loud_warn() {
    local line
    {
        echo -e "${BOLD}${RED}!! ========================================================= !!${RESET}"
        for line in "$@"; do
            echo -e "${BOLD}${RED}!!${RESET} ${YELLOW}${line}${RESET}"
        done
        echo -e "${BOLD}${RED}!! ========================================================= !!${RESET}"
    } >&2
}

# Interactive prompt helpers. They read from /dev/tty (not stdin) so they work
# under the recommended `curl ... | sudo bash`, where stdin is the script text;
# output goes to /dev/tty for the same reason. Gated by INTERACTIVE (set in main).
ask() {
    local prompt="$1" default="${2:-}" reply
    if [ -n "${default}" ]; then
        printf '%s [%s]: ' "${prompt}" "${default}" >/dev/tty
    else
        printf '%s: ' "${prompt}" >/dev/tty
    fi
    read -r reply </dev/tty || reply=""
    printf '%s' "${reply:-${default}}"
}

yesno() {
    local prompt="$1" default="${2:-y}" reply hint="[Y/n]"
    [ "${default}" = "n" ] && hint="[y/N]"
    printf '%s %s ' "${prompt}" "${hint}" >/dev/tty
    read -r reply </dev/tty || reply=""
    case "${reply:-${default}}" in [yY]*) return 0 ;; *) return 1 ;; esac
}

# Like ask, but does not echo the input — for passwords. Reads from /dev/tty.
ask_secret() {
    local prompt="$1" reply
    printf '%s: ' "${prompt}" >/dev/tty
    read -rs reply </dev/tty || reply=""
    printf '\n' >/dev/tty
    printf '%s' "${reply}"
}

# ===== installer/lib/30-platform.sh =====
# ---------------------------------------------------------------------------
# Privilege, architecture, and glibc preflight
# ---------------------------------------------------------------------------

# ---------------------------------------------------------------------------
# Package manager abstraction
#
# Raspberry Pi OS and Debian are the primary targets, but the binary is a plain
# x86_64/aarch64 ELF and people do run it on Fedora, Arch and openSUSE. Every
# auto-install path used to be gated on `command -v apt-get`, so on those
# distros the installer printed an apt command that cannot run — advice that is
# worse than silence, because it looks authoritative.
#
# Package names were checked against real containers rather than assumed
# (fedora:41, archlinux, opensuse/tumbleweed): alsa-utils, qrencode and
# util-linux carry the same name on all four. ffmpeg is the sole exception —
# Fedora's main repositories ship it as `ffmpeg-free`, with the unencumbered
# `ffmpeg` living in RPM Fusion, which we will not enable on an operator's box.
# ---------------------------------------------------------------------------

# apt | dnf | pacman | zypper | "" when none is recognised. Set by
# detect_pkg_mgr, which is idempotent, so callers can just call it first.
PKG_MGR=""

detect_pkg_mgr() {
    [ -n "${PKG_MGR}" ] && return 0
    if command -v apt-get &>/dev/null; then
        PKG_MGR="apt"
    elif command -v dnf &>/dev/null; then
        PKG_MGR="dnf"
    elif command -v pacman &>/dev/null; then
        PKG_MGR="pacman"
    elif command -v zypper &>/dev/null; then
        PKG_MGR="zypper"
    fi
    return 0
}

# Translate a generic package name into this distro's name for it.
pkg_name_for() {
    detect_pkg_mgr
    case "$1:${PKG_MGR}" in
        ffmpeg:dnf) echo "ffmpeg-free" ;;
        *)          echo "$1" ;;
    esac
}

# Install one package. Quiet on success; returns non-zero when the package
# manager is unknown or the install failed, and every caller treats that as
# "warn and carry on" rather than as fatal.
pkg_install() {
    detect_pkg_mgr
    local pkg
    pkg="$(pkg_name_for "$1")"
    case "${PKG_MGR}" in
        apt)
            apt-get install -y "${pkg}" &>/dev/null \
                || { apt-get update &>/dev/null && apt-get install -y "${pkg}" &>/dev/null; }
            ;;
        dnf)
            dnf install -y "${pkg}" &>/dev/null
            ;;
        pacman)
            # Deliberately NOT `-Syu`: a full system upgrade is not something an
            # application installer should trigger. `-S` alone fails on a box
            # whose package database was never synced, so refresh (`-Sy`) and
            # retry — accepting the documented partial-upgrade caveat, which is
            # the lesser evil against upgrading someone's whole system.
            pacman -S --noconfirm --needed "${pkg}" &>/dev/null \
                || { pacman -Sy --noconfirm &>/dev/null \
                     && pacman -S --noconfirm --needed "${pkg}" &>/dev/null; }
            ;;
        zypper)
            zypper --non-interactive --gpg-auto-import-keys install --no-recommends "${pkg}" &>/dev/null
            ;;
        *)
            return 1
            ;;
    esac
}

# The command an operator should run by hand when pkg_install could not.
# Accepts one or more generic package names.
pkg_install_hint() {
    detect_pkg_mgr
    local pkgs="" p
    for p in "$@"; do
        pkgs="${pkgs:+${pkgs} }$(pkg_name_for "${p}")"
    done
    case "${PKG_MGR}" in
        apt)    echo "sudo apt-get install -y ${pkgs}" ;;
        dnf)    echo "sudo dnf install -y ${pkgs}" ;;
        pacman) echo "sudo pacman -S --needed ${pkgs}" ;;
        zypper) echo "sudo zypper install ${pkgs}" ;;
        *)      echo "install ${pkgs} with your distribution's package manager" ;;
    esac
}

# Whether systemd is the running init, so `systemctl` calls will actually work.
#
# `systemctl` can be present on a system where systemd is NOT PID 1 — minimal
# containers, chroots, WSL1, some CI runners — and there every systemctl call
# fails. `/run/systemd/system` is systemd's own "I am running" marker, so this
# is the canonical guard. When it returns false the installer writes the unit
# but skips enable/start, degrading cleanly instead of aborting (see
# install_service / maybe_start_service).
has_systemd() {
    command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]
}

require_root() {
    if [ "$(id -u)" -ne 0 ]; then
        error "This installer needs root — it installs a systemd service."
        cat >&2 <<EOF

Re-run it by piping into sudo:

    curl --proto '=https' --tlsv1.2 -fsSL https://github.com/${REPO}/releases/latest/download/install.sh | sudo bash

To pin a version, pass it as an argument after a literal --:

    curl --proto '=https' --tlsv1.2 -fsSL https://github.com/${REPO}/releases/latest/download/install.sh | sudo bash -s -- --version ${VERSION:-X.Y.Z}

Already saved the script?   sudo bash install.sh [--version ${VERSION:-X.Y.Z}]

Avoid  sudo bash <(curl ...)  — process substitution gives bash a file
descriptor owned by your user, and sudo closes it on the way to root, so the
script vanishes ("/dev/fd/63: No such file or directory"). The pipe above works.
EOF
        exit 1
    fi
    # Determine who to run the service as.  When invoked via `sudo`, $SUDO_USER
    # is the original (non-root) user.  Refuse to run as root directly so the
    # service doesn't end up owned by root.
    if [ -z "${SUDO_USER:-}" ] || [ "${SUDO_USER}" = "root" ]; then
        fatal "Run the installer via sudo from a normal user account, not as root directly, so the service isn't owned by root.  E.g.:  curl --proto '=https' --tlsv1.2 -fsSL https://github.com/${REPO}/releases/latest/download/install.sh | sudo bash"
    fi
    SERVICE_USER="${SUDO_USER}"
    derive_home_paths
}

# Under sudo, $HOME is usually /root, not the service user's home — so the
# data dir computed at the top of this script can land in /root, which the
# non-root service user cannot reach (and ProtectHome=read-only would block
# it anyway). Re-derive every home-based path from the service user's actual
# home so the daemon can read its database, recordings, and model.
derive_home_paths() {
    local svc_home
    svc_home="$(getent passwd "${SERVICE_USER}" | cut -d: -f6)"
    if [ -n "${svc_home}" ]; then
        DATA_DIR="${svc_home}/BirdNet-Behavior"
        RECS_DIR="${DATA_DIR}/recordings"
        IMAGE_CACHE_DIR="${DATA_DIR}/image_cache"
        MODEL_DIR="${DATA_DIR}/models"
        DB_PATH="${DATA_DIR}/birds.db"
    fi
}

detect_arch() {
    local machine
    machine="$(uname -m)"
    case "${machine}" in
        aarch64 | arm64) echo "aarch64-unknown-linux-gnu" ;;
        x86_64)          echo "x86_64-unknown-linux-gnu" ;;
        armv6l | armv7l)
            # The `ort` crate does not ship prebuilt ONNX Runtime binaries
            # for armv7 / armv6, so BirdNet-Behavior does not publish a
            # 32-bit ARM release binary.  Every modern Raspberry Pi (Pi 3,
            # Pi 4, Pi 5, Pi 400, Pi Zero 2 W) is 64-bit-capable — if you
            # are seeing this message you are almost certainly running the
            # 32-bit Pi OS on 64-bit-capable hardware.  The fix is to
            # reflash with the 64-bit image, which is the Pi Foundation's
            # current recommendation anyway.
            cat >&2 <<'EOT'

  Unsupported architecture: 32-bit ARM (armv6l / armv7l).

  BirdNet-Behavior does not publish 32-bit ARM release binaries because
  the ONNX Runtime crate (`ort`) ships no prebuilt libraries for that
  target.

  If you are on a Raspberry Pi 3, 4, 5, 400, or Zero 2 W, your hardware
  is 64-bit-capable and you are just running the 32-bit Pi OS.  Reflash
  with the 64-bit image (this is the current Raspberry Pi Foundation
  recommendation) and re-run this installer:

      https://downloads.raspberrypi.com/raspios_arm64/images/

  After reflashing, `uname -m` should print `aarch64`, and this script
  will download the aarch64 release binary automatically.

  Only the original 2015 Pi 2 v1.1 (Cortex-A7) and the Pi 1 / Pi Zero /
  Pi Zero W (ARM11) lack a 64-bit mode entirely.  Those boards would
  need a from-source build, which is not currently supported upstream.

EOT
            fatal "Unsupported architecture: ${machine}."
            ;;
        *)
            fatal "Unsupported architecture: ${machine}. Supported: aarch64, x86_64."
            ;;
    esac
}

# The prebuilt release binaries are built on Ubuntu 24.04 (glibc 2.39) because
# pyke's prebuilt ONNX Runtime requires glibc >= 2.38. On an older system
# (notably Raspberry Pi OS Bookworm / Debian 12, glibc 2.36) the binary loads
# but dies with "version `GLIBC_2.39' not found". Catch that here, before we
# download 540 MB of model, and point the user at a path that actually works.
detect_glibc_version() {
    # Prefer getconf (prints "glibc 2.36"); fall back to `ldd --version`.
    local v
    v="$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}')"
    if [ -z "${v}" ]; then
        # `awk 'NR==1'` rather than `head -1`: awk reads its input to the end,
        # so the producer is never left writing into a closed pipe. `ldd
        # --version` prints five lines and `head -1` quits after one, which
        # under `set -o pipefail` made this assignment return 141 and `set -e`
        # abort the installer with no message at all — measured at 3 failures
        # in 200 runs. Only systems where `getconf GNU_LIBC_VERSION` is empty
        # reach this line, which is why it was never seen on Debian.
        v="$(ldd --version 2>/dev/null | awk 'NR==1' | grep -oE '[0-9]+\.[0-9]+' | tail -1)"
    fi
    echo "${v}"
}

check_glibc() {
    if [ "${BIRDNET_SKIP_GLIBC_CHECK:-0}" = "1" ]; then
        loud_warn "BIRDNET_SKIP_GLIBC_CHECK=1 — glibc compatibility check BYPASSED." \
                  "If this system's glibc is older than ${REQUIRED_GLIBC}, the daemon will" \
                  "crash at startup with a 'GLIBC_${REQUIRED_GLIBC} not found' error." \
                  "Unset BIRDNET_SKIP_GLIBC_CHECK to re-enable the check."
        return 0
    fi

    local current
    current="$(detect_glibc_version)"
    if [ -z "${current}" ]; then
        warn "Could not determine the system glibc version."
        warn "The prebuilt binary needs glibc >= ${REQUIRED_GLIBC}; continuing anyway."
        return 0
    fi

    # current >= required  iff  the lower of the two (sort -V) is the requirement.
    if [ "$(printf '%s\n%s\n' "${REQUIRED_GLIBC}" "${current}" | sort -V | awk 'NR==1')" = "${REQUIRED_GLIBC}" ]; then
        success "glibc ${current} (>= ${REQUIRED_GLIBC}) — OK"
        return 0
    fi

    error "System glibc is ${current}, but the prebuilt binary requires >= ${REQUIRED_GLIBC}."
    cat >&2 <<EOT

  Your OS is too old for the prebuilt native binary. Raspberry Pi OS
  Bookworm / Debian 12 ship glibc 2.36 and are NOT supported by the
  binary. Two paths that DO work:

    1. Run the Docker image — it bundles its own runtime, so the host
       glibc does not matter (works fine on Bookworm):

           bash <(curl -fsSL https://raw.githubusercontent.com/${REPO}/main/quickstart.sh)

    2. Upgrade the OS to Raspberry Pi OS Trixie / Debian 13 /
       Ubuntu 24.04 (or newer), then re-run this installer.

  Building from source against your system's older toolchain also works;
  see the documentation. To bypass this check anyway (you know what you
  are doing), re-run with BIRDNET_SKIP_GLIBC_CHECK=1.

EOT
    fatal "Unsupported glibc ${current} (need >= ${REQUIRED_GLIBC})."
}

# ===== installer/lib/40-download.sh =====
# ---------------------------------------------------------------------------
# Download helpers (curl or wget) and release-version resolution
# ---------------------------------------------------------------------------

# Every origin this installer talks to is https (GitHub). Say so to curl and wget, so that a redirect cannot move a
# download onto plain http or an older TLS, where the SHA256SUMS that the
# archive is checked against would be read over a channel anyone on the path
# can rewrite.
CURL_HTTPS_ONLY=(--proto '=https' --proto-redir '=https' --tlsv1.2)

download() {
    local url="$1"
    local dest="$2"
    if command -v curl &>/dev/null; then
        curl "${CURL_HTTPS_ONLY[@]}" -fsSL -L --retry 3 --retry-delay 2 -o "${dest}" "${url}"
    elif command -v wget &>/dev/null; then
        wget --https-only -q --tries=3 -O "${dest}" "${url}"
    else
        fatal "Neither curl nor wget is available. Please install one and retry."
    fi
}

# Large-file download helper — resumes on interrupt, shows a progress bar
# so the operator sees something is happening during a large download (the
# macOS binary; every model file is installed by the binary itself).
#
#   download_large URL DEST [HUMAN_NAME]
#
# Behaviour:
#   - If DEST already exists, resume from its current byte offset (-C -).
#   - Print a progress bar to the terminal (-#).
#   - Up to 5 automatic retries with exponential backoff for transient errors.
#   - Treat HTTP errors as failures (-f).
#   - A definitive HTTP 404 fails immediately (no retries) instead of stalling
#     ~10 s on five back-off retries. We do
#     NOT pass --retry-all-errors (which would retry the 404); curl's default
#     --retry already covers the transient cases (timeouts, 5xx, 429), and
#     --retry-connrefused keeps a slow-to-wake CDN resilient.
#   - Leave the partial file in place on failure so the next run can resume.
download_large() {
    local url="$1"
    local dest="$2"
    local name="${3:-${dest##*/}}"
    info "  Fetching ${name}…"
    if command -v curl &>/dev/null; then
        # -C - : resume; -# : progress bar.
        curl "${CURL_HTTPS_ONLY[@]}" -fL -C - -# \
            --retry 5 --retry-delay 2 --retry-connrefused --retry-max-time 600 \
            --connect-timeout 30 \
            -o "${dest}" "${url}"
    elif command -v wget &>/dev/null; then
        # -c : resume; --show-progress to stderr; tolerate transient failures.
        wget --https-only -c --tries=5 --waitretry=2 --timeout=30 --show-progress -O "${dest}" "${url}"
    else
        fatal "Neither curl nor wget is available. Please install one and retry."
    fi
}

resolve_version() {
    if [ -n "${VERSION:-}" ]; then
        echo "${VERSION}"
        return
    fi
    info "Querying latest release from GitHub…"
    local api_url="https://api.github.com/repos/${REPO}/releases/latest"
    local tmp
    tmp="$(mktemp)"
    if download "${api_url}" "${tmp}" 2>/dev/null; then
        local ver
        ver="$(grep '"tag_name"' "${tmp}" | sed -E 's/.*"v?([^"]+)".*/\1/' | awk 'NR==1')"
        rm -f "${tmp}"
        if [ -n "${ver}" ]; then
            echo "${ver}"
            return
        fi
    fi
    rm -f "${tmp}"
    fatal "Could not determine latest release version. Pass --version x.y.z (or set VERSION=x.y.z) to install a specific version."
}

# ===== installer/lib/45-preflight.sh =====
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

# ===== installer/lib/50-binary.sh =====
# ---------------------------------------------------------------------------
# Download and install the binary
#
# Release artifacts are gzipped tarballs of the form
#   birdnet-behavior-<version>-<target>.tar.gz
# containing a single top-level directory with the stripped binary alongside
# README, LICENSE, LICENSE-UPSTREAM, CHANGELOG, this script, and (since 0.6.0)
# a help/ directory holding the rendered operator manual served at /help/*. A
# single SHA256SUMS file is attached to each GitHub Release for verification.
# ---------------------------------------------------------------------------

# Temp dirs to remove however the run ends.
#
# install_binary used `trap "rm -rf …" RETURN`, which fires only when the
# function returns — and every refusal inside it is a `fatal`, which exits. So
# each failed download, missing SHA256SUMS or checksum mismatch left its
# workdir (the ~100 MB archive, and the extracted binary) behind in /tmp, and
# on a Pi whose /tmp is a small tmpfs a few retries filled it.
#
# One EXIT handler owns both jobs that must happen on the way out — this, and
# restarting a service stopped for the swap (77-manage.sh) — so arming one can
# never replace the other: both places install the same handler.
track_tmpdir() { # $1=dir to remove at exit
    INSTALLER_TMPDIRS+=("$1")
    trap installer_on_exit EXIT
}
remove_tracked_tmpdirs() {
    local d
    for d in "${INSTALLER_TMPDIRS[@]+"${INSTALLER_TMPDIRS[@]}"}"; do
        rm -rf -- "${d}"
    done
    INSTALLER_TMPDIRS=()
}
installer_on_exit() {
    local rc=$?
    remove_tracked_tmpdirs
    restore_service_if_we_stopped_it "${rc}"
}

# Put the new binary in place without the path ever being absent or short.
#
# `install -m 0755 src dst` is not atomic and does not fsync. Traced with
# strace, it does:
#
#     unlinkat(AT_FDCWD, "dst", 0)                            = 0
#     openat(AT_FDCWD, "src", O_RDONLY)                       = 3
#     openat(AT_FDCWD, "dst", O_WRONLY|O_CREAT|O_EXCL, 0600)  = 4
#
# — the working binary is unlinked *first*, then a fresh file is created at the
# same path and filled. Writing ~100 MB to an SD card is a multi-second window,
# and an upgrade is exactly when a solar or battery-backed box browns out.
# Afterwards `ExecStartPre` and `ExecStart` both fail, `Restart=always` with
# `StartLimitIntervalSec=0` retries every five minutes for ever, there is no web
# UI left to say so, and the previous binary was deleted rather than kept.
#
# That last part also made the *documented* recovery impossible:
# `docs/book/field/deployment.md` tells operators to "keep the previous binary
# in ${INSTALL_DIR}/${BINARY_NAME}.prev so a one-line `mv` rollback is
# possible", and nothing in the product ever created that file.
#
# So: keep the old one as `.prev`, write the new one beside it, flush it,
# prove it runs, and `mv` — `rename(2)` within one filesystem is atomic, so a
# reader either sees the whole old binary or the whole new one and never a hole.
#
# The in-tree Rust updater (`crates/birdnet-integrations/src/auto_update/`)
# already does exactly this. The installer, which is the path every real
# upgrade takes, did none of it.
install_binary_atomically() {
    local src="$1"
    local dst="${INSTALL_DIR}/${BINARY_NAME}"
    local staged="${dst}.new.$$"
    local prev="${dst}.prev"

    # Keep the outgoing binary before anything touches the path. `cp` rather
    # than `mv` so the live path stays valid until the rename below.
    if [ -f "${dst}" ]; then
        if cp -f "${dst}" "${prev}" 2>/dev/null; then
            chmod 0755 "${prev}" 2>/dev/null || true
        else
            warn "Could not save the previous binary to ${prev}; rollback will not be available."
        fi
    fi

    if ! install -m 0755 "${src}" "${staged}"; then
        rm -f "${staged}"
        fatal "Could not write the new binary to ${staged}."
    fi

    # Get it onto the medium before it becomes the live path. Without this a
    # completed install can still be partially persisted when the power goes a
    # moment later, which is the same failure with a longer fuse.
    sync "${staged}" 2>/dev/null || sync || true

    # Prove it runs before it becomes the thing that has to run. Catches a
    # wrong architecture, a truncated extraction, and a missing shared library
    # — while the working binary is still one `mv` away.
    if ! "${staged}" --version >/dev/null 2>&1; then
        rm -f "${staged}"
        fatal "The new binary would not start (\`${BINARY_NAME} --version\` failed); \
keeping the existing one at ${dst}."
    fi

    if ! mv -f "${staged}" "${dst}"; then
        rm -f "${staged}"
        fatal "Could not move the new binary into place at ${dst}."
    fi

    success "Binary installed to ${dst}"
    if [ -f "${prev}" ]; then
        info "Previous binary kept at ${prev} — roll back with: sudo mv ${prev} ${dst} && sudo systemctl restart ${SERVICE_NAME}"
    fi
}

install_binary() {
    local version="$1"
    local arch="$2"

    if [ -x "${INSTALL_DIR}/${BINARY_NAME}" ]; then
        local old_ver
        old_ver="$("${INSTALL_DIR}/${BINARY_NAME}" --version 2>/dev/null | awk '{print $NF}' || true)"
        if [ -n "${old_ver}" ]; then
            info "Existing install detected (v${old_ver}) — installing v${version}."
        fi
    fi

    local archive="${BINARY_NAME}-${version}-${arch}.tar.gz"
    local base_url="https://github.com/${REPO}/releases/download/v${version}"
    local archive_url="${base_url}/${archive}"
    local sums_url="${base_url}/SHA256SUMS"

    local workdir
    workdir="$(mktemp -d)"
    # RETURN removes it as soon as the install is done; the tracked copy is for
    # every `fatal` below, which exits without returning.
    track_tmpdir "${workdir}"
    # shellcheck disable=SC2064
    trap "rm -rf '${workdir}'" RETURN

    # Air-gapped / offline install: BIRDNET_BINARY_TARBALL points at a release
    # tarball already on disk (downloaded on another machine, or shipped on
    # media), so the install needs no network for the binary. The operator
    # vouches for a local file they placed themselves, so we skip the
    # SHA256SUMS round-trip and verify only the archive's internal layout.
    if [ -n "${BIRDNET_BINARY_TARBALL:-}" ]; then
        if [ ! -f "${BIRDNET_BINARY_TARBALL}" ]; then
            fatal "BIRDNET_BINARY_TARBALL=${BIRDNET_BINARY_TARBALL} is not a file."
        fi
        info "Using local binary tarball ${BIRDNET_BINARY_TARBALL} (offline install)."
        cp "${BIRDNET_BINARY_TARBALL}" "${workdir}/${archive}"
    else
        info "Downloading ${archive}…"
        if ! download "${archive_url}" "${workdir}/${archive}"; then
            fatal "Archive download failed. Check that release v${version} exists for ${arch}."
        fi

        info "Downloading SHA256SUMS for verification…"
        # A failed SHA256SUMS fetch used to warn and install anyway. That put
        # the choice of whether verification happened in the hands of whoever
        # controlled the network — and anyone able to substitute a 100 MB
        # binary can certainly drop one small request for the file that would
        # expose it. "Could not check" is not a weaker form of "checked out".
        if ! download "${sums_url}" "${workdir}/SHA256SUMS"; then
            fatal "SHA256SUMS could not be downloaded from ${sums_url}, so the archive cannot be verified. Refusing to install an unverified binary. Retry, or fetch the release and its SHA256SUMS by hand, check them with 'sha256sum -c', and install with BIRDNET_BINARY_TARBALL=/path/to/${archive}."
        fi

        # Verify *this* archive, by name.
        #
        # The previous command was `sha256sum -c SHA256SUMS --ignore-missing
        # --status --strict`, which answers a different question: "did anything
        # both listed and present fail?" With GNU coreutils 9.4 that exits 0
        # when our archive was never checked at all, as long as some other
        # listed file was present and matched — so "Checksum verified" could be
        # printed without our archive being verified. Nothing in the current
        # workdir makes that reachable, but the command has to assert what the
        # message claims, not something adjacent that happens to coincide.
        #
        # Narrow to the single line naming this archive first. Any directory
        # prefix and the binary-mode '*' are stripped and the line rewritten
        # with the bare name, because `sha256sum -c` looks up the path exactly
        # as written and would otherwise report a missing file for a
        # `release/${archive}`-style entry.
        local sums_line
        sums_line="$(awk -v want="${archive}" '
            { name = $2; sub(/^\*/, "", name); sub(/^.*\//, "", name)
              if (name == want) printf "%s  %s\n", $1, name }
        ' "${workdir}/SHA256SUMS")"

        if [ -z "${sums_line}" ]; then
            fatal "The published SHA256SUMS for v${version} has no entry for ${archive}, so it cannot be verified. Refusing to install. This usually means the release is incomplete for ${arch}, or the detected architecture is wrong."
        fi
        if [ "$(printf '%s\n' "${sums_line}" | wc -l)" -ne 1 ]; then
            fatal "The published SHA256SUMS for v${version} lists ${archive} more than once. Refusing to guess which digest is authoritative."
        fi

        printf '%s\n' "${sums_line}" >"${workdir}/SHA256SUMS.archive"
        # `--strict` also rejects a malformed digest, so a truncated or
        # HTML-error-page SHA256SUMS fails here rather than appearing to pass.
        if (cd "${workdir}" && sha256sum -c SHA256SUMS.archive --status --strict); then
            success "Checksum verified against SHA256SUMS (${archive})"
        else
            fatal "Checksum mismatch for ${archive} against published SHA256SUMS. The download is corrupt or tampered. Aborting install; nothing was written to ${INSTALL_DIR}."
        fi
    fi

    info "Extracting archive…"
    if ! tar -xzf "${workdir}/${archive}" -C "${workdir}"; then
        fatal "Archive extraction failed. The downloaded file may be corrupt."
    fi

    # The archive contains a single top-level directory named
    # birdnet-behavior-<version>-<target>. Locate the binary inside it.
    local extracted_binary
    # `awk 'NR==1'`, not `head -1`: with more than one match `find` is left
    # writing into a pipe `head` has already closed, and `set -euo pipefail`
    # turns that into a silent exit 141 — the installer stops with no output.
    # Verified: deterministic with 5000 matches, clean with one.
    extracted_binary="$(find "${workdir}" -mindepth 2 -maxdepth 3 -type f -name "${BINARY_NAME}" | awk 'NR==1')"
    if [ -z "${extracted_binary}" ] || [ ! -f "${extracted_binary}" ]; then
        fatal "Could not find '${BINARY_NAME}' binary inside the downloaded archive."
    fi

    # Stop the service here and not a moment earlier. Everything above can
    # fail — an unreachable release, an unverifiable checksum, a corrupt
    # archive — and none of it is a reason to take a working station off the
    # air. From this line on we have a verified binary in hand and the only
    # remaining obstacle is ETXTBSY, which is what the stop is for.
    stop_running_service_for_swap

    install_binary_atomically "${extracted_binary}"

    # Install the bundled operator manual (mdBook) if this release ships it, so
    # the dashboard's /help/* links work fully offline. The service points
    # BNB_HELP_DIR at ${HELP_DIR} (see 65-service.sh). Older releases have no
    # help/ in the tarball — we just skip, and /help 404s as it did before.
    local extracted_help
    extracted_help="$(find "${workdir}" -mindepth 2 -maxdepth 3 -type d -name help | awk 'NR==1')"
    if [ -n "${extracted_help}" ] && [ -d "${extracted_help}" ]; then
        rm -rf "${HELP_DIR}"
        install -d -m 0755 "$(dirname "${HELP_DIR}")"
        cp -a "${extracted_help}" "${HELP_DIR}"
        chmod -R a+rX "${HELP_DIR}"
        success "Operator manual installed to ${HELP_DIR} (served at /help)"
    else
        info "This release has no bundled manual; /help will be unavailable until you upgrade."
    fi
}

# ===== installer/lib/52-classifier.sh =====
# ---------------------------------------------------------------------------
# Choosing the classifier
#
# Which network a station runs decides every detection it stores, so the rule
# for choosing is written down here and held by installer/test/classifier-*.sh:
#
#   1. A station that already has a config keeps the classifier that config
#      names. The config is pinned per station (write_config never rewrites an
#      existing one), and an upgrade must never swap the model under a running
#      station: its history would split into rows two different networks
#      scored. Only a config whose MODEL_PATH is the V2.4 file this installer
#      manages selects V2.4; every other existing config selects the V3.0 files,
#      because that is what every install before V2.4 became the default
#      fetched, and what a repair of one of those must keep fetching.
#   2. Otherwise an explicit request (--classifier, else BIRDNET_CLASSIFIER).
#   3. Otherwise, if the V3.0 model file is already in the models directory
#      (a station restored from a backup of its data without its config), V3.0:
#      the same "never switch under a history" rule, applied to the evidence
#      that is left.
#   4. Otherwise the default, BirdNET+ V3.0.1 (`DEFAULT_CLASSIFIER`).
# ---------------------------------------------------------------------------

# Where an operator reads how the two classifiers differ and how to move a
# station from one to the other.
CLASSIFIER_GUIDE_URL="https://github.com/${REPO}/blob/main/docs/book/guides/parity.md"

# True when $1 is a classifier id this installer knows.
valid_classifier_id() {
    case "$1" in
        birdnet-v24 | birdnet-v3) return 0 ;;
        *) return 1 ;;
    esac
}

# Make $1 the classifier the rest of the installer works with, by copying its
# file names and its occurrence filter's catalogue id into the unprefixed names
# the install, config and summary code read. Silent: it only sets variables.
select_classifier() {
    case "$1" in
        birdnet-v24)
            CLASSIFIER="${V24_MODEL_ID}"
            CLASSIFIER_NAME="BirdNET V2.4"
            MODEL_FILE="${V24_MODEL_FILE}"
            LABELS_FILE="${V24_LABELS_FILE}"
            FILTER_ID="${V24_RANGE_ID}"
            MODEL_SIZE_HINT="~54 MB"
            # The binary will not install into less than the model's size plus
            # a 512 MiB margin, so the floor is above that, not above 85 MB.
            REQUIRED_FREE_MB=600
            ;;
        birdnet-v3)
            CLASSIFIER="${V3_MODEL_ID}"
            CLASSIFIER_NAME="BirdNET+ V3.0.1"
            MODEL_FILE="${V3_MODEL_FILE}"
            LABELS_FILE="${V3_LABELS_FILE}"
            FILTER_ID="${V3_GEOMODEL_ID}"
            MODEL_SIZE_HINT="~174 MB"
            REQUIRED_FREE_MB=750
            ;;
        *)
            fatal "Unknown classifier '$1'. Choose ${CLASSIFIER_V3} (the default) or ${CLASSIFIER_V24}."
            ;;
    esac
}

# The value of KEY in FILE (default: the station config): the last active
# `KEY=value` line, trimmed and unquoted. Prints nothing when there is none.
config_value() {
    local key="$1" file="${2:-${CONFIG_FILE}}" line
    [ -f "${file}" ] || return 0
    line="$(grep -E "^[[:space:]]*${key}[[:space:]]*=" "${file}" 2>/dev/null | tail -n 1 || true)"
    line="${line#*=}"
    line="${line#"${line%%[![:space:]]*}"}"
    line="${line%"${line##*[![:space:]]}"}"
    case "${line}" in
        \"*\") line="${line#\"}"; line="${line%\"}" ;;
    esac
    printf '%s' "${line}"
}

# Settle CLASSIFIER for this run (see the rules at the top of this file) and
# say what was decided and why. Needs MODEL_DIR and CONFIG_FILE final, so it
# runs after require_root has derived them.
resolve_classifier() {
    local requested="${CLASSIFIER_REQUEST}"
    if [ -n "${requested}" ] && ! valid_classifier_id "${requested}"; then
        fatal "Unknown classifier '${requested}'. Choose ${CLASSIFIER_V3} (the default) or ${CLASSIFIER_V24}."
    fi

    local chosen how kept_model=""
    if [ -f "${CONFIG_FILE}" ]; then
        how="kept"
        kept_model="$(config_value MODEL_PATH)"
        if [ "${kept_model}" = "${MODEL_DIR}/${V24_MODEL_FILE}" ]; then
            chosen="${CLASSIFIER_V24}"
        else
            chosen="${CLASSIFIER_V3}"
        fi
    elif [ -n "${requested}" ]; then
        how="requested"
        chosen="${requested}"
    elif [ -f "${MODEL_DIR}/${V3_MODEL_FILE}" ] || [ -f "${MODEL_DIR}/${V3_LEGACY_MODEL_FILE}" ]; then
        how="v3-files"
        chosen="${CLASSIFIER_V3}"
    elif [ -f "${MODEL_DIR}/${V24_MODEL_FILE}" ]; then
        how="v24-files"
        chosen="${CLASSIFIER_V24}"
    else
        how="default"
        chosen="${DEFAULT_CLASSIFIER}"
    fi
    select_classifier "${chosen}"

    case "${how}" in
        kept)
            if [ "${chosen}" = "${CLASSIFIER_V24}" ] \
                || [ "${kept_model}" = "${MODEL_DIR}/${V3_MODEL_FILE}" ] \
                || [ "${kept_model}" = "${MODEL_DIR}/${V3_LEGACY_MODEL_FILE}" ]; then
                CLASSIFIER_SUMMARY="$(classifier_summary "${chosen}")"
            elif [ -n "${kept_model}" ]; then
                CLASSIFIER_SUMMARY="the model in MODEL_PATH (${kept_model}) — this installer did not change it"
            else
                CLASSIFIER_SUMMARY="none named: ${CONFIG_FILE} has no MODEL_PATH, and this installer did not add one"
            fi
            info "Classifier: ${CLASSIFIER_SUMMARY}."
            info "  (kept from ${CONFIG_FILE} — an existing station's classifier is never changed by an install, update or repair.)"
            if [ -n "${requested}" ] && [ "${requested}" != "${chosen}" ]; then
                warn "--classifier ${requested} was NOT applied: ${CONFIG_FILE} already names this station's model,"
                warn "and changing a running station's classifier splits its detection history between two networks."
                warn "To switch on purpose, install the other classifier's files and edit MODEL_PATH, LABELS_PATH and"
                warn "METADATA_MODEL_PATH in that file — ${CLASSIFIER_GUIDE_URL} has the steps."
            fi
            ;;
        requested)
            CLASSIFIER_SUMMARY="$(classifier_summary "${chosen}")"
            info "Classifier: ${CLASSIFIER_SUMMARY} (--classifier ${chosen})."
            ;;
        v3-files)
            CLASSIFIER_SUMMARY="$(classifier_summary "${chosen}")"
            info "Classifier: ${CLASSIFIER_SUMMARY}."
            info "  The BirdNET+ V3.0 model is already in ${MODEL_DIR} and there is no ${CONFIG_FILE}, so this keeps it:"
            info "  a station restored from a backup must not change networks under its history."
            info "  Pass --classifier ${CLASSIFIER_V24} to use BirdNET V2.4 instead."
            ;;
        v24-files)
            CLASSIFIER_SUMMARY="$(classifier_summary "${chosen}")"
            info "Classifier: ${CLASSIFIER_SUMMARY}."
            info "  The BirdNET V2.4 model is already in ${MODEL_DIR} and there is no ${CONFIG_FILE}, so this keeps it:"
            info "  a station restored from a backup must not change networks under its history."
            info "  Pass --classifier ${CLASSIFIER_V3} to use BirdNET+ V3.0.1 instead."
            ;;
        default)
            CLASSIFIER_SUMMARY="$(classifier_summary "${chosen}")"
            info "Classifier: ${CLASSIFIER_SUMMARY}."
            info "  (the default; pass --classifier ${CLASSIFIER_V24} on a new install for BirdNET-Pi V2.4 parity.)"
            ;;
    esac
}

# The one-line description of a classifier for a station this run is setting up.
classifier_summary() {
    case "$1" in
        birdnet-v24) printf '%s' "BirdNET V2.4 + range filter v2 — the network BirdNET-Pi and birdnet-go run" ;;
        *)           printf '%s' "BirdNET+ V3.0.1 + Geomodel V4.0 (Apache-2.0, 12K species)" ;;
    esac
}

# Until main() knows better the default is selected, so every name the
# download and config code reads is defined whichever path reaches it first.
select_classifier "${DEFAULT_CLASSIFIER}"

# ===== installer/lib/55-model.sh =====
# ---------------------------------------------------------------------------
# Installing the models: the binary does it (MDL-09).
#
# Every model file a station runs — BirdNET+ V3.0.1 and Geomodel V4.0,
# BirdNET V2.4 and its range filter — is installed by
# `birdnet-behavior --install-model <id>`. The binary fetches each file from its
# origins in order (this project's release first, then the publisher's), resumes
# a transfer that dropped, gives up on one that stalls, tries the origins again a
# bounded number of times (BIRDNET_MODEL_RETRY_WAITS), checks the sha256 and the
# size it pins, and renames the file into place only when it matches; a file
# already there is re-hashed rather than trusted for being there, and one an
# earlier version of this script left under the publisher's name is adopted in
# place when it verifies, not downloaded again. This script asks for the files
# and reads the binary's exit status; what they must hash to, and where they
# come from, appears nowhere here.
#
# The same call on every run, install, update and repair alike, so a model that
# a bad card damaged after it was installed is found and replaced by the next
# `install.sh repair`, and a filter whose download failed at install is tried
# again by the next update — the filters used to be fetched once with no retry.
# ---------------------------------------------------------------------------

# Run `birdnet-behavior --install-model ID` into ${MODEL_DIR}. Output is the
# binary's own, shown as it comes: it says what it is installing, how far it
# has got, and why when it refuses. The binary is the installed one, or
# MODEL_BINARY when that is set (the macOS path, whose binary lives elsewhere).
install_model_with_binary() {
    local id="$1" bin="${MODEL_BINARY:-${INSTALL_DIR}/${BINARY_NAME}}"
    shift
    if [ ! -x "${bin}" ]; then
        warn "${bin} is not installed, so ${id} cannot be installed with it."
        return 127
    fi
    # The child gets the model directory and the retry schedule, and nothing
    # else of the installer's own settings: the binary reports every BIRDNET_*
    # variable it does not read, so `BIRDNET_CLASSIFIER=… sudo -E bash
    # install.sh` would open the install with "BIRDNET_CLASSIFIER is not a
    # variable this station reads". `--config /dev/null` is an empty config:
    # there is no config yet on a fresh install, and without one the binary
    # warns that it found none. Any further arguments are the binary's
    # (`--from-file PATH`).
    env -u BIRDNET_CLASSIFIER -u BIRDNET_SKIP_MODEL -u BIRDNET_NONINTERACTIVE \
        -u BIRDNET_BINARY_TARBALL -u BIRDNET_SKIP_GLIBC_CHECK -u BIRDNET_LOCAL_MODEL \
        BIRDNET_MODEL_RETRY_WAITS="${MODEL_RETRY_WAITS}" \
        BIRDNET_MODEL_DIR="${MODEL_DIR}" "${bin}" --config /dev/null --install-model "${id}" "$@"
}

# How many rounds the binary makes of a model's origins under
# MODEL_RETRY_WAITS, for the messages.
model_attempts() {
    local -a waits=()
    read -r -a waits <<<"${MODEL_RETRY_WAITS}"
    echo $(( ${#waits[@]} + 1 ))
}

# Record that the classifier is not installed, and say so now. The install
# carries on; print_summary repeats it last, and the run exits
# EXIT_NO_CLASSIFIER (10-config.sh). $1 is why, as a clause.
classifier_not_installed() {
    CLASSIFIER_MISSING=1
    CLASSIFIER_MISSING_WHY="$1"
    loud_warn "THE CLASSIFIER IS NOT INSTALLED: $1." \
              "The install carries on, so the configuration, the service and the dashboard" \
              "exist — but the station will detect NOTHING until the model is installed." \
              "How to install it is at the end of this run."
}

# Give the service user what the binary wrote into ${MODEL_DIR}: the files and
# their verification records.
own_model_dir() {
    chown -R "${SERVICE_USER}:${SERVICE_USER}" "${MODEL_DIR}" 2>/dev/null || true
}

# The selected classifier, from its origins or from --local-model.
download_classifier() {
    if [ "${BIRDNET_SKIP_MODEL:-0}" = "1" ]; then
        install -d -m 0750 -o "${SERVICE_USER}" -g "${SERVICE_USER}" "${MODEL_DIR}"
        local filter_files="${V24_RANGE_FILE}"
        [ "${FILTER_ID}" = "${V3_GEOMODEL_ID}" ] && filter_files="${GEOMODEL_FILE} and ${GEOMODEL_LABELS_FILE}"
        loud_warn "BIRDNET_SKIP_MODEL=1 — the ML model was NOT installed." \
                  "The service will start but will detect NOTHING until you stage it:" \
                  "  put ${MODEL_FILE} and ${LABELS_FILE} (and ${filter_files} to filter by location)" \
                  "  in ${MODEL_DIR}, then restart the service. They are what" \
                  "  ${BINARY_NAME} --install-model ${CLASSIFIER} and ${FILTER_ID} write."
        return
    fi

    info "Installing the ${CLASSIFIER_NAME} classifier (${MODEL_SIZE_HINT}) + labels with ${BINARY_NAME} --install-model ${CLASSIFIER}…"
    info "  The binary checks each file's sha256 and size before it keeps it, resumes a"
    info "  download that drops, and tries its origins $(model_attempts) time(s) before giving up."
    case "${CLASSIFIER}" in
        "${CLASSIFIER_V24}") info "  BirdNET V2.4 is licensed CC BY-NC-SA 4.0: free to use, but not for commercial purposes." ;;
        *)                   info "  BirdNET+ V3.0.1 is licensed Apache-2.0." ;;
    esac

    install -d -m 0750 -o "${SERVICE_USER}" -g "${SERVICE_USER}" "${MODEL_DIR}"

    if [ -n "${LOCAL_MODEL}" ]; then
        # The binary checks the file against the sha256 AND size it pins — the
        # same check a download passes — and copies it into place only when
        # both match. A file that does not match will not match on a retry.
        info "  From ${LOCAL_MODEL}, checked against the same sha256 and size as a download."
        if ! install_model_with_binary "${CLASSIFIER}" --from-file "${LOCAL_MODEL}"; then
            own_model_dir
            classifier_not_installed "${LOCAL_MODEL} was refused: it is not the ${CLASSIFIER_NAME} model this release pins (the reason is above)"
            return 0
        fi
    elif ! install_model_with_binary "${CLASSIFIER}"; then
        own_model_dir
        warn "${CLASSIFIER_NAME} could not be installed (the reason is above)."
        warn "Common causes: no internet connection, every origin of the model unreachable,"
        warn "less free space in ${MODEL_DIR} than the model plus 512 MiB, or a ${BINARY_NAME}"
        warn "older than this installer (it answers that the model is unknown) — install a current release."
        classifier_not_installed "${CLASSIFIER_NAME} could not be downloaded and verified ($(model_attempts) attempts)"
        return 0
    fi
    own_model_dir
    success "${CLASSIFIER_NAME} model and labels installed and verified in ${MODEL_DIR}"
}

# The occurrence filter that belongs to the selected classifier, and only that
# one: the V2.4 range filter for V2.4, the geomodel for V3.0.
#
# Deliberately NON-FATAL, unlike the classifier. A station without the
# classifier detects nothing and must stop; a station without the filter
# detects everything and merely stops filtering by location, so aborting an
# otherwise good install over an optional 14–30 MB download would be the worse
# failure. It warns, leaves METADATA_MODEL_PATH commented out, and `--doctor`
# reports the filter as off with the command that fixes it.
#
# Sets RANGE_FILTER_INSTALLED=1 or GEOMODEL_INSTALLED=1 once the binary has the
# files in place and verified, which is what 62-config-file.sh keys the
# METADATA_* settings on.
RANGE_FILTER_INSTALLED=0
GEOMODEL_INSTALLED=0

download_occurrence_filter() {
    if [ "${BIRDNET_SKIP_MODEL:-0}" = "1" ]; then
        info "BIRDNET_SKIP_MODEL=1 — skipping the occurrence filter install too."
        return 0
    fi
    local what="the BirdNET V2.4 range filter v2 (~30 MB)"
    [ "${FILTER_ID}" = "${V3_GEOMODEL_ID}" ] && what="the BirdNET+ Geomodel V4.0 (~19 MB) + labels"

    info "Installing ${what} with ${BINARY_NAME} --install-model ${FILTER_ID}…"
    info "  This is the species occurrence filter: it drops birds that do not"
    info "  occur near this station at this time of year (it needs LATITUDE and LONGITUDE)."

    install -d -m 0750 -o "${SERVICE_USER}" -g "${SERVICE_USER}" "${MODEL_DIR}"

    if ! install_model_with_binary "${FILTER_ID}"; then
        own_model_dir
        warn "The occurrence filter could not be installed (the reason is above)."
        warn "The station will run WITHOUT species occurrence filtering: every"
        warn "species the classifier knows stays a candidate wherever it is."
        warn "Re-run this installer to retry (sudo bash install.sh repair), then check with:"
        warn "  birdnet-behavior --doctor"
        return 0
    fi
    own_model_dir
    if [ "${FILTER_ID}" = "${V3_GEOMODEL_ID}" ]; then
        GEOMODEL_INSTALLED=1
    else
        RANGE_FILTER_INSTALLED=1
    fi
    success "Occurrence filter installed and verified in ${MODEL_DIR}"
    # Whether filtering is on depends on the config naming it, which
    # write_config settles and reports.
    return 0
}

# The V3.0 files under the names this installer gave them before the binary
# installed them, as config keys and file names: KEY LEGACY_NAME NEW_NAME.
legacy_model_names() {
    printf '%s %s %s\n' \
        MODEL_PATH "${V3_LEGACY_MODEL_FILE}" "${V3_MODEL_FILE}" \
        LABELS_PATH "${V3_LEGACY_LABELS_FILE}" "${V3_LABELS_FILE}" \
        METADATA_MODEL_PATH "${GEOMODEL_LEGACY_FILE}" "${GEOMODEL_FILE}" \
        METADATA_LABELS_PATH "${GEOMODEL_LEGACY_LABELS_FILE}" "${GEOMODEL_LABELS_FILE}"
}

# Move a kept config off the old V3.0 file names, and then remove the old files.
#
# The binary has, by now, adopted each old file that verified under its new
# name — a hard link, so no second copy and no download — and a config line that
# names the old path exactly is the one this installer wrote, so it is pointed at
# the new name. Only a line whose new file is really there is moved: a station
# whose model could not be installed keeps the path it had. An old file is
# removed only once no active line of the config names it (and only when the
# new one exists), so nothing the station loads disappears under it; a file an
# operator pointed somewhere else is never touched.
move_config_off_legacy_names() {
    [ -f "${CONFIG_FILE}" ] || return 0
    local key old new moved=0 active
    while read -r key old new; do
        [ -e "${MODEL_DIR}/${new}" ] || continue
        if [ "$(config_value "${key}")" = "${MODEL_DIR}/${old}" ]; then
            sed -i "s|^\\([[:space:]]*${key}[[:space:]]*=\\).*\$|\\1${MODEL_DIR}/${new}|" "${CONFIG_FILE}"
            moved=1
        fi
        active="$(grep -E '^[[:space:]]*[A-Z_0-9]+[[:space:]]*=' "${CONFIG_FILE}" || true)"
        if [ -e "${MODEL_DIR}/${old}" ] && ! grep -qF -- "${MODEL_DIR}/${old}" <<<"${active}"; then
            rm -f "${MODEL_DIR}/${old}" "${MODEL_DIR}/${old}.verified"
        fi
    done < <(legacy_model_names)
    if [ "${moved}" = 1 ]; then
        success "Pointed ${CONFIG_FILE} at the model files under the names ${BINARY_NAME} gives them (the same files, verified)."
    fi
}

# ===== installer/lib/60-dirs.sh =====
# ---------------------------------------------------------------------------
# Create data directories and the tmpfs streaming directory
# ---------------------------------------------------------------------------

create_directories() {
    info "Creating data directories…"
    # Directories owned by the service user, not root.
    install -d -m 0750 -o "${SERVICE_USER}" -g "${SERVICE_USER}" \
        "${DATA_DIR}" \
        "${RECS_DIR}" \
        "${IMAGE_CACHE_DIR}" \
        "${MODEL_DIR}" \
        "${DATA_DIR}/backups"
    # The config dir is root's, but the service must be able to write its
    # last-good copy of the configuration beside the file
    # (`birdnet.conf.last-good`, via a `.part` file and a rename). At 0755 it
    # could not, so the rollback every doc promises never had a copy to roll
    # back to, and one bad edit ran the station web-only. Group-writable for the
    # service, with the sticky bit so the service can create and replace only
    # files it owns — never the root-owned birdnet.conf itself.
    install -d -m 1770 -o root -g "${SERVICE_USER}" "${CONFIG_DIR}"
    success "Directories created under ${DATA_DIR}"
}

setup_tmpfs_streaming() {
    info "Setting up tmpfs for audio streaming (SD card wear protection)…"
    # Use /tmp/birdnet-stream for raw audio capture. On most Pi distros /tmp is
    # already a tmpfs; this ensures the streaming directory exists after reboot.
    #
    # NOTE: under systemd the service runs with PrivateTmp=yes, so it gets its
    # OWN /tmp and recreates /tmp/birdnet-stream there on every start (see the
    # ExecStartPre= in install_service). This host-side directory is what a
    # manual `birdnet-behavior --watch-dir /tmp/birdnet-stream` run (outside
    # systemd) uses, and is harmless under the service.
    install -d -m 0750 -o "${SERVICE_USER}" -g "${SERVICE_USER}" "${STREAM_DIR}"

    # If /tmp is NOT already tmpfs, create a dedicated mount.
    if findmnt -t tmpfs /tmp &>/dev/null; then
        success "/tmp is already tmpfs — ${STREAM_DIR} is RAM-backed"
    elif has_systemd; then
        local MOUNT_UNIT="/etc/systemd/system/tmp-birdnet\\x2dstream.mount"
        # 256M leaves headroom over the daemon's rolling raw-segment buffer
        # (STREAM_RETENTION_SECS, ~57 MB/source by default) so a manual, non-
        # systemd run on a non-tmpfs /tmp doesn't hit spurious write failures.
        # tmpfs `size=` is a ceiling, not a reservation — RAM is used only for
        # bytes actually written, which the daemon keeps drained. (Under the
        # systemd service PrivateTmp=yes gives its own /tmp, so this host mount
        # applies to manual runs only.)
        cat > "${MOUNT_UNIT}" <<MEOF
[Unit]
Description=tmpfs for BirdNet-Behavior audio streaming
Before=birdnet-behavior.service

[Mount]
What=tmpfs
Where=${STREAM_DIR}
Type=tmpfs
Options=size=256M,mode=0750,uid=$(id -u "${SERVICE_USER}"),gid=$(id -g "${SERVICE_USER}")

[Install]
WantedBy=multi-user.target
MEOF
        systemctl daemon-reload
        systemctl enable --now "tmp-birdnet\\x2dstream.mount" 2>/dev/null || true
        success "tmpfs mount unit installed for ${STREAM_DIR}"
    else
        # No systemd to manage a tmpfs mount; the plain directory created above
        # is enough for a manual / container run (it just isn't RAM-backed).
        success "Streaming directory ${STREAM_DIR} ready (no systemd tmpfs mount)."
    fi
}

# ===== installer/lib/62-config-file.sh =====
# ---------------------------------------------------------------------------
# Write the default configuration file
# ---------------------------------------------------------------------------

# The geomodel, downloaded on an update or a repair, is used only once the
# config names it — and write_config keeps an existing config. A station
# installed before the geomodel shipped was told "occurrence filtering is ON"
# and ran without it. Fill the settings in where that is certainly wanted:
#   * no METADATA_MODEL_PATH line at all — a config from before the geomodel;
#   * the template's own empty placeholders, written when a fresh install's
#     download failed.
# A line commented out with a path in it is the operator's choice; say so and
# leave it.
enable_geomodel_in_kept_config() {
    [ "${GEOMODEL_INSTALLED:-0}" = "1" ] || return 0
    # The geomodel belongs to the V3.0 classifier. A config that names the V2.4
    # file this installer manages is paired with the range filter instead
    # (enable_range_filter_in_kept_config); writing the geomodel into it would
    # hand one network the other's occurrence filter. Nothing in the install
    # flow gets here with both, so this is the file-level backstop for the
    # invariant rather than a path anyone takes.
    if [ "$(config_value MODEL_PATH "${CONFIG_FILE}")" = "${MODEL_DIR}/${V24_MODEL_FILE}" ]; then
        warn "${CONFIG_FILE} runs BirdNET V2.4, whose occurrence filter is the range filter, not the geomodel — leaving METADATA_* alone."
        return 0
    fi
    local model_line="METADATA_MODEL_PATH=${MODEL_DIR}/${GEOMODEL_FILE}"
    local labels_line="METADATA_LABELS_PATH=${MODEL_DIR}/${GEOMODEL_LABELS_FILE}"
    if ! grep -q 'METADATA_MODEL_PATH' "${CONFIG_FILE}"; then
        printf '\n# --- Species occurrence filtering (added by install.sh) ---\n%s\n%s\n' \
            "${model_line}" "${labels_line}" >>"${CONFIG_FILE}"
        success "Species occurrence filtering is ON: added the geomodel to ${CONFIG_FILE}."
        # A config with no METADATA line was written before the geomodel
        # shipped, so the binary kept as .prev predates it too. 0.15.0 loads
        # this 12K-output geomodel but pairs its outputs with the 11K
        # classifier by position, and with coordinates set it filtered a
        # magpie recording down to no detections. The plain `mv` rollback
        # brought back a station that ran and recorded nothing; this one also
        # takes back the three lines just added (the blank line before the
        # marker stays). Printed after the binary's own rollback line, so it is
        # the last one shown.
        local prev="${INSTALL_DIR}/${BINARY_NAME}.prev"
        if [ -f "${prev}" ]; then
            info "The previous binary predates the geomodel, so roll back with: sudo sed -i '/^# --- Species occurrence filtering (added by install\\.sh) ---\$/,+2d' ${CONFIG_FILE} && sudo mv ${prev} ${INSTALL_DIR}/${BINARY_NAME} && sudo systemctl restart ${SERVICE_NAME}"
        fi
    elif grep -qE '^# METADATA_MODEL_PATH=$' "${CONFIG_FILE}"; then
        sed -i -e "s|^# METADATA_MODEL_PATH=\$|${model_line}|" \
            -e "s|^# METADATA_LABELS_PATH=\$|${labels_line}|" "${CONFIG_FILE}"
        success "Species occurrence filtering is ON: filled in the geomodel settings in ${CONFIG_FILE}."
    elif grep -qE '^[[:space:]]*METADATA_MODEL_PATH=' "${CONFIG_FILE}"; then
        success "Species occurrence filtering is configured in ${CONFIG_FILE}."
    else
        warn "The geomodel is installed, but METADATA_MODEL_PATH is commented out in"
        warn "${CONFIG_FILE}, so species occurrence filtering stays OFF. Uncomment it to use it."
    fi
}

# The V2.4 twin of the function above, for a config that names the V2.4 file.
# Narrower on purpose: it fills in the template's own empty placeholders (the
# state a fresh install's failed range-filter download leaves behind) and
# nothing else. A config with no METADATA_MODEL_PATH line at all was written by
# hand — the installer has never written one without — and switching occurrence
# filtering on in it is the operator's decision, not an update's. The V3.0
# geomodel retrofit adds one because it was introduced as on-by-default in the
# same release; there is no such release to honour here.
enable_range_filter_in_kept_config() {
    [ "${RANGE_FILTER_INSTALLED:-0}" = "1" ] || return 0
    # Only the V2.4 file pairs with the V2.4 range filter. This guard is the
    # other half of the one above: a V3.0 (or any other) config is never given
    # a filter that is indexed like a different network's labels.
    if [ "$(config_value MODEL_PATH "${CONFIG_FILE}")" != "${MODEL_DIR}/${V24_MODEL_FILE}" ]; then
        warn "${CONFIG_FILE} does not run BirdNET V2.4, so the V2.4 range filter was not written into it."
        return 0
    fi
    local model_line="METADATA_MODEL_PATH=${MODEL_DIR}/${V24_RANGE_FILE}"
    if grep -qE '^# METADATA_MODEL_PATH=$' "${CONFIG_FILE}"; then
        sed -i -e "s|^# METADATA_MODEL_PATH=\$|${model_line}|" "${CONFIG_FILE}"
        success "Species occurrence filtering is ON: filled in the range filter in ${CONFIG_FILE}."
    elif grep -qE '^[[:space:]]*METADATA_MODEL_PATH=' "${CONFIG_FILE}"; then
        success "Species occurrence filtering is configured in ${CONFIG_FILE}."
    else
        warn "The range filter is installed, but ${CONFIG_FILE} does not name it, so species"
        warn "occurrence filtering stays OFF. Add this line (and LATITUDE/LONGITUDE) to use it:"
        warn "  ${model_line}"
    fi
}

write_config() {
    # Never through a link: chmod follows one, `sed -i` replaces it with a copy
    # and `>>` appends to the file behind it, which on BirdNET-Pi is BirdNET-Pi's
    # own settings (OOB-03). main refuses such a host first; this is the
    # backstop for any path that reaches here without it.
    if [ -L "${CONFIG_FILE}" ]; then
        fatal "${CONFIG_FILE} is a link (to $(readlink "${CONFIG_FILE}" 2>/dev/null || echo '?')); the installer does not write through links. Move it aside and run the installer again."
    fi
    if [ -f "${CONFIG_FILE}" ]; then
        warn "Config file already exists at ${CONFIG_FILE} — skipping."
        move_config_off_legacy_names
        enable_geomodel_in_kept_config
        enable_range_filter_in_kept_config
        # Upgrade from a version that left the config world-readable: tighten it
        # without touching the user's settings.
        chown "root:${SERVICE_USER}" "${CONFIG_FILE}" 2>/dev/null || true
        chmod 0640 "${CONFIG_FILE}"
        return
    fi

    # Bake interactive / auto-detected answers in; otherwise keep the commented
    # examples. Heredoc expansion is single-pass, so a value containing $ or
    # backticks (e.g. an RTSP URL with credentials) is written literally.
    local alsa_line="# ALSA_CARD=plughw:1,0"
    local rtsp_line="# RTSP_URL=rtsp://camera.local:554/stream"
    local lat_line="# LATITUDE=51.5074"
    local lon_line="# LONGITUDE=-0.1278"
    [ -n "${ALSA_CARD_VALUE}" ] && alsa_line="ALSA_CARD=${ALSA_CARD_VALUE}"
    [ -n "${RTSP_URL_VALUE}" ]  && rtsp_line="RTSP_URL=${RTSP_URL_VALUE}"
    [ -n "${LATITUDE_VALUE}" ]  && lat_line="LATITUDE=${LATITUDE_VALUE}"
    [ -n "${LONGITUDE_VALUE}" ] && lon_line="LONGITUDE=${LONGITUDE_VALUE}"
    local caddy_user_line="# CADDY_USER=admin"
    local caddy_pwd_line="# CADDY_PWD=change-me-to-a-strong-password"
    [ -n "${CADDY_USER_VALUE}" ] && caddy_user_line="CADDY_USER=${CADDY_USER_VALUE}"
    [ -n "${CADDY_PWD_VALUE}" ]  && caddy_pwd_line="CADDY_PWD=${CADDY_PWD_VALUE}"
    # Persist the bind address so `install.sh repair`/`update` keep it (the
    # installer reads BIRDNET_LISTEN back from here on re-run).
    local listen_line="BIRDNET_LISTEN=${LISTEN_ADDR}"
    # The geomodel is optional and its download is non-fatal, so the two
    # settings are only written live when both files actually landed. Writing
    # them unconditionally would point a fresh station at paths that do not
    # exist, and `--doctor` would then report FAIL on an install that had merely
    # declined an optional download.
    #
    # Which filter belongs to the station is decided by its classifier, never by
    # what happens to be on disk: V2.4 gets the range filter (and no labels
    # line — it is indexed like the V2.4 labels), everything else the geomodel
    # and its labels. The two are not interchangeable (see 10-config.sh).
    local geo_model_line="# METADATA_MODEL_PATH="
    local geo_labels_line="# METADATA_LABELS_PATH="
    local filter_lines occurrence_prose detection_prose sf_thresh_line
    if [ "${CLASSIFIER:-}" = "${CLASSIFIER_V24}" ]; then
        if [ "${RANGE_FILTER_INSTALLED:-0}" = "1" ]; then
            geo_model_line="METADATA_MODEL_PATH=${MODEL_DIR}/${V24_RANGE_FILE}"
        fi
        filter_lines="${geo_model_line}"
        sf_thresh_line="# SF_THRESH=0.03           # occurrence threshold; no effect while the filter is off"
        occurrence_prose=$'# Drops species that do not occur near this station at this time of year. Needs
# both of the following; the installer fetches the second for you, and the
# setting below is live when it succeeded, commented out when it did not.
#   1. station coordinates (set above, or on the dashboard)
#   2. METADATA_MODEL_PATH   — the BirdNET V2.4 range filter v2 (ONNX)
# The range filter is indexed like the V2.4 labels, so it needs no
# METADATA_LABELS_PATH of its own; and it means nothing to any other network,
# so do not point another classifier at it, or this one at the V3.0 geomodel.
# Run `birdnet-behavior --doctor` to see which of the two is missing.'
        detection_prose=$'# BirdNET-Pi\'s defaults, which BirdNET V2.4 shares with it and which mean here what
# they mean there. They are shown commented because they are what you get when
# you set nothing.
# CONFIDENCE=0.70          # 0.0–1.0 (detections below this are discarded).
#                          # The setup wizard asks for this on first login; note
#                          # that unlike SF_THRESH, 0 does not mean "disabled" —
#                          # it records every window as a detection.
# SENSITIVITY=1.25         # 0.5–1.5; the same number, with the same meaning, as BirdNET-Pi\'s
# OVERLAP=0.0              # seconds of overlap between analysis windows (0.0 = none)
# PRIVACY_RANK=10          # BirdNET-Pi\'s human-sound rule: drop a window (and its neighbours) when a human sound ranks in the model\'s top 10 classes; 0 = off
# DATABASE_LANG=en'
    else
        if [ "${GEOMODEL_INSTALLED:-0}" = "1" ]; then
            geo_model_line="METADATA_MODEL_PATH=${MODEL_DIR}/${GEOMODEL_FILE}"
            geo_labels_line="METADATA_LABELS_PATH=${MODEL_DIR}/${GEOMODEL_LABELS_FILE}"
        fi
        filter_lines="${geo_model_line}"$'\n'"${geo_labels_line}"
        sf_thresh_line="# SF_THRESH=0.10           # occurrence threshold (default 0.10 for Geomodel V4.0); no effect while the filter is off"
        occurrence_prose=$'# Drops species that do not occur near this station at this time of year. Needs
# all three of the following; the installer fetches the last two for you, and
# the two settings below are live when it succeeded, commented out when it did
# not.
#   1. station coordinates (set above, or on the dashboard)
#   2. METADATA_MODEL_PATH   — the BirdNET+ Geomodel V4.0 (ONNX)
#   3. METADATA_LABELS_PATH  — that model\'s own label file
# The geomodel scores a different species list from the classifier (17 612
# against 11 725), joined deterministically by birdnet_id via its label file;
# omit METADATA_LABELS_PATH only for a metadata model indexed identically to
# the classifier, which the station verifies at startup.
# Run `birdnet-behavior --doctor` to see which of the three is missing.'
        detection_prose=$'# BirdNET+ V3.0.1 defaults, shown commented because they are what you get when
# you set nothing.
# CONFIDENCE=0.50          # 0.0–1.0, default 0.50 for V3.0.1 (detections below this are discarded).
#                          # The setup wizard asks for this on first login; note
#                          # that unlike SF_THRESH, 0 does not mean "disabled" —
#                          # it records every window as a detection.
# SENSITIVITY=1.0          # 0.5–1.5, default 1.0 for V3.0.1 (1.0 = calibrated scores untouched; >1.0 more detections)
# OVERLAP=0.0              # seconds of overlap between analysis windows
# PRIVACY_THRESHOLD=0.04   # calibrated human-sound probability cutoff for V3.0.1 (replaces V2.4\'s top-10 rank rule; 0.0 = off)
# PRIVACY_RANK=0           # top-N rank rule (off by default on V3.0.1; 10 on V2.4)
# DATABASE_LANG=en'
    fi

    info "Writing default config to ${CONFIG_FILE}…"
    cat > "${CONFIG_FILE}" <<EOF
# BirdNet-Behavior configuration
# Generated by install.sh on $(date -u +"%Y-%m-%d %H:%M UTC")
#
# To change a setting safely, edit a copy and apply it — the copy is
# validated first, the previous file is kept as a backup, and the service is
# restarted:
#   sudo cp ${CONFIG_FILE} /tmp/birdnet.conf && sudo nano /tmp/birdnet.conf
#   sudo ${INSTALL_DIR}/${BINARY_NAME} --apply-config /tmp/birdnet.conf
# Editing this file in place and restarting also works; a file with errors
# is then run around, not on: the station starts on the last configuration a
# start succeeded on (${CONFIG_FILE}.last-good) and says so at /station.

# --- Paths ---
DB_PATH=${DB_PATH}
RECS_DIR=${RECS_DIR}
IMAGE_CACHE_DIR=${IMAGE_CACHE_DIR}

# --- Model (${CLASSIFIER_NAME:-the classifier}, downloaded automatically by installer) ---
MODEL_PATH=${MODEL_DIR}/${MODEL_FILE}
LABELS_PATH=${MODEL_DIR}/${LABELS_FILE}

# --- Audio source ---
# Use one of: ALSA microphone, RTSP stream, or an existing recordings directory.
${alsa_line}
${rtsp_line}
# Multiple RTSP cameras: comma-separated. Each becomes its own capture stream
# (filenames/metrics prefixed RTSP_1, RTSP_2, …). Overrides RTSP_URL when set.
# RTSP_URLS=rtsp://cam1:554/stream,rtsp://cam2:554/stream

# --- Location (used for species frequency filtering and BirdWeather) ---
${lat_line}
${lon_line}
# RECORDING_SCHEDULE=all-day   # all-day | solar | fixed:HH:MM-HH:MM
#                              # solar records sunrise-to-sunset and needs the
#                              # coordinates above. Fixed hours are in the
#                              # station's local time. Also settable in the web UI
#                              # under Settings -> Capture -> Location & Recording Schedule.

# --- Detection ---
${detection_prose}

# EXTRACTION_LENGTH=6      # seconds of audio saved around each detection
# RARE_SPECIES_THRESHOLD   # set on /admin/settings (days since last heard)

# --- Logging ---
# LOG_LEVEL=info           # trace|debug|info|warn|error|off (RUST_LOG wins)
# LOG_MODULES=             # per subsystem, e.g. audio=debug,web=warn
#                          # names: audio detection web db integrations analytics

# --- Species occurrence filtering ---
${occurrence_prose}
${filter_lines}
${sf_thresh_line}

# --- Disk management ---
# MAX_FILES_SPECIES=0      # 0 = keep all recordings per species; set e.g. 100 to cap
# DISK_PURGE_THRESHOLD=95
# Raw capture segments land in the RAM-backed stream dir (--watch-dir, default
# /tmp/birdnet-stream) and are drained once the detector has processed them, so
# the tmpfs cannot fill. Tune the rolling buffer if needed:
# STREAM_RETENTION_SECS=600  # delete processed raw segments older than this (0 = off)
# STREAM_MAX_MB=512          # hard cap on the stream dir; oldest segments drop first (0 = off)

# --- Notifications (Apprise) ---
# APPRISE_URL=http://localhost:8000

# --- BirdWeather ---
# BIRDWEATHER_TOKEN=your-token-here

# --- Site name shown in web UI ---
# SITENAME=My Bird Station

# --- Web dashboard bind address ---
# Default 0.0.0.0:8502 = reachable from other devices on your LAN. Viewing the
# dashboard is open; the /admin panel (settings, software update) is gated by
# CADDY_PWD below. To restrict the WHOLE dashboard to this device, set
# 127.0.0.1:8502, then apply it with:  sudo bash install.sh repair
${listen_line}

# --- Admin authentication (CADDY_PWD) ---
# The /admin panel can change settings, trigger backups, and update the
# software, so it requires a sign-in through the dashboard's login form.
# A fresh install sets a strong CADDY_PWD automatically; change it here any
# time, then apply it with:  sudo bash install.sh repair
#
# Sign in with the username "admin" — that is the account the dashboard seeds,
# and it is the only one that exists until you create more in the admin panel.
# CADDY_USER below does NOT rename it: the login form reads CADDY_USER from the
# process environment only, and this unit sets no EnvironmentFile, so on a
# bare-metal install it has no effect. It is honoured under Docker, where the
# environment does reach the process.
#
# Clearing CADDY_PWD leaves /admin OPEN to anyone who can reach the dashboard.
${caddy_user_line}
${caddy_pwd_line}
EOF
    # The config can hold secrets (CADDY_PWD, BIRDWEATHER_TOKEN), so keep it
    # readable by the service's group but never world-readable. Root owns it so
    # the non-root service can read but not rewrite its own config.
    chown "root:${SERVICE_USER}" "${CONFIG_FILE}"
    chmod 0640 "${CONFIG_FILE}"
    success "Default config written — edit ${CONFIG_FILE} to configure your station."
    # A station restored from a backup of its data may hold the V3.0 files under
    # the names an earlier installer gave them; the binary adopted them, and
    # nothing names the old ones now.
    move_config_off_legacy_names
    if [ "${GEOMODEL_INSTALLED:-0}" = "1" ]; then
        success "Species occurrence filtering is ON (threshold SF_THRESH, default 0.10)."
    elif [ "${RANGE_FILTER_INSTALLED:-0}" = "1" ]; then
        success "Species occurrence filtering is ON (threshold SF_THRESH, default 0.03)."
    fi
}

# ===== installer/lib/65-service.sh =====
# ---------------------------------------------------------------------------
# Install the systemd service unit
# ---------------------------------------------------------------------------

# Decide the dashboard bind address, PRESERVING it across re-runs so a repair or
# update never silently re-hides a LAN-exposed dashboard back on localhost.
# Precedence (highest first):
#   1. BIRDNET_LISTEN in the environment (explicit override; already in LISTEN_ADDR)
#   2. BIRDNET_LISTEN= in the config file (the operator-editable source of truth)
#   3. --listen in an existing service unit (carry the previous choice forward)
#   4. the interactive prompt / default already in LISTEN_ADDR (fresh installs)
resolve_listen_addr() {
    [ -n "${BIRDNET_LISTEN:-}" ] && return 0

    # The `|| true` keeps a no-match grep (exit 1) from tripping `set -o pipefail`
    # + `set -e` and aborting the whole installer — the common case is a config
    # with no uncommented BIRDNET_LISTEN.
    local from_cfg=""
    if [ -f "${CONFIG_FILE}" ]; then
        from_cfg="$(grep -E '^[[:space:]]*BIRDNET_LISTEN[[:space:]]*=' "${CONFIG_FILE}" 2>/dev/null \
            | tail -1 | cut -d= -f2- | tr -d '[:space:]' || true)"
    fi
    if [ -n "${from_cfg}" ]; then
        LISTEN_ADDR="${from_cfg}"
        info "Dashboard bind address from config: ${LISTEN_ADDR}"
        return 0
    fi

    if [ -f "${SERVICE_FILE}" ]; then
        local from_unit
        from_unit="$(grep -oE -- '--listen [^ ]+' "${SERVICE_FILE}" 2>/dev/null \
            | awk 'NR==1 {print $2}' || true)"
        if [ -n "${from_unit}" ] && [ "${from_unit}" != "${LISTEN_ADDR}" ]; then
            LISTEN_ADDR="${from_unit}"
            info "Preserving dashboard bind address from the existing unit: ${LISTEN_ADDR}"
        fi
    fi
}

install_service() {
    info "Installing systemd service…"

    # The one unit edit the unit's own comment invites: --analytics-db "" to run
    # without analytics. This function rewrites the unit on every update, so
    # the choice has to be read back from the unit it replaces, or the next
    # update turns analytics on again. Any other path is not carried: a custom
    # location belongs in a drop-in (`systemctl edit`), which updates keep.
    local analytics_arg="${DATA_DIR}/analytics.db"
    if [ -f "${SERVICE_FILE}" ] &&
        grep -qE -e '^ExecStart=.*--analytics-db (""|'"''"')( |$)' "${SERVICE_FILE}"; then
        analytics_arg='""'
        info "Keeping analytics off (--analytics-db \"\" in the existing unit)."
    fi

    cat > "${SERVICE_FILE}" <<EOF
[Unit]
Description=BirdNet-Behavior bird detection and analytics
Documentation=https://github.com/${REPO}
# Wait for the network stack AND sound subsystem before launching. The
# detection daemon needs both; running before them just causes an
# avoidable restart loop on slow-booting hardware (USB enumeration on Pi).
After=network-online.target sound.target time-sync.target
Wants=network-online.target
# Wait for the filesystem holding the database, recordings, and model. A no-op
# when the data dir is on the root filesystem (the usual case); load-bearing
# when it is an external USB disk, where systemd would otherwise start the
# service against an empty mount point and the doctor preflight below would
# fail on an unwritable recordings directory.
RequiresMountsFor=${DATA_DIR}
# No permanent give-up. This used to be StartLimitBurst=5 /
# StartLimitIntervalSec=300, which marks the unit failed after five restarts in
# five minutes and then stops trying — "for operator review (visible in the web
# UI's health page once the service comes back)", which is circular: the web UI
# *is* this service. An unattended box in a field would stay down until someone
# walked to it.
#
# Five restarts at RestartSec=10 is under a minute, so any cause that clears in
# a minute or two hit it: an external data disk that mounts late, a port still
# held by the previous process, a card that needs a second read. All recover on
# their own; none of them recovered from a unit systemd had given up on.
#
# So the rate limit is off and the tight-loop concern — which was real — is
# handled by backing off instead: 10 s, then longer, up to 5 minutes between
# attempts. A permanently broken install retries quietly every five minutes
# forever (the journal rate limits below cap the noise) and comes back by
# itself the moment its cause is fixed.
StartLimitIntervalSec=0

[Service]
# Type=notify pairs with sd_notify in src/sd_notify.rs:
#   - READY=1 when the web server has bound its socket
#   - WATCHDOG=1 periodic pings keep the watchdog happy
#   - STOPPING=1 on graceful shutdown
Type=notify
NotifyAccess=main
User=${SERVICE_USER}

# Serve the bundled operator manual (mdBook) at /help/*. install.sh installs it
# from the release tarball to ${HELP_DIR}; harmless if absent on older releases —
# the ServeDir simply returns 404 for /help, exactly as before.
Environment=BNB_HELP_DIR=${HELP_DIR}

# Recreate the ephemeral stream/watch dir before anything else runs. With
# PrivateTmp=yes (below) the service gets a FRESH, EMPTY /tmp on every start,
# so /tmp/birdnet-stream never survives a restart — create it here so the
# file-watcher has somewhere to attach and the doctor preflight sees a
# writable recordings dir. The binary also creates it at startup; doing it
# here keeps older binaries working too.
#
# IMPORTANT: ${STREAM_DIR} must NOT appear in ReadWritePaths= below. PrivateTmp
# mounts a new tmpfs over /tmp, and bind-mounting a path *beneath* that new
# mount fails namespace setup with "${STREAM_DIR}: No such file or directory"
# (which is exactly the start failure this avoids). The private /tmp is already
# writable, so the watch dir does not need to be in ReadWritePaths.
ExecStartPre=/bin/mkdir -p ${STREAM_DIR}

# Preflight: run the doctor before starting the main service, so its full
# report is in the journal for every start. --doctor-gate exits 2 only for a
# failure the station cannot run past (an unreadable config, an invalid listen
# address, an unwritable database directory, an unusable HTTPS setup); every
# other failure is reported and the service starts, running without what it
# names, with the same report at /admin/doctor. Exit 0 and 1 are accepted.
#
# A binary older than 0.17.0 has no --doctor-gate, and rejects it with exit 2.
# The update keeps the previous binary as ${BINARY_NAME}.prev and tells the
# operator to roll back by moving it into place, which leaves this unit in
# front of a binary that refuses its preflight: the station never started
# again. So the gate is asked for only when the binary accepts it (--doctor-gate
# --help exits 0; an older binary rejects the flag with 2), and the plain
# doctor runs otherwise, as it did before 0.17.0.
ExecStartPre=/bin/sh -c 'if ${INSTALL_DIR}/${BINARY_NAME} --doctor-gate --help >/dev/null 2>&1; then ${INSTALL_DIR}/${BINARY_NAME} --doctor-gate --config ${CONFIG_FILE}; else ${INSTALL_DIR}/${BINARY_NAME} --doctor --config ${CONFIG_FILE}; fi || [ \$? -le 1 ]'
# DuckDB behavioral analytics is compiled into every release binary and enabled
# here by default (the database is created on first run). To run without it
# (e.g. on a very low-RAM board), change the flag below to --analytics-db "":
# an update keeps that choice. Removing the flag does not turn analytics off, it
# falls back to <database>.duckdb. Any other change to this line is replaced by
# the next update; make it with \`sudo systemctl edit birdnet-behavior\` instead.
ExecStart=${INSTALL_DIR}/${BINARY_NAME} --config ${CONFIG_FILE} --listen ${LISTEN_ADDR} --watch-dir ${STREAM_DIR} --image-cache-dir ${IMAGE_CACHE_DIR} --analytics-db ${analytics_arg}
# \`systemctl reload birdnet-behavior\` re-reads LOG_LEVEL / LOG_MODULES from
# the config and applies them without a restart (the SIGHUP handler in main.rs).
ExecReload=/bin/kill -HUP \$MAINPID

# Restart policy. panic=abort means panics show up as SIGABRT exits;
# Restart=always covers panics, OOM kills, and any non-zero exit.
Restart=always
RestartSec=10
# Exponential backoff between 10 s and 5 minutes (systemd >= 254; older
# versions log "Unknown key name" and fall back to a constant RestartSec=10,
# which is the previous behaviour, so this is safe to ship everywhere).
RestartSteps=10
RestartMaxDelaySec=300
# Generous startup budget so a first-run model download / DB migration
# doesn't trip the watchdog while it is still legitimately working.
TimeoutStartSec=900
# Allow graceful shutdown to drain WAL and finish outstanding HTTP
# requests; SIGTERM is the friendly signal, SIGKILL is the fallback.
TimeoutStopSec=30
KillSignal=SIGTERM
KillMode=mixed
SendSIGKILL=yes

# Watchdog: src/sd_notify.rs pings every WatchdogSec/2.
# 120 s window is plenty: a healthy daemon pings every ~60 s.
WatchdogSec=120

# Resource ceilings — cap a runaway process without starving the workload.
# The bundled DuckDB analytics engine is on by default and its queries can be
# memory-hungry under load. The FP32 model is NOT mmap'd: ONNX Runtime loads
# its weights into anonymous memory, measured with BirdNET+ V3.0.1 (the default
# classifier) at ~575 MB idle and ~650 MB while analysing with analytics on, so
# 1 GiB is headroom, not slack. (BirdNET V2.4 is a smaller ~54 MB model; the
# ceiling stays sized for V3.0.1.) On a
# multi-GB Pi this is the binding limit; on a 512 MB board physical RAM + zram
# bind first, so raising the cgroup ceiling here is harmless there.
MemoryHigh=768M
MemoryMax=1G
TasksMax=512
LimitNOFILE=65536
LimitNPROC=256
# Recover gracefully under memory pressure.
OOMScoreAdjust=200
OOMPolicy=stop

# ── Filesystem isolation ─────────────────────────────────────────────────
# Read-only access to the rest of the filesystem; explicit write paths.
# ${STREAM_DIR} is intentionally absent — it lives in the PrivateTmp /tmp
# (see ExecStartPre= above); listing it here would break namespace setup.
ProtectSystem=strict
ProtectHome=read-only
ReadWritePaths=${DATA_DIR} ${CONFIG_DIR}
PrivateTmp=yes
ProtectKernelLogs=yes
ProtectKernelModules=yes
ProtectKernelTunables=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
ProtectProc=invisible
# Deliberately NOT ProcSubset=pid. The Station Health "Vitals" read the
# system-wide /proc files — /proc/stat and /proc/cpuinfo (CPU %, core count)
# and /proc/meminfo (memory), via the sysinfo crate, plus /proc/uptime.
# ProcSubset=pid hides exactly those non-process files, which made the
# dashboard report 0 CPU cores and 0 B memory while temperature/disk (read
# from /sys and statvfs) still worked. Leave /proc at the default (all);
# ProtectProc=invisible above still hides other users' processes.
# Block-listed kernel surfaces; we don't need them.
RestrictSUIDSGID=yes
RestrictRealtime=yes
RestrictNamespaces=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
NoNewPrivileges=yes
# Drop every capability from the bounding set — a non-root network + audio
# service needs none, and with NoNewPrivileges it can never regain them.
CapabilityBoundingSet=
# Files the service creates (database, recordings) are group-readable at most,
# never world-readable.
UMask=0027
# Restrict sockets to what a web service + journald + local-IP lookup require.
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK
SystemCallArchitectures=native
# Permit only POSIX, file I/O, networking, and signals — explicitly
# excludes things like raw_io / module_load / ptrace / mount / reboot.
SystemCallFilter=@system-service
SystemCallFilter=~@privileged @resources @mount @debug @cpu-emulation @obsolete @reboot @swap @raw-io @clock @module
# …except sched_setaffinity, from @resources. ONNX Runtime pins its pool
# threads with it whenever a session is built without a thread count, and the
# kernel answers a denied call by killing the process (SIGSYS). The geomodel
# session in every binary up to 0.17.0 was built that way, so with the geomodel
# configured — 0.17.0's installer configures it — those binaries die at start,
# including the .prev an update keeps for rolling back. Measured under this
# filter: 0.15.0 and 0.17.0 both killed by signal 31 without this line, both
# running with it. It lets the service place only its own threads on CPUs.
# A later allow line re-adds a call to the set the line above removed it from.
SystemCallFilter=sched_setaffinity

# Audio access — must keep these capability sets / device mounts.
#
# DeviceAllow= resolves a path to a *device node*. /dev/snd is a DIRECTORY, so
# "DeviceAllow=/dev/snd rw" matches nothing: with DevicePolicy=closed every ALSA
# node (/dev/snd/pcmC1D0c, controlC1, …) stayed denied, and microphone capture
# could never work on a bare-metal install. arecord still exec'd successfully —
# so the daemon logged "started microphone capture" — and only then failed the
# PCM open with "audio open error: No such file or directory", which the
# supervisor saw as a stalled source and restarted forever.
#
# char-alsa is systemd's documented subsystem form and is what actually grants
# the nodes. Verified on a Raspberry Pi 4 (Pi OS Trixie, USB mic on card 1) with
# an A/B under systemd-run: "/dev/snd rw" fails to open the device, "char-alsa
# rw" records normally. RTSP stations were unaffected — ffmpeg never touches
# /dev/snd — which is why this survived from v0.6.0 to v0.11.0 unnoticed.
SupplementaryGroups=audio
DeviceAllow=char-alsa rw
DevicePolicy=closed

# ── Logging ──────────────────────────────────────────────────────────────
StandardOutput=journal
StandardError=journal
SyslogIdentifier=birdnet-behavior
# Cap journal volume so a chatty failure mode can't exhaust the disk on
# a Pi with a small SD card.
LogRateLimitIntervalSec=30
LogRateLimitBurst=1000

[Install]
WantedBy=multi-user.target
EOF

    # ── journald: persistent and bounded (OB-15, PS-19, OP-5) ─────────────
    #
    # On a default Raspberry Pi OS there is no /var/log/journal, so the journal
    # is volatile: about a month on a 2 GB Pi and nothing across a reboot. Every
    # watchdog bounce, power cut and update erased the evidence of what caused
    # it — the one time the journal is needed is the one time it is gone. This
    # is host-wide by nature (journald has one configuration), which is the
    # right trade for a dedicated station and is undone by `uninstall`.
    # SystemMaxUse bounds it: the station's own INFO volume is ~150 MB/year
    # after the per-file lines were demoted, so 200 MB holds more than a year.
    if [ -n "${JOURNALD_DROPIN:-}" ]; then
        mkdir -p "$(dirname "${JOURNALD_DROPIN}")"
        cat > "${JOURNALD_DROPIN}" <<'JOURNALD'
# Installed by BirdNet-Behavior (install.sh); removed by `install.sh uninstall`.
# Keep the journal across reboots, and bound what it may take of the card.
[Journal]
Storage=persistent
SystemMaxUse=200M
SystemMaxFileSize=32M
JOURNALD
    fi

    if has_systemd; then
        systemctl daemon-reload
        systemctl enable birdnet-behavior.service
        # journald reads its configuration at start; restart it so the
        # drop-in takes effect now rather than at the next reboot. A failure
        # here is not worth aborting an install over: the drop-in is in place
        # and applies at the next boot regardless.
        if ! systemctl restart systemd-journald 2>/dev/null; then
            warn "systemd-journald could not be restarted; the persistent-journal setting applies at the next boot"
        fi
        success "Service installed and enabled (Type=notify, hardened, watchdog active); journal persistent and capped at 200 MB."
    else
        success "Service unit written to ${SERVICE_FILE} (Type=notify, hardened, watchdog active)."
        warn "systemd is not running here — not enabling/starting the unit."
        warn "  On a systemd host, finish with:"
        warn "    sudo systemctl daemon-reload && sudo systemctl enable --now birdnet-behavior"
    fi
}

# ===== installer/lib/70-station.sh =====
# ---------------------------------------------------------------------------
# Detect and configure the audio device + station location
# ---------------------------------------------------------------------------

# Lists detected ALSA capture devices ordered for zero-config onboarding:
#   tier 0: USB audio microphones/interfaces
#   tier 1: generic external / HAT capture devices (e.g. I2S voiceHAT)
#   tier 2: onboard/virtual cards (HDA Intel PCH, bcm2835, HDMI, Loopback, Dummy)
#
# Within each tier, `arecord -l` order is preserved. Each output line is
# tab-separated:  <tier>\t<spec>\t<friendly_name>\t<raw_arecord_line>
# where <spec> prefers the reboot-stable `plughw:CARD=<id>,DEV=<n>` form unless
# the id is ambiguous (shared by >1 card) or contains non-portable characters.
# Pure POSIX/mawk-compatible awk (no gawk-only 3-arg match).
list_audio_capture_devices() {
    command -v arecord &>/dev/null || return 0
    local listing
    listing="$(arecord -l 2>/dev/null)"
    [ -n "${listing}" ] || return 0

    printf '%s\n' "${listing}" | awk '
        /^card [0-9]+:/ {
            n++
            line[n] = $0
            cnum[n] = $2
            sub(/:$/, "", cnum[n])
            cid[n] = $3
            id_count[cid[n]]++

            if (match($0, /device [0-9]+/)) {
                dnum[n] = substr($0, RSTART + 7, RLENGTH - 7)
            } else {
                dnum[n] = "0"
            }

            if (match($0, /\[[^]]*\]/)) {
                cname[n] = substr($0, RSTART + 1, RLENGTH - 2)
            } else {
                cname[n] = cid[n]
            }

            low = tolower($0)
            if (low ~ /(loopback|dummy|vc4hdmi|hdmi|bcm2835|hda intel|pch)/) {
                tier[n] = 2
            } else if (low ~ /usb/) {
                tier[n] = 0
            } else {
                tier[n] = 1
            }
        }
        END {
            for (t = 0; t <= 2; t++) {
                for (i = 1; i <= n; i++) {
                    if (tier[i] != t) continue
                    if (cid[i] != "" && cid[i] ~ /^[A-Za-z0-9_-]+$/ && id_count[cid[i]] == 1) {
                        spec = "plughw:CARD=" cid[i] ",DEV=" dnum[i]
                    } else {
                        spec = "plughw:" cnum[i] "," dnum[i]
                    }
                    printf "%d\t%s\t%s\t%s\n", t, spec, cname[i], line[i]
                }
            }
        }
    '
}

# Returns the best detected ALSA capture device as "plughw:CARD=<id>,DEV=<n>"
# (or "plughw:<card>,<device>" when the id is ambiguous/unportable), prioritizing
# USB microphones ahead of onboard/virtual cards, or empty if none found.
detect_first_audio_device() {
    # No arecord means no card list AND no capture backend. check_required_tools
    # tries to install alsa-utils before we get here, so reaching this branch
    # means that failed (or apt-get is not this distro's package manager) —
    # say so, because a silent empty result reads as "no microphone attached"
    # and produces a station that records nothing without ever complaining.
    if ! command -v arecord &>/dev/null; then
        warn "arecord not found — cannot detect a microphone. Install alsa-utils, then:"
        warn "  sudo bash install.sh repair"
        return 0
    fi
    local first_row
    first_row="$(list_audio_capture_devices | awk 'NR==1 { print }')"
    [ -n "${first_row}" ] || return 0
    printf '%s\n' "${first_row}" | awk -F '\t' '{ print $2 }'
}

# ALSA capture mixer check and automatic unmute for the chosen ALSA device.
# Fresh Raspberry Pi OS + USB mic setups frequently boot with the microphone
# capture control muted ([off]) or at 0% (e.g. MOVO X1 MINI defaults to 0% /
# -31 dB), causing silent recordings with zero errors from arecord. When every
# capture control on the card is muted or at 0%, automatically unmute and set
# it to a CAP_PERCENT-safe 70% (landing at 69% on 0..16-step mics, below
# `--doctor`'s 75% cap) and persist with `alsactl store`. Falls back to an
# actionable manual `amixer` warning if automatic adjustment is disabled
# (`BIRDNET_NO_AUTO_MIXER=1`) or fails.
check_audio_mixer_capture() {
    local spec="${1:-}"
    [ -n "${spec}" ] || return 0
    command -v amixer &>/dev/null || return 0

    local card=""
    case "${spec}" in
        *CARD=*)
            card="${spec#*CARD=}"
            card="${card%%,*}"
            ;;
        plughw:[0-9]* | hw:[0-9]*)
            card="${spec#*:}"
            card="${card%%,*}"
            ;;
        *)
            return 0
            ;;
    esac
    [ -n "${card}" ] || return 0

    local mixer_out
    mixer_out="$(amixer -c "${card}" scontents 2>/dev/null || true)"
    [ -n "${mixer_out}" ] || return 0

    # Parse simple mixer controls with capture capabilities (cvolume/cswitch).
    # Only act when capture controls exist AND none of them is active/non-zero.
    local bad_ctrl
    bad_ctrl="$(printf '%s\n' "${mixer_out}" | awk '
        function flush() {
            if (!is_cap || ctrl == "") return
            cap_total++
            if (is_muted || (has_pct && max_pct == 0)) {
                if (first_bad == "") {
                    first_bad = ctrl
                    first_reason = is_muted ? "muted" : "0% capture volume"
                }
            } else {
                cap_ok++
            }
        }
        /^Simple mixer control / {
            flush()
            ctrl = $0
            sub(/^Simple mixer control \047/, "", ctrl)
            sub(/\047.*$/, "", ctrl)
            is_cap = 0; is_muted = 0; has_pct = 0; max_pct = 0
            next
        }
        /Capabilities:/ {
            if ($0 ~ /(cvolume|cswitch)/) is_cap = 1
            next
        }
        /Capture/ {
            if ($0 ~ /\[off\]/) is_muted = 1
            if (match($0, /\[[0-9]+%\]/)) {
                pct = substr($0, RSTART + 1, RLENGTH - 3) + 0
                has_pct = 1
                if (pct > max_pct) max_pct = pct
            }
            next
        }
        END {
            flush()
            if (cap_total > 0 && cap_ok == 0 && first_bad != "") {
                printf "%s\t%s\n", first_bad, first_reason
            }
        }
    ')"
    [ -n "${bad_ctrl}" ] || return 0

    local ctrl_name reason
    IFS=$'\t' read -r ctrl_name reason <<<"${bad_ctrl}"
    if [ "${BIRDNET_NO_AUTO_MIXER:-0}" != "1" ] \
        && amixer -c "${card}" -- sset "${ctrl_name}" cap 70% >/dev/null 2>&1; then
        if command -v alsactl &>/dev/null; then
            alsactl store "${card}" >/dev/null 2>&1 || alsactl store >/dev/null 2>&1 || true
        fi
        success "ALSA capture control '${ctrl_name}' on card '${card}' was ${reason} — unmuted and set to 70% (saved with alsactl)."
        return 0
    fi
    warn "ALSA capture control '${ctrl_name}' on card '${card}' appears to be ${reason}."
    warn "  Recordings may be silent until you unmute / raise capture gain (kept ≤ 75% cap):"
    warn "    amixer -c ${card} -- sset '${ctrl_name}' cap 70% && sudo alsactl store   # or: alsamixer -c ${card} -V capture"
}

# Best-effort approximate location from the station's public IP over HTTPS only,
# matching the exact two providers vetted in birdnet-web (`ipwho.is` -> fallback
# `get.geojs.io`). Prints "<lat>\t<lon>\t<label>" (or nothing on failure/opt-out).
# Skipped when BIRDNET_OFFLINE=1, BIRDNET_SKIP_GEO=1, or LOCAL_MODEL is set.
detect_approximate_location() {
    [ "${BIRDNET_OFFLINE:-0}" = "1" ] && return 0
    [ "${BIRDNET_SKIP_GEO:-0}" = "1" ] && return 0
    [ -n "${LOCAL_MODEL:-}" ] && return 0
    command -v curl &>/dev/null || return 0

    local body="" parsed=""
    for url in "https://ipwho.is/" "https://get.geojs.io/v1/ip/geo.json"; do
        body="$(curl -fsSL --proto '=https' --proto-redir '=https' \
            --connect-timeout 3 --max-time 4 "${url}" 2>/dev/null || true)"
        [ -n "${body}" ] || continue
        parsed="$(printf '%s' "${body}" | LC_ALL=C awk '
            function extract_num(s, key,   pat, tmp) {
                pat = "\"" key "\"[[:space:]]*:[[:space:]]*\"?[-+]?[0-9]+(\\.[0-9]+)?\"?"
                if (match(s, pat)) {
                    tmp = substr(s, RSTART, RLENGTH)
                    sub(/^[^:]*:[[:space:]]*"?/, "", tmp)
                    sub(/"$/, "", tmp)
                    return tmp
                }
                return ""
            }
            function extract_str(s, key,   pat, tmp) {
                pat = "\"" key "\"[[:space:]]*:[[:space:]]*\"[^\"]*\""
                if (match(s, pat)) {
                    tmp = substr(s, RSTART, RLENGTH)
                    sub(/^[^:]*:[[:space:]]*"/, "", tmp)
                    sub(/"$/, "", tmp)
                    gsub(/[[:cntrl:]]/, "", tmp)
                    return tmp
                }
                return ""
            }
            { all = all $0 }
            END {
                if (all ~ /"success"[[:space:]]*:[[:space:]]*false/) exit
                lat = extract_num(all, "latitude")
                lon = extract_num(all, "longitude")
                if (lat == "" || lon == "") exit
                if (lat + 0 < -90 || lat + 0 > 90 || lon + 0 < -180 || lon + 0 > 180) exit
                if ((lat + 0) == 0 && (lon + 0) == 0) exit
                city = extract_str(all, "city")
                country = extract_str(all, "country")
                lbl = city
                if (city != "" && country != "") lbl = city ", " country
                else if (country != "") lbl = country
                printf "%.4f\t%.4f\t%s\n", lat + 0, lon + 0, lbl
            }
        ')"
        if [ -n "${parsed}" ]; then
            printf '%s\n' "${parsed}"
            return 0
        fi
    done
    return 0
}

# True (0) if v is a decimal number within [lo, hi]. Used to sanity-check
# latitude/longitude so a typo doesn't get written into the config.
valid_coord() {
    LC_ALL=C awk -v v="$1" -v lo="$2" -v hi="$3" \
        'BEGIN { if (v ~ /^[-+]?([0-9]+\.?[0-9]*|\.[0-9]+)$/ && v+0 >= lo && v+0 <= hi) exit 0; exit 1 }'
}

# Read whatever the operator typed at the coordinate prompt and print either
# "lat lon" or a bare "lat", or nothing at all if it is not coordinates.
#
# The prompt used to accept exactly one shape — a lone dotted decimal — which
# was at odds with the tip printed directly above it: right-clicking on
# OpenStreetMap hands you a *pair*, "49.4521, 8.6724", and pasting that was
# rejected. It was also at odds with the rest of the product, since the web
# settings form accepts a decimal comma. Both now parse:
#
#   49.4521             a lone latitude; the longitude is asked for next
#   49.4521, 8.6724     the pair OpenStreetMap gives you
#   49,4521             decimal comma
#   49,4521 8,6724      decimal commas, space separated
#   49,4521,8,6724      decimal commas, comma separated
#
# The one real ambiguity is a single comma: is "49,45" the decimal 49.45 or the
# pair (49, 45)? It resolves on range wherever it can — in "49,4521" the tail
# 4521 is not a valid longitude, so the comma has to be a decimal point. Where
# both readings are valid the pair wins, matching the OpenStreetMap flow the
# tip sends people to; the caller echoes the result back so a wrong guess is
# visible and correctable rather than silently written to the config.
parse_coords() {
    awk -v s="$1" '
        function strip(x) { sub(/,$/, "", x); return x }
        function norm(x)  { gsub(/,/, ".", x); return x }
        function ok(x, lo, hi) {
            return x ~ /^[-+]?([0-9]+\.?[0-9]*|\.[0-9]+)$/ && x + 0 >= lo && x + 0 <= hi
        }
        BEGIN {
            gsub(/^[ \t]+|[ \t]+$/, "", s)
            n = split(s, tok, /[ \t]+/)

            if (n == 2) {
                a = norm(strip(tok[1])); b = norm(tok[2])
                if (ok(a, -90, 90) && ok(b, -180, 180)) print a " " b
                exit
            }
            if (n != 1) exit

            t = tok[1]
            if (index(t, ",") == 0) {            # a plain dotted decimal
                if (ok(t, -90, 90)) print t
                exit
            }
            m = split(t, p, ",")
            if (m == 2) {
                if (ok(p[1], -90, 90) && ok(p[2], -180, 180)) { print p[1] " " p[2]; exit }
                c = p[1] "." p[2]                # so the comma was a decimal point
                if (ok(c, -90, 90)) print c
                exit
            }
            if (m == 4) {                        # "49,4521,8,6724"
                a = p[1] "." p[2]; b = p[3] "." p[4]
                if (ok(a, -90, 90) && ok(b, -180, 180)) print a " " b
            }
        }'
}

# Compare the machine's UTC offset with the one the station's longitude implies
# (longitude / 15 hours), and print a warning when they are more than 3.5 hours
# apart (exit 0), or nothing (exit 1).
#
#   timezone_location_mismatch <lat> <lon> <offset as date +%z prints it> <zone name>
#
# The installer never reads or sets the time zone, and capture names every
# recording from the machine's local time — so a Pi left on Raspberry Pi OS's
# default Europe/London (or UTC) in Ohio files its dawn chorus at noon, and
# every hour-of-day chart is wrong without a word said. A location typed here
# gives the wizard nothing to look a zone up from, so this prompt is the one
# place that can notice.
#
# The margin is the doctor's (SOLAR_OFFSET_TOLERANCE_HOURS in
# src/doctor/clock.rs, which says why): some correct zones sit 3 hours from the
# sun with summer time on top — western Alaska, western China on Beijing time,
# Galicia on Central European time — and those must not be told they are
# wrong. Half-hour zones need no special case against the unrounded offset,
# and the gap is taken the short way round the clock, so Kiribati's UTC+14 at
# 157 W is 0.5 hours out, not 24.5.
timezone_location_mismatch() {
    awk -v lat="$1" -v lon="$2" -v off="$3" -v zone="$4" '
        function rnd(x) { return x < 0 ? -int(-x + 0.5) : int(x + 0.5) }
        function label(h,   s, a, m) {
            s = h < 0 ? "-" : "+"; a = h < 0 ? -h : h
            m = rnd((a - int(a)) * 60)
            return m ? sprintf("UTC%s%d:%02d", s, int(a), m) : sprintf("UTC%s%d", s, int(a))
        }
        BEGIN {
            if (off !~ /^[-+][0-9][0-9][0-9][0-9]$/) exit 1
            if (lon !~ /^[-+]?([0-9]+\.?[0-9]*|\.[0-9]+)$/ || lon + 0 < -180 || lon + 0 > 180) exit 1
            clock = (substr(off, 2, 2) + substr(off, 4, 2) / 60) * (substr(off, 1, 1) == "-" ? -1 : 1)
            gap = (clock - lon / 15) % 24
            if (gap < 0) gap += 24
            if (gap > 12) gap -= 24
            if (gap <= 3.5 && gap >= -3.5) exit 1
            hours = rnd(gap < 0 ? -gap : gap)
            # Not inline in the printf: a bare > there is output redirection.
            way = gap > 0 ? "ahead of" : "behind"
            printf "This machine'"'"'s clock is set to %s (%s), but the location %s, %s is near %s.\n", \
                zone, label(clock), lat, lon, label(rnd(lon / 15))
            printf "  The clock runs about %d hours %s the station'"'"'s day, so detections would be filed at the wrong hours.\n", \
                hours, way
            print "  Fix: sudo timedatectl set-timezone <Area/City>   (timedatectl list-timezones lists them),"
            print "  then sudo systemctl restart birdnet-behavior. A station kept on UTC on purpose can ignore this."
            exit 0
        }'
}

# The machine's time-zone name, for the warning above: what timedatectl says,
# else /etc/timezone, else the /etc/localtime link; "UTC" when none says.
host_timezone_name() {
    local tz=""
    if command -v timedatectl >/dev/null 2>&1; then
        tz="$(timedatectl show -p Timezone --value 2>/dev/null || true)"
    fi
    if [ -z "${tz}" ] && [ -r /etc/timezone ]; then
        tz="$(head -n 1 /etc/timezone 2>/dev/null || true)"
    fi
    if [ -z "${tz}" ] && [ -L /etc/localtime ]; then
        tz="$(readlink /etc/localtime 2>/dev/null || true)"
        tz="${tz##*/zoneinfo/}"
    fi
    echo "${tz:-UTC}"
}

# Warn (never stop) when this machine's time zone is far from the coordinates
# just entered. A warning only: the station works, its times are shifted, and
# only the operator knows which of the two is wrong.
warn_if_timezone_mismatches_location() {
    local msg line
    msg="$(timezone_location_mismatch "$1" "$2" "$(date +%z)" "$(host_timezone_name)")" || return 0
    while IFS= read -r line; do
        warn "${line}"
    done <<<"${msg}"
}

# Generate a strong, shell/URL-friendly random password.
#
# Neither branch may end in a consumer that stops reading early. The fallback
# used to be `tr -dc … </dev/urandom | head -c 22`: /dev/urandom never ends, so
# `head` always exits with the producer mid-write, `tr` always takes SIGPIPE,
# and under this script's `set -o pipefail` the pipeline always returns 141.
# The caller assigns the result (`CADDY_PWD_VALUE="$(gen_password)"`), so under
# `set -e` that killed the installer outright, silently, at the exact step that
# secures /admin. Measured: 200 failures in 200 runs.
#
# Only systems without openssl reached it, which is why it survived — Raspberry
# Pi OS and Debian both ship openssl, and that branch ends in `cut`, which reads
# its input to the end.
#
# So the randomness is now bounded at the source and consumed whole.
gen_password() {
    local raw=""
    if command -v openssl &>/dev/null; then
        raw="$(openssl rand -base64 48 2>/dev/null | tr -dc 'A-Za-z0-9')"
    fi
    if [ "${#raw}" -lt 22 ]; then
        # `head -c` on a *file* is a bounded read, not a pipeline: nothing is
        # left writing, so there is no SIGPIPE to take. 4096 random bytes yield
        # ~990 alphanumerics, so 22 is never short.
        raw="$(head -c 4096 /dev/urandom 2>/dev/null | LC_ALL=C tr -dc 'A-Za-z0-9')"
    fi
    if [ "${#raw}" -lt 22 ]; then
        fatal "Could not generate a random admin password (no openssl, and /dev/urandom yielded ${#raw} usable characters). Set CADDY_PWD in ${CONFIG_FILE} by hand."
    fi
    printf '%s' "${raw:0:22}"
}

# Guarantee the /admin panel is password-protected on a fresh LAN install. The
# dashboard binds to the LAN by default and viewing is open, but admin actions
# (settings, software update) must require a password — so if the operator
# didn't set one during onboarding, generate a strong one. No-ops when:
#   - the config already exists (never touch an operator's existing credentials)
#   - a password was already chosen during onboarding
#   - the dashboard is bound to localhost only (admin exposure is local anyway)
ensure_admin_password() {
    [ -f "${CONFIG_FILE}" ] && return 0
    [ -n "${CADDY_PWD_VALUE}" ] && return 0
    case "${LISTEN_ADDR}" in 127.0.0.1:* | localhost:*) return 0 ;; esac

    CADDY_USER_VALUE="admin"
    CADDY_PWD_VALUE="$(gen_password)"
    GENERATED_ADMIN_PASSWORD="${CADDY_PWD_VALUE}"
    info "Generated an admin password for the dashboard (shown at the end)."
}

# Collect the audio source and station location on a fresh install. When
# interactive we ask the operator directly (so a non-technical user gets a
# working station without hand-editing a file); otherwise we keep the historical
# behaviour — silently auto-detect ALSA and leave location for the config file.
# The config file always remains editable, but once the station has started, a
# setting saved in the web UI takes precedence over the same key in the file.
prompt_station_settings() {
    # Re-install / upgrade: the config already exists and is the user's own —
    # never re-prompt or overwrite their settings.
    [ -f "${CONFIG_FILE}" ] && return 0

    local candidate
    candidate="$(detect_first_audio_device)"

    if [ "${INTERACTIVE}" != "1" ]; then
        if [ -n "${candidate}" ]; then
            ALSA_CARD_VALUE="${candidate}"
            info "Auto-detected ALSA device: ${candidate}"
            check_audio_mixer_capture "${ALSA_CARD_VALUE}"
        else
            warn "No ALSA device detected — set ALSA_CARD or RTSP_URL in ${CONFIG_FILE}."
        fi
        if [ "${BIRDNET_AUTO_LOCATION:-0}" = "1" ] && [ -z "${LATITUDE_VALUE}" ]; then
            local auto_geo auto_lat auto_lon auto_lbl
            auto_geo="$(detect_approximate_location || true)"
            if [ -n "${auto_geo}" ]; then
                IFS=$'\t' read -r auto_lat auto_lon auto_lbl <<<"${auto_geo}"
                LATITUDE_VALUE="${auto_lat}"
                LONGITUDE_VALUE="${auto_lon}"
                info "Auto-detected approximate location: ${LATITUDE_VALUE}, ${LONGITUDE_VALUE}${auto_lbl:+ (${auto_lbl})}"
                warn_if_timezone_mismatches_location "${LATITUDE_VALUE}" "${LONGITUDE_VALUE}"
            fi
        fi
        return 0
    fi

    # ---- Audio source ----
    printf '\n  Audio source\n' >/dev/tty
    local -a dev_tiers=() dev_specs=() dev_names=() dev_raws=()
    local _t _s _n _r
    while IFS=$'\t' read -r _t _s _n _r; do
        [ -n "${_s}" ] || continue
        dev_tiers+=("${_t}")
        dev_specs+=("${_s}")
        dev_names+=("${_n}")
        dev_raws+=("${_r}")
    done < <(list_audio_capture_devices)

    if [ "${#dev_specs[@]}" -eq 1 ]; then
        printf '    %s\n' "${dev_raws[0]}" >/dev/tty
        yesno "  Use the microphone '${dev_names[0]:-${dev_specs[0]}}'?" y \
            && ALSA_CARD_VALUE="${dev_specs[0]}"
    elif [ "${#dev_specs[@]}" -gt 1 ]; then
        local idx tag pick
        for idx in "${!dev_specs[@]}"; do
            tag=""
            if [ "${idx}" -eq 0 ] && [ "${dev_tiers[idx]}" = "0" ]; then
                tag=" (USB — recommended)"
            elif [ "${dev_tiers[idx]}" = "0" ]; then
                tag=" (USB)"
            elif [ "${dev_tiers[idx]}" = "2" ]; then
                tag=" (onboard/virtual)"
            fi
            printf '    [%d] %s%s — %s\n' "$((idx + 1))" "${dev_names[idx]:-${dev_specs[idx]}}" "${tag}" "${dev_specs[idx]}" >/dev/tty
        done
        printf '    [0] None of these (enter an RTSP camera URL or configure later)\n' >/dev/tty
        while :; do
            pick="$(ask "  Choose a microphone [1-${#dev_specs[@]}, or 0 to skip]" "1")"
            case "${pick}" in
                0)
                    break ;;
                '' | *[!0-9]*)
                    warn "  Enter a number from 0 to ${#dev_specs[@]}." ;;
                *)
                    if [ "${pick}" -ge 1 ] && [ "${pick}" -le "${#dev_specs[@]}" ]; then
                        ALSA_CARD_VALUE="${dev_specs[pick - 1]}"
                        break
                    fi
                    warn "  Enter a number from 0 to ${#dev_specs[@]}."
                    ;;
            esac
        done
    else
        printf '  No microphone found.\n' >/dev/tty
    fi
    if [ -z "${ALSA_CARD_VALUE}" ]; then
        local audio_in
        while :; do
            audio_in="$(ask "  Paste a camera's stream address (starts with rtsp://), or press Enter and choose a microphone in the browser later" "")"
            case "${audio_in}" in
                '')
                    break ;;
                rtsp://?* | rtsps://?*)
                    RTSP_URL_VALUE="${audio_in}"; break ;;
                *://*)
                    # URL-like input whose scheme isn't rtsp(s):// is almost
                    # certainly a typo (e.g. http://…). Reject and re-prompt
                    # rather than silently storing it as an ALSA device string
                    # (which the capture path could never open). ALSA devices
                    # (plughw:1,0, hw:0, default) contain no '://', so this only
                    # catches mistyped stream URLs.
                    warn "  A stream URL must start with rtsp:// or rtsps:// — got '${audio_in}'. Try again." ;;
                *)
                    ALSA_CARD_VALUE="${audio_in}"; break ;;
            esac
        done
    fi
    if [ -n "${ALSA_CARD_VALUE}" ]; then
        success "Audio source: ALSA ${ALSA_CARD_VALUE}"
        check_audio_mixer_capture "${ALSA_CARD_VALUE}"
    elif [ -n "${RTSP_URL_VALUE}" ]; then
        success "Audio source: RTSP ${RTSP_URL_VALUE}"
    else
        warn "No microphone chosen yet — choose one in the dashboard under Settings → Capture."
    fi

    # ---- Station location ----
    #
    # This loops, like the audio-source prompt above it. It used to warn once
    # and fall through, which meant unreadable input was discarded into a
    # single [WARN] line that scrolled away behind the model download —
    # the operator answered the question, the station recorded no location, and
    # nothing said so again until the species filter silently stayed off.
    printf '\n  Where is the microphone? (so the station names only birds that live near you)\n' >/dev/tty
    local auto_geo="" auto_lat="" auto_lon="" auto_lbl="" auto_default=""
    auto_geo="$(detect_approximate_location || true)"
    if [ -n "${auto_geo}" ]; then
        IFS=$'\t' read -r auto_lat auto_lon auto_lbl <<<"${auto_geo}"
        auto_default="${auto_lat}, ${auto_lon}"
        printf '  Approximate location from this network: %s%s\n' "${auto_default}" "${auto_lbl:+ (${auto_lbl})}" >/dev/tty
        printf '  Press Enter to accept, paste exact coordinates (e.g. from https://openstreetmap.org), or type '\''skip'\''.\n' >/dev/tty
    else
        printf '  Tip: right-click your spot on https://openstreetmap.org and read off the coordinates.\n' >/dev/tty
        printf '  Paste both at once (49.4521, 8.6724) or enter them one at a time.\n' >/dev/tty
    fi
    printf '  A decimal comma (49,4521) is fine.\n' >/dev/tty
    local skip_hint="press Enter to skip"
    [ -n "${auto_default}" ] && skip_hint="type 'skip'"
    local coord_in lon_in coords
    while :; do
        if [ -n "${auto_default}" ]; then
            coord_in="$(ask "  Location (Enter for ${auto_default}, or 'skip')" "${auto_default}")"
        else
            coord_in="$(ask "  Latitude — or both coordinates (Enter to skip)" "")"
        fi
        if [ -z "${coord_in}" ] || [ "${coord_in}" = "skip" ] || [ "${coord_in}" = "SKIP" ]; then
            warn "No location set — species filtering stays off until you set one."
            warn "  Add LATITUDE/LONGITUDE to ${CONFIG_FILE}, or use the dashboard's setup wizard."
            break
        fi
        coords="$(parse_coords "${coord_in}")"
        if [ -z "${coords}" ]; then
            warn "  Could not read '${coord_in}' as coordinates — try again, or ${skip_hint}."
            continue
        fi
        # A lone latitude: collect its other half, then re-parse the two
        # together so the pair goes through exactly one validation path.
        case "${coords}" in
            *' '*) : ;;
            *)
                lon_in="$(ask "  Longitude (e.g. 8.6724)" "")"
                coords="$(parse_coords "${coords} ${lon_in}")"
                ;;
        esac
        case "${coords}" in
            *' '*)
                LATITUDE_VALUE="${coords%% *}"
                LONGITUDE_VALUE="${coords##* }"
                success "Location: ${LATITUDE_VALUE}, ${LONGITUDE_VALUE}"
                warn_if_timezone_mismatches_location "${LATITUDE_VALUE}" "${LONGITUDE_VALUE}"
                break
                ;;
            *)
                warn "  A latitude on its own does not locate the station — try again, or ${skip_hint}."
                ;;
        esac
    done

    # ---- Web dashboard ----
    printf '\n  Web dashboard\n' >/dev/tty
    printf '  The dashboard is reachable from other devices on your network. Viewing is\n' >/dev/tty
    printf '  open; the admin panel (settings, software update) is protected by a password.\n' >/dev/tty
    local pw1 pw2
    pw1="$(ask_secret "  Choose a password for changing settings (or press Enter to have one made for you)")"
    if [ -n "${pw1}" ]; then
        pw2="$(ask_secret "  Confirm password")"
        if [ "${pw1}" = "${pw2}" ]; then
            CADDY_USER_VALUE="admin"
            CADDY_PWD_VALUE="${pw1}"
            success "Admin password set (username: admin)."
        else
            warn "Passwords did not match — a strong one will be generated instead."
        fi
    fi
    # The dashboard intentionally binds all interfaces (0.0.0.0:8502) so it is
    # reachable from a phone or laptop out of the box. Restricting it to this
    # host is an advanced, easy-to-misfire choice — it strands a non-technical
    # operator who then "can't open the page" — so it is deliberately NOT a
    # setup-wizard question. Advanced users opt in explicitly by setting
    # BIRDNET_LISTEN=127.0.0.1:8502 in the environment or the config file, which
    # resolve_listen_addr honours (and the installer preserves across re-runs).
}

# ===== installer/lib/75-start.sh =====
# ---------------------------------------------------------------------------
# Start the service when appropriate
# ---------------------------------------------------------------------------

# True (0) if the config has an *active* (uncommented) audio source — ALSA_CARD,
# RTSP_URL(S), or PIPEWIRE_DEVICE. Used only to tailor the post-install message;
# the service is started regardless (a station with no source still serves the
# dashboard + onboarding wizard, exactly as it does on a reboot).
config_has_audio_source() {
    grep -qE '^[[:space:]]*(ALSA_CARD|RTSP_URL|RTSP_URLS|PIPEWIRE_DEVICE)[[:space:]]*=' \
        "${CONFIG_FILE}" 2>/dev/null
}

# True (0) if the config has *both* an active LATITUDE and LONGITUDE.
#
# Same "tailor the message" role as config_has_audio_source, and the same
# reason for existing: without coordinates the metadata model cannot run, so
# occurrence filtering is skipped and every species in the model stays a
# candidate. The station looks like it is working — it just reports birds from
# the wrong continent, which reads as a bad model rather than a missing
# setting. A non-interactive install (`BIRDNET_NONINTERACTIVE=1`, or no TTY
# under `curl | sudo bash`) never reaches the location prompt at all, so this
# is the common state, not the rare one.
#
# Both halves are required: `birdnet_core::config::validate` already warns
# about one without the other, and one alone disables the filter just as
# completely as neither.
config_has_location() {
    grep -qE '^[[:space:]]*LATITUDE[[:space:]]*=[[:space:]]*[^[:space:]]' \
        "${CONFIG_FILE}" 2>/dev/null \
    && grep -qE '^[[:space:]]*LONGITUDE[[:space:]]*=[[:space:]]*[^[:space:]]' \
        "${CONFIG_FILE}" 2>/dev/null
}

maybe_start_service() {
    # No systemd here (container / chroot / staged install): the unit is on disk
    # but there is nothing to start it. install_service already told the operator
    # how to finish on a real host; nothing more to do.
    if ! has_systemd; then
        return
    fi

    # Upgrade path: if we stopped a running service to swap the binary, bring
    # it back on the new version. Schema migrations run automatically on
    # startup, and the SQLite/DuckDB data + config were left untouched.
    if [ "${SERVICE_WAS_RUNNING}" = "1" ]; then
        info "Restarting service on the upgraded binary…"
        # Cleared first: restore_service_if_we_stopped_it is armed as an EXIT
        # trap and must not start it a second time.
        SERVICE_WAS_RUNNING=0
        systemctl start birdnet-behavior.service
        success "Service restarted (schema migrations applied on startup)."
        return
    fi

    # Fresh install: start the service now so the dashboard comes up immediately.
    # The unit is enabled (see install_service), so systemd brings it up on the
    # next reboot no matter what — starting it here closes the confusing gap
    # where nothing appears after install but a reboot "fixes" it.
    #
    # An audio source is deliberately NOT required to start. The web dashboard —
    # and its first-run onboarding wizard, where the operator picks a microphone
    # and sets their location — is the whole point of a fresh install, and the
    # detection daemon idles harmlessly until a source exists. The unit's doctor
    # preflight treats "no audio source" as a warning, not a failure, so the
    # start succeeds either way. Mirrors the Docker quickstart, which has always
    # brought the dashboard up regardless of audio.
    info "Starting service now…"
    if systemctl start birdnet-behavior.service; then
        if config_has_audio_source; then
            success "Service started."
        else
            success "Service started — finish setup in the dashboard."
            info  "No audio source yet: add one under Settings → Capture (/admin/audio) in the dashboard"
            info  "(or set ALSA_CARD / RTSP_URL in ${CONFIG_FILE}); detection begins once one is set."
        fi
    else
        warn "Service failed to start — inspect: sudo journalctl -u birdnet-behavior -e"
        warn "Once resolved: sudo systemctl start birdnet-behavior"
    fi
}

# ===== installer/lib/76-validate.sh =====
# ---------------------------------------------------------------------------
# Post-install validation
#
# After an install / update / repair, confirm the result is actually healthy
# and report each check. Advisory by design: it never aborts (the install
# already happened), but a FAIL line tells the operator exactly what to fix.
# ---------------------------------------------------------------------------

# Run a command as the service user so writability/ownership checks reflect
# what the daemon will actually see (root can write everywhere; the service
# user cannot). Falls back gracefully when runuser/sudo are unavailable.
run_as_service_user() {
    if command -v runuser &>/dev/null; then
        runuser -u "${SERVICE_USER}" -- "$@"
    elif command -v sudo &>/dev/null; then
        sudo -n -u "${SERVICE_USER}" -- "$@"
    else
        "$@"
    fi
}

# Number of validation problems found, for the caller's summary line.
VALIDATION_FAILURES=0

_v_pass() { success "  check: $*"; }
_v_warn() { warn "  check: $*"; }
_v_fail() { error "  check: $*"; VALIDATION_FAILURES=$((VALIDATION_FAILURES + 1)); }

validate_install() {
    info "Validating installation…"
    VALIDATION_FAILURES=0

    # 1. Binary runs.
    if [ -x "${INSTALL_DIR}/${BINARY_NAME}" ] \
        && "${INSTALL_DIR}/${BINARY_NAME}" --version &>/dev/null; then
        _v_pass "binary executes ($("${INSTALL_DIR}/${BINARY_NAME}" --version 2>/dev/null | awk 'NR==1'))"
    else
        _v_fail "binary at ${INSTALL_DIR}/${BINARY_NAME} is missing or won't run"
    fi

    # 2. Service unit parses. systemd-analyze verify catches typos and a number
    #    of sandboxing mistakes before they cause a start failure.
    if [ -f "${SERVICE_FILE}" ]; then
        if command -v systemd-analyze &>/dev/null; then
            local verify_out
            if verify_out="$(systemd-analyze verify "${SERVICE_FILE}" 2>&1)"; then
                _v_pass "systemd unit verifies clean"
            else
                _v_warn "systemd-analyze verify reported: ${verify_out}"
            fi
        else
            _v_pass "service unit present (systemd-analyze not available to verify)"
        fi
    else
        _v_fail "service unit ${SERVICE_FILE} is missing"
    fi

    # 3. Data directories exist and belong to the service user.
    local d owner
    for d in "${DATA_DIR}" "${RECS_DIR}" "${MODEL_DIR}"; do
        if [ ! -d "${d}" ]; then
            _v_fail "directory missing: ${d}"
            continue
        fi
        owner="$(stat -c '%U' "${d}" 2>/dev/null || echo '?')"
        if [ "${owner}" = "${SERVICE_USER}" ]; then
            _v_pass "${d} owned by ${SERVICE_USER}"
        else
            _v_fail "${d} owned by ${owner}, expected ${SERVICE_USER} (run: install.sh repair)"
        fi
    done

    # 4. Config is readable by the daemon (service user, via group).
    if [ -f "${CONFIG_FILE}" ]; then
        if run_as_service_user test -r "${CONFIG_FILE}" 2>/dev/null; then
            _v_pass "config readable by ${SERVICE_USER}"
        else
            _v_fail "${CONFIG_FILE} not readable by ${SERVICE_USER} (run: install.sh repair)"
        fi
    fi

    # 5. Doctor preflight, run as the service user (mirrors ExecStartPre).
    local rc=0
    run_as_service_user "${INSTALL_DIR}/${BINARY_NAME}" --doctor --config "${CONFIG_FILE}" \
        &>/dev/null || rc=$?
    case "${rc}" in
        0) _v_pass "doctor preflight passed" ;;
        1) _v_warn "doctor preflight passed with warnings (run: ${BINARY_NAME} --doctor --config ${CONFIG_FILE})" ;;
        *) _v_fail "doctor preflight reported errors (run: ${BINARY_NAME} --doctor --config ${CONFIG_FILE})" ;;
    esac

    # 6. If the service is up, confirm the web port is actually listening.
    if systemctl is-active --quiet "${SERVICE_NAME}" 2>/dev/null; then
        local port="${LISTEN_ADDR##*:}"
        # Capture first, then match against a here-string. `producer | grep -q`
        # is a trap under `set -o pipefail`: grep exits on its first match, the
        # producer takes SIGPIPE, and the pipeline reports 141 — so a match
        # reads as a miss. Measured at 1 in 300 with a 5000-line producer. Here
        # that meant reporting "port not seen listening" about a port that was.
        local listening=""
        if command -v ss &>/dev/null; then
            listening="$(ss -ltn 2>/dev/null || true)"
        fi
        if grep -q ":${port}\b" <<<"${listening}"; then
            _v_pass "service active and listening on port ${port}"
        else
            _v_warn "service active but port ${port} not seen listening yet (it may still be starting)"
        fi
    else
        info "  check: service not running yet (start it once an audio source is set)."
    fi

    if [ "${VALIDATION_FAILURES}" -eq 0 ]; then
        success "Validation passed."
    else
        warn "Validation found ${VALIDATION_FAILURES} problem(s) — see the check lines above."
    fi
}

# ===== installer/lib/77-manage.sh =====
# ---------------------------------------------------------------------------
# Top-level flows: install / update / reinstall / repair / uninstall, and the
# interactive menu shown when an existing install is detected.
# ---------------------------------------------------------------------------

# Put a service we stopped back, if the run is ending without having restarted
# it. Run from the shared EXIT handler (installer_on_exit, 50-binary.sh) that
# stop_running_service_for_swap arms.
#
# Every `fatal` between the stop and maybe_start_service used to leave a working
# station switched off: a failed model download, an unwritable directory, and —
# since verification became mandatory — an unreachable SHA256SUMS. An update
# that cannot proceed must leave the station exactly as it found it, running.
restore_service_if_we_stopped_it() {
    # Called by installer_on_exit (50-binary.sh), which passes the exit status.
    local rc="${1:-$?}"
    if [ "${SERVICE_WAS_RUNNING:-0}" = "1" ] && has_systemd; then
        if [ "${rc}" -ne 0 ]; then
            warn "The run is ending unsuccessfully; restarting the service that was stopped for the swap."
        fi
        systemctl start "${SERVICE_NAME}" 2>/dev/null \
            || warn "Could not restart ${SERVICE_NAME} — start it with: sudo systemctl start birdnet-behavior"
        SERVICE_WAS_RUNNING=0
    fi
    return "${rc}"
}

# Stop a running service before swapping the binary. You cannot overwrite a
# running executable in place (ETXTBSY), and a plain `systemctl start` on an
# already-running unit would not load the new binary. Records that it was
# running so the service is restarted afterwards — and arms the EXIT trap so
# that happens even when the run does not reach maybe_start_service.
stop_running_service_for_swap() {
    has_systemd || return 0
    if systemctl is-active --quiet "${SERVICE_NAME}" 2>/dev/null; then
        SERVICE_WAS_RUNNING=1
        # The shared handler, not this function alone: a bare
        # `trap restore_service_if_we_stopped_it EXIT` would replace the one
        # install_binary armed to remove its workdir.
        trap installer_on_exit EXIT
        info "Stopping the running service to swap the binary safely…"
        systemctl stop "${SERVICE_NAME}" || true
    fi
}

# Offer ZRAM compressed swap on boards with <= 2 GB RAM (Pi Zero 2W, Pi 2,
# etc.). Silently skipped on machines with adequate RAM or where it is off.
maybe_setup_zram() {
    local mem_mb
    mem_mb="$(awk '/MemTotal/ {printf "%d", $2/1024}' /proc/meminfo 2>/dev/null || echo 9999)"
    if [ "${mem_mb}" -le 2048 ] && [ "${SKIP_ZRAM:-0}" != "1" ]; then
        info "Low-RAM system detected (${mem_mb} MB) — setting up ZRAM compressed swap…"
        setup_zram || warn "ZRAM setup failed (non-fatal); continuing without it."
    fi
}

# The full, idempotent install flow. Used for a fresh install and — because
# every step is safe to repeat — for `update` and `reinstall` as well.
do_install() {
    local arch version
    arch="$(detect_arch)"
    check_glibc
    check_required_tools
    # Before anything is downloaded or sized: which classifier this station
    # runs decides which files are fetched and how much space they need.
    resolve_classifier
    check_rootfs_expansion
    check_disk_space
    version="$(resolve_version)"

    info "Arch: ${arch}, Version: ${version}"

    # NOTE: the running service is *not* stopped here. install_binary stops it
    # itself, immediately before the swap, so a download or checksum failure
    # never takes a working station off the air for a binary that was never
    # installed.
    install_binary "${version}" "${arch}"
    create_directories
    setup_tmpfs_streaming
    download_classifier
    download_occurrence_filter   # optional: the species occurrence filter that pairs with the classifier
    prompt_station_settings
    resolve_listen_addr      # finalize the bind address (env > config > unit > prompt)
    ensure_admin_password    # auto-protect /admin on a fresh LAN install
    write_config             # bakes BIRDNET_LISTEN + CADDY_* into the config
    ensure_capture_backend
    install_service
    maybe_setup_zram
    maybe_start_service
    validate_install
    print_summary
    exit_if_classifier_missing
}

# Repair: fix a broken or drifted install WITHOUT forcing the big downloads.
# This is the wizard for exactly the failure that motivated it — a service unit
# that won't start because of a bad ReadWritePaths entry, or directories that
# went missing. It rewrites the unit, recreates directories with correct
# ownership, fixes the config permissions, and restarts.
do_repair() {
    MODE="repair"
    info "Repairing the existing BirdNet-Behavior install…"
    check_required_tools
    resolve_classifier

    local was_active=0
    if has_systemd; then
        systemctl is-active --quiet "${SERVICE_NAME}" 2>/dev/null && was_active=1
    fi

    # Binary: only (re)download if it is actually missing.
    if [ ! -x "${INSTALL_DIR}/${BINARY_NAME}" ]; then
        warn "Binary missing — downloading it."
        local arch version
        arch="$(detect_arch)"
        check_glibc
        version="$(resolve_version)"
        install_binary "${version}" "${arch}"
    else
        success "Binary present ($("${INSTALL_DIR}/${BINARY_NAME}" --version 2>/dev/null | awk 'NR==1'))."
    fi

    create_directories
    setup_tmpfs_streaming

    # `repair` is the documented wizard for a broken install, so it must be
    # able to repair the commonest broken install there is: a model whose
    # download was interrupted. It used to check presence only, print "Model
    # present — skipping download", and compute no checksum — so the one
    # subcommand named for fixing this could not fix it. The binary re-hashes
    # what is there and fetches only what does not verify, so handing the
    # decision to it is both correct and one fewer place for the two to
    # disagree.
    download_classifier

    # A repair run is how a station installed before the geomodel shipped picks
    # it up, and how a filter whose download failed is tried again: the
    # install is a re-hash when the files are already there. Which filter that
    # is follows the station's classifier (V2.4: the range filter).
    download_occurrence_filter

    write_config             # idempotent: fixes ownership/permissions, keeps content
    resolve_listen_addr      # preserve LAN bind across re-runs (env > config > unit)
    ensure_capture_backend   # RTSP stations need ffmpeg or the daemon can't start
    install_service          # rewrites the unit (this is what fixes a bad unit) + reload

    # Clear any failed / rate-limited state from prior crash loops, then bring
    # the service up with the repaired unit.
    if ! has_systemd; then
        warn "systemd is not running here — rewrote the unit but did not (re)start it."
    elif [ "${was_active}" = 1 ] || grep -qE '^(ALSA_CARD|RTSP_URL)=' "${CONFIG_FILE}" 2>/dev/null; then
        systemctl reset-failed "${SERVICE_NAME}" 2>/dev/null || true
        info "Starting the service with the repaired unit…"
        if systemctl restart "${SERVICE_NAME}"; then
            success "Service (re)started."
        else
            warn "Service still failed to start — inspect: journalctl -xeu ${SERVICE_NAME}"
        fi
    else
        warn "No audio source configured — not starting."
        warn "Edit ${CONFIG_FILE}, then: sudo systemctl start birdnet-behavior"
    fi

    validate_install
    echo
    if [ "${CLASSIFIER_MISSING}" = 1 ]; then
        warn "Repair finished, but the classifier is still not installed."
    else
        success "Repair complete."
    fi
    echo "  Logs:  sudo journalctl -u birdnet-behavior -f"
    print_classifier_missing
    exit_if_classifier_missing
}

# Remove the software cleanly. Data/config are kept unless the operator opts in
# (interactively, or via BIRDNET_PURGE=1). Idempotent: safe to re-run when
# nothing — or only part — is installed.
do_uninstall() {
    info "Removing BirdNet-Behavior…"

    # Record what's actually present so we report accurately and stay idempotent.
    local had_unit=0 had_binary=0
    [ -f "${SERVICE_FILE}" ] && had_unit=1
    [ -x "${INSTALL_DIR}/${BINARY_NAME}" ] && had_binary=1

    if command -v systemctl >/dev/null 2>&1; then
        # The daemon may take its TimeoutStopSec to drain; `|| true` keeps a
        # slow or already-stopped unit from aborting the uninstall.
        systemctl stop "${SERVICE_NAME}" 2>/dev/null || true
        systemctl disable "${SERVICE_NAME}" 2>/dev/null || true
        systemctl disable --now 'tmp-birdnet\x2dstream.mount' 2>/dev/null || true
    fi

    rm -f "${SERVICE_FILE}" '/etc/systemd/system/tmp-birdnet\x2dstream.mount'
    # The journald drop-in goes too; the persisted journal itself stays,
    # since it is the host's record and may hold what the operator came for.
    rm -f "${JOURNALD_DROPIN}"

    if command -v systemctl >/dev/null 2>&1; then
        systemctl daemon-reload 2>/dev/null || true
        # Clear the lingering failed/timeout state so `systemctl status` reads a
        # clean "not-found" instead of "Active: failed" after the unit is gone.
        systemctl reset-failed "${SERVICE_NAME}" 2>/dev/null || true
    fi

    rm -f "${INSTALL_DIR}/${BINARY_NAME}"
    rm -rf "${STREAM_DIR}"
    # Bundled operator manual (and its parent dir if now empty).
    rm -rf "${HELP_DIR}"
    rmdir "$(dirname "${HELP_DIR}")" 2>/dev/null || true

    if [ "${had_unit}" = 0 ] && [ "${had_binary}" = 0 ]; then
        warn "No installed service or binary found — nothing to remove."
    else
        success "Removed the service, tmpfs unit, and binary."
    fi

    remove_data_or_keep
    verify_uninstall
}

# Offer to delete the data + config (interactive, or BIRDNET_PURGE=1); otherwise
# keep them and show how to remove them later. Guards against deleting anything
# but a real "<home>/BirdNet-Behavior" data directory.
remove_data_or_keep() {
    [ -e "${DATA_DIR}" ] || [ -e "${CONFIG_DIR}" ] || return 0

    local do_purge=0
    if [ "${BIRDNET_PURGE:-0}" = "1" ]; then
        do_purge=1
    elif [ "${INTERACTIVE}" = 1 ] \
        && yesno "  Also delete ALL data — database, recordings, models (~202 MB for V3.0.1, ~85 MB for V2.4), config?" n; then
        do_purge=1
    fi

    if [ "${do_purge}" = 1 ]; then
        if [ -z "${DATA_DIR}" ] || [ "${DATA_DIR}" = "/" ] \
            || [ "${DATA_DIR%/BirdNet-Behavior}" = "${DATA_DIR}" ]; then
            warn "Data dir ${DATA_DIR:-<unset>} looks unsafe to auto-delete — remove it manually."
        else
            rm -rf "${DATA_DIR}"
            success "Removed data directory ${DATA_DIR}."
        fi
        rm -rf "${CONFIG_DIR}"
        success "Removed config ${CONFIG_DIR}."
    else
        warn "Kept your data and config (reinstall will reuse them):"
        [ -e "${DATA_DIR}" ]   && warn "    data:   ${DATA_DIR}"
        [ -e "${CONFIG_DIR}" ] && warn "    config: ${CONFIG_DIR}"
        warn "    Remove later with:  sudo rm -rf ${DATA_DIR} ${CONFIG_DIR}"
    fi
}

# Confirm nothing BirdNet-Behavior remains, so the operator isn't left with a
# half-removed install.
verify_uninstall() {
    local problems=0
    if [ -e "${INSTALL_DIR}/${BINARY_NAME}" ]; then
        warn "binary still present: ${INSTALL_DIR}/${BINARY_NAME}"
        problems=1
    fi
    if [ -e "${SERVICE_FILE}" ]; then
        warn "service unit still present: ${SERVICE_FILE}"
        problems=1
    fi
    if [ -e "${JOURNALD_DROPIN}" ]; then
        warn "journald drop-in still present: ${JOURNALD_DROPIN}"
        problems=1
    fi
    # Captured, not piped into `grep -q`: `systemctl list-unit-files` prints
    # hundreds of lines, grep quits at the first match, and `set -o pipefail`
    # then reports the whole pipeline failed — so "the unit is still listed"
    # read as "it is gone" and this warning was skipped. Measured at 1 in 300
    # with a 5000-line producer.
    local unit_files=""
    if command -v systemctl >/dev/null 2>&1; then
        unit_files="$(systemctl list-unit-files 2>/dev/null || true)"
    fi
    if grep -q "^${SERVICE_NAME}" <<<"${unit_files}"; then
        warn "systemd still lists ${SERVICE_NAME} — try: sudo systemctl daemon-reload"
        problems=1
    fi
    if [ "${problems}" = 0 ]; then
        success "Uninstall verified — no BirdNet-Behavior service or binary remains."
    else
        warn "Some components could not be removed (see above)."
    fi
}

# Present the choices when an existing install is found (interactive only).
# Sets SUBCOMMAND to the chosen flow.
choose_existing_action() {
    printf '\n  An existing BirdNet-Behavior install was detected (%s).\n' "$(describe_existing_install)" >/dev/tty
    printf '  What would you like to do?\n\n' >/dev/tty
    printf '    1) Update      — install the latest binary, keep all settings (default)\n' >/dev/tty
    printf '    2) Repair      — recreate dirs, fix permissions, rewrite the service unit, restart\n' >/dev/tty
    printf '    3) Reinstall   — re-download the binary, rewrite the unit/config (keeps data + model)\n' >/dev/tty
    printf '    4) Uninstall   — remove the software, keep your data\n' >/dev/tty
    printf '    5) Cancel      — do nothing\n\n' >/dev/tty
    local choice
    choice="$(ask "  Choose [1-5]" "1")"
    case "${choice}" in
        1) SUBCOMMAND="update" ;;
        2) SUBCOMMAND="repair" ;;
        3) SUBCOMMAND="reinstall" ;;
        4) SUBCOMMAND="uninstall" ;;
        *) info "Cancelled — nothing changed."; exit 0 ;;
    esac
}

# ===== installer/lib/80-summary.sh =====
# ---------------------------------------------------------------------------
# Print post-install instructions
# ---------------------------------------------------------------------------

# Print a scannable QR of the dashboard URL when possible, so a phone can open
# the dashboard without anyone typing an IP. Best-effort: needs qrencode and a
# LAN-reachable host (a localhost-only bind has nothing for another device to
# scan). The IP URL is encoded on purpose — it always resolves on the LAN,
# whereas mDNS `.local` is not universal (some phones / networks never resolve it).
print_dashboard_qr() {
    local host="$1" port="$2"
    [ "${host}" = "localhost" ] && return 0
    command -v qrencode &>/dev/null || return 0
    echo
    echo -e "  ${BOLD}Scan to open on your phone${RESET} (same Wi-Fi network):"
    qrencode -t ANSIUTF8 -m 2 "http://${host}:${port}" 2>/dev/null | sed 's/^/    /' || true
}

# Admin login. Viewing the dashboard is open; the admin panel (settings,
# software update, system controls) requires signing in.
#
# This has to work on an UPGRADE, not only on a fresh install.
# GENERATED_ADMIN_PASSWORD and CADDY_PWD_VALUE are set only during onboarding,
# and onboarding is skipped whenever a config already exists
# (`70-station.sh` returns early on `[ -f "${CONFIG_FILE}" ]`). So on every
# update/repair/reinstall of an existing station both were empty and this block
# printed NOTHING — no username, no mention that a password exists at all.
#
# That is a lockout, not a cosmetic gap. This release closes an `/admin` that
# was served unauthenticated, so an operator who has never needed the password
# since install now needs one they were shown once, months ago, in scrollback
# that is long gone — and the only route back is a root grep of a file they
# have no reason to know exists.
#
# The password itself is deliberately NOT reprinted here. It is already in the
# operator's terminal history from install time, and an upgrade is not a reason
# to spray it into scrollback again. The exact command to reveal it is printed
# instead, so the recovery path is one copy-paste rather than a search.
print_admin_login() {
    if [ -n "${GENERATED_ADMIN_PASSWORD}" ]; then
        echo
        echo -e "  ${BOLD}Admin panel login${RESET} (settings + software update — viewing is open):"
        echo -e "      username:  ${BOLD}admin${RESET}"
        echo -e "      password:  ${BOLD}${GENERATED_ADMIN_PASSWORD}${RESET}"
        echo    "      Write it down now: it is not shown again. Forgotten it later? See"
        echo    "      'Forgotten the password?' on the dashboard's sign-in page."
        return 0
    fi
    if [ -n "${CADDY_PWD_VALUE}" ]; then
        echo
        echo -e "  ${BOLD}Admin panel login${RESET} (settings + software update — viewing is open):"
        echo -e "      username:  ${BOLD}admin${RESET}"
        echo    "      password:  the one you just set."
        return 0
    fi

    # Nothing was generated or entered this run — an upgrade or a repair. Read
    # the station's own config to say something useful rather than nothing.
    if grep -qE '^[[:space:]]*CADDY_PWD[[:space:]]*=[[:space:]]*[^[:space:]#]' \
        "${CONFIG_FILE}" 2>/dev/null; then
        echo
        echo -e "  ${BOLD}Admin panel login${RESET} (settings + software update — viewing stays open):"
        echo -e "      username:  ${BOLD}admin${RESET}"
        echo    "      password:  already set on this station. To see it:"
        echo -e "        ${BOLD}sudo grep '^CADDY_PWD' ${CONFIG_FILE}${RESET}"
        echo    "      Signing in is required for the admin panel — earlier versions"
        echo    "      served it without a password. Viewing the dashboard is unchanged."
        return 0
    fi

    # No password at all. On a LAN-reachable station that means the admin panel
    # is open to anyone who can load the dashboard, which the operator should
    # hear about loudly rather than discover.
    case "${LISTEN_ADDR}" in
        127.0.0.1:* | localhost:*)
            echo
            echo "  Admin panel: no password set (CADDY_PWD). The dashboard is bound to"
            echo "  this device only, so the panel is reachable just from here."
            ;;
        *)
            loud_warn \
                "The admin panel has NO PASSWORD and the dashboard is on your network." \
                "Anyone who can reach it can change settings and update the software." \
                "Fix: set CADDY_PWD in ${CONFIG_FILE}, then:" \
                "  sudo bash install.sh repair"
            ;;
    esac
    return 0
}

# The last thing a run says when the classifier is not installed (OOB-20): the
# station is not detecting, why, and the commands that fix it. Loud, and last,
# because "Installation complete!" over a station that hears nothing is the
# failure this repository warns about most; the exit status says the same to a
# script (EXIT_NO_CLASSIFIER, 10-config.sh).
#
# It does not name the dashboard's install button, which is there for some
# stations and not others: the button installs the station's configured
# catalogue classifier (default V3.0.1) where the configuration names no model
# or names a catalogue path. The commands below work for every station.
print_classifier_missing() {
    [ "${CLASSIFIER_MISSING}" = 1 ] || return 0
    local local_hint="${MODEL_FILE}"
    echo
    loud_warn "THIS STATION IS NOT DETECTING BIRDS: its classifier is not installed." \
              "  Why: ${CLASSIFIER_MISSING_WHY}." \
              "  Everything else is installed. To install the classifier, once this machine" \
              "  can reach the internet, run the installer again:" \
              "      sudo bash install.sh repair" \
              "  or, from a copy of ${local_hint} you already have" \
              "  (it must match the same pinned sha256 as a download, or it is refused):" \
              "      sudo bash install.sh repair --local-model /path/to/that/file" \
              "  Then check with:  ${BINARY_NAME} --doctor --config ${CONFIG_FILE}" \
              "  This run exits with status ${EXIT_NO_CLASSIFIER}: installed, not detecting."
}

# Exit with EXIT_NO_CLASSIFIER when the classifier could not be installed; a
# no-op otherwise. The last step of install and repair.
exit_if_classifier_missing() {
    if [ "${CLASSIFIER_MISSING}" = 1 ]; then
        exit "${EXIT_NO_CLASSIFIER}"
    fi
    return 0
}

print_summary() {
    local ip web_host mdns_host
    ip="$(hostname -I 2>/dev/null | awk '{print $1}' || echo 'localhost')"
    # Show the address — and port — the dashboard actually answers on, so an
    # operator who set a custom BIRDNET_LISTEN sees the right URL, not the default.
    case "${LISTEN_ADDR}" in
        127.0.0.1:* | localhost:*) web_host="localhost" ;;
        *)                         web_host="${ip}" ;;
    esac
    local web_port="${LISTEN_ADDR##*:}"
    case "${web_port}" in
        '' | *[!0-9]*) web_port="8502" ;; # no/invalid port → canonical default
    esac

    # Best-effort mDNS name. Pi OS ships avahi, so http://<hostname>.local is a
    # more durable bookmark than a DHCP-assigned IP (which can change on the next
    # lease). Only meaningful when the dashboard is exposed beyond localhost;
    # clients without an mDNS resolver fall back to the IP shown beside it.
    mdns_host=""
    if [ "${web_host}" != "localhost" ]; then
        local short
        short="$(hostname -s 2>/dev/null || true)"
        [ -n "${short}" ] && mdns_host="${short}.local"
    fi

    local headline="Installation complete!"
    case "${MODE}" in
        update)    headline="Update complete!" ;;
        reinstall) headline="Reinstall complete!" ;;
    esac

    echo
    if [ "${CLASSIFIER_MISSING}" = 1 ]; then
        echo -e "${BOLD}${YELLOW}Installed WITHOUT the classifier — this station is not detecting birds yet.${RESET}"
    else
        echo -e "${BOLD}${GREEN}${headline}${RESET}"
    fi
    echo
    echo -e "  ${BOLD}Binary:${RESET}  ${INSTALL_DIR}/${BINARY_NAME}"
    echo -e "  ${BOLD}Config:${RESET}  ${CONFIG_FILE}"
    echo -e "  ${BOLD}Data:${RESET}    ${DATA_DIR}"
    echo -e "  ${BOLD}Model:${RESET}   ${CLASSIFIER_SUMMARY:-${CLASSIFIER_NAME:-unknown}}"
    if [ "${MODE}" = "update" ]; then
        echo    "           This station keeps the model ${CONFIG_FILE} names."
        echo    "           How to move to another one on purpose: ${CLASSIFIER_GUIDE_URL}"
    fi
    # Lead with the IP address: it works for every device on the LAN. The mDNS
    # `.local` name is friendlier but NOT universal — some phones and networks
    # don't resolve it — so it is shown as a clearly-secondary convenience, never
    # the only address the operator is handed.
    echo -e "  ${BOLD}Web UI:${RESET}  http://${web_host}:${web_port}   (works from any device on your network)"
    [ -n "${mdns_host}" ] && echo -e "           http://${mdns_host}:${web_port}   (friendlier name — works on most devices, but not all)"
    print_dashboard_qr "${web_host}" "${web_port}"
    echo
    if systemctl is-active --quiet birdnet-behavior.service 2>/dev/null; then
        echo -e "${GREEN}Your dashboard is live${RESET} — open a web browser to:  ${BOLD}http://${web_host}:${web_port}${RESET}"
        [ "${web_host}" != "localhost" ] && echo "  (reachable from any device on your network)"
        # Live, but a station with no audio source won't detect anything yet.
        # Point the operator at the in-dashboard setup wizard (and the config
        # fallback) so it's clear why no birds are showing up.
        if ! config_has_audio_source; then
            echo
            echo "  No microphone yet, so no birds will be detected. Open the dashboard,"
            echo "  go to Settings → Capture, and choose your microphone or add a camera."
        fi
        # Live and listening, but with no coordinates the species filter cannot
        # run — so the station reports birds from the wrong continent and looks
        # like a bad model. Silence here was the whole problem: unlike a missing
        # microphone, this failure produces detections, just wrong ones.
        if ! config_has_location; then
            echo
            echo "  No station location set. Without it every species in the model stays a"
            echo "  candidate, so expect detections that don't belong in your area. Set it"
            echo "  in the dashboard's setup wizard (it can auto-detect), or add LATITUDE"
            echo "  and LONGITUDE to ${CONFIG_FILE} and:  sudo systemctl restart birdnet-behavior"
        fi
    else
        echo -e "${BOLD}Next steps:${RESET}"
        echo "  1. Set an audio source (edit as root):  sudo nano ${CONFIG_FILE}"
        echo "       ALSA_CARD=plughw:1,0      (ALSA microphone)"
        echo "       RTSP_URL=rtsp://…         (RTSP camera)"
        echo
        echo "  2. Set LATITUDE and LONGITUDE. Without them the species filter cannot"
        echo "     run and you will get detections from the wrong part of the world."
        echo
        echo "  3. sudo systemctl start birdnet-behavior"
        echo "  4. Open a web browser to  http://${web_host}:${web_port}"
    fi

    print_admin_login
    echo
    echo "  For troubleshooting, the station's log:  sudo journalctl -u birdnet-behavior -f"
    echo
    print_classifier_missing
}

# ===== installer/lib/82-zram.sh =====
# ---------------------------------------------------------------------------
# ZRAM compressed swap (optional — Pi Zero 2W and low-RAM boards)
# ---------------------------------------------------------------------------

# Install and enable a ZRAM swap device sized at half of physical RAM.
#
# ZRAM uses in-RAM compression rather than swapping to SD card, which:
#   - Dramatically reduces SD card wear (no swap writes to disk)
#   - Provides more effective working memory on Pi Zero 2W (512 MB RAM)
#   - Is transparent to the OS and BirdNet-Behavior
#
# Requires kernel >= 3.15 (all Pi models supported by BirdNET-Pi ship this).
# BirdNET-Pi equivalent: install_zram_service.sh
setup_zram() {
    info "Setting up ZRAM compressed swap…"

    # Check for zramctl (util-linux) — available on Raspberry Pi OS Bullseye+
    if ! command -v zramctl &>/dev/null; then
        warn "zramctl not found — installing util-linux…"
        pkg_install util-linux || {
            warn "Could not install util-linux ($(pkg_install_hint util-linux)). Skipping ZRAM setup."
            return 0
        }
    fi

    local mem_bytes
    mem_bytes="$(awk '/MemTotal/ {print $2 * 1024}' /proc/meminfo)"
    local zram_size=$(( mem_bytes / 2 ))   # 50% of physical RAM

    # Load the zram kernel module
    local loaded_modules
    loaded_modules="$(lsmod 2>/dev/null || true)"
    if ! grep -q '^zram' <<<"${loaded_modules}"; then
        modprobe zram num_devices=1 || {
            warn "Could not load zram module. Skipping ZRAM setup."
            return 0
        }
    fi

    local zram_dev
    zram_dev="$(zramctl --find --size "${zram_size}" --algorithm lz4 2>/dev/null)" || {
        warn "zramctl failed to allocate device. Skipping ZRAM setup."
        return 0
    }

    mkswap "${zram_dev}" &>/dev/null
    swapon --priority 100 "${zram_dev}" || {
        warn "Failed to activate ZRAM swap device. Skipping."
        return 0
    }

    success "ZRAM swap activated: ${zram_dev} ($(( zram_size / 1024 / 1024 )) MB, lz4)"

    # Persist across reboots via a systemd service unit.
    #
    # ExecStop deserves a note. It used to begin `swapoff -a`, which is
    # documented as "disable all swaps from /proc/swaps" — every swap on the
    # machine, not the zram device this unit made. Raspberry Pi OS enables
    # dphys-swapfile by default, so stopping this unit (on shutdown, on
    # `systemctl stop zram-swap`, during an uninstall) silently switched off the
    # operator's real swap on exactly the low-RAM boards this unit exists to
    # help. It then piped device paths into `rmmod`, which takes a module name,
    # so `rmmod /dev/zram0` failed on every run and `|| true` hid it.
    #
    # Now: only /dev/zram* are swapped off, and the module is unloaded by name.
    # This still cannot distinguish a zram device made by another provider
    # (zram-tools) from ours — the unit records no device id — but at shutdown
    # that is the difference between touching zram and touching everything.
    local zram_service="/etc/systemd/system/zram-swap.service"
    cat > "${zram_service}" << EOF
[Unit]
Description=ZRAM compressed swap for BirdNet-Behavior
After=multi-user.target

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/bin/sh -c 'modprobe zram num_devices=1 && zramctl --find --size ${zram_size} --algorithm lz4 | xargs -I{} sh -c "mkswap {} && swapon --priority 100 {}"'
ExecStop=/bin/sh -c 'for d in /dev/zram*; do [ -b "\$d" ] && swapoff "\$d" 2>/dev/null; done; rmmod zram 2>/dev/null || true'

[Install]
WantedBy=multi-user.target
EOF

    if has_systemd; then
        systemctl daemon-reload
        systemctl enable zram-swap.service &>/dev/null
        success "ZRAM swap service installed and enabled (persists across reboots)."
    else
        success "ZRAM swap unit written (enable it with systemctl on a systemd host)."
    fi
}

# ===== installer/lib/85-macos.sh =====
# ---------------------------------------------------------------------------
# macOS (Apple Silicon) install path
#
# The Linux flow above is systemd-specific and would break partway on macOS.
# macOS instead gets a per-user launchd LaunchAgent (no sudo), the
# aarch64-apple-darwin prebuilt when a release publishes one, and clear
# from-source guidance until then — so a Mac user who runs this script never
# ends up half-installed.
# ---------------------------------------------------------------------------
MAC_DATA_DIR="${HOME}/Library/Application Support/birdnet-behavior"
MAC_PLIST="${HOME}/Library/LaunchAgents/com.tomtom215.birdnet-behavior.plist"

mac_brew_dep() { # $1=formula  $2=why
    command -v "$1" &>/dev/null && { success "${1} present"; return 0; }
    warn "${1} not found — ${2}"
    if ! command -v brew &>/dev/null; then
        warn "Homebrew not found. Install it from https://brew.sh then: brew install ${1}"
        return 1
    fi
    local ans=""
    if [ -t 0 ]; then read -rp "  Install ${1} with Homebrew now? [Y/n] " ans </dev/tty 2>/dev/null || ans=""; fi
    case "$ans" in
        n|N|no|NO) warn "Skipped — install later with: brew install ${1}" ;;
        *) info "Running: brew install ${1}"; brew install "$1" || warn "brew install ${1} failed; continuing" ;;
    esac
}

# Put the classifier's files, and its occurrence filter's, in
# ${MAC_DATA_DIR}/models by asking the binary to install them (`--install-model`)
# — the one install mechanism every installer uses (55-model.sh says what it
# does). The files land under the names the binary gives them
# (birdnet-v24.onnx, birdnet-v24_labels.txt, birdnet-v24-range-v2.onnx; for
# BirdNET+ V3.0.1: birdnet-v3.onnx, birdnet-v3_labels.csv,
# birdnet-v3-geomodel.onnx and birdnet-v3-geomodel_labels.txt), which is what
# the config below names.
#
# Run on every install, also over a config that is kept, so a re-run retries
# what failed and replaces what does not verify. A failed classifier is
# recorded (CLASSIFIER_MISSING) and said loudly at the end, and the run exits
# EXIT_NO_CLASSIFIER, as on Linux; a failed filter only warns.
#
# Sets MAC_FILTER_INSTALLED=1 when the occurrence filter is in place.
MAC_FILTER_INSTALLED=0
macos_install_models() { # $1=binary path  $2=classifier id
    local classifier="$2" filter
    MODEL_BINARY="$1"
    MODEL_DIR="${MAC_DATA_DIR}/models"
    mkdir -p "${MODEL_DIR}"
    select_classifier "${classifier}"
    filter="${FILTER_ID}"
    info "Installing ${CLASSIFIER_NAME} into ${MODEL_DIR} (sha256-verified)…"
    if [ -n "${LOCAL_MODEL}" ]; then
        install_model_with_binary "${classifier}" --from-file "${LOCAL_MODEL}" \
            || classifier_not_installed "${LOCAL_MODEL} was refused: it is not the ${CLASSIFIER_NAME} model this release pins (the reason is above)"
    elif ! install_model_with_binary "${classifier}"; then
        classifier_not_installed "${CLASSIFIER_NAME} could not be downloaded and verified ($(model_attempts) attempts)"
    fi
    info "Installing its species-occurrence filter (${filter})…"
    if install_model_with_binary "${filter}"; then
        MAC_FILTER_INSTALLED=1
    else
        warn "The occurrence filter could not be installed; the station runs without it."
        warn "Run this installer again to retry."
    fi
}

# The classifier a kept macOS config runs: one of the two whose files this
# installer manages, by the MODEL_PATH it names, or nothing (a model of the
# operator's own, which is theirs to install).
macos_kept_classifier() { # $1=config file
    local models="${MAC_DATA_DIR}/models" model
    model="$(config_value MODEL_PATH "$1")"
    case "${model}" in
        "${models}/${V24_MODEL_FILE}") echo "${CLASSIFIER_V24}" ;;
        "${models}/${V3_MODEL_FILE}") echo "${CLASSIFIER_V3}" ;;
        *) ;;
    esac
}

# Fill in a kept macOS config's commented-out filter lines — the ones this
# installer wrote when the filter was not there — now that it is (MDL-14).
macos_enable_filter_in_kept_config() { # $1=config file  $2=classifier id
    local conf="$1" models="${MAC_DATA_DIR}/models"
    [ "${MAC_FILTER_INSTALLED}" = 1 ] || return 0
    if [ "$2" = "${CLASSIFIER_V24}" ]; then
        sed -i.bak -e "s|^# METADATA_MODEL_PATH=\(${models}/${V24_RANGE_FILE}\)\{0,1\}\$|METADATA_MODEL_PATH=${models}/${V24_RANGE_FILE}|" "${conf}"
    else
        # A config the previous macOS installer wrote for V3.0 has the model's
        # placeholder and no labels line at all; the geomodel is unusable
        # without its labels, so the line is added beside the model's.
        awk -v m="METADATA_MODEL_PATH=${models}/${GEOMODEL_FILE}" \
            -v l="METADATA_LABELS_PATH=${models}/${GEOMODEL_LABELS_FILE}" '
            { lines[NR] = $0 }
            /^#? ?METADATA_LABELS_PATH=/ { has_labels = 1 }
            END {
                for (i = 1; i <= NR; i++) {
                    if (lines[i] == "# METADATA_MODEL_PATH=") {
                        print m
                        if (!has_labels) print l
                    } else if (lines[i] == "# METADATA_LABELS_PATH=") {
                        print l
                    } else {
                        print lines[i]
                    }
                }
            }' "${conf}" >"${conf}.new" && mv "${conf}.new" "${conf}"
    fi
    rm -f "${conf}.bak"
    if grep -qE '^METADATA_MODEL_PATH=' "${conf}"; then
        success "Species-occurrence filtering is configured in ${conf}."
    fi
}

# The last thing a macOS run says when the classifier is not installed: the
# Linux summary's words, with the macOS commands.
macos_print_classifier_missing() { # $1=binary path
    [ "${CLASSIFIER_MISSING}" = 1 ] || return 0
    echo
    loud_warn "THIS STATION IS NOT DETECTING BIRDS: its classifier is not installed." \
              "  Why: ${CLASSIFIER_MISSING_WHY}." \
              "  Everything else is installed. To install the classifier, once this Mac" \
              "  can reach the internet, run this installer again (it keeps your config):" \
              "      bash install.sh" \
              "  or, from a copy of the model file you already have (it must match the" \
              "  same pinned sha256 as a download, or it is refused):" \
              "      bash install.sh --local-model /path/to/that/file" \
              "  Then check with:  \"$1\" --doctor --config \"${MAC_DATA_DIR}/birdnet.conf\"" \
              "  This run exits with status ${EXIT_NO_CLASSIFIER}: installed, not detecting."
}

macos_setup_config_and_agent() { # $1=binary path
    local bin="$1"
    mkdir -p "${MAC_DATA_DIR}" "${HOME}/Library/Logs" "$(dirname "${MAC_PLIST}")"
    if [ ! -f "${MAC_DATA_DIR}/birdnet.conf" ]; then
        # A config is written once, so there is no station here to keep: the
        # request, else the default. (An existing config below is left as it is,
        # and so is the model it names.)
        if [ -n "${CLASSIFIER_REQUEST}" ] && ! valid_classifier_id "${CLASSIFIER_REQUEST}"; then
            fatal "Unknown classifier '${CLASSIFIER_REQUEST}'. Choose ${CLASSIFIER_V3} (the default) or ${CLASSIFIER_V24}."
        fi
        local mac_classifier="${CLASSIFIER_REQUEST:-${DEFAULT_CLASSIFIER}}"
        local mac_models="${MAC_DATA_DIR}/models"
        local mac_model_path mac_labels_path mac_filter_lines mac_name
        macos_install_models "${bin}" "${mac_classifier}"
        mac_name="${CLASSIFIER_NAME}"
        mac_model_path="${mac_models}/${MODEL_FILE}"
        mac_labels_path="${mac_models}/${LABELS_FILE}"
        # Live only when the filter is really there, so a failed fetch cannot
        # leave a config the doctor reports as FAIL.
        if [ "${mac_classifier}" = "${CLASSIFIER_V24}" ]; then
            mac_filter_lines="# METADATA_MODEL_PATH=${mac_models}/${V24_RANGE_FILE}"
            [ "${MAC_FILTER_INSTALLED}" = 1 ] && mac_filter_lines="METADATA_MODEL_PATH=${mac_models}/${V24_RANGE_FILE}"
        elif [ "${MAC_FILTER_INSTALLED}" = 1 ]; then
            mac_filter_lines="METADATA_MODEL_PATH=${mac_models}/${GEOMODEL_FILE}"$'\n'"METADATA_LABELS_PATH=${mac_models}/${GEOMODEL_LABELS_FILE}"
        else
            mac_filter_lines="# METADATA_MODEL_PATH="$'\n'"# METADATA_LABELS_PATH="
        fi
        if [ "${CLASSIFIER_MISSING}" = 1 ]; then
            warn "The config below names the ${mac_name} files; the station detects nothing until they are installed."
        else
            success "Classifier: ${mac_name}."
        fi
        cat > "${MAC_DATA_DIR}/birdnet.conf" <<CONF
# BirdNet-Behavior config (macOS). Set your coordinates and a mic device.
#
# LATITUDE/LONGITUDE are left commented deliberately. They used to be written
# as 0.0/0.0, which is not "unset" — it is Null Island in the Gulf of Guinea,
# and the metadata model would filter this station's species list for that
# spot. An unset location skips occurrence filtering entirely, which is honest;
# a wrong one produces a confident species list for the wrong continent, and
# \`config_has_location\` would report the station as configured.
SITENAME=My Backyard
# LATITUDE=51.5074
# LONGITUDE=-0.1278
DB_PATH=${MAC_DATA_DIR}/birds.db
RECS_DIR=${MAC_DATA_DIR}/recordings
IMAGE_CACHE_DIR=${MAC_DATA_DIR}/image_cache

# --- Model (${mac_name}; installed by install.sh) ---
MODEL_PATH=${mac_model_path}
LABELS_PATH=${mac_labels_path}
# Species-occurrence filtering needs LATITUDE and LONGITUDE above as well.
${mac_filter_lines}
CONF
        success "Wrote starter config: ${MAC_DATA_DIR}/birdnet.conf"
    else
        info "Keeping existing config: ${MAC_DATA_DIR}/birdnet.conf"
        local kept
        kept="$(macos_kept_classifier "${MAC_DATA_DIR}/birdnet.conf")"
        if [ -n "${kept}" ]; then
            macos_install_models "${bin}" "${kept}"
            macos_enable_filter_in_kept_config "${MAC_DATA_DIR}/birdnet.conf" "${kept}"
        else
            info "Its MODEL_PATH names a model of your own, so no model is installed or changed."
        fi
    fi
    cat > "${MAC_PLIST}" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.tomtom215.birdnet-behavior</string>
  <key>ProgramArguments</key>
  <array>
    <string>${bin}</string>
    <string>-c</string><string>${MAC_DATA_DIR}/birdnet.conf</string>
    <string>--analytics-db</string><string>${MAC_DATA_DIR}/analytics.duckdb</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>${HOME}/Library/Logs/birdnet-behavior.log</string>
  <key>StandardErrorPath</key><string>${HOME}/Library/Logs/birdnet-behavior.err.log</string>
</dict>
</plist>
PLIST
    success "Wrote LaunchAgent: ${MAC_PLIST}"
    echo
    echo -e "${BOLD}Next steps (macOS):${RESET}"
    echo "  1. Edit your coordinates:  ${MAC_DATA_DIR}/birdnet.conf  (LATITUDE/LONGITUDE)"
    echo "  2. Start it:  launchctl load -w \"${MAC_PLIST}\""
    echo "  3. The first microphone access shows a permission prompt — approve it under"
    echo "     System Settings → Privacy & Security → Microphone."
    echo "  4. Open http://localhost:8502"
    echo "     The classifier's files are in ${MAC_DATA_DIR}/models; MODEL_PATH in the config names them."
    echo "     New installs take --classifier birdnet-v3 (default) or birdnet-v24; an existing config is kept."
    echo "  Uninstall any time with:  ./uninstall.sh   (or --purge to remove data too)"
}

# Verify a downloaded macOS release archive against the release's SHA256SUMS,
# matching Linux's verification standard in 50-binary.sh: a missing, unreachable,
# duplicate, malformed, or mismatched checksum aborts via `fatal` before
# anything is extracted or installed.
macos_verify_archive_sha256() { # $1=version  $2=asset  $3=workdir
    local version="$1" asset="$2" workdir="$3"
    local sums_url="https://github.com/${REPO}/releases/download/v${version}/SHA256SUMS"
    local sums_line expected actual

    info "Downloading SHA256SUMS for verification…"
    if ! download "${sums_url}" "${workdir}/SHA256SUMS"; then
        fatal "SHA256SUMS could not be downloaded from ${sums_url}, so ${asset} cannot be verified. Refusing to install an unverified binary."
    fi

    sums_line="$(awk -v want="${asset}" '
        { name = $2; sub(/\r$/, "", name); sub(/^\*/, "", name); sub(/^.*\//, "", name)
          if (name == want) printf "%s  %s\n", $1, name }
    ' "${workdir}/SHA256SUMS")"

    if [ -z "${sums_line}" ]; then
        fatal "The published SHA256SUMS for v${version} has no entry for ${asset}, so it cannot be verified. Refusing to install."
    fi
    if [ "$(printf '%s\n' "${sums_line}" | wc -l)" -ne 1 ]; then
        fatal "The published SHA256SUMS for v${version} lists ${asset} more than once. Refusing to guess which digest is authoritative."
    fi

    expected="$(printf '%s\n' "${sums_line}" | awk '{print tolower($1)}')"
    if ! [[ "${expected}" =~ ^[0-9a-f]{64}$ ]]; then
        fatal "The published SHA256SUMS entry for ${asset} has a malformed digest. Refusing to install."
    fi

    if command -v shasum >/dev/null 2>&1; then
        actual="$(shasum -a 256 "${workdir}/${asset}" | awk '{print tolower($1)}')"
    elif command -v sha256sum >/dev/null 2>&1; then
        actual="$(sha256sum "${workdir}/${asset}" | awk '{print tolower($1)}')"
    else
        fatal "Neither shasum nor sha256sum is available to verify ${asset}. Refusing to install an unverified binary."
    fi

    if [ "${actual}" = "${expected}" ]; then
        success "Checksum verified against SHA256SUMS (${asset})"
    else
        fatal "Checksum mismatch for ${asset} against published SHA256SUMS. The download is corrupt or tampered. Aborting install."
    fi
}

macos_install() {
    echo -e "${BOLD}BirdNet-Behavior — macOS (Apple Silicon)${RESET}"
    if [ "$(id -u)" -eq 0 ]; then
        fatal "Do NOT run the macOS install with sudo — the launchd LaunchAgent is per-user. Re-run without sudo."
    fi
    if [ "$(uname -m)" != "arm64" ]; then
        warn "This Mac is $(uname -m), not arm64 — there is no prebuilt ONNX Runtime for Intel macOS. The source build below may still work."
    fi

    mac_brew_dep ffmpeg "needed for microphone capture (avfoundation) and RTSP streams."

    local version asset url tmp inner bindst
    # tail -1 drops resolve_version's progress line; `|| true` + 2>/dev/null mean
    # "no releases yet" yields an empty version (→ friendly source guidance below)
    # rather than a hard fatal.
    version="$(resolve_version 2>/dev/null | tail -1 || true)"
    if [ -n "${version}" ]; then
        asset="${BINARY_NAME}-${version}-aarch64-apple-darwin.tar.gz"
        url="https://github.com/${REPO}/releases/download/v${version}/${asset}"
    fi

    if [ -n "${version}" ] && curl "${CURL_HTTPS_ONLY[@]}" -fsIL "${url}" >/dev/null 2>&1; then
        info "Downloading prebuilt macOS binary (v${version})…"
        tmp="$(mktemp -d)"
        track_tmpdir "${tmp}"
        download_large "${url}" "${tmp}/${asset}" "${asset}"
        macos_verify_archive_sha256 "${version}" "${asset}" "${tmp}"
        tar -xzf "${tmp}/${asset}" -C "${tmp}"
        inner="${tmp}/${BINARY_NAME}-${version}-aarch64-apple-darwin/${BINARY_NAME}"
        if [ -w "/opt/homebrew/bin" ]; then bindst="/opt/homebrew/bin"; else bindst="${HOME}/.local/bin"; mkdir -p "${bindst}"; fi
        install -m 0755 "${inner}" "${bindst}/${BINARY_NAME}"
        rm -rf "${tmp}"
        success "Installed ${bindst}/${BINARY_NAME}"
        case ":${PATH}:" in *":${bindst}:"*) ;; *) warn "${bindst} is not on your PATH — add it or call the binary by full path." ;; esac
        macos_setup_config_and_agent "${bindst}/${BINARY_NAME}"
    else
        mac_brew_dep cmake "needed to compile the bundled libduckdb when building from source."
        local script_dir
        script_dir="$(cd "$(dirname "$0")" 2>/dev/null && pwd || echo "")"
        if [ -n "${script_dir}" ] && [ -f "${script_dir}/Cargo.toml" ] && [ -d "${script_dir}/crates" ]; then
            # Already inside a source checkout — offer to build it right here
            # instead of telling the user to clone what they're running from.
            warn "No prebuilt macOS binary${version:+ for v${version}} is published yet — but you're in a source checkout."
            command -v cargo >/dev/null 2>&1 || fatal "cargo not found — install Rust from https://rustup.rs, then re-run."
            local ans="n"
            if [ -t 0 ]; then read -rp "  Build it now with 'cargo build --release --features analytics' (~6 min)? [Y/n] " ans </dev/tty 2>/dev/null || ans="y"; fi
            case "$ans" in
                n|N|no|NO)
                    echo "  Build later:  cargo build --release --features analytics && bash packaging/macos/verify-macos.sh" ;;
                *)
                    info "Building (this takes a few minutes)…"
                    ( cd "${script_dir}" && cargo build --release --features analytics ) || fatal "build failed — see the cargo output above."
                    success "Build complete."
                    macos_setup_config_and_agent "${script_dir}/target/release/${BINARY_NAME}" ;;
            esac
        else
            warn "No prebuilt macOS binary${version:+ for v${version}} is published yet — build from source (one time, ~6 min):"
            cat <<EOF

    git clone https://github.com/${REPO}.git
    cd BirdNet-Behavior
    cargo build --release --features analytics
    bash packaging/macos/verify-macos.sh   # verifies the build + writes a ready LaunchAgent

  (A Homebrew formula is planned so this becomes a one-line 'brew install'.)
EOF
        fi
    fi
}

# ===== installer/lib/90-args.sh =====
# ---------------------------------------------------------------------------
# Argument parsing and usage
# ---------------------------------------------------------------------------

usage() {
    cat <<EOF
BirdNet-Behavior installer

Linux / Raspberry Pi (installs a systemd service, so it needs root):
  curl --proto '=https' --tlsv1.2 -fsSL https://github.com/${REPO}/releases/latest/download/install.sh | sudo bash
  curl --proto '=https' --tlsv1.2 -fsSL https://github.com/${REPO}/releases/latest/download/install.sh | sudo bash -s -- --version X.Y.Z
  curl --proto '=https' --tlsv1.2 -fsSL https://github.com/${REPO}/releases/latest/download/install.sh | sudo bash -s -- --classifier birdnet-v3

From a saved copy of this script:
  sudo bash install.sh [--version X.Y.Z] [--classifier birdnet-v24|birdnet-v3]

Commands (auto-offered as a menu when an existing install is detected):
  install        Fresh install (the default when nothing is installed).
  update         Install the latest (or --version) binary; keep all settings.
  repair         Recreate directories, fix permissions, rewrite the systemd
                 unit, and restart. Fixes a service that won't start without
                 re-downloading anything.
  reinstall      Re-download the binary and rewrite the unit/config
                 (your data and the model are preserved).
  uninstall      Remove the software (binary, service, tmpfs unit); keep data.

Options:
  -v, --version X.Y.Z   Install a specific release (default: latest stable).
                        The VERSION environment variable is still honoured too.
      --classifier ID   Which classifier a NEW install runs (also: BIRDNET_CLASSIFIER):
                          birdnet-v3   BirdNET+ V3.0.1 Global 12K + Geomodel V4.0 (default).
                                       Apache-2.0, 12K species, 3.0 s @ 32 kHz. ~193 MB.
                          birdnet-v24  BirdNET V2.4 + its range filter v2.
                                       The network BirdNET-Pi and birdnet-go run,
                                       for BirdNET-Pi parity and migrations. ~85 MB.
                        An existing station keeps the classifier its config names:
                        install, update, repair and reinstall never change it.
      --local-model PATH
                        Install the classifier from a model file already on this
                        machine (also: BIRDNET_LOCAL_MODEL), for an install without
                        internet. It must have the sha256 and size this release
                        pins, like a download, or it is refused.
      --noninteractive  Don't prompt; auto-detect audio and leave location
                        unset (also implied by BIRDNET_NONINTERACTIVE=1 or no TTY).
                        With an existing install this implies 'update'.
  -h, --help            Show this help and exit.

Exit status: 0 installed; 75 installed, but the classifier could not be
installed, so the station is NOT detecting yet (the summary says how to fix it);
any other status, the run stopped.

Avoid  sudo bash <(curl ...)  — sudo closes the process-substitution file
descriptor on the way to root, so the script never loads. Use the pipe above.
EOF
}

parse_args() {
    while [ "$#" -gt 0 ]; do
        case "$1" in
            -v | --version)
                [ "$#" -ge 2 ] || fatal "--version needs a value, e.g. --version 0.5.1"
                VERSION="$2"
                shift 2
                ;;
            --version=*)
                VERSION="${1#*=}"
                shift
                ;;
            --classifier)
                [ "$#" -ge 2 ] || fatal "--classifier needs a value: ${CLASSIFIER_V24} or ${CLASSIFIER_V3}."
                CLASSIFIER_REQUEST="$2"
                shift 2
                ;;
            --classifier=*)
                CLASSIFIER_REQUEST="${1#*=}"
                shift
                ;;
            --local-model)
                [ "$#" -ge 2 ] || fatal "--local-model needs a path to the model file."
                LOCAL_MODEL="$2"
                shift 2
                ;;
            --local-model=*)
                LOCAL_MODEL="${1#*=}"
                shift
                ;;
            --noninteractive | --non-interactive)
                BIRDNET_NONINTERACTIVE=1
                shift
                ;;
            -h | --help)
                usage
                exit 0
                ;;
            install | update | repair | reinstall | uninstall)
                [ -z "${SUBCOMMAND}" ] || fatal "Specify only one command (got '${SUBCOMMAND}' and '$1')."
                SUBCOMMAND="$1"
                shift
                ;;
            --)
                shift
                ;;
            -*)
                fatal "Unknown option: $1  (run with --help for usage)."
                ;;
            *)
                fatal "Unexpected argument: $1  (run with --help for usage)."
                ;;
        esac
    done
    # A local model that is not there is a mistake in the command, not a
    # network failure: refuse it before anything is installed. Whether it is
    # the RIGHT file is decided later, against the pins, by what installs it.
    if [ -n "${LOCAL_MODEL}" ] && { [ ! -f "${LOCAL_MODEL}" ] || [ ! -r "${LOCAL_MODEL}" ]; }; then
        fatal "--local-model / BIRDNET_LOCAL_MODEL: ${LOCAL_MODEL} is not a readable file."
    fi
    # Refuse a typo now, before any download, whichever way it arrived (flag or
    # BIRDNET_CLASSIFIER). resolve_classifier checks again for the paths that
    # do not come through here.
    if [ -n "${CLASSIFIER_REQUEST}" ] && ! valid_classifier_id "${CLASSIFIER_REQUEST}"; then
        fatal "Unknown classifier '${CLASSIFIER_REQUEST}'. Choose ${CLASSIFIER_V24} (the default) or ${CLASSIFIER_V3}."
    fi
}

# ===== installer/lib/95-main.sh =====
# ---------------------------------------------------------------------------
# Main entry point
# ---------------------------------------------------------------------------

main() {
    parse_args "$@"

    # Prompt only with a real terminal to read from. Under `curl ... | sudo bash`
    # stdin is the pipe, but stdout (fd 1) and /dev/tty are still the user's
    # terminal — so gate on those, not on stdin.
    if [ "${BIRDNET_NONINTERACTIVE:-0}" != "1" ] && [ -t 1 ] && [ -r /dev/tty ]; then
        INTERACTIVE=1
    fi

    echo -e "${BOLD}BirdNet-Behavior Installer${RESET}"
    echo "  Repository: https://github.com/${REPO}"
    echo

    # macOS is not systemd — dispatch to the per-user launchd path before any
    # root check, download, or filesystem change, so a Mac user never gets a
    # half-finished Linux install.
    if [ "$(uname -s)" = "Darwin" ]; then
        if [ "${SUBCOMMAND}" = "uninstall" ]; then
            warn "On macOS, uninstall with:  ./uninstall.sh   (it handles the launchd LaunchAgent)."
            exit 0
        fi
        macos_install
        # The same ending as Linux when the classifier could not be installed:
        # said loudly, last, and exit 75 (installed, not detecting).
        macos_print_classifier_missing "${MODEL_BINARY:-${BINARY_NAME}}"
        exit_if_classifier_missing
        exit 0
    fi

    require_root
    detect_existing_install
    adopt_existing_service_user

    # No explicit command: a fresh box installs; an existing one offers the
    # menu interactively, or silently updates when non-interactive (preserving
    # the historical `curl | sudo bash` auto-upgrade behaviour for automation).
    if [ -z "${SUBCOMMAND}" ]; then
        if [ "${EXISTING_INSTALL}" = 1 ]; then
            if [ "${INTERACTIVE}" = 1 ]; then
                choose_existing_action
            else
                info "Existing install detected — updating (non-interactive)."
                SUBCOMMAND="update"
            fi
        else
            SUBCOMMAND="install"
        fi
    fi

    # Before anything is downloaded or written: never install over BirdNET-Pi's
    # files (OOB-03). Uninstall passes.
    refuse_birdnet_pi_host

    MODE="${SUBCOMMAND}"
    case "${SUBCOMMAND}" in
        install | update | reinstall) do_install ;;
        repair)                       do_repair ;;
        uninstall)                    do_uninstall ;;
        *)                            fatal "Unknown command: ${SUBCOMMAND}" ;;
    esac
}

main "$@"
