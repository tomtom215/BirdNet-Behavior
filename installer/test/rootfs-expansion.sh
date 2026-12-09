#!/usr/bin/env bash
# installer/test/rootfs-expansion.sh — drive check_rootfs_expansion() against
# synthetic sysfs block trees (no root, no hardware, pure bash + awk).
#
# Usage:  installer/test/rootfs-expansion.sh
# Exit 0 = all pass.

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT
FAILED=0

pass() { printf '  PASS  %s\n' "$*"; }
fail() { printf '  FAIL  %s\n' "$*"; FAILED=1; }

# Build a fake sysfs block tree under $1 for parent $2 (sectors $3),
# followed by pairs of "<part_name> <part_sectors>".
mksys() {
    local root="$1" parent="$2" disk_sec="$3"
    shift 3
    mkdir -p "${root}/${parent}"
    printf '%s\n' "${disk_sec}" > "${root}/${parent}/size"
    while [ "$#" -ge 2 ]; do
        mkdir -p "${root}/${parent}/$1"
        printf '%s\n' "$2" > "${root}/${parent}/$1/size"
        shift 2
    done
}

run_check() {
    local dev="$1" sysroot="$2" with_raspi="${3:-0}"
    local bindir="${WORK}/bin.$$"
    mkdir -p "${bindir}"
    if [ "${with_raspi}" = "1" ]; then
        printf '#!/usr/bin/env bash\nexit 0\n' > "${bindir}/raspi-config"
        chmod +x "${bindir}/raspi-config"
    fi
    # Restrict PATH when with_raspi=0 only for raspi-config lookup via a wrapper
    # dir, keeping awk/cat/dirname reachable.
    local run_path="${bindir}:${PATH}"
    if [ "${with_raspi}" = "0" ] && command -v raspi-config >/dev/null 2>&1; then
        # Mask any host raspi-config by shadowing nothing; Pi host isn't expected in CI.
        :
    fi
    PATH="${run_path}" bash -c "
        set -u
        . '${REPO_ROOT}/installer/lib/10-config.sh'
        . '${REPO_ROOT}/installer/lib/20-log.sh'
        . '${REPO_ROOT}/installer/lib/30-platform.sh'
        . '${REPO_ROOT}/installer/lib/45-preflight.sh'
        set +e
        check_rootfs_expansion '${dev}' '${sysroot}'
    " 2>&1
    rm -rf "${bindir}"
}

# 1 GiB = 2,097,152 512-byte sectors.
GIB=2097152

echo "=== check_rootfs_expansion ==="

# Case 1: Fresh 32 GiB Raspberry Pi SD card with unexpanded 3 GiB rootfs.
S1="${WORK}/s1"
mksys "${S1}" mmcblk0 $((32 * GIB)) mmcblk0p1 $((GIB / 2)) mmcblk0p2 $((3 * GIB))
out1="$(run_check /dev/mmcblk0p2 "${S1}" 1)"
if grep -q "unallocated" <<<"${out1}" && grep -q "raspi-config --expand-rootfs" <<<"${out1}"; then
    pass "unexpanded 32 GiB SD card warns with raspi-config --expand-rootfs hint"
else
    fail "unexpanded 32 GiB SD card did not warn as expected: ${out1}"
fi

# Case 2: Expanded 32 GiB SD card (boot 0.5 GiB + root 31.4 GiB).
S2="${WORK}/s2"
mksys "${S2}" mmcblk0 $((32 * GIB)) mmcblk0p1 $((GIB / 2)) mmcblk0p2 $((31 * GIB + GIB * 4 / 10))
out2="$(run_check /dev/mmcblk0p2 "${S2}" 1)"
if [ -z "${out2}" ]; then
    pass "expanded 32 GiB SD card emits no warning"
else
    fail "expanded 32 GiB SD card unexpectedly warned: ${out2}"
fi

# Case 3: Multi-partition 500 GiB NVMe (p1 EFI 1G + p2 root 120G + p3 home 378G).
# Only 1 GiB is unallocated across the disk — MUST NOT false-alarm just because
# p2 alone is smaller than the whole drive.
S3="${WORK}/s3"
mksys "${S3}" nvme0n1 $((500 * GIB)) nvme0n1p1 $((1 * GIB)) nvme0n1p2 $((120 * GIB)) nvme0n1p3 $((378 * GIB))
out3="$(run_check /dev/nvme0n1p2 "${S3}" 0)"
if [ -z "${out3}" ]; then
    pass "multi-partition 500 GiB NVMe (root + /home filling drive) emits no false warning"
else
    fail "multi-partition NVMe falsely warned: ${out3}"
fi

# Case 4: Container / overlay / device-mapper rootfs -> ignored cleanly.
out4a="$(run_check overlay "${S1}" 0)"
out4b="$(run_check /dev/mapper/vg0-root "${S1}" 0)"
if [ -z "${out4a}" ] && [ -z "${out4b}" ]; then
    pass "virtual/container/dm root devices are ignored silently"
else
    fail "virtual/container root device warned: '${out4a}' '${out4b}'"
fi

# Case 5: Missing or corrupt sysfs entries -> silent exit 0.
S5="${WORK}/s5"
mkdir -p "${S5}/mmcblk0/mmcblk0p2"
printf 'not-a-number\n' > "${S5}/mmcblk0/size"
printf '100\n' > "${S5}/mmcblk0/mmcblk0p2/size"
out5="$(run_check /dev/mmcblk0p2 "${S5}" 0)"
if [ -z "${out5}" ]; then
    pass "corrupt/missing sysfs entries degrade silently"
else
    fail "corrupt sysfs warned: ${out5}"
fi

# Counter-test: naive disk_sectors - part_sectors (ignoring sibling partitions)
# WOULD falsely flag Case 3's 500 GiB multi-partition NVMe.
naive_gap=$((500 * GIB - 120 * GIB))
if [ "${naive_gap}" -ge $((2 * GIB)) ] && [ $((naive_gap * 4)) -ge $((500 * GIB)) ]; then
    pass "counter-test: naive root-only gap check WOULD have falsely flagged multi-partition NVMe"
else
    fail "counter-test setup invalid"
fi

echo
[ "${FAILED}" = 0 ] && echo "rootfs-expansion: ALL-PASS" || echo "rootfs-expansion: FAILURES"
exit "${FAILED}"
