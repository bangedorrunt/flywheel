#!/usr/bin/env python3
"""Merge CI proof fragments into the clean-proof receipt shape (bd-7qhz0).

Usage: merge-proof-receipt.py PARTS_DIR RESULTS_CSV SHA > proof-receipt.json

RESULTS_CSV is the comma-separated job results in workflow `needs` order:
prepare,build,tests,integration,lints. A job result other than `success` is NEVER recorded
as ok: a skipped test job after a failed build must not look like a pass to
ship land or proof status.
"""

import json
import sys

names = ["prepare", "build", "tests", "integration", "lints"]
raw = sys.argv[2].split(",") if len(sys.argv) > 2 else []
results = dict(zip(names, [r.strip() for r in raw]))
sha = sys.argv[3] if len(sys.argv) > 3 else ""


def job_ok(name):
    return results.get(name, "missing") == "success"


def conclusion(name):
    value = results.get(name, "missing")
    if value == "success":
        return "success"
    if value == "skipped":
        return "skipped:" + name + " did not run"
    return value


steps = [{"name": name, "ok": job_ok(name), "conclusion": conclusion(name)} for name in names]
failed = next((name for name in names if not job_ok(name)), None)
doc = {
    "schema": "flywheel-clean-proof.v1",
    "ok": failed is None,
    "sha": sha,
    "short": sha[:12],
    "mode": "ci",
    "driver_sha": sha,
    "stamp": "",
    "steps": steps,
    "failed_step": failed,
    "siblings": [],
}
json.dump(doc, sys.stdout, indent=2, sort_keys=True)
print()
