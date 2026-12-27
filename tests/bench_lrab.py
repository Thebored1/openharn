#!/usr/bin/env python3
"""Run openharn's long-task mode on Mingbird's LRAB tasks, scored by their own scorer.

    python3 tests/bench_lrab.py --lrab <repo>/bench/lrab --out results WF-01 WF-05

Practice tasks (tasks/) only by default; --heldout switches to the final set.
Each run is sandboxed with bubblewrap: the disk is read-only except the run's folder.
"""
import argparse, glob, json, os, shutil, subprocess, sys, time

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ap = argparse.ArgumentParser()
ap.add_argument("tasks", nargs="*", help="task ids; empty = all")
ap.add_argument("--lrab", required=True)
ap.add_argument("--out", required=True)
ap.add_argument("--url", default="http://127.0.0.1:18080/v1")
ap.add_argument("--model", default="LFM2-8B-A1B-UD-Q2_K_XL")
ap.add_argument("--config", default="")
ap.add_argument("--minutes", type=float, default=20)
ap.add_argument("--heldout", action="store_true")
a = ap.parse_args()
sys.path.insert(0, os.path.join(a.lrab, "scoring"))
from score_task import score_task

files = sorted(glob.glob(os.path.join(a.lrab, "tasks_heldout" if a.heldout else "tasks", "tier*", "*.json")))
for path in files:
    task = json.load(open(path, encoding="utf-8"))
    if a.tasks and task["id"] not in a.tasks:
        continue
    run = os.path.abspath(os.path.join(a.out, f"{task['id']}_{time.strftime('%m%d_%H%M%S')}"))
    work = os.path.join(run, "workdir")
    os.makedirs(work)
    for rel in task.get("fixtures", []):
        src = os.path.join(a.lrab, rel)
        if os.path.isdir(src):
            shutil.copytree(src, os.path.join(work, os.path.basename(src)))
        else:
            shutil.copy2(src, work)
    prompt = os.path.join(run, "task.txt")
    open(prompt, "w", encoding="utf-8").write(task["prompt"])
    env = dict(os.environ, OPENHARN_BASE_URL=a.url, OPENHARN_MODEL=a.model,
               OPENHARN_TOOLS_SCHEMA=os.path.join(HERE, "notes/sample-tools.json"))
    cmd = ["bwrap", "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp",
           "--bind", run, run, "--chdir", work, "--die-with-parent",
           os.environ.get("OPENHARN_BIN", os.path.join(HERE, "target/release/openharn")), work, "--task", prompt]
    if a.config:
        cmd += ["--config", os.path.abspath(a.config)]
    t0, timed_out = time.time(), False
    with open(os.path.join(run, "transcript.txt"), "w") as log:
        try:
            subprocess.run(cmd, env=env, stdout=log, stderr=log, stdin=subprocess.DEVNULL, timeout=a.minutes * 60)
        except subprocess.TimeoutExpired:
            timed_out = True
    wall = time.time() - t0
    s = score_task(path, work, judge=False)
    # Same rule as the published study: a run that hits its time limit scores zero.
    rec = {"task": task["id"], "score": 0.0 if timed_out else s["total"], "files_score": s["total"],
           "seconds": round(wall, 1), "timed_out": timed_out, "milestones": s["milestone_score"], "final": s["final_score"]}
    json.dump({**rec, "detail": s}, open(os.path.join(run, "score.json"), "w"), indent=2, default=str)
    print(json.dumps(rec), flush=True)
