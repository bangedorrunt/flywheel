#!/usr/bin/env bash
# bd-events-plugin-pins-5h110: build the four reviewed events-plugin revisions
# into a caller-supplied data home. Git archive, not a checkout; npm ci and the
# build run in the temp export, never in the working plugin repos.
set -euo pipefail

PINS_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# clean-proof runs from an export; the git objects live in the real repo.
REAL_ROOT="${CLEAN_PROOF_REPO_ROOT:-$PINS_ROOT}"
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

require_lockfile() { # archive dir — npm ci needs the committed lockfile
  [ -f "$1/package-lock.json" ] || {
    echo "plugin-pins: archive has no package-lock.json: $1" >&2
    return 1
  }
}

plugin_build_src() { # name -> subdir inside the archive
  case "$1" in
    claude-mcp-events|agy-mcp-events) printf 'plugins/mcp-events\n' ;;
    *) printf '.\n' ;;
  esac
}

install_prebuilt_plugins() { # src-root -> install-root (no git, no npm)
  local src="$1" root="$2" dest backup
  [ -d "$src" ] || {
    echo "plugin-pins: prebuilt root missing: $src" >&2
    return 1
  }
  mkdir -p "$root"
  if [ "$src" != "$root" ]; then
    cp -R "$src/." "$root/"
  fi
  if [ -d "$src/.gemini/config/plugins/mcp-events" ]; then
    dest="$(plugin_install_path "$root" agy-mcp-events)"
    mkdir -p "${dest%/*}"
    if [ -d "$dest" ]; then
      backup="$dest.backup.$(date +%Y%m%d%H%M%S)"
      mv "$dest" "$backup"
      echo "plugin-pins: previous agy plugin moved to $backup"
    fi
    rm -rf "$dest"
    cp -R "$src/.gemini/config/plugins/mcp-events" "$dest"
  fi
  check_plugin_pins "$root"
}

build_plugin_pins() { # root
  local root="$1" name rev repo work src dest backup mirror
  [ -n "$root" ] || { echo "plugin-pins: empty data home" >&2; return 2; }
  # A build ALWAYS archives and builds the pinned rev. Prebuilt copies are an
  # install-only path (install_prebuilt_plugins), never a build shortcut.
  work="$(mktemp -d "${TMPDIR:-/tmp}/flywheel-plugin-pins.XXXXXX")"
  for name in $PLUGIN_NAMES; do
    rev="$(plugin_pin "$name")"
    repo="$REAL_ROOT/../$name"
    git -C "$repo" cat-file -e "$rev^{commit}" 2>/dev/null || {
      echo "plugin-pins: repo $repo has no pinned rev $rev" >&2
      rm -rf "$work"
      return 1
    }
    git -C "$repo" archive "$rev" | tar -x -C "$work"
    echo "plugin-pins: building $name @ $rev from $repo"
    require_lockfile "$work" || {
      rm -rf "$work"
      return 1
    }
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
    if [ "$name" = "agy-mcp-events" ]; then
      # A transport mirror so a prebuilt data home can install agy under a
      # different HOME without rebuilding.
      mirror="$root/.gemini/config/plugins/mcp-events"
      if [ "$mirror" != "$dest" ]; then
        mkdir -p "${mirror%/*}"
        rm -rf "$mirror"
        cp -R "$dest" "$mirror"
      fi
    fi
    rm -rf "$work"
    work="$(mktemp -d "${TMPDIR:-/tmp}/flywheel-plugin-pins.XXXXXX")"
  done
  rm -rf "$work"
  check_plugin_pins "$root"
}

check_plugin_pins() { # root — every copy must have both hooks in its bundle
  local root="$1" name dest
  for name in $PLUGIN_NAMES; do
    dest="$(plugin_install_path "$root" "$name")"
    [ -d "$dest/dist" ] || { echo "plugin-pins: missing install $dest" >&2; return 1; }
    grep -Rqs 'tokenFile' "$dest/dist" || {
      echo "plugin-pins: $name bundle has no tokenFile" >&2; return 1; }
    grep -Rqs 'MCP_EVENTS_DELIVERY_LOG' "$dest/dist" || {
      echo "plugin-pins: $name bundle has no delivery-log hook" >&2; return 1; }
  done
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
  case "${1:-}" in
    build) shift; build_plugin_pins "${1:?usage: plugin-pins.sh build <data-home>}" ;;
    check) shift; check_plugin_pins "${1:?usage: plugin-pins.sh check <data-home>}" ;;
    lockfile) shift; require_lockfile "${1:?usage: plugin-pins.sh lockfile <archive-dir>}" ;;
    prebuilt-install) shift; install_prebuilt_plugins "$1" "${2:?usage: plugin-pins.sh prebuilt-install <src> <root>}" ;;
    *) echo "usage: plugin-pins.sh {build|check|lockfile|prebuilt-install} <dir>" >&2; exit 2 ;;
  esac
fi
