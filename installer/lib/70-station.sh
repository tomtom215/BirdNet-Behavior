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
