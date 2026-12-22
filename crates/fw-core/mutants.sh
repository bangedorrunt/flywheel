#!/usr/bin/env bash
# Planted-bug check: each `try` plants one bug in fw-core's source, runs the
# tests (release; the trace test checks against spock when it is installed)
# and reports whether they caught it. Prints caught/total at the end.
#   crates/fw-core/mutants.sh            # all
#   crates/fw-core/mutants.sh merge      # only names containing "merge"
set -u
cd "$(dirname "$0")"
only="${1:-}"
keep=$(mktemp -d)
cp src/*.rs "$keep/"
trap 'cp "$keep"/*.rs src/; rm -rf "$keep"' EXIT
caught=0 total=0 survivors=()
try() {
  local name=$1 file=src/$2 old=$3 new=$4
  [[ -n $only && $name != *"$only"* ]] && return
  cp "$keep"/*.rs src/
  python3 - "$file" "$old" "$new" <<'PY' || { echo "BROKEN    $name (pattern not found)"; exit 1; }
import sys
path, a, b = sys.argv[1:]
s = open(path).read()
if s.count(a) != 1:
    sys.exit(1)
open(path, "w").write(s.replace(a, b, 1))
PY
  total=$((total + 1))
  if timeout 600 cargo test -q -p fw-core --release >/dev/null 2>&1; then
    echo "SURVIVED  $name"
    survivors+=("$name")
  else
    echo "caught    $name"
    caught=$((caught + 1))
  fi
}
c=conductor.rs w=weave.rs

# Processes and slots
try "double process" $c "let resume = t.phase == Phase::Building && !t.live && !t.paused" "let resume = t.phase == Phase::Building && !t.paused"
try "resume a paused task" $c "&& !t.live && !t.paused && t.parked.is_none();" "&& !t.live && t.parked.is_none();"
try "start a paused task" $c $'            && !t.paused\n            && t.after' $'            && t.after'
try "ignore slots" $c $'        if free == 0 {\n            return;\n        }\n' ""
try "end a paused task" $c $'    if t.live && t.paused {\n        t.end_deferred = true;\n    } else if t.live {' $'    if t.live {'
try "deferred end lost on resume" $c "if std::mem::take(&mut t.end_deferred) && t.live {" "if false {"
try "cap costs an attempt" $c $'                t.turn_since = None;\n                end_process(t, *task, &mut fx);\n                fx.push(Effect::Reprofile {' $'                t.turn_since = None;\n                t.attempts += 1;\n                end_process(t, *task, &mut fx);\n                fx.push(Effect::Reprofile {'
try "budget ignored" $c "if t.attempts >= budget {" "if t.attempts >= 250 {"
try "no escalation on a failed attempt" $c $'            t.tier += 1;\n' ""
# Path claims
try "no path claim" $c "o != ix(id) && u.phase.active() && !self.specs[o].paths.is_disjoint(paths)" "false"
try "merged task frees its paths" $c "!matches!(self, Self::Ready | Self::Done | Self::Blocked)" "!matches!(self, Self::Ready | Self::Done | Self::Blocked | Self::Merged)"
# Gate, queue and merge
try "trust fw done" $c $'                    t.phase = Phase::Gating;\n                    t.gate_for = Some(generation);\n                    t.turn_since = None;\n                    end_process(t, *task, &mut fx);\n                    fx.push(Effect::RunGate {\n                        task: *task,\n                        head: *head,\n                        main: generation,\n                    });' $'                    t.phase = Phase::Queued;\n                    t.gated = Some((*head, generation));\n                    end_process(t, *task, &mut fx);\n                    enqueue(&mut s.queue, *task);'
try "merge on a stale gate" $c "Phase::Queued if t.gated == Some((t.head, s.generation)) => {" "Phase::Queued if t.gated.is_some() => {"
try "no gate fencing (equivalent: the merge stamp fences again)" $c "t.phase == Phase::Gating && t.gate_for == Some(main) && head.is_none_or(|h| h == t.head)" "t.phase == Phase::Gating && head.is_none_or(|h| h == t.head)"
try "no conflict limit" $c "if t.conflicts > MAX_CONFLICTS {" "if t.conflicts > 250 {"
try "conflict keeps the queue" $c $'                    t.phase = Phase::Building;\n                }\n                leave_queue(&mut s, *task);' $'                    t.phase = Phase::Building;\n                }'
try "red gate keeps the queue" $c $'                    fail_attempt(&mut s, *task, &mut fx);\n                    leave_queue(&mut s, *task);' $'                    fail_attempt(&mut s, *task, &mut fx);'
try "review keeps the queue" $c $'                        // A review takes minutes: free the queue meanwhile.\n                        leave_queue(&mut s, *task);' ""
# Batch proof and rollback
try "red batch still advances main" $c $'                if *pass {\n                    for m in' $'                if true {\n                    for m in'
try "stale batch answer trusted" $c "if s.batch == Some((*upto, *g)) {" "if s.batch.is_some_and(|b| b.0 == *upto) {"
try "rollback without a generation bump" $c $'    let tail = s.merged.split_off(at);\n    s.generation += 1;' $'    let tail = s.merged.split_off(at);'
try "culprit kept, tail dropped" $c "let tail = s.merged.split_off(at);" "let tail = s.merged.split_off((at + 1).min(s.merged.len()));"
try "rollback forgets the tail" $c $'            t.phase = Phase::Queued;\n            enqueue(&mut s.queue, m.task);' ""
# Restart
try "restart forgets gates" $c $'            Phase::Gating => {\n                t.gate_for = Some(generation);\n                fx.push(Effect::RunGate {\n                    task: id,\n                    head: t.head,\n                    main: generation,\n                });\n            }' $'            Phase::Gating => {}'
try "restart forgets reviews" $c $'            Phase::Reviewing => {\n                t.review_for = Some(t.head);\n                fx.push(Effect::RunReview {\n                    task: id,\n                    head: t.head,\n                });\n            }' $'            Phase::Reviewing => {}'
try "restart trusts old live flags" $c $'        t.live = running.contains(&id);\n' ""
try "restart forgets the batch" $c $'    s.batch = None;\n    let generation = s.generation;' $'    let generation = s.generation;'
# Messages and review
try "done turn skips unread messages" $c $'                t.returns.clone_from(returns);\n                if t.inbox.is_empty() {' $'                t.returns.clone_from(returns);\n                if true {'
try "steer interrupt counted as a failure" $c $'                if t.inbox.is_empty() {\n                    fail_attempt' $'                if true {\n                    fail_attempt'
try "launch drops waiting messages" $c $'        let msgs = t.inbox.drain(..).map(|(m, _)| m).collect();\n        fx.push(Effect::Launch {' $'        t.inbox.clear();\n        let msgs = Vec::new();\n        fx.push(Effect::Launch {'
try "finished task keeps messages" $c $'        if t.phase.finished() {\n            for (msg, to)' $'        if false {\n            for (msg, to)'
try "send to a finished task dropped" $c $'            _ => fx.push(Effect::Bounce {\n                msg: *msg,\n                task: *to,\n                to: *from,\n            }),' $'            _ => {}'
try "answer leaves the task parked" $c "if let Some(n) = t.parked.take() {" "if let Some(n) = t.parked {"
try "review skipped" $c "if s.needs_review(*task) && s.tasks[ix(*task)].approved != Some(*head) {" "if false {"
try "stale review verdict trusted" $c $'                && t.review_for == Some(*head)\n                && t.head == *head\n' ""
try "typed returns dropped" $c $'                t.returns.clone_from(returns);\n' ""
# Weave on the conductor
try "start before the contract froze" $c ".all(|c| t.gives.contains(c) || self.frozen.contains_key(c))" ".all(|_| true)"
try "start before chains reach main" $c "                .all(|a| self.tasks[ix(*a)].phase == Phase::Done)" "                .all(|a| self.tasks[ix(*a)].phase != Phase::Ready)"
try "consumer merges before its owner" $c "o == id || matches!(self.tasks[ix(o)].phase, Phase::Merged | Phase::Done)" "true"
try "no block when upstream blocks" $c "            if let Some(u) = upstream {" "            if let Some(u) = upstream.filter(|_| false) {"
try "no implicit freeze when the owner is done" $c $'                    for c in t.gives.clone() {\n                        s.frozen.entry(c).or_insert(*head);\n                    }' ""
try "decision to an owner that cannot answer" $c "Some(o) if o != *task && s.can_answer(o) => Party::Task(o)," "Some(o) if o != *task => Party::Task(o),"
try "need to a gone owner not rerouted" $c $'    reroute(&mut s, &mut fx);\n' ""
try "need never moves up a rung" $c "if need.to != Party::You && now - need.since >= NEED_RUNG_MS {" "if false {"
try "stall never reported" $c "if t.turn_since.is_some_and(|since| now - since >= STALL_MS) {" "if false {"
try "reopen keeps the contract frozen" $c $'    s.frozen.remove(&c);\n' ""
try "reopen while the owner is gone" $c " || s.tasks[ix(o)].phase != Phase::Building" ""
try "running consumer not told of a reopen" $c "            Phase::Building => t.inbox.push((msg, Party::Captain))," "            Phase::Building => {}"
try "held consumer keeps an old pass after a reopen" $c "Phase::Gating | Phase::Reviewing | Phase::Queued | Phase::Held => {" "Phase::Gating | Phase::Reviewing | Phase::Queued => {"
try "addition not checked" $c "    if let Err(e) = weave::check(&plan) {" "    if let Some(e) = None::<PlanError> {"
try "refused addition half applied" $c $'    plan.tasks.extend(new.iter().cloned());\n' $'    plan.tasks.extend(new.iter().cloned());\n    s.specs.extend(new.iter().cloned());\n'
# Weave checker and parser
try "checker misses cycles" $w $'    if stuck.is_empty() {\n        Ok(())' $'    if true {\n        Ok(())'
try "checker allows two owners" $w "if owner.insert(c, i).is_some_and(|o| o != i) {" "if false {"
try "checker allows a need with no owner" $w $'                None => {\n                    return Err(PlanError::NoOwner {\n                        task: t.id.clone(),\n                        contract: c.clone(),\n                    });\n                }' $'                None => {}'
try "checker allows no verify" $w "if t.verify.as_deref().is_none_or(|v| v.trim().is_empty()) {" "if false {"
try "checker allows no touches" $w "if t.touches.is_empty() {" "if false {"
try "parser drops the default verify" $w "verify: default_verify.cloned()," "verify: None,"

echo "caught $caught/$total"
for s in "${survivors[@]}"; do echo "survivor: $s"; done
