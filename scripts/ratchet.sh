#!/usr/bin/env bash
# Counts may only fall (bd-fence-ratchet-r3jxt). Each counter scans a fixed
# path set; a count above the baseline fails and prints the sites, a count
# below passes and prints the baseline line to lower.
#
#   scripts/ratchet.sh [--repo <dir>] [--baseline <file>] [--counts]
#
# --counts prints `name=count` for recalibrating scripts/ratchet.toml.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REPO="$ROOT"
BASELINE=""
COUNTS=0
while [ $# -gt 0 ]; do
    case "$1" in
        --repo) REPO="$2"; shift ;;
        --baseline) BASELINE="$2"; shift ;;
        --counts) COUNTS=1 ;;
        -h | --help) sed -n '2,10p' "$0"; exit 0 ;;
        *) echo "ratchet: unknown arg: $1" >&2; exit 2 ;;
    esac
    shift
done
BASELINE="${BASELINE:-$REPO/scripts/ratchet.toml}"

sleep_pat='thread::sleep|tokio::time::sleep|(^|[^A-Za-z0-9_])sleep\('
ignore_pat='#\[ignore'
legacy_pat='heal_tick_body|dead_dispatchers|install_doorbell_supervisor|cmd_doorbell_supervise|dev\.flywheel\.doorbell\.'

dirs_of() {
    local p
    for p in "$@"; do
        [ -d "$p" ] && printf '%s\n' "$p"
    done
}

test_files() {
    local roots=() p
    while IFS= read -r p; do roots+=("$p"); done < <(dirs_of "$REPO/tests" "$REPO"/crates/*/tests)
    [ "${#roots[@]}" -gt 0 ] || return 0
    find "${roots[@]}" -type f -name '*.rs' 2>/dev/null | sort
}

src_files() {
    local roots=() p
    while IFS= read -r p; do roots+=("$p"); done < <(dirs_of "$REPO/src" "$REPO"/crates/*/src)
    [ "${#roots[@]}" -gt 0 ] || return 0
    find "${roots[@]}" -type f -name '*.rs' 2>/dev/null | sort
}

# Sleeps in a src test module: the text after the file's last #[cfg(test)]
# marker (tests live at the end of src files; brace-walking miscounts braces in
# string literals).
src_test_sleeps() {
    local f
    while IFS= read -r f; do
        [ -n "$f" ] || continue
        awk '
{ line[NR] = $0; if ($0 ~ /#\[cfg\(test\)\]/) last = NR }
END {
    for (i = last + 1; i <= NR; i++) {
        if (line[i] ~ /thread::sleep|tokio::time::sleep|(^|[^A-Za-z0-9_])sleep\(/) print FILENAME ":" i ":" line[i]
    }
}' "$f"
    done < <(src_files)
}

sites_test_sleeps() {
    local f
    while IFS= read -r f; do
        [ -n "$f" ] || continue
        grep -nE "$sleep_pat" "$f" 2>/dev/null | sed "s|^|$f:|" || true
    done < <(test_files)
    src_test_sleeps
}

sites_retry_masks() {
    local f
    while IFS= read -r f; do
        [ -n "$f" ] || continue
        awk -v pat="$sleep_pat" '
{ line[NR] = $0 }
END {
    for (i = 1; i <= NR; i++) {
        if (line[i] ~ /for _ in 0\.\./) {
            for (j = i + 1; j <= i + 20 && j <= NR; j++) {
                if (line[j] ~ /sleep/) { print FILENAME ":" i ":" line[i]; break }
            }
        }
    }
}' "$f"
    done < <(test_files)
}

sites_ignores() {
    local f
    { src_files; test_files; } | while IFS= read -r f; do
        case "$f" in */tests/live_*.rs) continue ;; esac
        grep -nE "$ignore_pat" "$f" 2>/dev/null | sed "s|^|$f:|" || true
    done
}

sites_legacy_wake() {
    local f
    { src_files; test_files; find "$REPO/scripts" -type f -name '*.sh' ! -name 'ratchet.sh' 2>/dev/null | sort; } |
        while IFS= read -r f; do
            [ -n "$f" ] || continue
            grep -nE "$legacy_pat" "$f" 2>/dev/null | sed "s|^|$f:|" || true
        done
}

sites_of() {
    case "$1" in
        test_sleeps) sites_test_sleeps ;;
        retry_masks) sites_retry_masks ;;
        ignores) sites_ignores ;;
        legacy_wake) sites_legacy_wake ;;
        *) return 1 ;;
    esac
}

baseline_of() {
    [ -f "$BASELINE" ] || {
        printf '0'
        return
    }
    sed -n "s/^[[:space:]]*$1[[:space:]]*=[[:space:]]*\([0-9][0-9]*\).*/\1/p" "$BASELINE" | head -1
}

if [ "$COUNTS" = 1 ]; then
    for name in test_sleeps retry_masks ignores legacy_wake; do
        printf '%s=%s\n' "$name" "$(sites_of "$name" | grep -c . || true)"
    done
    exit 0
fi

rc=0
for name in test_sleeps retry_masks ignores legacy_wake; do
    sites="$(sites_of "$name")"
    count="$(printf '%s\n' "$sites" | grep -c . || true)"
    baseline="$(baseline_of "$name")"
    baseline="${baseline:-0}"
    if [ "$count" -gt "$baseline" ]; then
        printf 'ratchet: %s: %s sites (baseline %s)\n' "$name" "$count" "$baseline" >&2
        printf '%s\n' "$sites" | tail -n 40 >&2
        rc=1
    elif [ "$count" -lt "$baseline" ]; then
        printf 'ratchet: %s: %s < %s; lower it: scripts/ratchet.toml: %s = %s\n' \
            "$name" "$count" "$baseline" "$name" "$count"
    fi
done
exit "$rc"
