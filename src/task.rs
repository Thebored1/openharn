//! Long-task mode (`--task <file>`): work until the files the task names exist.
//!
//! The REPL loop in `agent.rs` is tuned for short questions. Given a ten-step job, a weak
//! model narrates the work ("all files created") and nothing lands on disk; forced into
//! tool calls it sends `write` without content, because fitting a whole document into a
//! JSON string is the hard part. So this mode splits the work:
//!
//! - The harness does the mechanical part: finds the files the task names, reads the ones
//!   that exist, saves replies, runs scripts and tests, and decides when the run is over.
//! - The model does the thinking part: it is asked for one file at a time and answers with
//!   that file's plain text. No JSON, no tool choice, no way to claim work it did not do.
//!
//! The conversation only grows at the end, so a CPU server reuses its prompt cache.
//! Scripts the model writes are run in the working directory; OPENHARN_NO_RUN=1 turns
//! that off. A task that names no new file falls back to the normal agent loop.

use crate::agent::{self, Config};
use crate::tools;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

const EXTENSIONS: &str =
    "md|py|csv|jsonl|json|txt|png|svg|html|yaml|yml|toml|sh|tex|xml|sql|js|ts|rs|css";
/// Attempts at one file before moving on to the next.
const ATTEMPTS: usize = 3;
const RUN_SECONDS: u64 = 60;

const SYSTEM: &str = "You complete a task by writing files, one at a time. When you are asked for a file, \
reply with only the complete finished content of that file: no introduction, no comments about it. \
Use only facts from the input files and the results you are shown. Never invent data, names or numbers.";

fn env_or<T: std::str::FromStr>(key: &str, default: T) -> T {
    std::env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// File names mentioned in the task, in order, without duplicates.
fn named_files(task: &str) -> Vec<String> {
    let re = Regex::new(&format!(r"(?:[\w-]+/)*[\w-]+\.(?:{EXTENSIONS})\b")).unwrap();
    let mut out: Vec<String> = Vec::new();
    for m in re.find_iter(task) {
        // part of a URL, an absolute path, or a pattern such as *.md
        let before = task[..m.start()].chars().next_back();
        if matches!(before, Some('/') | Some('*') | Some('.') | Some(':') | Some('@')) {
            continue;
        }
        let name = m.as_str().to_string();
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

fn missing_files(cwd: &Path, needed: &[String]) -> Vec<String> {
    needed
        .iter()
        .filter(|f| std::fs::metadata(cwd.join(f)).map(|m| m.len() == 0).unwrap_or(true))
        .cloned()
        .collect()
}

/// The parts of the task that talk about `name`, so the model sees what the next file
/// needs without searching a long prompt for it.
fn requirements(task: &str, name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    task.lines()
        .map(str::trim)
        .filter(|l| l.contains(base) && l.len() < 700)
        .take(4)
        .collect::<Vec<_>>()
        .join("\n")
}

/// True when a text file restates the assignment instead of doing it: nearly all of its
/// longer words come from the task, or it opens by telling someone to write this file.
fn repeats_task(task: &str, name: &str, content: &str) -> bool {
    if !(name.ends_with(".md") || name.ends_with(".txt")) || name.contains("plan") {
        return false;
    }
    let words = |t: &str| -> Vec<String> {
        t.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() > 3)
            .map(String::from)
            .collect()
    };
    let base = name.rsplit('/').next().unwrap_or(name);
    let first = content.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let order = Regex::new(r"(?i)^[\s#*\d.)-]*(write|create|draft|generate|extract|produce|compile|prepare|document|list|build|add|note)\b").unwrap();
    if first.contains(base) && order.is_match(first) {
        return true;
    }
    let known: HashSet<String> = words(task).into_iter().collect();
    let mine = words(content);
    mine.len() >= 8 && mine.iter().filter(|w| known.contains(*w)).count() * 10 >= mine.len() * 7
}

fn cap(s: String, max: usize) -> String {
    if s.chars().count() <= max {
        return s;
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}\n…[cut at {max} characters; use read with offset to see more]")
}

/// Cut a runaway: keep the first copy when a block of 1-8 lines repeats 3+ times at the end.
fn trim_loop(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    for size in 1..=8usize {
        let mut end = lines.len();
        let mut copies = 1;
        while end >= 2 * size && lines[end - size..end] == lines[end - 2 * size..end - size] {
            end -= size;
            copies += 1;
        }
        if copies >= 3 && lines[end - size..end].iter().any(|l| !l.trim().is_empty()) {
            return format!("{}\n", lines[..end].join("\n"));
        }
    }
    text.to_string()
}

fn is_script(name: &str) -> bool {
    name.ends_with(".py")
}

fn is_test(name: &str) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name);
    is_script(name) && (base.starts_with("test_") || base.ends_with("_test.py"))
}

/// Files a script usually produces, better computed than typed by the model.
fn is_data(name: &str) -> bool {
    [".csv", ".json", ".jsonl", ".png", ".svg"].iter().any(|e| name.ends_with(e))
}

/// Existing scripts the task asks to change, judged by the verb on the line naming them.
fn files_to_change(task: &str, existing: &[String]) -> Vec<String> {
    let verb = Regex::new(r"(?i)\b(add|extend|modify|update|fix|implement|edit|refactor|change|repair|patch)\w*\b").unwrap();
    existing
        .iter()
        .filter(|f| is_script(f) && !is_test(f))
        .filter(|f| task.lines().any(|l| l.contains(f.as_str()) && verb.is_match(l)))
        .cloned()
        .collect()
}

/// Order of work: changed scripts first, then the task's own order, except that a data
/// file waits until the scripts that may produce it have been written and run.
fn work_order(changes: &[String], needed: &[String]) -> Vec<String> {
    let mut order: Vec<String> = changes.to_vec();
    let mut scripts: Vec<String> =
        needed.iter().filter(|f| is_script(f) && !is_test(f)).cloned().collect();
    for f in needed {
        if order.contains(f) {
            continue;
        }
        if is_data(f) {
            order.append(&mut scripts);
        }
        if !order.contains(f) {
            order.push(f.clone());
        }
        scripts.retain(|s| s != f);
    }
    order
}

/// The file text inside a reply: the code block for code, the whole reply otherwise.
fn file_text(name: &str, reply: &str) -> String {
    let t = reply.trim();
    let fence = Regex::new(r"(?s)```[\w+-]*[ \t]*\r?\n(.*?)(?:\n```|\z)").unwrap();
    let body = if name.ends_with(".md") {
        if t.starts_with("```") {
            let inner = t.split_once('\n').map(|x| x.1).unwrap_or("");
            inner.strip_suffix("```").unwrap_or(inner).to_string()
        } else {
            t.to_string()
        }
    } else {
        fence
            .captures_iter(t)
            .map(|c| c[1].to_string())
            .max_by_key(|b| b.len())
            .unwrap_or_else(|| t.to_string())
    };
    trim_loop(body.trim_end())
}

/// Run a command in `cwd`, killing it after RUN_SECONDS. Returns (succeeded, output).
fn run_command(cwd: &Path, args: &[&str]) -> (bool, String) {
    let out_path = cwd.join(".openharn-run.log");
    let Ok(log) = std::fs::File::create(&out_path) else {
        return (false, "could not create a log file".into());
    };
    let Ok(log2) = log.try_clone() else {
        return (false, "could not open the log file".into());
    };
    let child = std::process::Command::new(args[0])
        .args(&args[1..])
        .current_dir(cwd)
        .env("MPLBACKEND", "Agg")
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(log2)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return (false, format!("could not start {}: {e}", args[0])),
    };
    let started = Instant::now();
    let ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if started.elapsed() > Duration::from_secs(RUN_SECONDS) => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => break false,
        }
    };
    let text = String::from_utf8_lossy(&std::fs::read(&out_path).unwrap_or_default()).to_string();
    let _ = std::fs::remove_file(&out_path);
    let mut lines: Vec<&str> = text.lines().collect();
    if lines.len() > 40 {
        lines = lines.split_off(lines.len() - 40);
    }
    (ok, cap(lines.join("\n"), 3_000))
}

/// Check a file just written. Ok carries output worth showing, Err what must be fixed.
fn check(cwd: &Path, name: &str, may_run: bool) -> Result<String, String> {
    if name.ends_with(".json") {
        let text = std::fs::read_to_string(cwd.join(name)).unwrap_or_default();
        return serde_json::from_str::<Value>(&text)
            .map(|_| String::new())
            .map_err(|e| format!("It is not valid JSON: {e}"));
    }
    if !is_script(name) {
        return Ok(String::new());
    }
    let compile = "import sys; compile(open(sys.argv[1], encoding='utf-8').read(), sys.argv[1], 'exec')";
    let (ok, out) = run_command(cwd, &["python3", "-c", compile, name]);
    if !ok {
        return Err(format!("It has a syntax error:\n{out}"));
    }
    if !may_run {
        return Ok(String::new());
    }
    let (ok, out) = if is_test(name) {
        run_command(cwd, &["python3", "-m", "pytest", "-q", "-x", name])
    } else {
        run_command(cwd, &["python3", name])
    };
    // A command-line tool run without arguments prints usage and exits with an error.
    if is_test(name) && out.contains("No module named pytest") {
        return Ok(String::new()); // nothing to run it with, which is not the model's fault
    }
    if ok || out.contains("usage:") || out.to_lowercase().starts_with("usage") {
        Ok(out)
    } else {
        Err(format!("Running it failed:\n{out}"))
    }
}

/// Names the original script defines that the new version lost.
fn lost_names(old: &str, new: &str) -> Vec<String> {
    let def = Regex::new(r"(?m)^(?:async )?(?:def|class) (\w+)").unwrap();
    let names = |t: &str| def.captures_iter(t).map(|c| c[1].to_string()).collect::<Vec<_>>();
    let kept = names(new);
    names(old).into_iter().filter(|n| !kept.contains(n)).collect()
}

/// Record ids (S001, SN-04, ...) in `text` that look like the ones in the input files but
/// are not there. A weak model likes to continue a numbered list past its end.
fn invented_ids(sources: &str, text: &str) -> Vec<String> {
    let id = Regex::new(r"\b[A-Z]{1,4}-?\d{2,5}\b").unwrap();
    let shape = |s: &str| -> String {
        s.chars().map(|c| if c.is_ascii_digit() { '0' } else { c }).collect()
    };
    let real: HashSet<&str> = id.find_iter(sources).map(|m| m.as_str()).collect();
    let mut count = std::collections::HashMap::<String, usize>::new();
    for r in &real {
        *count.entry(shape(r)).or_default() += 1;
    }
    let mut out: Vec<String> = Vec::new();
    for m in id.find_iter(text) {
        let t = m.as_str();
        // three or more ids of one shape make it a numbering scheme, not a coincidence
        if !real.contains(t) && count.get(&shape(t)).is_some_and(|n| *n >= 3) && !out.iter().any(|o| o == t) {
            out.push(t.to_string());
        }
    }
    out
}

/// Drop the oldest exchanges once the conversation is too long. The first two messages
/// (instructions, then the task with its input files) always stay.
fn fit(history: &mut Vec<Value>, max_chars: usize) {
    let total = |h: &[Value]| h.iter().map(|m| m.to_string().len()).sum::<usize>();
    while total(history) > max_chars && history.len() > 4 {
        history.drain(2..4);
    }
}

struct Model<'a> {
    cfg: &'a Config,
    client: reqwest::blocking::Client,
    url: String,
    budget: usize,
}

impl Model<'_> {
    fn ask(&mut self, history: &mut Vec<Value>) -> Option<String> {
        for _ in 0..5 {
            fit(history, self.budget);
            let mut body = json!({
                "model": self.cfg.model,
                "messages": history,
                "temperature": env_or("OPENHARN_TEMPERATURE", self.cfg.temperature as f64),
                "max_tokens": env_or("OPENHARN_MAX_TOKENS", 3_000u32),
                "stream": true,
                "stream_options": { "include_usage": true },
            });
            let min_p: f64 = env_or("OPENHARN_MIN_P", 0.0);
            if min_p > 0.0 {
                body["min_p"] = json!(min_p);
            }
            let penalty: f64 = env_or("OPENHARN_REPEAT_PENALTY", 1.0);
            if penalty > 1.0 {
                body["repeat_penalty"] = json!(penalty);
            }
            let mut req = self.client.post(&self.url).json(&body);
            if let Some(k) = &self.cfg.api_key {
                req = req.bearer_auth(k);
            }
            match req.send() {
                Ok(r) if r.status().is_success() => {
                    return Some(agent::stream_response(r, false, true).0);
                }
                Ok(r) => {
                    let code = r.status();
                    let text = r.text().unwrap_or_default();
                    if code.as_u16() == 400 && text.contains("context") && self.budget > 8_000 {
                        self.budget /= 2;
                        continue;
                    }
                    println!("[error] HTTP {code}: {text}");
                    return None;
                }
                Err(e) => {
                    println!("[error] request failed: {e}");
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        }
        None
    }
}

/// Run one task to completion. Returns true when every file it names exists.
pub fn run(cfg: &Config, session: &mut tools::Session, task: &str, schemas: &Value) -> bool {
    let cwd = session.cwd.clone();
    let (existing, needed): (Vec<String>, Vec<String>) =
        named_files(task).into_iter().partition(|f| cwd.join(f).is_file());
    if needed.is_empty() {
        println!("[task] no new file named; using the normal loop");
        agent::run(cfg, &mut Vec::new(), session, task, schemas);
        return true;
    }
    let may_run = std::env::var_os("OPENHARN_NO_RUN").is_none();
    let input_cap: usize = env_or("OPENHARN_RESULT_CAP", 16_000);
    let changes = files_to_change(task, &existing);
    let order = work_order(&changes, &needed);
    println!("[task] input files: {}", existing.join(", "));
    println!("[task] files to write: {}", order.join(", "));

    let mut first = format!("Task:\n{task}");
    for f in existing.iter().filter(|f| !f.ends_with(".png")) {
        let text = String::from_utf8_lossy(&std::fs::read(cwd.join(f)).unwrap_or_default()).to_string();
        first.push_str(&format!("\n\nInput file {f}:\n```\n{}\n```", cap(text, input_cap)));
    }
    let mut sources = first.clone();
    let mut history =
        vec![json!({ "role": "system", "content": SYSTEM }), json!({ "role": "user", "content": first })];
    let mut model = Model {
        cfg,
        client: agent::http_client(),
        url: format!("{}/chat/completions", cfg.base_url.trim_end_matches('/')),
        budget: env_or("OPENHARN_HISTORY_CHARS", 60_000),
    };

    for name in &order {
        let changing = changes.contains(name);
        let path = cwd.join(name);
        if !changing && std::fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false) {
            println!("  · {name}: already produced");
            continue;
        }
        if name.ends_with(".png") {
            println!("  · {name}: no script produced it");
            continue;
        }
        let original = if changing { std::fs::read_to_string(&path).ok() } else { None };
        let need = requirements(task, name);
        let mut ask = if changing {
            format!("Now change {name} as the task says. Reply with the complete new file.")
        } else {
            format!("Now write {name}. Reply with its complete content.")
        };
        if !need.is_empty() {
            ask.push_str(&format!("\nThe task says:\n{need}"));
        }
        if is_script(name) && !is_test(name) && !changing {
            ask.push_str("\nIt will be run as `python3 ");
            ask.push_str(name);
            ask.push_str("` with no arguments, in the folder that holds the input files. Open them by name.");
        }
        let mut refused = 0;
        let mut corrected = false;
        for attempt in 1..=ATTEMPTS {
            history.push(json!({ "role": "user", "content": ask }));
            let Some(reply) = model.ask(&mut history) else { return false };
            let text = file_text(name, &reply);
            history.push(json!({ "role": "assistant", "content": text }));
            let too_short = original.as_ref().is_some_and(|o| text.len() * 2 < o.len());
            if text.trim().is_empty() || too_short {
                println!("  · {name}: attempt {attempt} was {}", if too_short { "incomplete" } else { "empty" });
                ask = format!("That was not the complete file. Reply with all of {name}.");
                continue;
            }
            let lost = original.as_ref().map(|o| lost_names(o, &text)).unwrap_or_default();
            if !lost.is_empty() {
                println!("  · {name}: attempt {attempt} dropped {}", lost.join(", "));
                ask = format!("You removed {}. Keep everything the file already had and reply with all of {name}.", lost.join(", "));
                continue;
            }
            let fake = invented_ids(&sources, &text);
            if !fake.is_empty() && !corrected && !is_script(name) {
                corrected = true;
                println!("  · {name}: attempt {attempt} invented {}", fake.join(", "));
                ask = format!("These do not exist in the input files: {}. Write {name} again without them, using only real entries.", fake.join(", "));
                continue;
            }
            if refused < 1 && repeats_task(task, name, &text) {
                refused += 1;
                println!("  · {name}: attempt {attempt} repeated the instructions");
                ask = format!("That repeats the instructions. Write the actual finished text of {name}, with the real facts from the input files.");
                continue;
            }
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Err(e) = std::fs::write(&path, format!("{}\n", text.trim_end())) {
                println!("  · {name}: {e}");
                break;
            }
            match check(&cwd, name, may_run) {
                Ok(out) => {
                    println!("  · {name}: saved, {} words", text.split_whitespace().count());
                    let mut seen = String::new();
                    if !out.trim().is_empty() {
                        seen.push_str(&format!("\nIt printed:\n{out}"));
                    }
                    if is_script(name) {
                        for f in needed.iter().filter(|f| is_data(f) && !f.ends_with(".png")) {
                            if let Ok(t) = std::fs::read_to_string(cwd.join(f)) {
                                seen.push_str(&format!("\nIt produced {f}:\n{}", cap(t, 3_000)));
                            }
                        }
                    }
                    sources.push_str(&seen);
                    if !seen.is_empty() {
                        history.push(json!({ "role": "user", "content": format!("{name} ran.{seen}") }));
                        history.push(json!({ "role": "assistant", "content": "Understood. I will use these results." }));
                    }
                    break;
                }
                Err(problem) => {
                    println!("  · {name}: attempt {attempt} failed its check: {}", problem.lines().last().unwrap_or(""));
                    ask = format!("{problem}\n\nFix it and reply with the complete corrected {name}.");
                    if attempt == ATTEMPTS {
                        // Never leave the user's own script broken.
                        if let Some(o) = &original {
                            let _ = std::fs::write(&path, o);
                            println!("  · {name}: restored the original");
                        }
                    }
                }
            }
        }
    }

    let left = missing_files(&cwd, &needed);
    if left.is_empty() {
        println!("[task] finished: every named file exists");
    } else {
        println!("[task] stopped with files missing: {}", left.join(", "));
    }
    left.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn finds_named_files_once_and_skips_urls_and_patterns() {
        let t = "Read data.csv. Write plan.md, out/fig_1.png and plan.md. See https://x.org/a.md or *.py";
        assert_eq!(named_files(t), v(&["data.csv", "plan.md", "out/fig_1.png"]));
    }

    #[test]
    fn scripts_come_before_the_data_they_produce() {
        let order = work_order(&v(&["app.py"]), &v(&["plan.md", "out.csv", "clean.py", "test_app.py", "report.md"]));
        assert_eq!(order, v(&["app.py", "plan.md", "clean.py", "out.csv", "test_app.py", "report.md"]));
    }

    #[test]
    fn only_scripts_the_task_changes_are_rewritten() {
        let t = "Read data.csv.\nAdd an export command to app.py.\nRun helper.py to see its output.";
        assert_eq!(files_to_change(t, &v(&["data.csv", "app.py", "helper.py"])), v(&["app.py"]));
    }

    #[test]
    fn takes_code_out_of_a_reply_but_keeps_markdown_whole() {
        assert_eq!(file_text("a.py", "Here:\n```python\nprint(1)\n```\nDone."), "print(1)");
        assert_eq!(file_text("a.md", "# T\n```\ncode\n```\nend"), "# T\n```\ncode\n```\nend");
        assert_eq!(file_text("a.md", "```markdown\n# T\ntext\n```"), "# T\ntext");
    }

    #[test]
    fn trims_a_repeating_tail_but_not_normal_text() {
        assert_eq!(trim_loop("a\nb\nb\nb\nb\n"), "a\nb\n");
        assert_eq!(trim_loop("x\na\nb\na\nb\na\nb\n"), "x\na\nb\n");
        assert_eq!(trim_loop("a\nb\nc\n"), "a\nb\nc\n");
    }

    #[test]
    fn trimming_never_drops_the_task() {
        let mut h = vec![json!({"role":"system","content":"s"}), json!({"role":"user","content":"TASK"})];
        for i in 0..20 {
            h.push(json!({"role":"user","content":format!("ask {i}")}));
            h.push(json!({"role":"assistant","content":"x".repeat(500)}));
        }
        fit(&mut h, 3_000);
        assert_eq!(h[1]["content"], "TASK");
        assert!(h.len() > 4 && h.iter().map(|m| m.to_string().len()).sum::<usize>() <= 3_000);
    }

    #[test]
    fn refuses_a_file_that_repeats_the_task() {
        let task = "3. Write shortlist.md listing each selected paper as: id, title, first author, year, DOI.\n4. Write data.md";
        assert!(repeats_task(task, "shortlist.md", "3. Write shortlist.md listing 6+ papers with id prefix"));
        assert!(!repeats_task(task, "shortlist.md", "# Shortlist\n- S001, Aging of Ti-6Al-4V sheet, Tanaka, 2019, 10.1016/x"));
        assert_eq!(requirements(task, "data.md"), "4. Write data.md");
    }

    #[test]
    fn spots_ids_that_are_not_in_the_inputs() {
        let src = "S001 S002 S003 sensor A12";
        assert_eq!(invented_ids(src, "see S002, S019 and S019; alloy B77"), v(&["S019"]));
        assert!(invented_ids("only S001 here", "S002").is_empty());
    }

    #[test]
    fn spots_functions_a_rewrite_dropped() {
        let old = "def a():\n    pass\nclass B:\n    def m(self): pass\ndef c(): pass\n";
        assert_eq!(lost_names(old, "def a(): pass\nclass B: pass\ndef d(): pass"), v(&["c"]));
    }

    #[test]
    fn a_broken_script_is_reported_and_a_good_one_shows_its_output() {
        let d = std::env::temp_dir().join(format!("openharn-task-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.py"), "print(1").unwrap();
        std::fs::write(d.join("b.py"), "print('hello')").unwrap();
        std::fs::write(d.join("c.py"), "raise ValueError('bad row')").unwrap();
        assert!(check(&d, "a.py", true).unwrap_err().contains("syntax error"));
        assert_eq!(check(&d, "b.py", true).unwrap(), "hello");
        assert!(check(&d, "c.py", true).unwrap_err().contains("bad row"));
        assert_eq!(check(&d, "c.py", false).unwrap(), "");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
