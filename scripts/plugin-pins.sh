#!/usr/bin/env bash
# bd-events-plugins-uniform-05zl7: build the four MCP Events adapters from the
# unified ../mcp-events monorepo into a caller-supplied data home. Git archive,
# not a checkout; npm ci and build run in the temp export, never in the working
# repo.
#
# Isolation: every install destination derives from the data-home argument.
# build/install/check/relocate/aside/stamp never touch the real HOME. The live
# ~/.gemini copy exists only because stack.sh install syncs it afterwards via
# sync-home; a bare `plugin-pins.sh build <tmpdir>` leaves HOME alone.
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
    # A plain data-home path like the other three adapters (never a dotdir,
    # never HOME): a sandboxed build stays inside the data home. stack.sh
    # install syncs this copy to the live ~/.gemini load path (sync_agy_to_home).
    agy-mcp-events) printf '%s/flywheel/plugins/agy-mcp-events\n' "$root" ;;
    *) echo "plugin-pins: unknown plugin $name" >&2; return 2 ;;
  esac
}

backup_root() { # one place for agy backups and retired legacy installs
  printf '%s/flywheel/plugin-backups' "${XDG_STATE_HOME:-$HOME/.local/state}"
}

relocate_agy_backups() { # root — move stale copies OUT of the data-home plugins dir; never delete
  local root="$1" plugins backup dest stamp
  plugins="$root/flywheel/plugins"
  [ -d "$plugins" ] || return 0
  for backup in "$plugins"/agy-mcp-events.backup.*; do
    [ -e "$backup" ] || continue
    stamp="$(date +%Y%m%d%H%M%S)-$$"
    dest="$(backup_root)/agy/$stamp/$(basename "$backup")"
    mkdir -p "${dest%/*}"
    mv "$backup" "$dest"
    echo "plugin-pins: moved stale $backup to $dest"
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
  echo "plugin-pins: moved aside $dest to $backup"
}

stamp_plugin_revision() { # dest rev — the installer owns the rev stamp for all paths
  local dest="$1" rev="$2"
  mkdir -p "$dest/dist"
  printf '%s\n' "$rev" > "$dest/dist/REVISION"
}

stamp_installed_revisions() { # root — stamp every pinned copy
  local root="$1" name dest rev
  rev="$(mcp_events_pin)"
  for name in $ADAPTER_NAMES; do
    dest="$(plugin_install_path "$root" "$name")"
    stamp_plugin_revision "$dest" "$rev"
  done
}

sync_agy_to_home() { # root — copy the data-home agy build to the live load path
  # The ONLY writer to the operator's HOME. stack.sh install calls this after
  # the data-home build; a bare build/prebuilt-install never touches HOME, so
  # a sandboxed data home cannot move the live plugin aside.
  local root="$1" src dest backup
  src="$(plugin_install_path "$root" agy-mcp-events)"
  dest="${HOME:?HOME must be set for the agy plugin target}/.gemini/config/plugins/mcp-events"
  [ "$src" != "$dest" ] || return 0
  [ -d "$src" ] || { echo "plugin-pins: no built agy copy at $src" >&2; return 1; }
  for backup in "${dest%/*}"/mcp-events.backup.*; do
    [ -e "$backup" ] || continue
    move_agy_plugin_aside "$backup"
  done
  mkdir -p "${dest%/*}"
  move_agy_plugin_aside "$dest"
  rm -rf "$dest"
  cp -R "$src" "$dest"
  echo "plugin-pins: agy live copy synced to $dest"
}

install_prebuilt_plugins() { # src-root -> install-root (no git, no npm)
  local src="$1" root="$2" dest
  [ -d "$src" ] || {
    echo "plugin-pins: prebuilt root missing: $src" >&2
    return 1
  }
  mkdir -p "$root"
  relocate_legacy "$root"
  relocate_agy_backups "$root"
  if [ "$src" != "$root" ]; then
    move_agy_plugin_aside "$(plugin_install_path "$root" agy-mcp-events)"
    cp -R "$src/." "$root/"
    # Old prebuilt layout carried agy under .gemini; fold it into the
    # canonical data-home path and drop the orphan.
    if [ -d "$src/.gemini/config/plugins/mcp-events" ]; then
      dest="$(plugin_install_path "$root" agy-mcp-events)"
      rm -rf "$dest"
      cp -R "$src/.gemini/config/plugins/mcp-events" "$dest"
      rm -rf "$root/.gemini/config/plugins/mcp-events"
      rmdir -p "$root/.gemini/config/plugins" 2>/dev/null || true
    fi
  fi
  stamp_installed_revisions "$root"
  check_plugin_pins_data "$root"
}

build_plugin_pins() { # root
  local root="$1" rev repo work src dest name
  [ -n "$root" ] || { echo "plugin-pins: empty data home" >&2; return 2; }
  mkdir -p "$root"
  relocate_legacy "$root"
  relocate_agy_backups "$root"
  rev="$(mcp_events_pin)"
  repo="$REAL_ROOT/../mcp-events"
  git -C "$repo" cat-file -e "$rev^{commit}" 2>/dev/null || {
    echo "plugin-pins: repo $repo has no pinned rev $rev" >&2
    return 1
  }
  work="$(mktemp -d "${TMPDIR:-/tmp}/flywheel-plugin-pins.XXXXXX")"
  # Self-clearing: a RETURN trap stays set after this function returns and
  # would fire again when the CALLER (stack.sh do_plugins) returns, where the
  # local $work is unset and set -u kills the install. Clear it on first fire.
  trap 'trap - RETURN; rm -rf "$work"' RETURN
  git -C "$repo" archive "$rev" | tar -x -C "$work"
  echo "plugin-pins: building mcp-events @ $rev from $repo"
  require_lockfile "$work" || return 1
  # The archive has no .git, so git rev-parse in write-revision.mjs would
  # print "fatal: not a git repository ... build rev unknown". Hand the pin
  # in; pi/opencode honor FLYWHEEL_PLUGIN_REV (the installer stamps it anyway).
  ( cd "$work" && npm ci --no-audit --no-fund && FLYWHEEL_PLUGIN_REV="$rev" npm run build ) || {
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
  done
  stamp_installed_revisions "$root"
  # Data-home only: the live ~/.gemini comparison runs after sync-home in
  # do_plugins, never inside build, so a stale live copy cannot fail the
  # build that would replace it.
  check_plugin_pins_data "$root"
}

check_plugin_pins_data() { # root — every data-home copy must have both hooks in its bundle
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
  plugins="$root/flywheel/plugins"
  for backup in "$plugins"/agy-mcp-events.backup.*; do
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

check_live_agy_copy() { # root — the synced ~/.gemini copy must be at the pin
  # Runs only in the full check (and install after sync-home), never inside
  # build: on a machine whose live agy predates the pin, build must still pass
  # so sync-home — the step that fixes exactly this — can run.
  local root="$1" rev home_agy home_loaded
  rev="$(mcp_events_pin)"
  home_agy="${HOME:-}/.gemini/config/plugins/mcp-events"
  if [ -n "${HOME:-}" ] && [ "$home_agy" != "$(plugin_install_path "$root" agy-mcp-events)" ] \
      && [ -d "$home_agy/dist" ]; then
    if [ -f "$home_agy/dist/REVISION" ]; then
      home_loaded="$(tr -d '[:space:]' < "$home_agy/dist/REVISION")"
    else
      home_loaded="missing"
    fi
    if [ "$home_loaded" != "$rev" ]; then
      echo "plugin-pins: live agy copy $home_agy is $home_loaded, pinned $rev: reinstall (stack.sh plugins syncs it)" >&2
      return 1
    fi
  fi
}

check_plugin_state_layout() { # root — every built adapter must store directly in its configured stateDir
  # Boots each installed adapter against a temp mcp-events.json and runs the
  # verifier's marker lookup plus the unified-layout contract (marker at
  # <stateDir>/load-marker.json, v1, stateDir field == configured). Catches a
  # layout regression at install instead of in live delivery.
  local root="$1"
  command -v node >/dev/null 2>&1 || { echo "plugin-pins: node required for state-layout check" >&2; return 1; }
  # The unbundled pi dist imports @mcp-events/core by package name; the
  # harness resolves it from the sibling checkout (same rev family as the
  # pin) through a symlink farm, so node needs --preserve-symlinks.
  local sibling_core="$PINS_ROOT/../mcp-events/packages/core"
  if [ -f "$sibling_core/package.json" ]; then
    export MCP_EVENTS_CORE_PKG="$sibling_core"
  fi
  node --preserve-symlinks "$PINS_ROOT/scripts/check-plugin-state-layout.mjs" "$root" || return 1
}

check_plugin_pins() { # root — data-home copies plus the synced live agy copy
  local root="$1"
  check_plugin_pins_data "$root" || return 1
  check_plugin_state_layout "$root" || return 1
  check_live_agy_copy "$root"
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
  case "${1:-}" in
    build) shift; build_plugin_pins "${1:?usage: plugin-pins.sh build <data-home>}" ;;
    check) shift; check_plugin_pins "${1:?usage: plugin-pins.sh check <data-home>}" ;;
    lockfile) shift; require_lockfile "${1:?usage: plugin-pins.sh lockfile <archive-dir>}" ;;
    prebuilt-install) shift; install_prebuilt_plugins "$1" "${2:?usage: plugin-pins.sh prebuilt-install <src> <root>}" ;;
    relocate) shift; relocate_legacy "${1:?usage: plugin-pins.sh relocate <data-home>}"; relocate_agy_backups "$1" ;;
    aside) shift; move_agy_plugin_aside "${1:?usage: plugin-pins.sh aside <dest>}" ;;
    stamp) shift; stamp_installed_revisions "${1:?usage: plugin-pins.sh stamp <data-home>}" ;;
    sync-home) shift; sync_agy_to_home "${1:?usage: plugin-pins.sh sync-home <data-home>}" ;;
    *) echo "usage: plugin-pins.sh {build|check|prebuilt-install|relocate|aside|stamp|sync-home} <dir>" >&2; exit 2 ;;
  esac
fi
