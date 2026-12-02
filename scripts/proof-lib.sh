#!/usr/bin/env bash
# Helpers shared by scripts/clean-proof.sh and scripts/proof-selftest.sh
# (bd-v6j35). Sourced, never executed. Every function is side-effect free
# unless its name says otherwise.

# bd-xwn96: stop the mutation stage at the first spec that failed to prove
# every row, unless the caller explicitly asked to keep going. Pure over the
# two numbers so the decision is witnessable without running a whole proof.
proof_mutation_stops() {
  [ "$1" -ne 0 ] && [ "$2" -eq 0 ]
}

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

# proof_mutation_base <repo-root> [<rev>]
# Print the `[mutations] base` revision from the proof.toml of <rev> (bd-gmrxv;
# working tree when no rev is given), or nothing. It is the last revision a
# FULL mutation run covered, so a landing only re-proves the specs whose target
# files changed since then. Unset means "no base": every spec runs (the safe
# default, and what a fresh clone does).
proof_mutation_base() {
  local root="$1" rev="${2:-}"
  proof_toml "$root" "$rev" | awk '
    /^\[/ { in_block = ($0 ~ /^\[mutations\]/) ; next }
    in_block && /^[[:space:]]*base[[:space:]]*=/ {
      v=$0; sub(/^[^=]*=[[:space:]]*"/,"",v); sub(/".*/,"",v); print v; exit
    }
  '
}

# proof_green_base <repo-root> <proven-sha> <receipt-archive-dir>
# bd-b2yg7: the automatic mutation base is the newest GREEN receipt whose sha is
# an ancestor of the proven revision. A stale manual pin cannot advance, and a
# commit id on the cache key cannot hit across landings; this is the one place
# that moves the base forward. Red receipts never count: they prove nothing.
proof_green_base() {
  local root="$1" proven="$2" archive="${3:-}" f sha stamp digits best="" best_stamp=0
  [ -d "$archive" ] || return 0
  for f in "$archive"/*.json; do
    [ -f "$f" ] || continue
    # One row per green receipt: "<sha> <stamp>". A malformed file is skipped.
    read -r sha stamp < <(python3 - "$f" <<'PY'
import json, sys
try:
    d = json.load(open(sys.argv[1], encoding="utf-8"))
    if d.get("ok") is not True or not d.get("sha"):
        raise SystemExit
    # bd-r7852: a green receipt advances the base ONLY when its mutation set
    # was actually verified — changed|full with every row RED/DEAD-CONFIRMED,
    # or a witness-mode landing whose marker ship land wrote after checking
    # every changed spec. A proof alone never writes a witnessed marker.
    verified = False
    if d.get("source") == "ship-land" and d.get("witnessed") is True:
        verified = True
    elif d.get("mutations_mode") in ("changed", "full"):
        rows = d.get("mutations") or []
        verified = bool(rows) and all(
            isinstance(r, dict) and r.get("verdict") in ("RED", "DEAD-CONFIRMED")
            for r in rows
        )
    if verified:
        print(d["sha"], d.get("stamp") or 0)
except Exception:
    pass
PY
) || continue
    [ -n "${sha:-}" ] || continue
    [ "$sha" = "$proven" ] && continue
    git -C "$root" merge-base --is-ancestor "$sha" "$proven" 2>/dev/null || continue
    # Real receipts carry PROOF_STAMP as compact ISO ("20261118T041942Z"), not
    # an integer. Compare DIGITS only: fixed-width ISO sorts chronologically
    # this way, and a legacy numeric stamp still works.
    digits="$(printf '%s' "${stamp:-}" | tr -cd '0-9')"
    [ -n "$digits" ] || digits=0
    if [ "$digits" -gt "$best_stamp" ]; then
      best="$sha"; best_stamp="$digits"
    fi
  done
  printf '%s\n' "$best"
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

# proof_apply_mutation <file> <find> <replace>
# Replace the FIRST literal <find> in <file> with <replace>, keeping a backup
# beside it. Prints the backup path. Fails when <find> is absent — a mutation
# that never applied is not a mutation.
proof_apply_mutation() {
  local file="$1" find="$2" replace="$3" backup status
  backup="$(mktemp "${TMPDIR:-/tmp}/proof-mutation.XXXXXX")" || return 1
  cp "$file" "$backup"
  MUT_FILE="$file" MUT_FIND="$find" MUT_REPLACE="$replace" python3 - <<'PY'
import os, sys
path, find, repl = os.environ["MUT_FILE"], os.environ["MUT_FIND"], os.environ["MUT_REPLACE"]
with open(path, encoding="utf-8") as fh:
    text = fh.read()
if find not in text:
    sys.exit("mutation find text is absent from " + path)
with open(path, "w", encoding="utf-8") as fh:
    fh.write(text.replace(find, repl, 1))
PY
  status=$?
  if [ "$status" -ne 0 ]; then
    rm -f "$backup"
    return 1
  fi
  printf '%s\n' "$backup"
}

# proof_restore_mutation <file> <backup>
proof_restore_mutation() {
  cp "$2" "$1"
  rm -f "$2"
}

# proof_mutation_verdict <actual> <expect>
# 0 when the observed RED/GREEN matches the expectation, 1 otherwise.
proof_mutation_verdict() {
  [ "$1" = "$2" ]
}

# proof_write_receipt <receipt> <ok:0|1> <sha> <short> <stamp> <mode> <tmpdir>
#                     <failed-step> <steps> <statuses> <siblings> <mutations-file>
# Write the machine-readable proof receipt (flywheel-clean-proof.v1). An empty
# mutations-file states `"mutations": "none"` rather than failing.
proof_write_receipt() {
  PROOF_RECEIPT="$1" PROOF_OK="$2" PROOF_SHA="$3" PROOF_SHORT="$4" \
  PROOF_STAMP="$5" PROOF_MODE="$6" PROOF_TMP="$7" PROOF_FAILED="$8" \
  PROOF_STEPS="$9" PROOF_STATUSES="${10}" PROOF_SIBLINGS="${11}" \
  PROOF_MUTATIONS_FILE="${12}" PROOF_STEP_SECS="${13:-}" \
  PROOF_DRIVER_SHA="${CLEAN_PROOF_DRIVER_SHA:-}" python3 - <<'PY'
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
mid = os.environ.get("PROOF_MUTATIONS_FILE", "")
mutations = []
if mid and os.path.exists(mid):
    with open(mid, encoding="utf-8") as fh:
        for line in fh:
            line = line.strip()
            if not line:
                continue
            try:
                mutations.append(json.loads(line))
            except ValueError:
                mutations.append(line)

# How the mutation set was chosen, so a landing can tell "nothing to re-prove"
# (changed, base known, no spec target touched) from "nobody asked for a proof"
# (none) and from "a full run covered everything". `changed_paths` is the diff
# the selection was made from; the landing re-derives the target match itself
# rather than trusting this list.
mutations_mode = os.environ.get("PROOF_MUTATIONS_MODE") or None
mutations_base = os.environ.get("PROOF_MUTATIONS_BASE") or None
changed_paths = lines("PROOF_CHANGED_PATHS")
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
    # bd-xwn96: when the mutation stage stops at the first unproven spec, name
    # it here so a caller does not have to read the log to find the cause.
    "failed_mutation_spec": os.environ.get("PROOF_MUTATION_FAILED_SPEC") or None,
    "siblings": siblings,
    "mutations": mutations,
    "mutations_mode": mutations_mode,
    "mutations_base": mutations_base,
    "changed_paths": changed_paths,
    "logs": os.environ.get("PROOF_TMP"),
}
path = os.environ["PROOF_RECEIPT"]
body = json.dumps(receipt, indent=2, sort_keys=True) + "\n"
with open(path, "w", encoding="utf-8") as fh:
    fh.write(body)
print("clean-proof: receipt " + path)
# bd-b2yg7: archive GREEN receipts so the next proof can advance its mutation
# base to the newest installed ancestor instead of a stale manual pin.
if receipt["ok"]:
    archive = os.environ.get("PROOF_RECEIPT_ARCHIVE")
    if archive:
        os.makedirs(archive, exist_ok=True)
        with open(os.path.join(archive, receipt["sha"] + ".json"), "w", encoding="utf-8") as fh:
            fh.write(body)
PY
}
