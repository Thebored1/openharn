# Long tasks: 18 multi-step jobs with a 2-bit model

`--task <file>` runs one long job and works until every file the job names exists. This note
measures it on the 18 practice tasks of LRAB, the benchmark in
[Mingbird](https://github.com/Mingbird/Mingbird-agent) (Apache-2.0), scored by its own scorer.

| | openharn `--task` | Mingbird |
|---|---:|---:|
| Mean score | **0.80** | 0.02 |
| Full marks | 6 / 18 | 0 / 18 |
| Total time | 20 min | 31 min |

Same model for both: `LFM2-8B-A1B-UD-Q2_K_XL` (8.3B parameters, about 1.5B active, 3.1 GB).
Same llama-server, 32k context, 20 minutes per task, one run per task, on an RTX 2050 laptop
GPU (4 GB). 27 December 2026.

## What these numbers do not show

- **Not that openharn is better in general.** Mingbird needs a model that makes tool calls, and
  this one rarely does. Its authors report 0.97 with Qwen3.5-4B on their held-out tasks. No
  other model was compared here.
- **Not that the work is correct.** The scorer mostly checks that files exist, contain certain
  words and compile. In WF-01, 7 of 20 numbers in the data table are not in the paper they are
  listed under. In WF-05 the summary gives a sensor 100 readings; it has 16. Several scripts
  still crash, three of them only because pandas or Flask was not installed.
- **Not a held-out result.** These are the practice tasks. The mode was developed on WF-01,
  WF-03 and WF-05; the other 15 average 0.76. The 18 held-out tasks have not been run.
- **Not a CPU result.** The CPU run is still to do.
- **It suits this benchmark.** Every task names the files it wants. A task that names no new
  file falls back to the normal loop.

pytest was not installed, so WF-04 could not be fully scored for either harness. Doing nothing
scores 0.31 on LH-03 and 0 everywhere else.

## Why it works

Asked to use tools freely, this model describes the work and says it is finished. Forced into
tool calls by a grammar, it sends `write` with no content. So the mode splits the job:

- **The harness** finds the files the task names, reads the ones that exist, saves replies, runs
  scripts, sends errors back and decides when the run is over.
- **The model** is asked for one file at a time and answers in plain text. No JSON, no tool choice.

It also refuses a file that only repeats the instructions, points out record ids that are not in
the inputs, and rejects a rewrite that drops functions the original had. The task text is never
trimmed from the context.

## Per task

| Task | openharn | seconds | Mingbird | seconds |
|---|---:|---:|---:|---:|
| LH-01 | 0.29 | 59 | 0.00 | 79 |
| LH-02 | 0.71 | 16 | 0.00 | 215 |
| LH-03 | 0.97 | 54 | 0.31 | 116 |
| WF-01 | 1.00 | 30 | 0.00 | 35 |
| WF-02 | 0.79 | 23 | 0.00 | 47 |
| WF-03 | 1.00 | 40 | 0.00 | 112 |
| WF-04 | 0.57 | 15 | 0.00 | 30 |
| WF-05 | 1.00 | 68 | 0.00 | 83 |
| WF-06 | 0.57 | 34 | 0.00 | 41 |
| WF-07 | 0.71 | 23 | 0.00 | 38 |
| WF-08 | 1.00 | 62 | 0.00 | 22 |
| WF-09 | 1.00 | 431 | 0.00 | 50 |
| WF-10 | 1.00 | 42 | 0.00 | 271 |
| WF-11 | 0.93 | 33 | 0.00 | 45 |
| WF-12 | 0.86 | 76 | 0.00 | 283 |
| WF-13 | 0.57 | 47 | 0.00 | 162 |
| WF-14 | 0.79 | 28 | 0.00 | 77 |
| WF-15 | 0.71 | 135 | 0.00 | 142 |

Raw results: [`lrab/`](lrab/).

## Reproduce

```sh
git clone https://github.com/Mingbird/Mingbird-agent
cargo build --release
llama-server -m LFM2-8B-A1B-UD-Q2_K_XL.gguf --jinja --ctx-size 32768 --port 18080
python3 tests/bench_lrab.py --lrab Mingbird-agent/bench/lrab --out runs/lrab \
  --config configs/LFM2-8B-A1B-task.conf
```

Needs `bwrap`: scripts written by the model are run, with the disk read-only outside the run's folder.
