#!/usr/bin/env bash
# Planted-bug check for the one tree (src/tree, src/pack.rs): each `try`
# plants one bug, runs the tree tests (release; the trace test checks against
# spock when it is installed) and reports whether they caught it. Prints
# caught/total at the end. The first 26 are rev 6's mutants.py, adapted.
#   crates/fw-core/tree-mutants.sh          # all
#   crates/fw-core/tree-mutants.sh crash    # only names containing "crash"
set -u
export PROPTEST_DISABLE_FAILURE_PERSISTENCE=1 PROPTEST_MAX_SHRINK_ITERS=0
cd "$(dirname "$0")"
only="${1:-}"
keep=$(mktemp -d)
cp src/tree/*.rs src/pack.rs "$keep/"
restore() { cp "$keep"/mod.rs "$keep"/rules.rs "$keep"/trace.rs src/tree/; cp "$keep"/pack.rs src/; }
trap 'restore; rm -rf "$keep"' EXIT
caught=0 total=0 survivors=()
try() {
  local name=$1 file=src/$2 old=$3 new=$4
  [[ -n $only && $name != *"$only"* ]] && return
  restore
  python3 - "$file" "$old" "$new" <<'PY' || { echo "BROKEN    $name (pattern not found once)"; exit 1; }
import sys
path, a, b = sys.argv[1:]
s = open(path).read()
if s.count(a) != 1:
    sys.exit(1)
open(path, "w").write(s.replace(a, b, 1))
PY
  total=$((total + 1))
  if timeout 600 cargo test -q -p fw-core --release --test tree --test tree_trace >/dev/null 2>&1; then
    echo "SURVIVED  $name"
    survivors+=("$name")
  else
    echo "caught    $name"
    caught=$((caught + 1))
  fi
}
t=tree/mod.rs p=pack.rs

# Restart and fencing
try "a crash after main moved gates the group again" $t "Some(n) if *group == Some(n) => self.landed(n, fx)," "Some(n) if *group == Some(n) && self.stage != Stage::Probing => self.landed(n, fx),"
try "a crash counts any open group as landed" $t "Some(n) if *group == Some(n) => self.landed(n, fx)," "Some(n) => self.landed(n, fx),"
try "a crash forgets the open group" $t $'                self.stage = Stage::Idle;\n                if self.open.is_some() {' $'                self.stage = Stage::Idle;\n                self.open = None;\n                if self.open.is_some() {'
try "an older conductor is not fenced" $t "_ => r.by == s.process && s.process > 0," "_ => r.by <= s.process && s.process > 0,"
try "two processes share an epoch" $t "Event::Opened => r.by > s.process," "Event::Opened => r.by >= s.process,"
# Sessions
try "a replaced session's program stays queued" $t $'        self.queue.retain(|id| id.crew != crew);\n' ""
try "a replaced session may still send" $t "Some(s) if s.epoch != id.epoch =>" "Some(s) if s.epoch < id.epoch =>"
try "a new session starts with the old program" $t $'        s.program.clear();\n' ""
try "a landed crew can be started again" $t $'        if self.at(crew) == Some(At::Landed) {\n            return;\n        }\n' ""
try "a repeated call is a second program" $t "Some(_) if self.answers.contains_key(&id) =>" "Some(_) if false =>"
try "a crew may send while its program is out" $t "Some(s) if s.at != Some(At::Working) => Answer::Refused," "Some(s) if s.at == Some(At::Landed) => Answer::Refused,"
try "a stuck crew may go on" $t "if returns >= RETURNS" "if returns >= 200"
# Groups
try "a red group goes back whole" $t $'            let job = self.next_job();\n            fx.push(Effect::Blame { job, why, members });\n            self.stage = Stage::Blaming;' $'            self.open = None;\n            for m in members {\n                self.back(m, &why, &[], fx);\n            }\n            self.settle(fx);'
try "a suspect is gated with its victims for ever" $t $'let keep = if left.is_empty() || left.len() == members.len() {\n                    members[..members.len().div_ceil(2)].to_vec()\n                } else {\n                    left\n                };' "let keep = if left.is_empty() { members.clone() } else { left };"
try "a neighbour's change sends a program back" $t "                members.retain(|id| !alone.iter().any(|m| m.id == *id) && !clashed.contains(id));" $'                for id in clashed {\n                    if members.contains(id) {\n                        self.back(*id, "does not fit", &[], fx);\n                    }\n                }\n                members.retain(|id| !alone.iter().any(|m| m.id == *id) && !clashed.contains(id));'
try "an edit that does not fit is dropped quietly" $t $'                for m in alone {\n                    if members.contains(&m.id) {\n                        self.back(m.id, &m.why, &m.lost, fx);\n                    }\n                }\n                members.retain(|id| !alone.iter().any(|m| m.id == *id) && !clashed.contains(id));' "                members.retain(|id| !clashed.contains(id));"
try "a miss forgets the whole program" $t "s.program.retain(|e| !lost.contains(e));" "s.program.retain(|e| !lost.contains(e) && lost.is_empty());"
try "a miss keeps the edits that do not fit" $t "s.program.retain(|e| !lost.contains(e));" "s.program.retain(|_| true);"
try "a red program forgets its edits" $t "s.program.retain(|e| !lost.contains(e));" $'s.program.retain(|e| !lost.contains(e));\n        if lost.is_empty() {\n            s.program.clear();\n        }'
try "main moves before the gate" $t $'                    fx.push(Effect::Gate { job, group });\n                    self.stage = Stage::Gating;' $'                    fx.push(Effect::Advance { job, group, from: self.main });\n                    self.stage = Stage::Advancing;'
try "a smaller group is gated on the bigger tree" $t $'                self.reopen();\n                self.compose(keep, fx);' $'                let (group, all) = self.open.take().expect("open");\n                for id in all.iter().rev().filter(|id| !keep.contains(id)) {\n                    self.queue.push_front(*id);\n                }\n                self.open = Some((group, keep));\n                let job = self.next_job();\n                fx.push(Effect::Gate { job, group });\n                self.stage = Stage::Gating;'
try "groups reuse a number" $t "        self.groups += 1;" "        self.groups = self.groups.max(1);"
try "left-out members are lost" $t $'                self.reopen();\n                self.compose(keep, fx);' $'                self.compose(keep, fx);'
try "landed is said before main moves" $t $'        fx.push(Effect::Advance { job, group, from: self.main });\n        self.stage = Stage::Advancing;' $'        self.landed(group, fx);\n        fx.push(Effect::Advance { job, group, from: self.main });\n        self.stage = Stage::Advancing;'
# Packer
try "a pack goes over the limit" $p ".filter(|p| p.lines + size(t) <= limit)" ".filter(|p| p.lines <= limit)"
try "every task gets its own crew" $p ".filter(|p| p.lines + size(t) <= limit)" ".filter(|p| p.lines + size(t) <= limit && limit == 0)"
# Beyond rev 6
try "a rerun is trusted whatever it says" $t $'                if *pass {\n                    self.advance(fx);' $'                if true {\n                    self.advance(fx);'
try "a red test blames without a rerun" $t "                if tests.is_empty() {" "                if true {"
try "a stale result is trusted" $t "if Self::result_job(ev).is_some_and(|j| j != self.job || self.stage == Stage::Idle) {" "if Self::result_job(ev).is_some_and(|_| self.stage == Stage::Idle) {"
try "a launch during advance stops the round" $t $'        if self.in_open(crew) && matches!(self.stage, Stage::Advancing | Stage::Probing) {\n            self.deferred.insert(crew);\n            return;\n        }\n' ""
try "a deferred launch is lost" $t "for crew in std::mem::take(&mut self.deferred) {" "for crew in std::mem::take(&mut self.deferred).into_iter().filter(|_| false) {"
try "advance skips the compare-and-swap" $t "fx.push(Effect::Advance { job, group, from: self.main });" "fx.push(Effect::Advance { job, group, from: None });"
try "a chain does not follow its first task" $p "(!pre.is_empty() && packs[at].lines + size(t) <= limit).then_some((at, *t))" "None::<(usize, &TaskSpec)>.filter(|_| at > 0)"

echo "$caught of $total caught"
[ ${#survivors[@]} -eq 0 ] || printf 'survivor: %s\n' "${survivors[@]}"
