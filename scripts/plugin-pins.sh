#!/usr/bin/env bash
# bd-events-plugin-pins-5h110: build the four reviewed events-plugin revisions
# into a caller-supplied data home. Git archive, not a checkout; npm ci and the
# build run in the temp export, never in the working plugin repos.
set -euo pipefail

PINS_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=proof-lib.sh
. "$PINS_ROOT/scripts/proof-lib.sh"

PLUGIN_NAMES="claude-mcp-events pi-mcp-events opencode-mcp-events agy-mcp-events"

plugin_pin() { # name -> rev
  local name="$1" rel rev
  while IFS=$'\t' read -r rel rev; do
    [ "${rel##*/}" = "$name" ] && { printf '%s\n' "$rev"; return 0; }
  done < <(proof_siblings "$PINS_ROOT")
  echo "plugin-pins: no proof.toml pin for $name" >&2
  return 2
}

plugin_install_path() { # root name -> absolute-ish path
  local root="$1" name="$2"
  case "$name" in
    claude-mcp-events) printf '%s/flywheel/plugins/claude-mcp-events\n' "$root" ;;
    pi-mcp-events) printf '%s/flywheel/extensions/pi-mcp-events\n' "$root" ;;
    opencode-mcp-events) printf '%s/flywheel/plugins/opencode-mcp-events\n' "$root" ;;
    agy-mcp-events) printf '%s/.gemini/config/plugins/mcp-events\n' "${HOME:?HOME must be set for the agy plugin target}" ;;
    *) echo "plugin-pins: unknown plugin $name" >&2; return 2 ;;
  esac
}

plugin_build_src() { # name -> subdir inside the archive
  case "$1" in
    claude-mcp-events|agy-mcp-events) printf 'plugins/mcp-events\n' ;;
    *) printf '.\n' ;;
  esac
}

build_plugin_pins() { # root
  local root="$1" name rev repo work src dest backup
  [ -n "$root" ] || { echo "plugin-pins: empty data home" >&2; return 2; }
  work="$(mktemp -d "${TMPDIR:-/tmp}/flywheel-plugin-pins.XXXXXX")"
  for name in $PLUGIN_NAMES; do
    rev="$(plugin_pin "$name")"
    repo="$(cd "$PINS_ROOT/../$name" && pwd)"
    git -C "$repo" archive "$rev" | tar -x -C "$work"
    echo "plugin-pins: building $name @ $rev"
    ( cd "$work" && npm ci --no-audit --no-fund && npm run build ) || {
      rm -rf "$work"
      echo "plugin-pins: build failed for $name @ $rev" >&2
      return 1
    }
    src="$work/$(plugin_build_src "$name")"
    dest="$(plugin_install_path "$root" "$name")"
    mkdir -p "${dest%/*}"
    if [ "$name" = "agy-mcp-events" ] && [ -d "$dest" ]; then
      backup="$dest.backup.$(date +%Y%m%d%H%M%S)"
      mv "$dest" "$backup"
      echo "plugin-pins: previous agy plugin moved to $backup"
    fi
    rm -rf "$dest"
    cp -R "$src" "$dest"
    rm -rf "$work"
    work="$(mktemp -d "${TMPDIR:-/tmp}/flywheel-plugin-pins.XXXXXX")"
  done
  rm -rf "$work"
  check_plugin_pins "$root"
}

check_plugin_pins() { # root — fail fast on a missing or unreviewed copy
  local root="$1" name dest marker
  for name in $PLUGIN_NAMES; do
    dest="$(plugin_install_path "$root" "$name")"
    [ -d "$dest" ] || { echo "plugin-pins: missing install $dest" >&2; return 1; }
    case "$name" in
      claude-mcp-events)
        [ -f "$dest/dist/bridge.mjs" ] || { echo "plugin-pins: no claude bridge in $dest" >&2; return 1; }
        grep -q 'MCP_EVENTS_DELIVERY_LOG' "$dest/dist/bridge.mjs" || {
          echo "plugin-pins: claude bridge has no delivery-log hook" >&2; return 1; } ;;
      agy-mcp-events)
        [ -f "$dest/dist/bridge.mjs" ] || { echo "plugin-pins: no agy bridge in $dest" >&2; return 1; }
        grep -q 'MCP_EVENTS_CONFIG' "$dest/dist/bridge.mjs" || {
          echo "plugin-pins: agy bridge has no config hook" >&2; return 1; } ;;
      *)
        [ -d "$dest/dist" ] || { echo "plugin-pins: no dist in $dest" >&2; return 1; }
        grep -Rqs 'tokenFile' "$dest/dist" || {
          echo "plugin-pins: $name bundle has no tokenFile support" >&2; return 1; } ;;
    esac
  done
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
  case "${1:-}" in
    build) shift; build_plugin_pins "${1:?usage: plugin-pins.sh build <data-home>}" ;;
    check) shift; check_plugin_pins "${1:?usage: plugin-pins.sh check <data-home>}" ;;
    *) echo "usage: plugin-pins.sh {build|check} <data-home>" >&2; exit 2 ;;
  esac
fi
