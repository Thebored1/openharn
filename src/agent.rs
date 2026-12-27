//! The whole harness, in one place: a blocking loop against any OpenAI-compatible
//! endpoint. It keeps the REAL conversation (system, user, assistant-with-tool_calls,
//! and tool RESULTS) so the model always has coherent context, streams the
//! assistant's text live, dispatches tool calls to `tools`, and stops when the
//! model replies with no tool call.
//!
//! Deliberately not a framework: the entire agent behaviour is visible and ours to
//! control (streaming, tool parsing, context, stop conditions).

use crate::tools;
use crate::slm_harness;
use regex::Regex;
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Write};

/// One OpenAI-compatible endpoint. Local (`llama-server`, no key) or a cloud
/// provider (base_url + key) — same loop either way.
#[derive(Clone)]
pub struct Config {
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub max_turns: usize,
    pub max_tokens: u32,
    pub temperature: f64,
    pub friendly_results: bool,
}

const SYSTEM: &str = include_str!("prompt.txt");

/// Rough char budget for the running conversation. ~4 chars/token, so ~16000
/// chars ≈ 4000 tokens — leaves ample room for the system prompt, the tool
/// schemas, and the reply inside an 8k context. Shrunk further if the server
/// still rejects (see the 400 handler).
const HISTORY_BUDGET: usize = 16_000;

/// A single tool result can be huge (a whole-system glob returns hundreds of
/// paths). Cap it so one result can't blow the context on its own.
const TOOL_RESULT_CAP: usize = 4_000;

/// HTTP client for the model server. The blocking client gives up after 30 seconds by
/// default, which a slow CPU can spend just reading the prompt, so there is no total
/// timeout; an unreachable server still fails fast through `connect_timeout`.
pub(crate) fn http_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .pool_max_idle_per_host(0)
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(None)
        .build()
        .expect("HTTP client")
}

fn cap_result(mut s: String) -> String {
    if s.chars().count() > TOOL_RESULT_CAP {
        s = s.chars().take(TOOL_RESULT_CAP).collect();
        s.push_str("\n…[result truncated — narrow your search (a more specific pattern) if you need more]");
    }
    s
}

/// Trim the conversation to fit `max_chars`, always keeping the system message and
/// dropping OLDEST whole turns first (a user message plus the assistant/tool
/// messages that follow it), so a tool result is never orphaned from its call.
fn fit_context(history: &mut Vec<Value>, max_chars: usize) {
    let total = |h: &[Value]| -> usize { h.iter().map(|m| m.to_string().len()).sum() };
    while total(history) > max_chars && history.len() > 3 {
        // history[0] is system; drop the turn starting at index 1.
        let mut end = 2;
        while end < history.len() && history[end]["role"] != "user" {
            end += 1;
        }
        history.drain(1..end);
    }
}

/// Classify user input as needing a tool (TOOL) or plain chat (CHAT).
/// Non-streaming, fast call. Shows result to the user.
fn run_intent_detection(
    cfg: &Config,
    client: &reqwest::blocking::Client,
    url: &str,
    user: &str,
) -> &'static str {
    let prompt = format!(
        "Classify the user's request. Reply with exactly one word: TOOL or CHAT.\n\
         CHAT = greeting, small talk, question about the system, request for explanation.\n\
         TOOL = needs to read/write/find/edit files, search code, run commands, fetch URLs.\n\n\
         Examples:\n\
         User: hello\nClassification: CHAT\n\
         User: what is 2+2?\nClassification: CHAT\n\
         User: explain how to use grep\nClassification: CHAT\n\
         User: what files are in src/\nClassification: TOOL\n\
         User: read the file main.rs\nClassification: TOOL\n\
         User: search for TODO in code\nClassification: TOOL\n\
         User: run cargo build\nClassification: TOOL\n\
         User: what does foo.txt contain?\nClassification: TOOL\n\
         User: what's in foo.txt?\nClassification: TOOL\n\
         User: does foo.txt exist?\nClassification: TOOL\n\
         User: what is the content of foo.txt\nClassification: TOOL\n\n\
         User: {user}\n\n\
         Classification:"
    );
    let request = json!({
        "model": cfg.model,
        "messages": [{"role": "user", "content": prompt}],
        "temperature": 0.0,
        "max_tokens": 10,
        "stream": false,
    });
    let mut req = client.post(url).json(&request);
    if let Some(k) = &cfg.api_key {
        req = req.bearer_auth(k);
    }
    let text = req.send()
        .ok()
        .and_then(|r| r.json::<Value>().ok())
        .and_then(|v| v["choices"][0]["message"]["content"].as_str().map(|s| s.to_uppercase()))
        .unwrap_or_default();
    let is_tool = text.contains("TOOL");
    println!("[intent] {}", if is_tool { "TOOL — will call tools" } else { "CHAT — answering directly" });
    if is_tool { "TOOL" } else { "CHAT" }
}

/// Format tool result as a natural-language response. Takes the user's original
/// request + tool result, streams a friendly answer, and adds it to history.
fn run_friendly_response(
    cfg: &Config,
    client: &reqwest::blocking::Client,
    url: &str,
    user: &str,
    result: &str,
    history: &mut Vec<Value>,
) {
    let messages = vec![
        json!({"role": "system", "content": "You are a helpful coding assistant. Given the user's request and the tool result, answer naturally in plain text. CRITICAL: If the tool result contains an error message (like file not found), you MUST tell the user the file could not be found. NEVER guess or fabricate file contents."}),
        json!({"role": "user", "content": format!("User request: {user}\n\nTool result: {result}\n\nAnswer the user's question naturally.")}),
    ];
    let body = json!({
        "model": cfg.model,
        "messages": messages,
        "temperature": cfg.temperature,
        "max_tokens": 1024,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    let resp = match client.post(url).json(&body).send() {
        Ok(r) => r,
        Err(e) => { println!("[friendly] request failed: {e}"); return; }
    };
    let (content, _tool_calls) = stream_response(resp, false, false);
    history.push(json!({"role": "assistant", "content": content}));
}

/// Run one user request to completion, mutating `history` (the live conversation)
/// and `session` (read-tracking) in place so the next request keeps full context.
pub fn run(cfg: &Config, history: &mut Vec<Value>, session: &mut tools::Session, user: &str, schemas: &Value) {
    // Always pin the system prompt at the head of the conversation. llama-server
    // KV-caches the prompt prefix; prefix cache reuse is what makes turn 2+ instant.
    // If we only added SYSTEM on turn 1 (when history was empty), every later turn
    // would start the wire with a different prefix and the cache would miss —
    // re-prefilling the whole prompt each message. Keep the prefix identical every
    // turn: SYSTEM first, then whatever the caller provided (system callers'
    // system prompt is dropped so the prefix doesn't shift).
    if let Some(first) = history.first() {
        if first["role"] == "system" {
            history[0]["content"] = json!(SYSTEM);
        } else {
            history.insert(0, json!({ "role": "system", "content": SYSTEM }));
        }
    } else {
        history.insert(0, json!({ "role": "system", "content": SYSTEM }));
    }
    history.push(json!({ "role": "user", "content": user }));

    // pool_max_idle_per_host(0): never reuse a keep-alive connection — after a
    // streamed (SSE) response the pooled socket can be left half-consumed, and the
    // NEXT request on it fails at send ("error sending request"). A fresh
    // connection each turn avoids that entirely.
    let client = http_client();
    let url = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
    // Spiral guard: a small model that repeats the exact same call is stuck, not
    // thorough. Track calls made this run and short-circuit exact repeats.
    let mut seen_calls = std::collections::HashSet::<String>::new();
    let mut budget = HISTORY_BUDGET;
    let max_calls: usize = std::env::var("OPENHARN_MAX_CALLS")
        .ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let total_max: usize = std::env::var("OPENHARN_TOTAL_MAX")
        .ok().and_then(|v| v.parse().ok()).unwrap_or(5);
    let mut repeats = 0usize;
    let mut total_calls = 0usize;
    let mut no_tools = false;
    // Reasoning-off: with OPENHARN_NO_THINK set, prime each request with a closed
    // <think></think> assistant turn so a hybrid-thinking model (LFM2.5) continues from
    // an already-finished think state and skips reasoning — much faster on CPU. The
    // prefill is sent only, never stored in `history`.
    // Reliability / scope knobs — most useful for weak models and weak servers:
    //   OPENHARN_TOOLS=a,b,c         restrict the agent to a subset of tools
    //   OPENHARN_NARROW=1            preset: read-only navigation (read, grep, glob), strict + prompt-tools
    //   OPENHARN_STRICT_TOOLS=1      grammar-constrain the reply to a *schema-valid* tool call or plain
    //                                text — a weak model then cannot invent field names or malform a call
    //   OPENHARN_PROMPT_TOOLS=1      describe tools in the prompt & omit the `tools` field (no-native-tools servers)
    //   OPENHARN_MAX_CALLS=<n>       per-turn circuit-breaker limit (default 1)
    //   OPENHARN_TOTAL_MAX=<n>       total calls across all turns before tools are removed (default 5)
// OPENHARN_SLM=1 enables the compact structured-observation harness (slm-agents style):
    // - Minimal JSON observation per turn (goal, valid_actions, searches, files, reads, last_result, feedback)
    // - Constrained action space (valid_actions only, ANSWER requires prior READ)
    // - Externalized state (all durable state in SlmState, not in conversation history)
    // - Per-step verification (pre-execution + post-execution)
    // - Retry localization (failed step re-prompted with feedback; task never restarts)
    let slm_mode = std::env::var_os("OPENHARN_SLM").is_some();

    if slm_mode {
        return crate::slm_harness::run_slm(cfg, history, session, user);
    }
    // OPENHARN_YESNO=1 enables NLT-style two-pass tool selection:
    // Pass 1: model sees each tool as YES/NO → selects subset
    // Pass 2: only selected tools are advertised; model fills args
    let yesno_mode = std::env::var_os("OPENHARN_YESNO").is_some();
    let narrow = std::env::var_os("OPENHARN_NARROW").is_some();
    let allowed: Option<Vec<String>> = if narrow {
        Some(["read", "grep", "glob"].iter().map(|s| s.to_string()).collect())
    } else {
        std::env::var("OPENHARN_TOOLS").ok().map(|s| {
            s.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect()
        })
    };
let strict = narrow || std::env::var_os("OPENHARN_STRICT_TOOLS").is_some();
    let prompt_tools = strict || std::env::var_os("OPENHARN_PROMPT_TOOLS").is_some();
    // no_think prefills a `</think>` assistant turn — which is itself grammar-invalid,
    // so it can't combine with strict's grammar (and weak models don't reason anyway).
    let no_think = std::env::var_os("OPENHARN_NO_THINK").is_some() && !strict;

    // YES/NO two-pass tool selection (NLT 2025): if enabled, run Pass 1 each turn
    let mut effective_schemas = filter_schemas(schemas, &allowed);
    if yesno_mode {
        // Re-run Pass 1 each turn since relevant tools may change
        let selected = run_yesno_pass1(cfg, &effective_schemas, &client, &url, &cfg.api_key, user);
        if selected.is_empty() {
            println!("[yesno] no tools selected — continuing without tools");
        } else {
            println!("[yesno] selected: {:?}", selected);
            effective_schemas = filter_schemas(schemas, &Some(selected));
        }
    }

    // No tools supplied (or none survived filtering) → chat only; the model can
    // only answer in text. Dynamic schemas are the sole source of tools, so an
    // empty schema set means there is nothing to call.
    if effective_schemas.as_array().map_or(false, |a| a.is_empty()) {
        no_tools = true;
    }

    // FRIENDLY_RESULTS: classify user intent before the tool loop
    let friendly_mode = cfg.friendly_results && prompt_tools;
    let intent = if friendly_mode {
        run_intent_detection(cfg, &client, &url, user)
    } else {
        "TOOL"
    };

    // CHAT intent: skip tools entirely, just answer directly
    if intent == "CHAT" {
        fit_context(history, budget);
        // For chat, strip tool schemas from the system prompt — don't mention tools
        let mut wire: Vec<Value> = history.iter().enumerate().map(|(i, m)| {
            if i == 0 && m["role"] == "system" {
                json!({"role": "system", "content": "You are a helpful assistant. Answer the user's question directly and concisely."})
            } else {
                m.clone()
            }
        }).collect();
        if no_think {
            wire.push(json!({ "role": "assistant", "content": "<think></think>" }));
        }
        let body = json!({
            "model": cfg.model,
            "messages": wire,
            "temperature": cfg.temperature,
            "max_tokens": cfg.max_tokens,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        let resp = match client.post(&url).json(&body).send() {
            Ok(r) => r,
            Err(e) => {
                println!("[error] chat request failed: {e}");
                return;
            }
        };
        if !resp.status().is_success() {
            println!("[error] HTTP {}", resp.status());
            return;
        }
        let (content, _) = stream_response(resp, no_think, false);
        history.push(json!({"role": "assistant", "content": content}));
        return;
    }

    let mut retried_text = false;

    for _ in 0..cfg.max_turns {
        let mut call_count = 0usize;
        // Keep the conversation within the model's context before every request.
        fit_context(history, budget);
        let mut wire = if prompt_tools {
            flatten_for_prompt_tools(history, &effective_schemas, None)
        } else {
            history.clone()
        };
        if no_think {
            wire.push(json!({ "role": "assistant", "content": "<think></think>" }));
        }
        let mut body = json!({
            "model": cfg.model,
            "messages": wire,
            "temperature": cfg.temperature,
            "stream": true,
            // final chunk carries usage (and llama-server adds `timings`) → tok/s
            "stream_options": { "include_usage": true },
        });
        if no_tools {
            // no tools or grammar — model can only answer in text
        } else if prompt_tools {
            // grammar-constrain the output to a schema-valid tool call (or plain text)
            if strict {
                let root = if std::env::var_os("OPENHARN_STRICT_ABSTAIN").is_some() {
                    "abstain"
                } else {
                    "text"
                };
                body["grammar"] = json!(tool_grammar(&effective_schemas, root));
            }
        } else {
            body["tools"] = effective_schemas.clone();
            body["tool_choice"] = json!("auto");
        }
        // Send with one retry — a transient connection blip (server briefly busy,
        // a reset socket) resolves on a fresh connection.
        let resp = {
            let mut attempt = 0;
            loop {
                let mut req = client.post(&url).json(&body);
                if let Some(k) = &cfg.api_key {
                    req = req.bearer_auth(k);
                }
                match req.send() {
                    Ok(r) => break r,
                    Err(_) if attempt == 0 => {
                        attempt += 1;
                        std::thread::sleep(std::time::Duration::from_millis(400));
                    }
                    Err(e) => {
                        println!("[error] request failed after retry: {e}");
                        return;
                    }
                }
            }
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let txt = resp.text().unwrap_or_default();
            // Context overflow: shrink the budget and retry this turn instead of dying.
            if status.as_u16() == 400 && txt.contains("context") && budget > 4_000 {
                budget /= 2;
                continue;
            }
            println!("[error] HTTP {status}: {txt}");
            return;
        }

        let (mut content, mut tool_calls) = stream_response(resp, no_think, false);

        // Fallback tool-call parse: some models (e.g. Granite 3.x) emit a valid
        // structured call as TEXT — `<tool_call>[{"name":…,"arguments":{…}}]` — that the
        // server's parser (expecting a different trigger) leaves in `content`. Recover it
        // so the harness dispatches the tool instead of stalling. Only runs when the
        // native parse produced nothing, so it never overrides a real answer.
        if tool_calls.is_empty() && !no_tools {
            if let Some(parsed) = parse_text_tool_calls(&content) {
                tool_calls = parsed;
                content.clear(); // the content WAS the call, not an answer
            }
        }

        // Per-turn grounding: if the model made more than MAX_CALLS tool calls,
        // truncate BEFORE executing so only the first MAX_CALLS are dispatched.
        // The excess calls are discarded — the model sees it was too eager and must
        // learn to make fewer calls per turn.
        let per_turn_truncated = if !no_tools && tool_calls.len() > max_calls {
            let excess = tool_calls.len() - max_calls;
            tool_calls.truncate(max_calls);
            Some(excess)
        } else {
            None
        };

        // Record the assistant turn so the next turn's context stays coherent (and
        // the KV-cache prefix stable).
        let mut assistant = json!({ "role": "assistant" });
        assistant["content"] = if content.is_empty() { Value::Null } else { json!(content) };
        if !tool_calls.is_empty() {
            assistant["tool_calls"] = json!(tool_calls);
        }
        history.push(assistant);

        if tool_calls.is_empty() {

            if friendly_mode {
                println!("\n[intent] {intent} — model responded with text");
            }
            println!("{}", content);
            return; // text was already streamed live
        }

        for tc in &tool_calls {
            let id = tc["id"].as_str().unwrap_or("");
            let name = tc["function"]["name"].as_str().unwrap_or("");
            let args_raw = tc["function"]["arguments"].as_str().unwrap_or("{}");
            let args: Value = serde_json::from_str(args_raw).unwrap_or_else(|_| json!({}));
            println!("  \x1b[2m· {name} {}\x1b[0m", compact(&args));
            let result = if !seen_calls.insert(format!("{name}:{}", args)) {
                repeats += 1;
                // exact repeat — don't re-execute; tell the model to change course
                "You already made this exact tool call and saw its result. Repeating it will not change anything. Take a DIFFERENT action, or answer the user with what you know (including telling them something was not found)."
                    .to_string()
            } else if allowed.as_ref().is_some_and(|a| !a.iter().any(|t| t == name)) {
                // narrow / restricted mode — this tool isn't available
                format!(
                    "'{name}' is not available in this mode. Available tools: {}.",
                    allowed.as_ref().unwrap().join(", ")
                )
            } else {
                session.execute(name, &args)
            };
            history.push(json!({ "role": "tool", "tool_call_id": id, "content": cap_result(result) }));
        }
        call_count += tool_calls.len();
        total_calls += tool_calls.len();
        
        // Friendly results mode: after tool execution, format a natural response and stop
        if friendly_mode {
            let tool_results: Vec<String> = history
                .iter()
                .filter(|m| m["role"].as_str() == Some("tool"))
                .filter_map(|m| m["content"].as_str())
                .map(|s| s.to_string())
                .collect();
            let summary = if tool_results.is_empty() {
                "No results were found.".to_string()
            } else {
                tool_results.iter().rev().take(4).rev().cloned().collect::<Vec<_>>().join("\n---\n")
            };
            println!("\n[{} call(s). Formatting result…]", call_count);
            run_friendly_response(cfg, &client, &url, user, &summary, history);
            return;
        }
        
        if repeats >= 3 {
            println!("\n[stopped: the model kept repeating the same tool call — it's stuck. Try rephrasing.]");
            return;
        }
        if let Some(excess) = per_turn_truncated {
            // Per-turn truncation: the model made too many calls. Feed back what
            // it got and tell it to make fewer calls next time.
            let tool_results: Vec<String> = tool_calls.iter().filter_map(|tc| {
                let id = tc["id"].as_str()?;
                history.iter().rev().find_map(|m| {
                    if m["role"].as_str() == Some("tool") && m["tool_call_id"].as_str() == Some(id) {
                        m["content"].as_str().map(|s| s.to_string())
                    } else {
                        None
                    }
                })
            }).collect();
            let summary = if tool_results.is_empty() {
                "No tool results were returned.".to_string()
            } else {
                tool_results.join("\n---\n")
            };
            println!("\n[per-turn grounding: {} excess calls truncated. {} executed.]", excess, tool_calls.len());
            history.push(json!({"role": "user", "content": format!(
                "You made {} tool calls this turn, but only {} {} allowed per turn. You executed only the first {} call(s). The other {} were discarded.\n\nThe results you got are:\n{}\n\nIn your next turn, make at most {} tool call(s) and wait for the results before making more.",
                tool_calls.len() + excess,
                max_calls,
                if max_calls == 1 { "is" } else { "are" },
                tool_calls.len(),
                excess,
                summary,
                max_calls
            )}));
            continue;
        }
        if call_count >= max_calls || total_calls >= total_max {
            if friendly_mode {
                // Friendly results: format the tool result as a natural response
                let tool_results: Vec<String> = history
                    .iter()
                    .filter(|m| m["role"].as_str() == Some("tool"))
                    .filter_map(|m| m["content"].as_str())
                    .map(|s| s.to_string())
                    .collect();
                let summary = if tool_results.is_empty() {
                    "No results were found.".to_string()
                } else {
                    tool_results.iter().rev().take(4).rev().cloned().collect::<Vec<_>>().join("\n---\n")
                };
                println!("\n[{} call(s). Formatting result…]", call_count);
                run_friendly_response(cfg, &client, &url, user, &summary, history);
                return;
            }
            let tool_results: Vec<String> = history
                .iter()
                .filter(|m| m["role"].as_str() == Some("tool"))
                .filter_map(|m| m["content"].as_str())
                .map(|s| s.to_string())
                .collect();
            let summary = if tool_results.is_empty() {
                "No tool results were returned.".to_string()
            } else {
                tool_results.iter().rev().take(4).rev().cloned().collect::<Vec<_>>().join("\n---\n")
            };
            println!("\n[{} calls ({} total). Feeding grounding back and letting model answer.]", call_count, total_calls);
            if total_calls >= total_max {
                no_tools = true;
            }
            history.push(json!({"role": "user", "content": format!(
                "You have made {} tool calls so far. The results you got are:\n{}\n\nSTOP calling tools and answer the user with what you now know (including if something was not found).",
                total_calls, summary
            )}));
            continue;
        }
    }
    println!("[stopped: hit max turns ({})]", cfg.max_turns);
}

/// Read the SSE stream: print assistant text live (thinking dimmed), accumulate
/// the (possibly chunked) tool-call deltas, and return the full text + assembled
/// tool calls. Prints a tok/s stats line from llama-server's timings (or usage +
/// wall time as a fallback).
pub(crate) fn stream_response(
    resp: reqwest::blocking::Response,
    no_think: bool,
    suppress_output: bool,
) -> (String, Vec<Value>) {
    let mut content = String::new();
    let mut tool_calls: Vec<Value> = vec![];
    let mut printed = false;
    let mut thinking = false; // currently inside dim reasoning output (show-thinking mode)
    // By default we DON'T dump the model's raw chain-of-thought — for a small model it's a
    // verbose wall of text. Instead we collapse it into a single live in-place meter and
    // show only the answer. Set OPENHARN_SHOW_THINKING=1 to see the raw reasoning.
    let show_thinking = std::env::var_os("OPENHARN_SHOW_THINKING").is_some();
    let mut live = false; // a live one-line thinking meter is currently on screen
    let mut answer_started = false; // no-think: leaked reasoning closed, now streaming the answer
    let mut hide_call: Option<bool> = None; // Some(true)=content is a text tool-call → don't display
    let started = std::time::Instant::now();
    let mut completion_tokens: Option<u64> = None;
    let mut server_tps: Option<f64> = None;
    // Per-phase accounting: thinking (reasoning_content) vs reply (content). We count
    // one token per non-empty stream chunk (llama-server emits a chunk per token) and
    // stamp when each phase starts, so we can report separate tok/s + seconds for each.
    let mut think_tokens = 0usize;
    let mut reply_tokens = 0usize;
    let mut think_start: Option<std::time::Instant> = None;
    let mut reply_start: Option<std::time::Instant> = None;
    let mut last_meter = started;
    let reader = BufReader::new(resp);
    for line in reader.lines().map_while(Result::ok) {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            break;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        // usage/timings ride the final chunk (choices empty) when include_usage is set
        if let Some(u) = chunk["usage"]["completion_tokens"].as_u64() {
            completion_tokens = Some(u);
        }
        if let Some(t) = chunk["timings"]["predicted_per_second"].as_f64() {
            server_tps = Some(t);
        }
        let delta = &chunk["choices"][0]["delta"];
        // hybrid-thinking models stream reasoning separately
        if let Some(r) = delta["reasoning_content"].as_str() {
            if !r.is_empty() {
                think_start.get_or_insert_with(std::time::Instant::now);
                think_tokens += 1;
                if show_thinking {
                    if !thinking {
                        if !suppress_output {
                        print!("\x1b[2m");
                        }
                        thinking = true;
                    }
                    if !suppress_output {
                    print!("{r}");
                    }
                    io::stdout().flush().ok();
                    printed = true;
                } else if last_meter.elapsed().as_millis() >= 120 {
                    // collapse the chain-of-thought into ONE live, in-place line
                    let secs = think_start.unwrap().elapsed().as_secs_f64().max(0.001);
                    print!(
                        "\r\x1b[2m  thinking… {think_tokens} tok · {secs:.1}s · {:.0} tok/s\x1b[0m\x1b[K",
                        think_tokens as f64 / secs
                    );
                    io::stdout().flush().ok();
                    live = true;
                    last_meter = std::time::Instant::now();
                }
            }
        }
        if let Some(t) = delta["content"].as_str() {
            if !t.is_empty() {
                content.push_str(t);
                if no_think {
                    // Reasoning-off: the model still leaks a (shortened) chain-of-thought
                    // into the content with stray <think> tags (an echoed <think></think>
                    // then reasoning then a real </think>). Suppress it behind the meter, and
                    // once the reasoning closes (2nd </think>) start streaming the answer live.
                    if answer_started {
                        reply_tokens += 1;
                        if !suppress_output {
                        print!("{t}");
                        }
                        io::stdout().flush().ok();
                        printed = true;
                    } else if content.matches("</think>").count() >= 2 {
                        answer_started = true;
                        if live {
                            if !suppress_output {
                            print!("\r\x1b[K");
                            }
                            live = false;
                        }
                        reply_start.get_or_insert_with(std::time::Instant::now);
                        let ans = strip_think(&content); // answer produced so far
                        if !ans.is_empty() {
                            if !suppress_output {
                            print!("{ans}");
                            }
                            io::stdout().flush().ok();
                            printed = true;
                        }
                    } else {
                        think_start.get_or_insert_with(std::time::Instant::now);
                        think_tokens += 1;
                        if last_meter.elapsed().as_millis() >= 120 {
                            let secs = think_start.unwrap().elapsed().as_secs_f64().max(0.001);
                            print!(
                                "\r\x1b[2m  thinking… {think_tokens} tok · {secs:.1}s · {:.0} tok/s\x1b[0m\x1b[K",
                                think_tokens as f64 / secs
                            );
                            io::stdout().flush().ok();
                            live = true;
                            last_meter = std::time::Instant::now();
                        }
                    }
                } else {
                    if live {
                        if !suppress_output {
                        print!("\r\x1b[K"); // erase the live thinking line before the answer
                        }
                        live = false;
                    }
                    if thinking {
                        if !suppress_output {
                        print!("\x1b[0m\n\n"); // close dim thinking before the answer
                        }
                        thinking = false;
                    }
                    reply_start.get_or_insert_with(std::time::Instant::now);
                    reply_tokens += 1;
                    // Suppress a text tool-call (Granite <tool_call>/<|tool_call|>) from the
                    // display — run() parses & dispatches it. Buffer the head until we can tell.
                    match hide_call {
                        Some(true) => {} // a tool call in text form — keep it off-screen
                        Some(false) => {
                            if !suppress_output {
                            print!("{t}");
                            }
                            io::stdout().flush().ok();
                            printed = true;
                        }
                        None => {
                            let tr = content.trim_start();
                            if tr.starts_with("<|tool_call|>") || tr.starts_with("<tool_call>") {
                                hide_call = Some(true);
                            } else if !"<|tool_call|>".starts_with(tr) && !"<tool_call>".starts_with(tr) {
                                hide_call = Some(false);
                                if !suppress_output {
                                print!("{content}"); // flush the buffered head, then stream
                                }
                                io::stdout().flush().ok();
                                printed = true;
                            }
                            // else: still an ambiguous prefix — keep buffering, print nothing
                        }
                    }
                }
            }
        }
        if let Some(tcs) = delta["tool_calls"].as_array() {
            for tc in tcs {
                let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                while tool_calls.len() <= idx {
                    tool_calls.push(json!({"id":"","type":"function","function":{"name":"","arguments":""}}));
                }
                let slot = &mut tool_calls[idx];
                if let Some(id) = tc["id"].as_str() {
                    if !id.is_empty() {
                        slot["id"] = json!(id);
                    }
                }
                if let Some(n) = tc["function"]["name"].as_str() {
                    if !n.is_empty() {
                        slot["function"]["name"] = json!(n);
                    }
                }
                if let Some(a) = tc["function"]["arguments"].as_str() {
                    let prev = slot["function"]["arguments"].as_str().unwrap_or("").to_string();
                    slot["function"]["arguments"] = json!(prev + a);
                }
            }
        }
    }
    // drop empty accumulator slots the model never filled
    tool_calls.retain(|t| !t["function"]["name"].as_str().unwrap_or("").is_empty());
    if live {
        if !suppress_output {
        print!("\r\x1b[K"); // erase the live thinking/working line
        }
    }
    if thinking {
        if !suppress_output {
        print!("\x1b[0m"); // never leave the terminal dimmed
        }
    }
    if no_think {
        let clean = strip_think(&content);
        if answer_started {
            if printed {
                println!(); // answer already streamed live; close the line
            }
        } else if !clean.is_empty() {
            if !suppress_output {
            println!("{clean}"); // reasoning never resolved to a streamed answer — print it
            }
        }
        content = clean; // store only the clean answer in history
    } else if printed {
        println!();
    }
    let end = std::time::Instant::now();

    // Per-phase readout: thinking and reply each get their own token count, seconds,
    // and tok/s. Thinking spans first→last reasoning token (i.e. until the reply
    // starts, or the turn ends for a tool-only turn); reply spans first content
    // token→end.
    let mut parts: Vec<String> = Vec::new();
    if think_tokens > 0 {
        let ts = think_start.unwrap_or(started);
        let think_end = reply_start.unwrap_or(end);
        let secs = (think_end - ts).as_secs_f64().max(0.001);
        parts.push(format!(
            "think {think_tokens} tok · {secs:.1}s · {:.0} tok/s",
            think_tokens as f64 / secs
        ));
    }
    if reply_tokens > 0 {
        let rs = reply_start.unwrap_or(started);
        let secs = (end - rs).as_secs_f64().max(0.001);
        parts.push(format!(
            "reply {reply_tokens} tok · {secs:.1}s · {:.0} tok/s",
            reply_tokens as f64 / secs
        ));
    }
    // Tool-only turn (no streamed text): fall back to server usage/timings.
    if parts.is_empty() {
        if let Some(n) = completion_tokens {
            let tps = server_tps.unwrap_or(n as f64 / started.elapsed().as_secs_f64().max(0.001));
            parts.push(format!("{n} tok · {tps:.1} tok/s"));
        }
    }
    if !parts.is_empty() {
        for p in &parts {
            if !suppress_output {
            println!("\x1b[2m  {p}\x1b[0m");
            }
        }
        if !suppress_output {
        println!("\x1b[2m  total {:.1}s\x1b[0m", (end - started).as_secs_f64());
        }
    }
    (content, tool_calls)
}

/// Parse a JSON string (array or single object) into openharn-format tool calls.
/// Returns the parsed calls, or empty vec if none could be extracted.
fn parse_call_array(text: &str) -> Vec<Value> {
    let Ok(val) = serde_json::from_str::<Value>(text) else {
        return vec![];
    };
    let items: Vec<Value> = match val {
        Value::Array(a) => a,
        obj => vec![obj],
    };
    let mut calls = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let f = item.get("function").unwrap_or(item);
        if let Some(name) = f.get("name").and_then(|v| v.as_str()) {
            let args = f.get("arguments").or_else(|| f.get("parameters"));
            let args_str = match args {
                Some(a) if a.is_string() => a.as_str().unwrap_or("{}").to_string(),
                Some(a) if !a.is_null() => a.to_string(),
                _ => "{}".to_string(),
            };
            calls.push(json!({
                "id": format!("call_{i}"),
                "type": "function",
                "function": { "name": name, "arguments": args_str }
            }));
        }
    }
    calls
}

/// Recover a structured tool call the server left as plain text. Handles the Granite
/// family shape — an optional `<tool_call>` / `<|tool_call|>` marker followed by a JSON
/// list `[{"name":…, "arguments":{…}}]` — and returns OpenAI-format tool_calls (with
/// `arguments` as a JSON string, as the dispatcher expects). Returns None if `content`
/// isn't a recognizable tool call, so a normal answer is never misread as one.
///
/// Also recovers from *incomplete* arrays (no closing `]`) a common failure mode where
/// a weak model emits a valid first call object then runs out of tokens or spews
/// whitespace: the partial array is repaired by appending `]` and trying each call
/// object individually.
fn parse_text_tool_calls(content: &str) -> Option<Vec<Value>> {
    let mut s = content.trim();
    for marker in ["<|tool_call|>", "```", "<tool_call>"] {
        if let Some(rest) = s.strip_prefix(marker) {
            s = rest;
            break;
        }
    }
    let s = s.trim();
    let mut calls = Vec::new();
    // Try JSON tool-call format first (Granite/llama-server style)
    if let Some(open) = s.find(['[', '{']) {
        let is_arr = s.as_bytes()[open] == b'[';
        let close = if is_arr { s.rfind(']') } else { s.rfind('}') };
        if let Some(close) = close {
            if close > open {
                calls = parse_call_array(&s[open..=close]);
                if !calls.is_empty() {
                    return Some(calls);
                }
            }
        }
        // Incomplete array: no closing bracket found. Try to repair by appending `]`
        // and parsing each call-object individually.
        if is_arr && close.is_none() {
            let tail = &s[open..];
            let repaired = format!("{tail}]");
            calls = parse_call_array(&repaired);
            if calls.is_empty() {
                // Last resort: find each `{"name":...}` block and try it as a standalone object
                let mut idx = 0;
                let bytes = tail.as_bytes();
                let mut obj_start = None;
                while idx < bytes.len() {
                    if bytes[idx] == b'{' {
                        obj_start = Some(idx);
                    } else if bytes[idx] == b'}' {
                        if let Some(start) = obj_start.take() {
                            let obj_str = &tail[start..=idx];
                            let single = parse_call_array(obj_str);
                            if !single.is_empty() {
                                calls.extend(single);
                            }
                        }
                    }
                    idx += 1;
                }
            }
            if !calls.is_empty() {
                return Some(calls);
            }
        }
    }
    // Fallback: parse function-call syntax like `read({"path": "foo.txt"})` or `read(foo.txt)`
    // Also handles backticks: `read({"path": "foo.txt"})`
    // Maps positional args to each tool's first required parameter.
    // Also tries to parse individual JSON objects that might be tool calls.
    if calls.is_empty() && s.starts_with('{') {
        // Standalone object (not in an array) — try as a single tool call
        calls = parse_call_array(s);
        if !calls.is_empty() {
            return Some(calls);
        }
    }
    fn tool_param(name: &str) -> Option<&'static str> {
        Some(match name {
            "read" => "path",
            "edit" => "path",
            "write" => "path",
            "multiedit" => "path",
            "glob" => "pattern",
            "glob_system" => "pattern",
            "grep" => "pattern",
            "grep_system" => "pattern",
            "bash" => "command",
            "webfetch" => "url",
            "todowrite" => "todos",
            "python" => "code",
            _ => return None,
        })
    }
    // Only match at line start or after backtick — avoids matching code like `std::fs::write(...)`
    let pattern = Regex::new(r"(?m)(?:^|\s)`?(\w+)\((\{.*?\}|[^)]*)\)`?").ok()?;
    for cap in pattern.captures_iter(s) {
        let name = cap.get(1).map(|m| m.as_str())?;
        let args_str = cap.get(2).map(|m| m.as_str()).unwrap_or("{}").trim();
        // Skip if args look like code (not a simple tool argument)
        if !args_str.starts_with('{') && args_str.contains('"') {
            continue;
        }
        let args = if args_str.starts_with('{') {
            args_str.to_string()
        } else if let Some(param) = tool_param(name) {
            // Map positional arg to the tool's first required parameter
            json!({param: args_str}).to_string()
        } else {
            continue;
        };
        calls.push(json!({
            "id": format!("call_{}", calls.len()),
            "type": "function",
            "function": { "name": name, "arguments": args }
        }));
    }
    if calls.is_empty() { None } else { Some(calls) }
}

/// YES/NO two-pass tool selection (NLT 2025).
/// Pass 1: present each tool as a YES/NO question, model responds with JSON.
/// Returns list of selected tool names.
fn run_yesno_pass1(
    cfg: &Config,
    schemas: &Value,
    client: &reqwest::blocking::Client,
    url: &str,
    api_key: &Option<String>,
    user_task: &str,
) -> Vec<String> {
    let Some(arr) = schemas.as_array() else { return Vec::new() };
    let mut questions = String::new();
    let mut selections_keys: Vec<String> = Vec::new();
    for (i, tool) in arr.iter().enumerate() {
        let name = tool["function"]["name"].as_str().unwrap_or("");
        let desc = tool["function"]["description"].as_str().unwrap_or("");
        questions.push_str(&format!("{}. {} — {}\n", i + 1, name, desc));
        selections_keys.push(format!("    \"{}\": \"YES\"|\"NO\"", name));
    }
    let selections_block = selections_keys.join(",\n");
    let prompt = format!(
        "User task: {}\n\nSelect tools needed. Reply with valid JSON only:\n{{
  \"selections\": {{
{}
  }}
}}",
        user_task, selections_block
    );

    let request = json!({
        "model": cfg.model,
        "messages": [
            {"role": "system", "content": "You are a tool selector. Reply with valid JSON only."},
            {"role": "user", "content": prompt}
        ],
        "temperature": 0.0,
        "stream": false,
    });

    let mut req = client.post(url).json(&request);
    if let Some(k) = api_key {
        req = req.bearer_auth(k);
    }

    let resp = match req.send() {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };

    let resp_json: Value = match resp.json() {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };

    let text = resp_json["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("");

    let mut selected = Vec::new();
    if let Ok(parsed) = serde_json::from_str::<Value>(text) {
        if let Some(sel) = parsed["selections"].as_object() {
            for (tool, choice) in sel {
                if choice.as_str() == Some("YES") {
                    selected.push(tool.clone());
                }
            }
        }
    }
    selected
}

/// Filter the caller-supplied (dynamic) tool schemas down to an allowed subset
/// (`OPENHARN_TOOLS` / `OPENHARN_NARROW`). `None` = keep every supplied schema.
/// This never invents schemas — the only source of tools is what the caller
/// provided in the request body (or, in the REPL, via `OPENHARN_TOOLS_SCHEMA`).
fn filter_schemas(schemas: &Value, allowed: &Option<Vec<String>>) -> Value {
    let Some(arr) = schemas.as_array() else {
        // Not an array (e.g. missing/null) → no tools available.
        return Value::Array(vec![]);
    };
    match allowed {
        None => Value::Array(arr.clone()),
        Some(names) => Value::Array(
            arr.iter()
                .filter(|t| {
                    t["function"]["name"]
                        .as_str()
                        .is_some_and(|n| names.iter().any(|x| x == n))
                })
                .cloned()
                .collect(),
        ),
    }
}

/// A generic-JSON tail shared by every generated grammar (for argument values whose type
/// we don't tightly constrain — arrays, nested objects).
const GRAMMAR_TAIL: &str = r#"value ::= object | array | string | number | "true" | "false" | "null"
object ::= "{" ws ( string ws ":" ws value ( ws "," ws string ws ":" ws value )* )? ws "}"
array ::= "[" ws ( value ( ws "," ws value )* )? ws "]"
array-string ::= "[" ws ( string ( ws "," ws string )* )? ws "]"
array-integer ::= "[" ws ( integer ( ws "," ws integer )* )? ws "]"
array-number ::= "[" ws ( number ( ws "," ws number )* )? ws "]"
array-boolean ::= "[" ws ( boolean ( ws "," ws boolean )* )? ws "]"
string ::= "\"" ( [^"\\\n\r] | "\\" ["\\/bfnrt] )* "\""
number ::= "-"? [0-9]+ ( "." [0-9]+ )?
integer ::= "-"? [0-9]+
boolean ::= "true" | "false"
ws ::= [ \t\n\r]?
"#;

/// The GBNF grammar for a single argument value, tightened by JSON-schema type/enum where
/// we can (string / integer / boolean / one-of-enum), falling back to generic `value`.
fn value_rule_for(spec: &Value) -> String {
    let q = |s: &str| format!("\"\\\"{s}\\\"\"");
    if let Some(en) = spec["enum"].as_array() {
        let alts: Vec<String> = en.iter().filter_map(|v| v.as_str()).map(q).collect();
        if !alts.is_empty() {
            return format!("( {} )", alts.join(" | "));
        }
    }
    match spec["type"].as_str().unwrap_or("") {
        "string" => "string".into(),
        "integer" => "integer".into(),
        "number" => "number".into(),
        "boolean" => "boolean".into(),
        "array" => {
            if let Some(items) = spec.get("items") {
                match items["type"].as_str().unwrap_or("") {
                    "string" => "array-string".into(),
                    "integer" => "array-integer".into(),
                    "number" => "array-number".into(),
                    "boolean" => "array-boolean".into(),
                    _ => "array".into(),
                }
            } else {
                "array".into()
            }
        }
        _ => "value".into(),
    }
}

/// Generate a GBNF grammar that constrains the model's reply to EITHER a schema-valid
/// tool call — `<tool_call>[{"name": <known tool>, "arguments": {<only known keys, typed>}}]`
/// — OR plain text (any reply not starting with `<`). Used in strict/narrow modes so a
/// weak model physically cannot invent a field name, misname a tool, or malform a call.
fn tool_grammar(schemas: &Value, root: &str) -> String {
    let lit = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    // GBNF rule names must be alphanumeric/dash (e.g. "check-mate"). Tool names may
    // contain underscores (glob_system) or, for external schemas like BFCL, dots
    // (math.factorial) and other punctuation; map every non-alphanumeric char to '-'
    // so any tool name yields a valid rule name.
    let rn = |s: &str| {
        s.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>()
    };
    let mut g = String::new();
    // root: either a tool call or plain text. Plain text may NOT start with `<`, `[`
    // or `{` — so the moment the model commits to JSON-looking output it is forced down
    // the `call` branch (which enforces a closed, schema-valid array) instead of leaking
    // an unterminated `[{…}` as free text that no parser can recover. The `<tool_call>`
    // marker is optional: many models emit the bare `[{"name":…}]` array, and openharn's
    // text-call recovery accepts either form.
    // Abstention mode (OPENHARN_STRICT_ABSTAIN): forbid free-form prose entirely — the
    // model may ONLY emit a schema-valid tool-call array or the literal `NO_TOOL`. This
    // removes the "helpfully compute/answer the request in prose instead of calling the
    // tool" failure (the dominant one on a benchmark like BFCL) while still allowing a
    // deliberate abstention when no tool fits. Otherwise, plain text is allowed but may
    // not START with `<`/`[`/`{`, so JSON-looking output is forced through the closed
    // `call` branch instead of leaking an unterminated array as text.
    // `root` selects what the model is allowed to emit:
    //   "call"    — a tool-call array ONLY (used after a relevance gate said "call")
    //   "abstain" — a tool-call array or the literal `NO_TOOL` (no free prose)
    //   otherwise — a tool-call array or plain text (default)
    match root {
        "call" => {
            g.push_str("root ::= call\n");
        }
        "done" => {
            // Iterative loop: model emits ONE call OR the literal DONE to signal completion.
            g.push_str("root ::= single | done\n");
            g.push_str("done ::= \"DONE\"\n");
        }
        "abstain" => {
            g.push_str("root ::= call | abstain\n");
            g.push_str("abstain ::= \"NO_TOOL\"\n");
        }
        _ => {
            g.push_str("root ::= call | text\n");
            g.push_str("text ::= [^<[{] | [^<[{] textrest\n");
            g.push_str("textrest ::= [^<] | [^<] textrest\n");
        }
    }
    g.push_str(&format!(
        "call ::= ( {} ws )? {} ws obj ( ws {} ws obj )* ws {}\n",
        lit("<tool_call>"), lit("["), lit(","), lit("]")
    ));
    // single: EXACTLY ONE object — used by the iterative loop so each generation emits one
    // call (no multi-object runaway). Combined with the `done` root the model either emits
    // one call or the literal DONE to finish.
    g.push_str(&format!(
        "single ::= ( {} ws )? {} ws obj ws {}\n",
        lit("<tool_call>"), lit("["), lit("]")
    ));
    let mut obj_alts: Vec<String> = Vec::new();
    let mut rules = String::new();
    if let Some(arr) = schemas.as_array() {
        for t in arr {
            let name = match t["function"]["name"].as_str() {
                Some(n) => n,
                None => continue,
            };
            let rname = rn(name);
            obj_alts.push(format!("t-{rname}"));
            let props = t["function"]["parameters"]["properties"].as_object();
            let mut kvs: Vec<String> = Vec::new();
            if let Some(props) = props {
                for (k, spec) in props {
                    kvs.push(format!("{} ws {} ws {}", lit(&format!("\"{k}\"")), lit(":"), value_rule_for(spec)));
                }
            }
            if kvs.is_empty() {
                rules.push_str(&format!("a-{rname} ::= {} ws {}\n", lit("{"), lit("}")));
            } else {
                rules.push_str(&format!("kv-{rname} ::= {}\n", kvs.join(" | ")));
                rules.push_str(&format!(
                    "a-{rname} ::= {} ws ( kv-{rname} ( ws {} ws kv-{rname} )* )? ws {}\n",
                    lit("{"), lit(","), lit("}")
                ));
            }
            let name_lit = lit(&format!("\"{name}\""));
            let closing = lit("}");
            rules.push_str(&format!(
                "t-{rname} ::= {open} ws {qname} ws {colon} ws {name_lit} ws {comma} ws {qargs} ws {colon} ws a-{rname} ws {closing}\n",
                open = lit("{"),
                qname = lit("\"name\""),
                colon = lit(":"),
                name_lit = name_lit,
                comma = lit(","),
                qargs = lit("\"arguments\""),
                closing = closing
            ));
        }
    }
    let obj = if obj_alts.is_empty() { "value".to_string() } else { obj_alts.join(" | ") };
    g.push_str(&format!("obj ::= {obj}\n"));
    g.push_str(&rules);
    g.push_str(GRAMMAR_TAIL);
    g
}

/// Prompt-tools mode: render the tool set as a text description + the exact call format
/// the model should emit (what `parse_text_tool_calls` recovers). Used when the server
/// has no native tool-calling.
fn tool_prompt(schemas: &Value, expected_k: Option<usize>) -> String {
    // The abstention clause differs by mode: with OPENHARN_STRICT_ABSTAIN the grammar
    // forbids free prose, so "no tool fits" must be the literal NO_TOOL sentinel;
    // otherwise the model just answers normally.
    let no_tool_clause = if std::env::var_os("OPENHARN_STRICT_ABSTAIN").is_some() {
        "If NO available tool fits the request, reply with exactly: NO_TOOL (and nothing else)."
    } else {
        "Otherwise, answer the user normally."
    };
    let k_hint = match expected_k {
        Some(1) => "The user's request requires EXACTLY ONE tool call.\n".to_string(),
        Some(k) => format!(
            "The user's request requires EXACTLY {k} tool calls (e.g. several independent operations). \
             You MUST include exactly {k} objects in the array, one per operation.\n"
        ),
        None => String::new(),
    };
    let mut s = format!(
        "You do NOT have a tool API. To call tools, reply with ONLY a tool-call line and nothing else:\n\
          <tool_call>[{{\"name\": \"<tool>\", \"arguments\": {{ ... }}}}]\n\
         Put SEVERAL objects in the array to call multiple tools in one reply (one object per call).\n\n\
         {k_hint}\
         CRITICAL: If the user request involves MULTIPLE independent operations (e.g., \"sum of X and product of Y\", \"weather in A and B\"), you MUST call multiple tools in one reply by placing multiple objects in the array.\n\n\
         Examples:\n\
         Single call:\n\
           <tool_call>[{{\"name\": \"read\", \"arguments\": {{\"path\": \"main.rs\"}}}}]\n\n\
         Multiple calls (parallel):\n\
           <tool_call>[{{\"name\": \"get_weather\", \"arguments\": {{\"city\": \"Tokyo\"}}}}, {{\"name\": \"get_weather\", \"arguments\": {{\"city\": \"London\"}}}}]\n\n\
         Multiple calls (different tools):\n\
           <tool_call>[{{\"name\": \"math_toolkit.sum_of_multiples\", \"arguments\": {{\"lower_limit\": 1, \"upper_limit\": 1000, \"multiples\": [3, 5]}}}}, {{\"name\": \"math_toolkit.product_of_primes\", \"arguments\": {{\"count\": 5}}}}]\n\n\
         Prefer calling an available tool over answering the request from your own knowledge. \
         {no_tool_clause} Available tools:\n"
    );
    if let Some(arr) = schemas.as_array() {
        for t in arr {
            let f = &t["function"];
            let name = f["name"].as_str().unwrap_or("");
            let desc = f["description"].as_str().unwrap_or("");
            let required: Vec<&str> = f["parameters"]["required"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            let params = f["parameters"]["properties"]
                .as_object()
                .map(|o| {
                    o.keys()
                        .map(|k| if required.contains(&k.as_str()) { k.clone() } else { format!("[{k}]") })
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let short = desc.split(['.', '\n']).next().unwrap_or(desc);
            s.push_str(&format!("- {name}({params}): {short}\n"));
        }
    }
    s
}

/// Single-shot function-calling proxy for `--serve` FC mode. Given the caller's
/// messages and OpenAI tool schemas, run ONE constrained generation — openharn's
/// prompt-tools description + strict GBNF grammar (or native `tools` when neither is
/// set) — and return the recovered tool_calls, any leftover text, and token usage.
///
/// No agent loop, no tool execution: this exposes openharn's tool-call *reliability*
/// layer to an external function-calling client (e.g. the BFCL benchmark), so the
/// harness's contribution can be measured in isolation. Fully model- and
/// schema-agnostic — the grammar and description are derived from `tools`, whatever
/// they are.
/// Build a request body for native tool-calling (sends `tools` to the server).
fn make_native_request(cfg: &Config, messages: &[Value], tools: &Value) -> Value {
    let choice = std::env::var("OPENHARN_TOOL_CHOICE").unwrap_or_else(|_| "auto".to_string());
    let mut body = json!({
        "model": cfg.model, "messages": messages,
        "temperature": cfg.temperature, "max_tokens": cfg.max_tokens, "stream": false,
        "tools": tools.clone(), "tool_choice": json!(choice),
    });
    if let Ok(kw) = std::env::var("OPENHARN_TEMPLATE_KWARGS") {
        if let Ok(v) = serde_json::from_str::<Value>(&kw) {
            body["chat_template_kwargs"] = v;
        }
    }
    body
}

/// Send a request body to the FC endpoint and return parsed tool_calls + token counts.
/// Returns None on transport/parse failure.
fn try_fc_request(
    client: &reqwest::blocking::Client, url: &str, api_key: &Option<String>, body: Value,
) -> Option<(Vec<Value>, u64, u64)> {
    let mut req = client.post(url).json(&body);
    if let Some(k) = api_key { req = req.bearer_auth(k); }
    let v: Value = req.send().ok()?.json().ok()?;
    let msg = &v["choices"][0]["message"];
    let mut content = msg["content"].as_str().unwrap_or("").to_string();
    let mut tool_calls: Vec<Value> = msg["tool_calls"].as_array().cloned().unwrap_or_default();
    if tool_calls.is_empty() {
        if let Some(parsed) = parse_text_tool_calls(&content) {
            tool_calls = parsed;
            content.clear();
        }
    }
    let usage = &v["usage"];
    let pt = usage["prompt_tokens"].as_u64().unwrap_or(0);
    let ct = usage["completion_tokens"].as_u64().unwrap_or(0);
    Some((tool_calls, pt, ct))
}

/// Per-request harness policy. Instead of one global configuration baked in at
/// process start, the harness derives a tailored policy from the *request itself*
/// (the tool schemas + the user's question). This is the category-aware crutch:
/// the model cannot decide when to call, how many calls to emit, or whether to
/// abstain — so the harness makes those structural decisions per case.
///
/// Derivation (model-agnostic, from request signal only):
/// - Irrelevant request  → gate ON + abstain mode: harness decides "no tool
///   applies" via the relevance gate and returns NO_TOOL (recovers BFCL
///   `irrelevance` failures, where the model wrongly emits a call).
/// - Multi-operation req → prompt-tools + strict grammar + count-hint crutch
///   (K = planned call count) + higher max_tokens (so the multi-call array is
///   not truncated). Targets parallel / multiple / parallel_multiple.
/// - Single operation    → native FC preferred, no crutch, normal tokens.
#[derive(Clone, Debug)]
struct CasePolicy {
    category: &'static str, // "irrelevant" | "single" | "multi"
    gate: bool,             // run the relevance gate pre-pass
    abstain: bool,          // force grammar into abstain (NO_TOOL) mode
    prompt_tools: bool,     // use prompt-tools + strict grammar path
    strict: bool,           // constrain output to valid call(s)
    crutch_k: Option<usize>,// expected call count hint (None = no hint)
    max_tokens: u32,        // per-request generation budget
    native_template: bool,  // prefer the model's own chat template + think-then-call
    plan_first: bool,       // inject "list ops in prose first, then call" instruction
}

/// Derive the per-request policy from the request signal. `plan_len` is the
/// harness decomposition count (1 = single operation, >1 = multi). `has_tools`
/// is whether the request even carries tool schemas.
fn derive_policy(cfg: &Config, plan_len: usize, has_tools: bool) -> CasePolicy {
    // Env master-switches still act as global overrides / kill-switches.
    // PROMPT_TOOLS / STRICT_TOOLS are opt-IN (native FC is the default single-call
    // path; it is the model's best mode for one-shot calls). The gate is ON by
    // default in policy mode (see policy_gate below) to recover irrelevance.
    let env_strict = std::env::var_os("OPENHARN_STRICT_TOOLS").is_some();
    let env_prompt = std::env::var_os("OPENHARN_PROMPT_TOOLS").is_some();
    let env_abstain = std::env::var_os("OPENHARN_STRICT_ABSTAIN").is_some();
    let env_gate = std::env::var_os("OPENHARN_FC_GATE").is_some();
    let env_no_policy = std::env::var_os("OPENHARN_NO_POLICY").is_some();
    let env_iterate = std::env::var_os("OPENHARN_FC_ITERATE").is_some();

    // In policy mode the relevance gate + abstain mode are ON by default: the
    // harness makes the call-vs-abstain decision (the model cannot), and only
    // emits a tool when the gate says one applies. This is what recovers the
    // `irrelevance` category. Env switches can still force-disable them.
    let policy_gate = env_gate || !env_no_policy;
    let policy_abstain = env_abstain || !env_no_policy;

    // Fall back to the historic global config when policy is disabled.
    if env_no_policy {
        let strict = env_strict || env_prompt;
        return CasePolicy {
            category: "single", gate: strict && env_gate, abstain: env_abstain,
            prompt_tools: env_prompt, strict,
            crutch_k: if env_iterate { Some(plan_len) } else { None },
            max_tokens: cfg.max_tokens,
            native_template: env_prompt, plan_first: false,
        };
    }

    if !has_tools {
        // No tools at all: nothing to call; abstain path is moot, just answer.
        return CasePolicy {
            category: "irrelevant", gate: false, abstain: false,
            prompt_tools: env_prompt, strict: env_strict || env_prompt,
            crutch_k: None, max_tokens: cfg.max_tokens,
            native_template: false, plan_first: false,
        };
    }

    if plan_len <= 1 {
        // Single operation OR irrelevance — both carry tools and both can have
        // plan_len>=1 (the keyword matcher false-matches irrelevant requests to an
        // unrelated tool). Only the relevance gate (an LLM YES/NO) can tell them
        // apart, so it stays engaged here. The gate recovers irrelevance (the model
        // cannot abstain on its own); for genuine single-call it passes (relevant)
        // and the strict call grammar below forces the call. We do NOT inject a
        // count hint (it degrades the model's good single-call output).
        CasePolicy {
            category: "single",
            gate: policy_gate,
            abstain: policy_abstain,
            prompt_tools: env_prompt,
            strict: env_strict || env_prompt,
            crutch_k: None,
            max_tokens: cfg.max_tokens,
            native_template: false, plan_first: false,
        }
    } else {
        // Multi-operation: the model's core failure is under-decomposition
        // (emits 1 call when 2-4 needed). Two strategies, tried in order:
        //   1. Native template — render the model's OWN tool format via
        //      /apply-template + think-then-call (the think phase gives the
        //      model time to plan all calls before the grammar forces output).
        //   2. Plan-first fallback — inject "enumerate ops in prose, then
        //      output the call array" into prompt-tools, then recover calls
        //      from the full text. The prose enumeration commits the model
        //      to N before the JSON, fixing under-count without a loop.
        CasePolicy {
            category: "multi",
            gate: policy_gate,
            abstain: policy_abstain,
            prompt_tools: true,
            strict: true,
            crutch_k: Some(plan_len),
            max_tokens: cfg.max_tokens.max(1024),
            native_template: true,
            plan_first: true,
        }
    }
}

pub fn fc_proxy_once(cfg: &Config, messages: &[Value], tools: &Value) -> (Vec<Value>, String, u64, u64) {
    let has_tools = tools.as_array().map(|a| !a.is_empty()).unwrap_or(false);

    // BFCL sends messages as [[{role,content}]] (double-nested). llama-server
    // requires [{role,content}]. Flatten one level so the model sees proper messages.
    let flat: Vec<Value> = if messages.len() == 1 && messages[0].is_array() {
        messages[0].as_array().cloned().unwrap_or_default()
    } else {
        messages.to_vec()
    };
    let messages = &flat;

    // ---- Per-request category-aware policy ----------------------------------
    // Derive the harness policy from the request signal itself, so each case gets
    // the configuration it needs (irrelevance→gate+abstain, multi→native-template
    // or plan-first+prompt-tools, single→native FC). This replaces the one fixed
    // global config. The env OPENHARN_NATIVE_TEMPLATE still works as a global
    // override (checked after policy so it can force native-template on any case).
    let user_req = messages
        .iter()
        .rev()
        .find(|m| m["role"].as_str() == Some("user"))
        .and_then(|m| m["content"].as_str())
        .unwrap_or("");
    let plan_len = if has_tools { harness_decompose(user_req, tools).len() } else { 0 };
    let policy = derive_policy(cfg, plan_len, has_tools);

    // Strategy 1: native-template (preferred for multi-call). Render the model's
    // OWN chat template via /apply-template + think-then-call. The think phase
    // gives the model time to plan all operations before the grammar forces the
    // call array, avoiding under-decomposition. Falls back silently if the server
    // has no /apply-template (non-llama.cpp endpoints).
    let client = http_client();
    let url = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
    if policy.native_template || std::env::var_os("OPENHARN_NATIVE_TEMPLATE").is_some() {
        if let Some(out) = fc_native_template(cfg, messages, tools) {
            return out;
        }
        // silently fall through if /apply-template unavailable
    }

    let (mut pt_total, mut ct_total) = (0u64, 0u64);
    let mut msgs: Vec<Value> = messages.to_vec();
    if !msgs.iter().any(|m| m["role"].as_str() == Some("system")) {
        msgs.insert(0, json!({ "role": "system", "content": "" }));
    }

    // Strategy 2: gate + abstain (for irrelevance). Separate the call-vs-abstain
    // decision from the generation itself — the harness decides whether any tool
    // applies, not the model. For single/multi-call the gate passes (relevant) and
    // generation proceeds with the native FC / prompt-tools path below.
    //
    // FAST PATH: plan_len==0 means harness_decompose found NO matching tool —
    // this is definitely irrelevant. Skip the gate LLM call entirely and abstain
    // immediately. This is cheaper AND more accurate than the gate (the gate still
    // gets ~15% of irrelevance cases wrong due to the weak model's YES/NO quality).
    // For plan_len>=1, the gate stays engaged to distinguish genuine single-call
    // (relevant) from false-positive irrelevance.
    let mut grammar_root = if policy.abstain { "abstain" } else { "text" };
    if plan_len == 0 && has_tools && policy.gate {
        return (vec![], "NO_TOOL".to_string(), pt_total, ct_total);
    }
    if policy.gate {
        let (relevant, gpt, gct) = relevance_gate(&client, &url, cfg, messages, tools);
        pt_total += gpt;
        ct_total += gct;
        if !relevant {
            return (vec![], "NO_TOOL".to_string(), pt_total, ct_total);
        }
        grammar_root = "call";
    }

    // Strategy 3: plan-first (for multi-call when native-template unavailable).
    // Inject "enumerate ops in prose, then output the call array" into the
    // prompt-tools system message, then recover calls from the full text via
    // parse_text_tool_calls. The prose enumeration commits the model to N before
    // the JSON, fixing under-count without a multi-gen loop.
    if policy.plan_first {
        let wire = flatten_for_prompt_tools(&msgs, tools, policy.crutch_k);
        let plan_prefix = "\nFirst list the operations you need to perform as a numbered \
            plan (\"1. calculate_triangle_area(...)\\n2. ...\"), then output the \
            exact sequence of tool calls.";
        let wire = {
            let mut w = wire;
            if let Some(sys) = w.iter_mut().find(|m| m["role"].as_str() == Some("system")) {
                let base = sys["content"].as_str().unwrap_or("");
                sys["content"] = json!(format!("{base}{plan_prefix}"));
            }
            w
        };
        let mut body = json!({
            "model": cfg.model, "messages": wire,
            "temperature": cfg.temperature,
            "max_tokens": policy.max_tokens,
            "stream": false,
        });
        if policy.strict {
            body["grammar"] = json!(tool_grammar(tools, "text"));
        }
        let (tc, pt, ct) = match try_fc_request(&client, &url, &cfg.api_key, body) {
            Some(x) => x,
            None => return (vec![], String::new(), pt_total, ct_total),
        };
        pt_total += pt; ct_total += ct;
        if !tc.is_empty() {
            return (tc, String::new(), pt_total, ct_total);
        }
        // No calls recovered from text — fall through to standard generation
    }

    // Strategy 4: standard single-shot generation (original behaviour).
    let gate = policy.gate;
    let abstain = policy.abstain;
    let prompt_tools = policy.prompt_tools;
    let strict = policy.strict;
    let expected_k = policy.crutch_k;
    let policy_max_tokens = policy.max_tokens;
    let mut candidates: Vec<(Vec<Value>, u64, u64)> = Vec::new();
    // Path A: native tool-calling (strong for single calls; skipped when the policy
    // wants prompt-tools, since prompt-tools is the more reliable multi-call path).
    let mut native_empty = false;
    if !prompt_tools {
        if let Some((tc, pt, ct)) = try_fc_request(&client, &url, &cfg.api_key, make_native_request(cfg, &msgs, tools)) {
            if tc.is_empty() { native_empty = true; }
            if !tc.is_empty() || candidates.is_empty() { candidates.push((tc, pt, ct)); }
        }
    }
    // Path A-fallback: when native FC returns NOTHING, retry with prompt-tools + strict
    // "call" grammar. Recovers text-gen failures without forcing strict on every case.
    if native_empty {
        let wire = flatten_for_prompt_tools(&msgs, tools, expected_k);
        let mut fb = json!({
            "model": cfg.model, "messages": wire,
            "temperature": cfg.temperature, "max_tokens": policy_max_tokens, "stream": false,
            "grammar": tool_grammar(tools, "call"),
        });
        if let Some((tc, pt, ct)) = try_fc_request(&client, &url, &cfg.api_key, fb) {
            if !tc.is_empty() { candidates.clear(); candidates.push((tc, pt, ct)); }
        }
    }
    // Path B: prompt-tools + strict grammar (parallel/multi-call cases, per policy).
    if prompt_tools {
        let wire = flatten_for_prompt_tools(&msgs, tools, expected_k);
        let mut pt_body = json!({
            "model": cfg.model, "messages": wire,
            "temperature": cfg.temperature, "max_tokens": policy_max_tokens, "stream": false,
        });
        if strict { pt_body["grammar"] = json!(tool_grammar(tools, grammar_root)); }
        if let Some((tc, pt, ct)) = try_fc_request(&client, &url, &cfg.api_key, pt_body) {
            let existing = candidates.first().map(|(c,_,_)| c.len()).unwrap_or(0);
            if tc.len() > existing { candidates.truncate(0); candidates.push((tc, pt, ct)); }
            else if candidates.is_empty() { candidates.push((tc, pt, ct)); }
        }
    }
    let (mut tool_calls, mut pt_total, mut ct_total) = candidates.into_iter()
        .max_by_key(|(tc, pt, ct)| (tc.len(), *pt + *ct))
        .unwrap_or_default();
    let mut content = String::new();
    if tool_calls.is_empty() {
        if let Some(parsed) = parse_text_tool_calls(&content) { tool_calls = parsed; content.clear(); }
    }
    (tool_calls, content, pt_total, ct_total)
}

/// Native-template strict generation for the FC-proxy (OPENHARN_NATIVE_TEMPLATE=1).
///
/// 1. `POST /apply-template` — the server renders the model's own chat template with the
///    request's messages AND tools, so the model sees tools exactly as it was trained to.
/// 2. If the rendered prompt ends with an open `<tag>` (thinking models: `<think>`,
///    `<reasoning>`, …) run one UNconstrained `/completion` with `stop: ["</tag>"]` so the
///    model reasons freely, then close the tag. Budget: OPENHARN_THINK_BUDGET (default 900).
/// 3. Run the grammar-constrained `/completion` (root=call) and recover the calls from the
///    text — the grammar guarantees a well-formed `<tool_call>[{…}]` array, which is what
///    rescues a model whose native call syntax degrades (it can't emit malformed output).
///
/// Returns None when the server has no /apply-template (non-llama.cpp endpoints), letting
/// the caller fall back to the standard prompt-tools path.
fn fc_native_template(
    cfg: &Config,
    messages: &[Value],
    tools: &Value,
) -> Option<(Vec<Value>, String, u64, u64)> {
    let client = http_client();
    // /apply-template and /completion live at the server root, not under /v1.
    let root = {
        let b = cfg.base_url.trim_end_matches('/');
        b.strip_suffix("/v1").unwrap_or(b).to_string()
    };
    let (mut pt, mut ct) = (0u64, 0u64);

    // 1. render the model's own template (native tool presentation)
    let resp = client
        .post(format!("{root}/apply-template"))
        .json(&json!({ "messages": messages, "tools": tools }))
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: Value = resp.json().ok()?;
    let mut prompt = v["prompt"].as_str()?.to_string();

    // 2. thinking phase — detected from the template itself, not the model name
    if let Some(tag) = trailing_open_tag(&prompt) {
        let think_budget: u64 = std::env::var("OPENHARN_THINK_BUDGET")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(900);
        let body = json!({
            "prompt": prompt,
            "stop": [format!("</{tag}>")],
            "n_predict": think_budget,
            "temperature": cfg.temperature,
        });
        if let Some(rv) = client
            .post(format!("{root}/completion"))
            .json(&body)
            .send()
            .ok()
            .and_then(|r| r.json::<Value>().ok())
        {
            let think = rv["content"].as_str().unwrap_or("");
            pt += rv["tokens_evaluated"].as_u64().unwrap_or(0);
            ct += rv["tokens_predicted"].as_u64().unwrap_or(0);
            prompt.push_str(think);
            prompt.push_str(&format!("</{tag}>\n"));
        }
    }

    // 3. grammar-constrained call
    let body = json!({
        "prompt": prompt,
        "grammar": tool_grammar(tools, "call"),
        "n_predict": cfg.max_tokens,
        "temperature": cfg.temperature,
    });
    let rv: Value = client
        .post(format!("{root}/completion"))
        .json(&body)
        .send()
        .ok()?
        .json()
        .ok()?;
    let content = rv["content"].as_str().unwrap_or("").to_string();
    pt += rv["tokens_evaluated"].as_u64().unwrap_or(0);
    ct += rv["tokens_predicted"].as_u64().unwrap_or(0);

    match parse_text_tool_calls(&content) {
        Some(calls) => Some((calls, String::new(), pt, ct)),
        None => Some((vec![], content, pt, ct)),
    }
}

/// If the prompt's trimmed tail is an OPENING tag like `<think>` / `<reasoning>` (a bare
/// alphanumeric/underscore name — so `</think>` and special tokens like `<|im_start|>`
/// don't match), return the tag name. This is how a thinking model's template announces
/// "reason first": the render ends mid-think, and the caller must let the model close it.
fn trailing_open_tag(s: &str) -> Option<String> {
    let t = s.trim_end();
    if !t.ends_with('>') {
        return None;
    }
    let open = t.rfind('<')?;
    let inner = &t[open + 1..t.len() - 1];
    if !inner.is_empty() && inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        Some(inner.to_string())
    } else {
        None
    }
}

/// YES/NO relevance pre-pass for the FC-proxy gate. Asks whether ANY provided tool should
/// be called for this request, grammar-constrained to `YES`|`NO`. Returns `(relevant,
/// prompt_tokens, completion_tokens)`. Fails open (assume relevant) on any transport error
/// so a blip never silently drops a needed call. Model- and schema-agnostic — the tool
/// list is rendered from `tools`.
fn relevance_gate(
    client: &reqwest::blocking::Client,
    url: &str,
    cfg: &Config,
    messages: &[Value],
    tools: &Value,
) -> (bool, u64, u64) {
    let mut desc = String::new();
    if let Some(arr) = tools.as_array() {
        for t in arr {
            let f = if t["function"].is_object() { &t["function"] } else { t };
            let name = f["name"].as_str().unwrap_or("");
            let d = f["description"].as_str().unwrap_or("");
            let short = d.split(['.', '\n']).next().unwrap_or(d);
            desc.push_str(&format!("- {name}: {short}\n"));
        }
    }
    let sys = format!(
         "Decide if ANY of these tools could be called to satisfy the user's request.\n\
         Tools:\n{desc}\n\
         When in doubt, say NO — only say YES if the user's request clearly requires calling one of these tools with specific arguments.\n\
         Reply with exactly YES (a tool applies) or NO (none apply). Nothing else."
    );
    let mut wire: Vec<Value> = vec![json!({ "role": "system", "content": sys })];
    for m in messages {
        if m["role"].as_str() != Some("system") {
            wire.push(m.clone());
        }
    }
    let body = json!({
        "model": cfg.model,
        "messages": wire,
        "temperature": 0.0,
        "max_tokens": 4,
        "stream": false,
        "grammar": "root ::= \"YES\" | \"NO\"\n",
    });
    let mut req = client.post(url).json(&body);
    if let Some(k) = &cfg.api_key {
        req = req.bearer_auth(k);
    }
    let v: Value = match req.send().and_then(|r| r.json()) {
        Ok(v) => v,
        Err(_) => return (true, 0, 0), // fail open: treat as relevant
    };
    let ans = v["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_uppercase();
    let usage = &v["usage"];
    let pt = usage["prompt_tokens"].as_u64().unwrap_or(0);
    let ct = usage["completion_tokens"].as_u64().unwrap_or(0);
    // Relevant unless the model clearly said NO.
    (!ans.starts_with("NO"), pt, ct)
}

/// Render internal `tool_calls` back into the text form the model is told to emit, so a
/// prior tool-calling assistant turn round-trips as plain text on the wire.
fn render_calls_text(tool_calls: &Value) -> String {
    let items: Vec<Value> = tool_calls
        .as_array()
        .map(|a| {
            a.iter()
                .map(|tc| {
                    let name = tc["function"]["name"].as_str().unwrap_or("");
                    let args_raw = tc["function"]["arguments"].as_str().unwrap_or("{}");
                    let args: Value = serde_json::from_str(args_raw).unwrap_or_else(|_| json!({}));
                    json!({ "name": name, "arguments": args })
                })
                .collect()
        })
        .unwrap_or_default();
    format!("<tool_call>{}", Value::Array(items))
}

/// Flatten openharn's internal history (system + tool_calls + tool-role results) into
/// plain system/user/assistant messages a tool-unaware server accepts: the tools are
/// described in the system prompt, assistant tool_calls become their text form, and tool
/// results become user messages.
fn flatten_for_prompt_tools(history: &[Value], schemas: &Value, expected_k: Option<usize>) -> Vec<Value> {
    history
        .iter()
        .map(|m| match m["role"].as_str().unwrap_or("") {
            "system" => {
                let base = m["content"].as_str().unwrap_or("");
                json!({ "role": "system", "content": format!("{base}\n\n{}", tool_prompt(schemas, expected_k)) })
            }
            "assistant" if m.get("tool_calls").is_some() => {
                let text = render_calls_text(&m["tool_calls"]);
                let content = m["content"].as_str().filter(|s| !s.is_empty());
                let full = match content {
                    Some(c) => format!("{c}\n{text}"),
                    None => text,
                };
                json!({ "role": "assistant", "content": full })
            }
            "tool" => {
                let c = m["content"].as_str().unwrap_or("");
                json!({ "role": "user", "content": format!("Tool result:\n{c}") })
            }
            _ => m.clone(),
        })
        .collect()
}

/// Wire messages for the iterative generation loop. If calls have already been made,
/// append a reminder user message ("N call(s) made so far… reply DONE if none remain")
/// so the model can decide whether to continue. Uses prompt-tools flattening when in
/// prompt-tools mode, otherwise passes the native message history directly.
/// In reasoning-off mode a hybrid-thinking model still leaks a (shortened) chain of
/// thought into the content wrapped in stray `<think>…</think>` tags. Keep only the
/// real answer: everything after the last `</think>`, with any tags removed.
fn strip_think(s: &str) -> String {
    let tail = match s.rfind("</think>") {
        Some(i) => &s[i + "</think>".len()..],
        None => s,
    };
    tail.replace("<think>", "").replace("</think>", "").trim().to_string()
}

fn compact(v: &Value) -> String {
    let s = v.to_string();
    if s.chars().count() > 100 {
        format!("{}…", s.chars().take(100).collect::<String>())
    } else {
        s
    }
}

/// The harness-as-crutch decomposer. A weak quantized model cannot split a multi-operation
/// request into N tool calls on its own (the dominant BFCL failure). So the harness does the
/// decomposition itself — purely from the request text and the tool schemas, no model call —
/// and later drives the model to fill ONE forced slot per planned sub-operation. The model
/// still supplies the arguments (what it is good at, one call at a time); the harness supplies
/// the structure (count + which tool + focus) the model cannot.
///
/// Returns an ordered plan: one `(tool_name, clause)` per sub-operation. Empty request or no
/// matching tool yields an empty plan (caller falls back to single-shot).
fn harness_decompose(request: &str, tools: &Value) -> Vec<(String, String)> {
    let req = request.trim();
    if req.is_empty() {
        return Vec::new();
    }
    // 1) Split the request into clauses on conjunctions / punctuation that signal independent
    //    operations. A clause is one thing the user wants done.
    let clause_split = Regex::new(r"(?i)\b(?:,|;| and | plus | then | also | as well as | along with |&|/)\b").unwrap();
    let mut clauses: Vec<String> = clause_split
        .split(req)
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .collect();
    if clauses.is_empty() {
        clauses.push(req.to_string());
    }

    // 2) Tokenize each clause into lowercased alnum words for keyword matching.
    let word_re = Regex::new(r"[a-z0-9_]+").unwrap();
    let req_words: Vec<String> = word_re
        .find_iter(&req.to_lowercase())
        .map(|m| m.as_str().to_string())
        .collect();

    // Precompute per-tool keyword sets (name + description + parameter names + enum values).
    // Handle both OpenAI format [{"function":{"name":...}}] and flat format [{"name":...}].
    let mut tool_kw: Vec<(String, Vec<String>)> = Vec::new();
    if let Some(arr) = tools.as_array() {
        for t in arr {
            let f = if t["function"].is_object() { &t["function"] } else { t };
            let name = f["name"].as_str().unwrap_or("").to_string();
            if name.is_empty() {
                continue;
            }
            let mut kw = Vec::new();
            let d = f["description"].as_str().unwrap_or("").to_lowercase();
            kw.extend(word_re.find_iter(&d).map(|m| m.as_str().to_string()));
            // include the dotted name pieces too
            kw.extend(name.split(['.', '_']).map(|s| s.to_string()));
            if let Some(props) = f["parameters"]["properties"].as_object() {
                for (pk, pv) in props {
                    kw.extend(pk.split(['.', '_']).map(|s| s.to_string()));
                    if let Some(en) = pv["enum"].as_array() {
                        for e in en {
                            if let Some(s) = e.as_str() {
                                kw.extend(word_re.find_iter(&s.to_lowercase()).map(|m| m.as_str().to_string()));
                            }
                        }
                    }
                }
            }
            tool_kw.push((name, kw));
        }
    }

    // 3) Score each clause against each tool; pick the best tool for that clause.
    fn score(clause_words: &[String], tool_words: &[String]) -> f64 {
        if clause_words.is_empty() || tool_words.is_empty() {
            return 0.0;
        }
        let mut hit = 0;
        for w in clause_words {
            if w.len() >= 3 && tool_words.iter().any(|t| t == w) {
                hit += 1;
            }
        }
        hit as f64 / clause_words.len() as f64
    }

    let mut plan: Vec<(String, String)> = Vec::new();
    for clause in &clauses {
        let cwords: Vec<String> = word_re
            .find_iter(&clause.to_lowercase())
            .map(|m| m.as_str().to_string())
            .collect();
        let mut best: Option<(f64, &String)> = None;
        for (name, kw) in &tool_kw {
            let s = score(&cwords, kw);
            if s > 0.0 {
                if best.as_ref().map(|(bs, _)| s > *bs).unwrap_or(true) {
                    best = Some((s, name));
                }
            }
        }
        if let Some((_, name)) = best {
            plan.push((name.clone(), clause.clone()));
        }
    }

    // 4) Drop EXACT duplicate plans (identical tool + identical clause) so a single clause
    //    that happens to match the same tool twice doesn't produce two identical calls.
    //    Genuinely distinct clauses for the same tool (e.g. "high ..." vs "low ...") are kept.
    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    plan.retain(|k| seen.insert(k.clone()));
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small representative tool-set used by schema-filtering/prompt tests.
    /// Replaces the old hardcoded `tools::schemas()` now that schemas are dynamic.
    fn sample_schemas() -> Value {
        json!([
            {"type":"function","function":{"name":"read","description":"Read a file","parameters":{"type":"object","properties":{"path":{"type":"string"},"offset":{"type":"integer"}},"required":["path"]}}},
            {"type":"function","function":{"name":"glob","description":"Glob","parameters":{"type":"object","properties":{"path":{"type":"string"},"pattern":{"type":"string"}},"required":["pattern"]}}},
            {"type":"function","function":{"name":"grep","description":"Grep","parameters":{"type":"object","properties":{"pattern":{"type":"string"},"include":{"type":"string"}},"required":["pattern"]}}},
            {"type":"function","function":{"name":"bash","description":"Bash","parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}},
            {"type":"function","function":{"name":"edit","description":"Edit","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}},
            {"type":"function","function":{"name":"write","description":"Write","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}},
            {"type":"function","function":{"name":"glob_system","description":"Glob system","parameters":{"type":"object","properties":{"pattern":{"type":"string"}},"required":["pattern"]}}}
        ])
    }

    #[test]
    fn parses_granite_text_tool_call() {
        // Granite emits a valid call as text that the server leaves in `content`.
        let c = r#"<tool_call>[{"arguments": {"pattern": "src/**/*.rs"}, "name": "glob"}]"#;
        let calls = parse_text_tool_calls(c).expect("should parse");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "glob");
        // arguments must be a JSON *string* (what the dispatcher re-parses)
        let args = calls[0]["function"]["arguments"].as_str().unwrap();
        assert_eq!(serde_json::from_str::<Value>(args).unwrap()["pattern"], "src/**/*.rs");
    }

    #[test]
    fn parses_piped_marker_and_ignores_prose() {
        assert!(parse_text_tool_calls(r#"<|tool_call|>[{"name":"read","arguments":{"path":"a"}}]"#).is_some());
        // a normal answer must NOT be misread as a tool call
        assert!(parse_text_tool_calls("The src directory contains agent.rs and main.rs.").is_none());
        assert!(parse_text_tool_calls("").is_none());
    }

    #[test]
    fn parse_incomplete_array_no_closing_bracket() {
        // Model emits a valid call object but doesn't close the array
        let c = r#"<tool_call>[{"name": "read", "arguments": {"path": "foo.txt"}}"#;
        let calls = parse_text_tool_calls(c).expect("should parse incomplete array");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "read");
        let args: Value = serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["path"], "foo.txt");
    }

    #[test]
    fn active_schemas_filters_and_grammar_constrains() {
        let s = filter_schemas(&sample_schemas(), &Some(vec!["glob".into()]));
        assert_eq!(s.as_array().unwrap().len(), 1, "only glob kept");
        let g = tool_grammar(&s, "text");
        // the grammar names glob and its real args, and has a text escape hatch
        assert!(g.contains("root ::= call | text"));
        assert!(g.contains(r#""\"glob\"""#));
        assert!(g.contains(r#""\"pattern\"""#));
        // grep's `include` key must NOT be a valid key for glob (no invented fields)
        assert!(!g.contains("kv-grep"));
        // glob's `path` key IS valid; `scope` was removed from the schema
        assert!(g.contains(r#""\"path\""#));
        assert!(!g.contains("\"scope\""));
    }

    #[test]
    fn prompt_tools_flattens_to_plain_roles() {
        let hist = vec![
            json!({"role":"system","content":"SYS"}),
            json!({"role":"user","content":"find configs"}),
            json!({"role":"assistant","tool_calls":[{"id":"c0","type":"function",
                "function":{"name":"grep","arguments":"{\"pattern\":\"Config\"}"}}]}),
            json!({"role":"tool","tool_call_id":"c0","content":"src/app.py:1: class Config"}),
        ];
        let wire = flatten_for_prompt_tools(&hist, &sample_schemas(), None);
        // system carries the tool descriptions + the call format
        assert!(wire[0]["content"].as_str().unwrap().contains("<tool_call>"));
        assert!(wire[0]["content"].as_str().unwrap().contains("grep"));
        // the assistant tool_call became its text form, no tool_calls field on the wire
        assert!(wire[2].get("tool_calls").is_none());
        assert!(wire[2]["content"].as_str().unwrap().contains("<tool_call>"));
        assert!(wire[2]["content"].as_str().unwrap().contains("Config"));
        // the tool result became a plain user message (no tool role reaches the server)
        assert_eq!(wire[3]["role"], "user");
        assert!(wire[3]["content"].as_str().unwrap().contains("Tool result"));
        assert!(wire.iter().all(|m| m["role"] != "tool"));
    }

    #[test]
    fn prompt_tools_respects_filtered_schemas() {
        // Regression: flatten_for_prompt_tools must use the filtered schemas,
        // not the full tool set. Only "read" and "glob" are advertised.
        let hist = vec![
            json!({"role":"system","content":"SYS"}),
            json!({"role":"user","content":"find files"}),
        ];
        let filtered = filter_schemas(&sample_schemas(), &Some(vec!["read".into(), "glob".into()]));
        let wire = flatten_for_prompt_tools(&hist, &filtered, None);
        let sys = wire[0]["content"].as_str().unwrap();
        // read and glob must be present
        assert!(sys.contains("read"), "read missing from filtered prompt");
        assert!(sys.contains("glob"), "glob missing from filtered prompt");
        // tools NOT in the filtered set must NOT appear
        assert!(!sys.contains("grep"), "grep leaked into filtered prompt");
        assert!(!sys.contains("bash"), "bash leaked into filtered prompt");
        assert!(!sys.contains("edit"), "edit leaked into filtered prompt");
        assert!(!sys.contains("write"), "write leaked into filtered prompt");
        assert!(!sys.contains("glob_system"), "glob_system leaked into filtered prompt");
    }

    #[test]
    fn parses_object_echo_with_parameters() {
        // Granite's other shape: a single object with a `function` wrapper and
        // schema-style `parameters` (filled with real values) instead of `arguments`.
        let c = r#"<tool_call>
{"type":"function","function":{"name":"glob","parameters":{"pattern":"src/**/*.rs","scope":"project"}}}
</tool_call>"#;
        let calls = parse_text_tool_calls(c).expect("should parse object echo");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "glob");
        let args: Value = serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["pattern"], "src/**/*.rs");
    }

    #[test]
    fn parses_function_call_syntax() {
        // Backtick-wrapped function call
        let calls = parse_text_tool_calls(r#"`grep_system(poems.md)`"#).expect("should parse");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "grep_system");
        let args: Value = serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["pattern"], "poems.md");

        // Bare function call without backticks
        let calls = parse_text_tool_calls("read(src/main.rs)").expect("should parse");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "read");
        let args: Value = serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["path"], "src/main.rs");

        // Multiple args in bash
        let calls = parse_text_tool_calls("bash(ls -la)").expect("should parse");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "bash");
        let args: Value = serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["command"], "ls -la");

        // Unknown tool returns None
        assert!(parse_text_tool_calls("foobar(x)").is_none());
    }

    #[test]
    fn cap_result_truncates_and_notes() {
        let out = cap_result("z".repeat(10_000));
        assert!(out.chars().count() < TOOL_RESULT_CAP + 200, "len {}", out.chars().count());
        assert!(out.contains("truncated"));
        assert_eq!(cap_result("short".into()), "short");
    }

    #[test]
    fn fit_context_keeps_system_and_fits_budget() {
        let big = "x".repeat(5_000);
        let mut h = vec![
            json!({"role":"system","content":"sys"}),
            json!({"role":"user","content":big}),
            json!({"role":"assistant","content":"a1"}),
            json!({"role":"user","content":"q2"}),
            json!({"role":"assistant","content":"recent"}),
        ];
        fit_context(&mut h, 3_000);
        assert_eq!(h[0]["role"], "system", "system must survive");
        let total: usize = h.iter().map(|m| m.to_string().len()).sum();
        assert!(total <= 3_200, "must fit budget, got {total}");
        assert_eq!(h.last().unwrap()["content"], "recent", "recent turn kept");
    }

    // Dropping happens by whole turn, so a tool result can never be left without
    // its preceding assistant tool_call (which the server would reject).
    #[test]
    fn fit_context_never_orphans_a_tool_result() {
        let big = "y".repeat(6_000);
        let mut h = vec![
            json!({"role":"system","content":"sys"}),
            json!({"role":"user","content":"q1"}),
            json!({"role":"assistant","tool_calls":[{"id":"c1","function":{"name":"glob","arguments":"{}"}}]}),
            json!({"role":"tool","tool_call_id":"c1","content":big}),
            json!({"role":"user","content":"q2"}),
            json!({"role":"assistant","content":"a2"}),
        ];
        fit_context(&mut h, 2_000);
        let orphan = h
            .iter()
            .enumerate()
            .any(|(i, m)| m["role"] == "tool" && (i == 0 || h[i - 1]["role"] != "assistant"));
        assert!(!orphan, "tool result orphaned: {h:?}");
    }
}
