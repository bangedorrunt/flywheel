#!/usr/bin/env bash
# bd-events-plugins-uniform-05zl7: build the four MCP Events adapters from the
# unified ../mcp-events monorepo into a caller-supplied data home. Git archive,
# not a checkout; npm ci and build run in the temp export, never in the working
# repo.
set -euo pipefail

PINS_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# clean-proof runs from an export; the git objects live in the real repo.
REAL_ROOT="${CLEAN_PROOF_REPO_ROOT:-$PINS_ROOT}"
# shellcheck source=proof-lib.sh
. "$PINS_ROOT/scripts/proof-lib.sh"

# Adapter name -> install artifact inside mcp-events archive.
adapter_build_src() { # name -> subdir inside the archive
  case "$1" in
    claude-mcp-events) printf 'adapters/claude/plugins/mcp-events\n' ;;
    agy-mcp-events) printf 'adapters/agy/plugins/mcp-events\n' ;;
    pi-mcp-events) printf 'adapters/pi\n' ;;
    opencode-mcp-events) printf 'adapters/opencode\n' ;;
    *) echo "plugin-pins: unknown adapter $1" >&2; return 2 ;;
  esac
}

ADAPTER_NAMES="claude-mcp-events pi-mcp-events opencode-mcp-events agy-mcp-events"

require_lockfile() { # archive dir — npm ci needs the committed lockfile
  [ -f "$1/package-lock.json" ] || {
    echo "plugin-pins: archive has no package-lock.json: $1" >&2
    return 1
  }
}

mcp_events_pin() { # -> rev
  local rel rev
  while IFS=$'\t' read -r rel rev; do
    [ "${rel##*/}" = "mcp-events" ] && { printf '%s\n' "$rev"; return 0; }
  done < <(proof_siblings "$PINS_ROOT")
  echo "plugin-pins: no proof.toml pin for ../mcp-events" >&2
  return 2
}

plugin_pin() { # name -> rev (all adapters share monorepo rev)
  case "$1" in
    claude-mcp-events|pi-mcp-events|opencode-mcp-events|agy-mcp-events) mcp_events_pin ;;
    *) echo "plugin-pins: unknown plugin $1" >&2; return 2 ;;
  esac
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

backup_root() { # one place for agy backups and retired legacy installs
  printf '%s/flywheel/plugin-backups' "${XDG_STATE_HOME:-$HOME/.local/state}"
}

relocate_agy_backups() { # move stale copies OUT of the plugins dir; never delete
  local plugins backup dest stamp
  plugins="${HOME:?HOME must be set for the agy plugin target}/.gemini/config/plugins"
  [ -d "$plugins" ] || return 0
  for backup in "$plugins"/mcp-events.backup.*; do
    [ -e "$backup" ] || continue
    stamp="$(date +%Y%m%d%H%M%S)-$$"
    dest="$(backup_root)/agy/$stamp/$(basename "$backup")"
    mkdir -p "${dest%/*}"
    mv "$backup" "$dest"
    echo "plugin-pins: moved agy backup to $dest"
  done
}

relocate_legacy() { # data home — retired hooks/extensions must not stay loadable
  local root="$1" src dest stamp
  for src in "$root/flywheel/plugins/claude-flywheel" \
             "$root/flywheel/extensions/pi-flywheel-events"; do
    [ -d "$src" ] || continue
    stamp="$(date +%Y%m%d%H%M%S)-$$"
    dest="$(backup_root)/legacy/$stamp/$(basename "$src")"
    mkdir -p "${dest%/*}"
    mv "$src" "$dest"
    echo "plugin-pins: moved stale legacy install to $dest"
  done
}

move_agy_plugin_aside() { # one backup path for BOTH install paths
  local dest="$1" backup
  [ -d "$dest" ] || return 0
  backup="$(backup_root)/agy/$(date +%Y%m%d%H%M%S)-$$/mcp-events"
  mkdir -p "${backup%/*}"
  mv "$dest" "$backup"
  echo "plugin-pins: previous agy plugin moved to $backup"
}

stamp_plugin_revision() { # dest rev — the installer owns the rev stamp for all paths
  local dest="$1" rev="$2"
  mkdir -p "$dest/dist"
  printf '%s\n' "$rev" > "$dest/dist/REVISION"
}

stamp_installed_revisions() { # root — stamp every pinned copy, including the agy mirror
  local root="$1" name dest mirror rev
  rev="$(mcp_events_pin)"
  for name in $ADAPTER_NAMES; do
    dest="$(plugin_install_path "$root" "$name")"
    stamp_plugin_revision "$dest" "$rev"
    if [ "$name" = "agy-mcp-events" ]; then
      mirror="$root/.gemini/config/plugins/mcp-events"
      if [ "$mirror" != "$dest" ] && [ -d "$mirror" ]; then
        stamp_plugin_revision "$mirror" "$rev"
      fi
    fi
  done
}

install_prebuilt_plugins() { # src-root -> install-root (no git, no npm)
  local src="$1" root="$2" dest
  [ -d "$src" ] || {
    echo "plugin-pins: prebuilt root missing: $src" >&2
    return 1
  }
  mkdir -p "$root"
  relocate_legacy "$root"
  relocate_agy_backups
  if [ "$src" != "$root" ]; then
    cp -R "$src/." "$root/"
  fi
  if [ -d "$src/.gemini/config/plugins/mcp-events" ]; then
    dest="$(plugin_install_path "$root" agy-mcp-events)"
    mkdir -p "${dest%/*}"
    move_agy_plugin_aside "$dest"
    rm -rf "$dest"
    cp -R "$src/.gemini/config/plugins/mcp-events" "$dest"
  fi
  stamp_installed_revisions "$root"
  check_plugin_pins "$root"
}

build_plugin_pins() { # root
  local root="$1" rev repo work src dest mirror name
  [ -n "$root" ] || { echo "plugin-pins: empty data home" >&2; return 2; }
  mkdir -p "$root"
  relocate_legacy "$root"
  relocate_agy_backups
  rev="$(mcp_events_pin)"
  repo="$REAL_ROOT/../mcp-events"
  git -C "$repo" cat-file -e "$rev^{commit}" 2>/dev/null || {
    echo "plugin-pins: repo $repo has no pinned rev $rev" >&2
    return 1
  }
  work="$(mktemp -d "${TMPDIR:-/tmp}/flywheel-plugin-pins.XXXXXX")"
  trap 'rm -rf "$work"' RETURN
  git -C "$repo" archive "$rev" | tar -x -C "$work"
  echo "plugin-pins: building mcp-events @ $rev from $repo"
  require_lockfile "$work" || return 1
  ( cd "$work" && npm ci --no-audit --no-fund && npm run build ) || {
    echo "plugin-pins: build failed for mcp-events @ $rev" >&2
    return 1
  }
  for name in $ADAPTER_NAMES; do
    src="$work/$(adapter_build_src "$name")"
    [ -d "$src" ] || {
      echo "plugin-pins: missing adapter artifact $src" >&2
      return 1
    }
    dest="$(plugin_install_path "$root" "$name")"
    mkdir -p "${dest%/*}"
    if [ "$name" = "agy-mcp-events" ]; then
      move_agy_plugin_aside "$dest"
    fi
    rm -rf "$dest"
    cp -R "$src" "$dest"
    if [ "$name" = "agy-mcp-events" ]; then
      mirror="$root/.gemini/config/plugins/mcp-events"
      if [ "$mirror" != "$dest" ]; then
        mkdir -p "${mirror%/*}"
        rm -rf "$mirror"
        cp -R "$dest" "$mirror"
      fi
    fi
  done
  stamp_installed_revisions "$root"
  check_plugin_pins "$root"
}

check_plugin_pins() { # root — every copy must have both hooks in its bundle
  local root="$1" name dest plugins backup legacy rev pin loaded
  rev="$(mcp_events_pin)"
  for name in $ADAPTER_NAMES; do
    pin="$rev"
    dest="$(plugin_install_path "$root" "$name")"
    [ -d "$dest/dist" ] || { echo "plugin-pins: missing install $dest" >&2; return 1; }
    grep -Rqs 'tokenFile' "$dest/dist" || {
      echo "plugin-pins: $name bundle has no tokenFile" >&2; return 1; }
    grep -Rqs 'MCP_EVENTS_DELIVERY_LOG' "$dest/dist" || {
      echo "plugin-pins: $name bundle has no delivery-log hook" >&2; return 1; }
    if [ -f "$dest/dist/REVISION" ]; then
      loaded="$(tr -d '[:space:]' < "$dest/dist/REVISION")"
    else
      loaded="missing"
    fi
    if [ "$loaded" != "$pin" ]; then
      echo "plugin-pins: $name installed build $loaded, pinned $pin: reinstall from the pin" >&2
      return 1
    fi
    echo "plugin-pins: $name loads from $dest @ $pin"
  done
  plugins="${HOME:-}/.gemini/config/plugins"
  for backup in "$plugins"/mcp-events.backup.*; do
    [ -e "$backup" ] || continue
    echo "plugin-pins: agy backup still in plugins dir: $backup" >&2
    return 1
  done
  for legacy in "$root/flywheel/plugins/claude-flywheel" \
                "$root/flywheel/extensions/pi-flywheel-events"; do
    [ -d "$legacy" ] || continue
    echo "plugin-pins: stale legacy install still loadable: $legacy" >&2
    return 1
  done
  echo "plugin-pins: backups and retired installs live outside the load paths"
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
  case "${1:-}" in
    build) shift; build_plugin_pins "${1:?usage: plugin-pins.sh build <data-home>}" ;;
    check) shift; check_plugin_pins "${1:?usage: plugin-pins.sh check <data-home>}" ;;
    lockfile) shift; require_lockfile "${1:?usage: plugin-pins.sh lockfile <archive-dir>}" ;;
    prebuilt-install) shift; install_prebuilt_plugins "$1" "${2:?usage: plugin-pins.sh prebuilt-install <src> <root>}" ;;
    relocate) shift; relocate_legacy "${1:?usage: plugin-pins.sh relocate <data-home>}"; relocate_agy_backups ;;
    aside) shift; move_agy_plugin_aside "${1:?usage: plugin-pins.sh aside <dest>}" ;;
    stamp) shift; stamp_installed_revisions "${1:?usage: plugin-pins.sh stamp <data-home>}" ;;
    *) echo "usage: plugin-pins.sh {build|check|prebuilt-install|relocate|aside|stamp} <dir>" >&2; exit 2 ;;
  esac
fi
