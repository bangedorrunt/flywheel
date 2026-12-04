#!/usr/bin/env node
// Lint for the hand-kept flywheel and toron skills under ~/.agents/skills.
// A skill states rules and the one command to run. It holds no ledger id, date,
// commit sha or retired port, stays under a size ceiling, and names only
// subcommands the real binaries list.
//
// Usage: node docs/guides/check-skills.mjs [skills-dir]   (default ~/.agents/skills)
// Generated skills (swarm-mode, open-mode, loop-mode) come from integrations/prompts
// and are not checked here.
import { readdirSync, readFileSync, existsSync, statSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { join } from "node:path";
import { homedir } from "node:os";

const skillsDir = process.argv[2] ?? join(homedir(), ".agents", "skills");
const SKILLS = ["flywheel", "flywheel-captain", "flywheel-crew", "flywheel-open", "toron"];

// Line ceilings for SKILL.md. Lower a number when a skill shrinks; never raise one.
const MAX_SKILL_LINES = { flywheel: 100, "flywheel-captain": 114, "flywheel-crew": 100, "flywheel-open": 100, toron: 175 };
const MAX_REFERENCE_LINES = 450;

const BD = "b" + "d" + "-";
const RULES = [
  { kind: "bead id", re: new RegExp(`\\b${BD}[a-z0-9][a-z0-9-]*`) },
  { kind: "ADR number", re: /\bADR-?\d{4}\b/ },
  { kind: "ship gate", re: /\bGS-\d{3}\b/ },
  { kind: "date", re: /\b20\d\d-\d\d-\d\d\b/ },
  { kind: "retired port", re: /:18980\b/ },
  { kind: "commit sha", re: /`(?=[0-9a-f]*[0-9])(?=[0-9a-f]*[a-f])[0-9a-f]{7,40}`/ },
];

function findings(text) {
  const out = [];
  for (const [i, line] of text.split("\n").entries()) {
    for (const { kind, re } of RULES) {
      const m = line.match(re);
      if (m) out.push(`${i + 1}: ${kind} \`${m[0]}\``);
    }
  }
  return out;
}

function topCommands(bin) {
  const r = spawnSync(bin, ["--help"], { encoding: "utf8" });
  if (r.status !== 0) return null;
  const lines = r.stdout.split("\n");
  const start = lines.findIndex((l) => /^Commands:\s*$/.test(l));
  const names = new Set();
  for (let i = start + 1; start !== -1 && i < lines.length && !/^\S/.test(lines[i]); i++) {
    const m = lines[i].match(/^\s{2}([a-z][a-z0-9-]*)\b/);
    if (m) names.add(m[1]);
  }
  return names;
}

function unknownCommands(text, bin, known) {
  const out = [];
  const re = new RegExp(`\\\`${bin} ([a-z][a-z0-9-]*)`, "g");
  for (const [i, line] of text.split("\n").entries()) {
    for (const m of line.matchAll(re)) {
      if (!known.has(m[1])) out.push(`${i + 1}: \`${bin} ${m[1]}\` is not a ${bin} command`);
    }
  }
  return out;
}

// Self-test: a lint that cannot fail proves nothing.
const probe = findings(`see ${BD}z9q2, ADR-0001, 2026-01-02, :18980, \`a537a858\``);
if (probe.length !== 5) {
  console.error(`FAIL the skill lint missed a probe id (found ${probe.length} of 5), refusing to trust this run`);
  process.exit(1);
}
if (findings("plain words, `abcdefgh` and 12345678 are fine").length !== 0) {
  console.error("FAIL the skill lint flags clean text, refusing to trust this run");
  process.exit(1);
}

const known = { flywheel: topCommands("flywheel"), toron: topCommands("toron") };
for (const alias of ["dashboard", "ui"]) known.toron?.add(alias);
let failed = 0;
for (const skill of SKILLS) {
  const dir = join(skillsDir, skill);
  if (!existsSync(dir)) continue;
  const files = [join(dir, "SKILL.md")];
  const refs = join(dir, "references");
  if (existsSync(refs)) for (const f of readdirSync(refs).sort()) if (f.endsWith(".md")) files.push(join(refs, f));
  for (const f of files) {
    if (!existsSync(f) || !statSync(f).isFile()) continue;
    const text = readFileSync(f, "utf8");
    const rel = f.slice(skillsDir.length + 1);
    const errors = findings(text);
    const lines = text.split("\n").length - 1;
    const cap = f.endsWith("SKILL.md") ? MAX_SKILL_LINES[skill] : MAX_REFERENCE_LINES;
    if (lines > cap) errors.push(`${lines} lines; the ceiling is ${cap}`);
    for (const bin of ["flywheel", "toron"]) {
      if (known[bin]) errors.push(...unknownCommands(text, bin, known[bin]));
    }
    if (errors.length === 0) console.log(`ok   ${rel}`);
    else {
      failed = 1;
      for (const e of errors) console.error(`FAIL ${rel}: ${e}`);
    }
  }
}
process.exit(failed);
