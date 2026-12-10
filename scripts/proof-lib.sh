#!/usr/bin/env bash
# Helpers shared by scripts/clean-proof.sh and scripts/proof-selftest.sh
# (bd-v6j35). Sourced, never executed. Every function is side-effect free
# unless its name says otherwise.

# proof_toml <repo-root> [<rev>]
# The proof.toml a proof of <rev> must use. With a rev the blob is read from
# that commit, so another lane's dirty pin cannot move what "proved at <sha>"
# covers (bd-gmrxv); without one the working copy is the input by definition.
proof_toml() {
  local root="$1" rev="${2:-}"
  if [ -n "$rev" ]; then
    git -C "$root" show "$rev:proof.toml" 2>/dev/null || true
  elif [ -f "$root/proof.toml" ]; then
    cat "$root/proof.toml"
  fi
}

# proof_siblings <repo-root> [<rev>]
# Print one `path<TAB>rev` line per [[sibling]] in the proof.toml of <rev>
# (bd-gmrxv), or in the working tree when no rev is given.
# No file, or no [[sibling]] block: print nothing (single-repo project).
proof_siblings() {
  local root="$1" rev="${2:-}"
  proof_toml "$root" "$rev" | awk '
    /^\[\[sibling\]\]/ { if (path != "") print path "\t" rev; path=""; rev=""; in_block=1; next }
    /^\[/ { if (path != "") print path "\t" rev; path=""; rev=""; in_block=0; next }
    in_block && /^[[:space:]]*path[[:space:]]*=/ { v=$0; sub(/^[^=]*=[[:space:]]*"/,"",v); sub(/".*/,"",v); path=v }
    in_block && /^[[:space:]]*rev[[:space:]]*=/ { v=$0; sub(/^[^=]*=[[:space:]]*"/,"",v); sub(/".*/,"",v); rev=v }
    END { if (path != "") print path "\t" rev }
  '
}

# plugin_pins_guard <repo-root>
# Decide the plugin-pins step for a checkout; print exactly one word.
#   run       ../mcp-events is present; build the pinned adapters from it.
#   missing   proof.toml pins ../mcp-events but the directory is absent: fail loudly.
#   unpinned  neither present nor pinned; the step has nothing to prove.
# bd-events-plugins-uniform-05zl7: the unified monorepo replaced the four
# per-adapter sibling checkouts; gating on those always skips the step now.
plugin_pins_guard() {
  local root="$1"
  if [ -d "$root/../mcp-events" ]; then printf 'run\n'; return 0; fi
  if proof_siblings "$root" | cut -f1 | grep -qxF '../mcp-events'; then printf 'missing\n'; return 0; fi
  printf 'unpinned\n'
}

# proof_git: git with worktree-hook env stripped. A pre-commit hook inherits
# GIT_DIR pointing at the worktree's gitdir; `git -C <repo>` still honours it,
# so a sibling pin would be read from the WRONG repo (bd-1umbz). Resolving from
# the path is correct for both the main repo and pinned siblings.
proof_git() {
  env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE -u GIT_COMMON_DIR \
      -u GIT_OBJECT_DIRECTORY -u GIT_ALTERNATE_OBJECT_DIRECTORIES \
      git "$@"
}

# proof_archive <source-repo> <rev> <dest-dir>
# Extract one revision from git objects into <dest-dir> (created). Fails loud
# if the rev is not in that repo.
proof_archive() {
  local repo="$1" rev="$2" dest="$3"
  proof_git -C "$repo" cat-file -e "${rev}^{commit}" 2>/dev/null \
    || { echo "proof: rev $rev not found in $repo" >&2; return 1; }
  mkdir -p "$dest"
  proof_git -C "$repo" archive "$rev" | tar -x -C "$dest"
}

# proof_write_receipt <receipt> <ok:0|1> <sha> <short> <stamp> <mode> <tmpdir>
#                     <failed-step> <steps> <statuses> <siblings> <step-secs>
# Write the machine-readable proof receipt (flywheel-clean-proof.v1).
proof_write_receipt() {
  PROOF_RECEIPT="$1" PROOF_OK="$2" PROOF_SHA="$3" PROOF_SHORT="$4" \
  PROOF_STAMP="$5" PROOF_MODE="$6" PROOF_TMP="$7" PROOF_FAILED="$8" \
  PROOF_STEPS="$9" PROOF_STATUSES="${10}" PROOF_SIBLINGS="${11}" \
  PROOF_STEP_SECS="${12:-}" \
  PROOF_DRIVER_SHA="${CLEAN_PROOF_DRIVER_SHA:-}" PROOF_FAILED_TESTS_FILE="${PROOF_FAILED_TESTS_FILE:-}" python3 - <<'PY'
import json, os

def lines(key):
    return [x for x in os.environ.get(key, "").splitlines() if x]

secs = lines("PROOF_STEP_SECS")
steps = []
for i, (n, s) in enumerate(zip(lines("PROOF_STEPS"), lines("PROOF_STATUSES"))):
    step = {"name": n, "status": int(s)}
    if i < len(secs):
        step["secs"] = int(secs[i])
    steps.append(step)
siblings = []
for row in lines("PROOF_SIBLINGS"):
    path, _, rev = row.partition("=")
    siblings.append({"path": path, "rev": rev})
# bd-0jaqn: every failing test the suite reported (binary::test), so a red
# receipt names them all instead of just the step. Empty when the suite
# passed (or never ran); a missing file is not an error.
failed_tests = []
_ftf = os.environ.get("PROOF_FAILED_TESTS_FILE", "")
if _ftf and os.path.exists(_ftf):
    with open(_ftf, encoding="utf-8") as fh:
        failed_tests = [l.strip() for l in fh if l.strip()]
receipt = {
    "schema": "flywheel-clean-proof.v1",
    "ok": os.environ["PROOF_OK"] == "0",
    "sha": os.environ["PROOF_SHA"],
    "short": os.environ["PROOF_SHORT"],
    "mode": os.environ["PROOF_MODE"],
    # bd-jp9z1.3 follow-up: the revision the driver scripts came from. None in
    # dirty-tree mode, where the working copy is the input by definition.
    "driver_sha": os.environ.get("PROOF_DRIVER_SHA") or None,
    "stamp": os.environ["PROOF_STAMP"],
    "steps": steps,
    "failed_step": os.environ.get("PROOF_FAILED") or None,
    "siblings": siblings,
    "failed_tests": failed_tests,
    "logs": os.environ.get("PROOF_TMP"),
}
path = os.environ["PROOF_RECEIPT"]
body = json.dumps(receipt, indent=2, sort_keys=True) + "\n"
with open(path, "w", encoding="utf-8") as fh:
    fh.write(body)
print("clean-proof: receipt " + path)
PY
}

# bd-0jaqn: the changed-file step must pass cargo-valid invocations. libtest
# flags (--exact, --list) go after `--`; a bare fn name matches nothing under
# --bin, so resolve it against one `-- --list` run first. All helpers are pure
# text filters (no cargo, no daemon) so a hermetic witness can cover them.

# changed_test_fns <export-file>
# Print the bare fn names carrying a #[test] (or #[tokio::test]) attribute.
changed_test_fns() {
  grep -A1 '#\[.*test' "$1" 2>/dev/null \
    | sed -n 's/.*fn \([A-Za-z0-9_]*\)(.*/\1/p'
}

# changed_test_target <repo-relative path>
# Print the cargo target selector for a changed .rs file: `__BIN__` for
# src/ (the --bin flywheel unit tests), `__TEST__:<x>` for top-level
# tests/<x>.rs. Anything else (helpers, benches, unknown shapes) is skipped
# via a nonzero exit — never a loud failure.
changed_test_target() {
  case "$1" in
    src/*) printf '__BIN__\n' ;;
    tests/*.rs)
      local base="${1#tests/}"
      base="${base%.rs}"
      case "$base" in "" | */*) return 1 ;; esac
      case "$base" in *[!A-Za-z0-9_-]*) return 1 ;; esac
      printf '__TEST__:%s\n' "$base"
      ;;
    *) return 1 ;;
  esac
}

# changed_test_bin_list
# Print `cargo test -p flywheel --bin flywheel -- --list` (one run per proof;
# the caller caches it). Overridable by a witness stub.
changed_test_bin_list() {
  "${MBX[@]}" test -p flywheel --bin flywheel -- --list 2>/dev/null
}

# changed_test_one_list <test-target>
# Print the `-- --list` output for one tests/<x>.rs target. Overridable.
changed_test_one_list() {
  "${MBX[@]}" test -p flywheel --test "$1" -- --list 2>/dev/null
}

# changed_test_full_paths <list-output> <bare>
# Print the full module paths in a `-- --list` output whose test name is
# <bare> or ends in ::<bare>. Empty when nothing matches.
changed_test_full_paths() {
  local list="$1" bare="$2" line name
  while IFS= read -r line; do
    name="${line%: *}"
    if [ "$name" = "$bare" ]; then
      printf '%s\n' "$name"
    else
      case "$name" in
        *"::$bare") printf '%s\n' "$name" ;;
      esac
    fi
  done <<<"$list"
}

# changed_test_log_ran <logfile>
# Fail loudly when a step's log proves it ran zero tests (cargo still exits
# 0 there, so without this the step reads green while proving nothing).
changed_test_log_ran() {
  local log="$1"
  if grep -q 'running 0 tests' "$log" 2>/dev/null; then
    echo "clean-proof: changed test matched nothing (see $log)" >&2
    return 1
  fi
  if grep -q 'test result: ok\. 0 passed' "$log" 2>/dev/null; then
    echo "clean-proof: changed test matched nothing (see $log)" >&2
    return 1
  fi
  return 0
}
