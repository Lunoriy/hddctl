#!/usr/bin/env bash
# Set up small loop-backed device-mapper fault targets for hddctl tests.
# Every setup path cleans up its loop device and dm target on failure.
set -euo pipefail

STATE_DIR="${HDDCTL_FAULT_DIR:-/tmp/hddctl-fault-inject}"
SIZE_MB=64
TMP_NAME=""
TMP_LOOP=""
TMP_IMAGE=""
TMP_SCSI=""

usage() {
    cat <<'EOF'
Usage: fault-inject.sh <command> [args]
  create <kind> <name> [size_mb] [delay_ms]
      kind: flakey | error | delay | linear
      Prints the /dev/mapper/<name> path. The device stays until cleanup.
  flakey-down <name>      Switch a flakey target to the down interval (I/O errors).
  flakey-up <name>        Switch a flakey target back to the up interval.
  set-error <name>        Reload an existing target as dm-error.
  set-linear <name>       Reload an existing target as dm-linear over its loop device.
  cleanup <name>          Remove the dm target, detach its loop, remove state.
  scsi-debug-create [size_mb]  Load scsi_debug and print the fake /dev/sdX.
  scsi-debug-cleanup      Unload scsi_debug.
Set HDDCTL_FAULT_DIR to choose the state/image directory.
EOF
}

die() {
    echo "fault-inject: $*" >&2
    exit 1
}

cleanup_temp() {
    if [ -n "$TMP_NAME" ]; then
        dmsetup remove "$TMP_NAME" >/dev/null 2>&1 || true
    fi
    if [ -n "$TMP_LOOP" ]; then
        losetup -d "$TMP_LOOP" >/dev/null 2>&1 || true
    fi
    if [ -n "$TMP_IMAGE" ]; then
        rm -f "$TMP_IMAGE"
    fi
    if [ -n "$TMP_SCSI" ]; then
        modprobe -r scsi_debug >/dev/null 2>&1 || true
    fi
}
trap cleanup_temp EXIT INT TERM

require_root() {
    [ "$(id -u)" -eq 0 ] || die "must run as root"
}

require_dm() {
    for tool in dmsetup losetup truncate; do
        command -v "$tool" >/dev/null 2>&1 || die "missing tool: $tool"
    done
    [ -e /dev/mapper/control ] || die "device-mapper control node /dev/mapper/control is missing"
}

valid_name() {
    [[ "$1" =~ ^[A-Za-z0-9_.-]+$ ]] || die "invalid target name: $1"
}

state_file() {
    echo "$STATE_DIR/$1.state"
}

load_state() {
    local name="$1"
    local state
    state="$(state_file "$name")"
    [ -f "$state" ] || die "no state for target $name"
    # shellcheck disable=SC1090
    . "$state"
    [ -n "${SECTORS:-}" ] || die "state for $name has no SECTORS"
    [ -n "${LOOP:-}" ] || die "state for $name has no LOOP"
}

reload_table() {
    local name="$1"
    local table="$2"
    dmsetup suspend --noflush "$name" >/dev/null
    if ! dmsetup reload "$name" --table "$table" >/dev/null; then
        dmsetup resume "$name" >/dev/null 2>&1 || true
        die "could not reload table for $name"
    fi
    dmsetup resume "$name" >/dev/null
}

wait_dm_node() {
    local name="$1"
    local node="/dev/mapper/$name"
    dmsetup mknodes "$name" >/dev/null 2>&1 || true
    for _ in $(seq 1 100); do
        [ -b "$node" ] && return 0
        sleep 0.05
    done
    die "device node $node did not appear"
}

cmd_create() {
    require_root
    require_dm
    local kind="${1:-}"
    local name="${2:-}"
    local size_mb="${3:-$SIZE_MB}"
    local delay_ms="${4:-100}"
    [ -n "$kind" ] && [ -n "$name" ] || die "usage: create <kind> <name> [size_mb] [delay_ms]"
    case "$kind" in
        flakey|error|delay|linear) ;;
        *) die "unknown kind: $kind" ;;
    esac
    valid_name "$name"
    [[ "$size_mb" =~ ^[0-9]+$ ]] && [ "$size_mb" -ge 8 ] || die "invalid size_mb: $size_mb"
    [[ "$delay_ms" =~ ^[0-9]+$ ]] || die "invalid delay_ms: $delay_ms"
    mkdir -p "$STATE_DIR"
    [ ! -e "$(state_file "$name")" ] || die "target $name already exists in $STATE_DIR"
    if dmsetup info "$name" >/dev/null 2>&1; then
        die "dm target $name already exists"
    fi
    local image="$STATE_DIR/$name.img"
    local loop
    local sectors=$((size_mb * 1024 * 1024 / 512))
    TMP_NAME="$name"
    TMP_IMAGE="$image"
    truncate -s "${size_mb}M" "$image"
    loop="$(losetup --find --show "$image")"
    TMP_LOOP="$loop"
    local table
    case "$kind" in
        flakey) table="0 $sectors flakey $loop 0 3600 1" ;;
        error) table="0 $sectors error" ;;
        delay) table="0 $sectors delay $loop 0 $delay_ms $delay_ms" ;;
        linear) table="0 $sectors linear $loop 0" ;;
    esac
    dmsetup create "$name" --table "$table" >/dev/null
    wait_dm_node "$name"
    {
        printf "KIND=%q\n" "$kind"
        printf "NAME=%q\n" "$name"
        printf "LOOP=%q\n" "$loop"
        printf "IMAGE=%q\n" "$image"
        printf "SECTORS=%q\n" "$sectors"
    } > "$(state_file "$name")"
    TMP_NAME=""
    TMP_LOOP=""
    TMP_IMAGE=""
    echo "/dev/mapper/$name"
}

cmd_flakey_down() {
    require_root
    require_dm
    local name="${1:?usage: flakey-down <name>}"
    valid_name "$name"
    load_state "$name"
    [ "$KIND" = "flakey" ] || die "target $name is not flakey"
    reload_table "$name" "0 $SECTORS flakey $LOOP 0 1 3600"
    # The new table is down after the one second up interval.
    sleep 2
}

cmd_flakey_up() {
    require_root
    require_dm
    local name="${1:?usage: flakey-up <name>}"
    valid_name "$name"
    load_state "$name"
    [ "$KIND" = "flakey" ] || die "target $name is not flakey"
    reload_table "$name" "0 $SECTORS flakey $LOOP 0 3600 1"
    sleep 1
}

cmd_set_table() {
    require_root
    require_dm
    local mode="$1"
    local name="${2:?usage: $mode <name>}"
    valid_name "$name"
    load_state "$name"
    reload_table "$name" "0 $SECTORS $mode"
    sleep 1
}

cmd_cleanup() {
    require_root
    require_dm
    local name="${1:?usage: cleanup <name>}"
    valid_name "$name"
    local state
    state="$(state_file "$name")"
    [ -f "$state" ] || return 0
    # shellcheck disable=SC1090
    . "$state"
    local failed=0
    if dmsetup info "$name" >/dev/null 2>&1; then
        if ! dmsetup remove "$name" >/dev/null 2>&1; then
            echo "fault-inject: could not remove dm target $name" >&2
            failed=1
        fi
    fi
    if [ -n "${LOOP:-}" ]; then
        if ! losetup -d "$LOOP" >/dev/null 2>&1; then
            echo "fault-inject: could not detach loop $LOOP" >&2
            failed=1
        fi
    fi
    rm -f "${IMAGE:-}" "$state"
    return "$failed"
}

cmd_scsi_debug_create() {
    require_root
    command -v modprobe >/dev/null 2>&1 || die "missing tool: modprobe"
    local size_mb="${1:-16}"
    [[ "$size_mb" =~ ^[0-9]+$ ]] && [ "$size_mb" -ge 8 ] || die "invalid size_mb: $size_mb"
    mkdir -p "$STATE_DIR"
    local state="$STATE_DIR/scsi_debug.state"
    [ ! -f "$state" ] || die "scsi_debug state already exists; run scsi-debug-cleanup first"
    TMP_SCSI=1
    modprobe scsi_debug dev_size_mb="$size_mb" >/dev/null
    local device=""
    for _ in $(seq 1 100); do
        for model in /sys/block/sd*/device/model; do
            [ -r "$model" ] || continue
            if grep -q "scsi_debug" "$model" 2>/dev/null; then
                local block
                block="$(basename "$(dirname "$(dirname "$model")")")"
                device="/dev/$block"
                break 2
            fi
        done
        sleep 0.05
    done
    [ -n "$device" ] || die "scsi_debug did not create a /dev/sdX disk"
    printf "DEVICE=%q\n" "$device" > "$state"
    TMP_SCSI=""
    echo "$device"
}

cmd_scsi_debug_cleanup() {
    require_root
    command -v modprobe >/dev/null 2>&1 || die "missing tool: modprobe"
    local state="$STATE_DIR/scsi_debug.state"
    if [ -f "$state" ]; then
        modprobe -r scsi_debug >/dev/null 2>&1 || die "could not unload scsi_debug (is it still in use?)"
        rm -f "$state"
    fi
}

subcommand="${1:-}"
[ -n "$subcommand" ] || {
    usage >&2
    exit 2
}
shift
case "$subcommand" in
    create) cmd_create "$@" ;;
    flakey-down) cmd_flakey_down "$@" ;;
    flakey-up) cmd_flakey_up "$@" ;;
    set-error) cmd_set_table error "$@" ;;
    set-linear) cmd_set_table linear "$@" ;;
    cleanup) cmd_cleanup "$@" ;;
    scsi-debug-create) cmd_scsi_debug_create "$@" ;;
    scsi-debug-cleanup) cmd_scsi_debug_cleanup "$@" ;;
    -h|--help|help) usage ;;
    *) usage >&2; exit 2 ;;
esac
