//! The Ollama backend, for a model running on this machine.
//!
//! bhai speaks Responses-shaped items everywhere, so this module is a translator: the
//! history and the tool schemas go out as Ollama chat messages, and the reply comes back
//! as the same `message` and `function_call` items the Codex path produces, so nothing
//! downstream knows which backend answered.
//!
//! `POST {url}/api/chat` streams one JSON object per line rather than SSE, and a tool
//! call arrives whole in a single chunk, so nothing is reassembled from deltas.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Result, anyhow};
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::client::{self, Delta, Error, Usage};
use crate::tools::{image_gen, view_image};

pub const DEFAULT_URL: &str = "http://localhost:11434";
/// What picks this backend in a model id: `ollama:gemma4:e2b`.
pub const PREFIX: &str = "ollama:";

/// The model id as Ollama knows it, without the prefix that chose the backend.
pub fn model_name(spec: &str) -> &str {
    spec.strip_prefix(PREFIX).unwrap_or(spec)
}

/// The `/api/chat` request body for one call. `window` is asked for as `num_ctx`: left
/// out, the server applies its own 4096 and truncates the front of the prompt, which is
/// the instructions and the tool schemas, saying so only in its own log.
pub fn request_body(
    model: &str,
    instructions: &str,
    tools: &[Value],
    input: &[Value],
    window: u64,
) -> Value {
    let mut body = json!({
        "model": model_name(model),
        "messages": messages(instructions, input),
        "stream": true,
        "options": { "num_ctx": window },
    });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tool_defs(tools));
    }
    body
}

/// `body` with its output capped at `cap` tokens as `num_predict`, which counts thinking
/// too, when there is a cap.
pub fn with_output_cap(mut body: Value, cap: Option<u64>) -> Value {
    if let Some(cap) = cap {
        body["options"]["num_predict"] = json!(cap);
    }
    body
}

/// The history as chat messages: the instructions as a system message, then every item
/// that carries something the model reads. Reasoning items are dropped, since the
/// encrypted thinking they hold is the other backend's and cannot be replayed here.
pub fn messages(instructions: &str, input: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(input.len() + 1);
    if !instructions.is_empty() {
        out.push(json!({ "role": "system", "content": instructions }));
    }
    // A `function_call_output` carries only the call id, and Ollama pairs a result with
    // its tool by name, so the names are remembered as the calls go past.
    let mut names: HashMap<&str, Cow<str>> = HashMap::new();
    let input = crate::tools::timed_input(input);
    for item in &input {
        let field = |key: &str| item.get(key).and_then(Value::as_str);
        let text = crate::tokens::item_text(item).unwrap_or_default();
        match field("type") {
            Some("message") => out.push(json!({
                // Ollama has no developer role; a system message is the nearest.
                "role": match field("role") {
                    Some("developer") => "system",
                    role => role.unwrap_or("user"),
                },
                "content": text,
            })),
            Some("function_call") => {
                // A function `tool_search` loaded is named by its namespace and name
                // together, which is its `mcp__server__tool` name.
                let name = match field("namespace") {
                    Some(namespace) => {
                        Cow::Owned(format!("{namespace}{}", field("name").unwrap_or_default()))
                    }
                    None => Cow::Borrowed(field("name").unwrap_or_default()),
                };
                if let Some(id) = field("call_id") {
                    names.insert(id, name.clone());
                }
                out.push(json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{ "function": {
                        "name": name,
                        "arguments": arguments(field("arguments").unwrap_or_default()),
                    }}],
                }));
            }
            // A custom tool is the Responses API's own, so its call goes over as a function
            // call with the freeform input as its one argument.
            Some("custom_tool_call") => {
                let name = Cow::Borrowed(field("name").unwrap_or_default());
                if let Some(id) = field("call_id") {
                    names.insert(id, name.clone());
                }
                out.push(json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{ "function": {
                        "name": name,
                        "arguments": { "input": field("input").unwrap_or_default() },
                    }}],
                }));
            }
            Some("function_call_output" | "custom_tool_call_output") => out.push(json!({
                "role": "tool",
                "tool_name": field("call_id")
                    .and_then(|id| names.get(id).cloned())
                    .unwrap_or_default(),
                "content": text,
            })),
            _ => {}
        }
    }
    out
}

/// The flat Responses function schemas as Ollama's nested ones. A tool of another type,
/// like `tool_search`, is the Responses API's own and is left out.
pub fn tool_defs(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter(|tool| tool.get("type").and_then(Value::as_str) == Some("function"))
        // Tool output reaches Ollama as text only, so a tool whose answer is an image has
        // nothing to give it; `image_gen` runs on the Codex backend only.
        .filter(|tool| {
            let name = tool.get("name").and_then(Value::as_str);
            name != Some(view_image::NAME) && name != Some(image_gen::NAME)
        })
        .map(|tool| {
            let field = |key: &str| tool.get(key).cloned();
            json!({
                "type": "function",
                "function": {
                    "name": field("name").unwrap_or_else(|| json!("")),
                    "description": field("description").unwrap_or_else(|| json!("")),
                    "parameters": field("parameters")
                        .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
                }
            })
        })
        .collect()
}

/// Tool arguments as an object. Both backends pass them around as a JSON string;
/// Ollama wants the object, and anything unparseable is sent as no arguments at all.
fn arguments(raw: &str) -> Value {
    serde_json::from_str(raw)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// One call: post the body and read the newline-delimited reply into output items.
pub async fn attempt(
    http: &reqwest::Client,
    url: &str,
    body: &Value,
    on_delta: &mut impl FnMut(Delta),
    cancel: &Arc<AtomicBool>,
) -> std::result::Result<Vec<Value>, Error> {
    let endpoint = format!("{}/api/chat", url.trim_end_matches('/'));
    let resp = client::watched(
        http.post(&endpoint).json(body).send(),
        cancel,
        "request timed out",
    )
    .await?
    .map_err(|e| {
        let failed = anyhow!("request to {endpoint} failed: {e}");
        match client::offline(&e) {
            true => Error::Offline(failed),
            false => Error::Retryable(failed),
        }
    })?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        let msg = error_message(&text).unwrap_or(text);
        return Err(match status.as_u16() {
            code if code >= 500 => Error::Retryable(anyhow!("{status}: {msg}")),
            _ => Error::Fatal(anyhow!("{status}: {msg}")),
        });
    }

    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let mut text = String::new();
    let mut calls: Vec<Value> = Vec::new();
    let mut done = false;
    // Held until the attempt succeeds, so a retry after the final event does not count
    // one call's usage twice.
    let mut counted = None;
    let mut gaps = client::Gaps::new(std::time::Instant::now());
    let mut output = crate::speed::Meter::default();
    let model = body["model"].as_str().unwrap_or("");

    loop {
        let chunk = match client::watched(stream.next(), cancel, "stream idle for too long").await?
        {
            None => break,
            Some(Err(e)) => return Err(Error::Retryable(anyhow!("stream error: {e}"))),
            Some(Ok(chunk)) => chunk,
        };
        let received = std::time::Instant::now();
        buf.extend_from_slice(&chunk);

        while let Some(line) = client::take_line(&mut buf) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            gaps.event(std::time::Instant::now());
            if let Some(msg) = event.get("error").and_then(Value::as_str) {
                return Err(Error::Fatal(anyhow!("{msg}")));
            }
            if let Some(part) = event.pointer("/message/thinking").and_then(Value::as_str)
                && !part.is_empty()
            {
                if let Some(sample) = output.push(received, model, "thinking".into(), part) {
                    on_delta(Delta::Output(sample));
                }
                on_delta(Delta::Reasoning(part.to_string()));
            }
            if let Some(part) = event.pointer("/message/content").and_then(Value::as_str)
                && !part.is_empty()
            {
                text.push_str(part);
                if let Some(sample) = output.push(received, model, "content".into(), part) {
                    on_delta(Delta::Output(sample));
                }
                on_delta(Delta::Text(part.to_string()));
            }
            if let Some(found) = event
                .pointer("/message/tool_calls")
                .and_then(Value::as_array)
            {
                for call in found {
                    let function = &call["function"];
                    let text = format!(
                        "{}{}",
                        function["name"].as_str().unwrap_or(""),
                        function["arguments"]
                    );
                    if let Some(sample) =
                        output.push(received, model, format!("tool:{}", calls.len()), &text)
                    {
                        on_delta(Delta::Output(sample));
                    }
                    calls.push(call_item(call));
                }
            }
            if event.get("done").and_then(Value::as_bool) == Some(true) {
                done = true;
                on_delta(Delta::Output(output.finish(model).unwrap_or(
                    client::Output::Sample {
                        elapsed: std::time::Duration::ZERO,
                        tokens: 0,
                        finished: true,
                    },
                )));
                // `stop` and a missing reason are a finished answer; `length` means the
                // model was cut off at `num_predict` or the context window.
                if event.get("done_reason").and_then(Value::as_str) == Some("length") {
                    on_delta(Delta::Truncated);
                }
                if let Some(input) = input(&event) {
                    on_delta(Delta::Input(input));
                }
                counted = Some(usage(&event));
            }
        }
        // The rest of the batch is drained above, so nothing sharing the final event's
        // chunk is lost by leaving here rather than waiting for the close.
        if done {
            break;
        }
    }

    if !done {
        return Err(Error::Retryable(anyhow!("stream ended before done")));
    }
    if let Some(usage) = counted {
        on_delta(Delta::Stalls(gaps.stalls()));
        on_delta(Delta::Usage(usage));
    }
    Ok(items(text, calls))
}

/// One streamed tool call as a `function_call` item. Ollama sends the arguments as an
/// object and, before 0.6, no id at all, so one is made up to pair the result with.
fn call_item(call: &Value) -> Value {
    let function = call.get("function").unwrap_or(call);
    let arguments = match function.get("arguments") {
        Some(Value::String(raw)) => raw.clone(),
        Some(other) => other.to_string(),
        None => "{}".to_string(),
    };
    json!({
        "type": "function_call",
        "call_id": call
            .get("id")
            .and_then(Value::as_str)
            .map_or_else(|| uuid::Uuid::new_v4().simple().to_string(), str::to_string),
        "name": function.get("name").and_then(Value::as_str).unwrap_or_default(),
        "arguments": arguments,
    })
}

/// The turn's output items: the assistant's text, when it said anything, then its calls.
fn items(text: String, calls: Vec<Value>) -> Vec<Value> {
    let mut items = Vec::with_capacity(calls.len() + 1);
    if !text.is_empty() {
        items.push(json!({
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": text }],
        }));
    }
    items.extend(calls);
    items
}

/// Older runners report evaluated tokens only; newer ones include an explicit cache count.
fn input(event: &Value) -> Option<client::Input> {
    let total = event.get("prompt_eval_count")?.as_u64()?;
    let cached = match event.get("prompt_eval_cached_count") {
        None | Some(Value::Null) => 0,
        Some(value) => value.as_u64()?,
    };
    let tokens = total.checked_sub(cached)?;
    let nanos = event.get("prompt_eval_duration")?.as_u64()?;
    (tokens > 0 && nanos > 0).then_some(client::Input {
        tokens,
        elapsed: std::time::Duration::from_nanos(nanos),
    })
}

/// Token counts from the final chunk, including cache reuse where reported.
fn usage(event: &Value) -> Usage {
    let count = |key: &str| event.get(key).and_then(Value::as_u64).unwrap_or(0);
    Usage {
        input: count("prompt_eval_count"),
        cached: count("prompt_eval_cached_count").min(count("prompt_eval_count")),
        cache_write: 0,
        output: count("eval_count"),
        reasoning: 0,
    }
}

/// Check the server is up and the model is pulled, before the TUI takes the terminal.
pub async fn preflight(http: &reqwest::Client, url: &str, model: &str) -> Result<()> {
    let endpoint = format!("{}/api/tags", url.trim_end_matches('/'));
    let resp = match http.get(&endpoint).send().await {
        Ok(resp) => resp,
        // Nothing listening is the ordinary case, not a fault, and reqwest's words for it
        // say nothing the sentence has not already said.
        Err(e) if e.is_connect() || e.is_timeout() => {
            anyhow::bail!("no Ollama server at {url}. Start one with `ollama serve`.")
        }
        Err(e) => return Err(anyhow!("{endpoint} failed: {e}")),
    };
    let body: Value = resp
        .json()
        .await
        .map_err(|e| anyhow!("{endpoint} did not answer JSON: {e}"))?;
    let wanted = model_name(model);
    let installed: Vec<&str> = body
        .get("models")
        .and_then(Value::as_array)
        .map(|models| {
            models
                .iter()
                .filter_map(|m| m.get("name").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    // `gemma4:e2b` and a bare `gemma4`, which Ollama reads as `gemma4:latest`.
    let has = |name: &str| {
        installed.contains(&name)
            || installed
                .iter()
                .any(|i| i.strip_suffix(":latest") == Some(name))
    };
    if !has(wanted) {
        anyhow::bail!(
            "Ollama has no model `{wanted}`. Pull it with `ollama pull {wanted}`, or pick one of: {}",
            match installed.is_empty() {
                true => "nothing is installed".to_string(),
                false => installed.join(", "),
            }
        );
    }
    Ok(())
}

fn error_message(body: &str) -> Option<String> {
    serde_json::from_str::<Value>(body)
        .ok()?
        .get("error")?
        .as_str()
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history() -> Vec<Value> {
        vec![
            json!({"type": "message", "role": "user",
                   "content": [{"type": "input_text", "text": "list the files"}]}),
            json!({"type": "reasoning", "encrypted_content": "gAAA"}),
            json!({"type": "function_call", "call_id": "c1", "name": "bash",
                   "arguments": "{\"command\":\"ls\"}"}),
            json!({"type": "function_call_output", "call_id": "c1", "output": "Cargo.toml"}),
            json!({"type": "message", "role": "assistant",
                   "content": [{"type": "output_text", "text": "one file"}]}),
        ]
    }

    /// One `/api/chat` reply written as `chunks` over a raw socket that is never closed,
    /// so the read loop has to end on `done` rather than on the transport.
    async fn serve_chunks(chunks: Vec<Vec<u8>>) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut [0u8; 4096]).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
                      Transfer-Encoding: chunked\r\n\r\n",
                )
                .await
                .unwrap();
            for chunk in chunks {
                let framed = format!("{:x}\r\n", chunk.len());
                socket.write_all(framed.as_bytes()).await.unwrap();
                socket.write_all(&chunk).await.unwrap();
                socket.write_all(b"\r\n").await.unwrap();
            }
            std::future::pending::<()>().await;
        });
        url
    }

    #[test]
    fn prompt_evaluation_excludes_cache_and_requires_valid_measurements() {
        let mut event = json!({
            "prompt_eval_count": 1000,
            "prompt_eval_cached_count": 800,
            "prompt_eval_duration": 100_000_000
        });
        assert_eq!(
            input(&event),
            Some(client::Input {
                tokens: 200,
                elapsed: std::time::Duration::from_millis(100),
            })
        );
        assert_eq!(usage(&event).cached, 800);
        event
            .as_object_mut()
            .unwrap()
            .remove("prompt_eval_cached_count");
        assert_eq!(input(&event).unwrap().tokens, 1000);
        for patch in [
            json!({"prompt_eval_duration": 0}),
            json!({"prompt_eval_duration": null}),
            json!({"prompt_eval_duration": -1}),
            json!({"prompt_eval_count": 0}),
            json!({"prompt_eval_count": null}),
            json!({"prompt_eval_cached_count": 1000}),
            json!({"prompt_eval_cached_count": 1001}),
            json!({"prompt_eval_cached_count": -1}),
        ] {
            let mut invalid = event.clone();
            invalid
                .as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            assert_eq!(input(&invalid), None, "{invalid}");
        }
        assert_eq!(input(&json!({"done": true})), None);
    }

    #[tokio::test]
    async fn prompt_evaluation_is_reported_on_the_backend_clock() {
        let body = concat!(
            "{\"message\":{\"content\":\"hi\"},\"done\":true,",
            "\"prompt_eval_count\":1000,\"prompt_eval_cached_count\":800,",
            "\"prompt_eval_duration\":100000000,\"eval_count\":1}\n",
        );
        let url = serve_chunks(vec![body.as_bytes().to_vec()]).await;
        let mut inputs = Vec::new();
        let mut usages = Vec::new();
        let read = attempt(
            &reqwest::Client::new(),
            &url,
            &json!({"model": "test"}),
            &mut |delta| match delta {
                Delta::Input(input) => inputs.push(input),
                Delta::Usage(usage) => usages.push(usage),
                _ => {}
            },
            &Arc::new(AtomicBool::new(false)),
        )
        .await;
        assert!(read.is_ok());
        assert_eq!(
            inputs,
            [client::Input {
                tokens: 200,
                elapsed: std::time::Duration::from_millis(100),
            }]
        );
        assert_eq!(usages[0].input, 1000);
        assert_eq!(usages[0].cached, 800);
    }

    #[tokio::test]
    async fn output_in_the_done_chunk_is_counted_before_the_stream_stops() {
        let body = concat!(
            "{\"message\":{\"thinking\":\"think\",\"content\":\"hi\"},\"done\":false}\n",
            "{\"message\":{\"content\":\"!\",\"tool_calls\":[{\"function\":{\"name\":\"test\",\"arguments\":{}}}]},\"done\":true,\"eval_count\":999}\n",
        );
        let url = serve_chunks(vec![body.as_bytes().to_vec()]).await;
        let mut samples = Vec::new();
        let http = reqwest::Client::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let read = attempt(
            &http,
            &url,
            &json!({"model":"gpt-test"}),
            &mut |delta| {
                if let Delta::Output(sample) = delta {
                    samples.push(sample);
                }
            },
            &cancel,
        )
        .await;
        assert!(read.is_ok());
        let tokenizer = crate::tokens::for_model("gpt-test");
        let tokens = ["think", "hi!", "test{}"]
            .iter()
            .map(|text| tokenizer.count(text) as u64)
            .sum();
        assert_eq!(
            samples.last(),
            Some(&client::Output::Sample {
                elapsed: std::time::Duration::ZERO,
                tokens,
                finished: true
            })
        );
    }

    #[tokio::test]
    async fn a_reply_ends_at_done_with_a_character_split_across_chunks() {
        let body = concat!(
            "{\"message\":{\"content\":\"héllo 🙂\"},\"done\":false}\n",
            "{\"message\":{\"content\":\"!\"},\"done\":true}\n",
        );
        let split = body.find('🙂').unwrap() + 2;
        let chunks = vec![
            body.as_bytes()[..split].to_vec(),
            body.as_bytes()[split..].to_vec(),
        ];
        let url = serve_chunks(chunks).await;

        let mut text = String::new();
        let mut on_delta = |delta: Delta| {
            if let Delta::Text(part) = delta {
                text.push_str(&part);
            }
        };
        let http = reqwest::Client::new();
        let request = json!({});
        let cancel = Arc::new(AtomicBool::new(false));
        let read = attempt(&http, &url, &request, &mut on_delta, &cancel);
        let items = match tokio::time::timeout(std::time::Duration::from_secs(5), read).await {
            Ok(Ok(items)) => items,
            Ok(Err(_)) => panic!("the reply was refused"),
            Err(_) => panic!("the reply waited for a socket that never closed"),
        };
        assert_eq!(text, "héllo 🙂!");
        assert_eq!(items[0]["content"][0]["text"], "héllo 🙂!");
    }

    /// A reply the model was cut off in is still the answer, and the transcript says so.
    #[tokio::test]
    async fn a_length_capped_reply_is_kept_and_reported() {
        /// One reply whose final event carries `done` plus whatever `done` names, as the
        /// items it produced and whether it reported being cut off.
        async fn reported(done: &str) -> (Vec<Value>, bool) {
            let body = format!(
                "{{\"message\":{{\"content\":\"as far as I got\"}},\"done\":true{done}}}\n"
            );
            let url = serve_chunks(vec![body.into_bytes()]).await;
            let mut cut = false;
            let mut on_delta = |delta: Delta| {
                if matches!(delta, Delta::Truncated) {
                    cut = true;
                }
            };
            let http = reqwest::Client::new();
            let request = json!({});
            let cancel = Arc::new(AtomicBool::new(false));
            let read = attempt(&http, &url, &request, &mut on_delta, &cancel);
            let items = match tokio::time::timeout(std::time::Duration::from_secs(5), read).await {
                Ok(Ok(items)) => items,
                Ok(Err(_)) => panic!("a capped reply is an answer, not an error"),
                Err(_) => panic!("the reply waited for a socket that never closed"),
            };
            (items, cut)
        }

        let (items, cut) = reported(",\"done_reason\":\"length\"").await;
        assert!(cut, "a length-capped reply says so");
        assert_eq!(items[0]["content"][0]["text"], "as far as I got");
        assert!(!reported(",\"done_reason\":\"stop\"").await.1);
        assert!(!reported("").await.1);
    }

    /// Usage belongs to a call that came back with an answer. An error sharing the final
    /// event's chunk sends the whole call again, and an attempt already counted would put
    /// one call's tokens in twice.
    #[tokio::test]
    async fn a_failure_after_the_final_event_counts_nothing() {
        let body = concat!(
            "{\"message\":{\"content\":\"hi\"},\"done\":true,\"prompt_eval_count\":9,\
             \"eval_count\":3}\n",
            "{\"error\":\"the model was unloaded\"}\n",
        );
        let url = serve_chunks(vec![body.as_bytes().to_vec()]).await;

        let mut counted = Vec::new();
        let mut on_delta = |delta: Delta| {
            if let Delta::Usage(usage) = delta {
                counted.push(usage);
            }
        };
        let http = reqwest::Client::new();
        let request = json!({});
        let cancel = Arc::new(AtomicBool::new(false));
        let read = attempt(&http, &url, &request, &mut on_delta, &cancel);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), read)
            .await
            .expect("the reply waited for a socket that never closed");
        assert!(result.is_err(), "the error after `done` ends the attempt");
        assert!(counted.is_empty(), "{counted:?}");
    }

    /// A silence before the final event is reported with the call, ahead of its usage.
    #[tokio::test]
    async fn a_pause_in_the_stream_is_reported_as_a_stall() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut [0u8; 4096]).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
                      Transfer-Encoding: chunked\r\n\r\n",
                )
                .await
                .unwrap();
            let lines = [
                "{\"message\":{\"content\":\"a\"},\"done\":false}\n",
                "{\"message\":{\"content\":\"b\"},\"done\":true}\n",
            ];
            for (i, line) in lines.iter().enumerate() {
                if i > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                }
                let framed = format!("{:x}\r\n{line}\r\n", line.len());
                socket.write_all(framed.as_bytes()).await.unwrap();
            }
            std::future::pending::<()>().await;
        });

        let mut seen = Vec::new();
        let mut on_delta = |delta: Delta| match delta {
            Delta::Stalls(stalls) => seen.push(Some(stalls)),
            Delta::Usage(_) => seen.push(None),
            _ => {}
        };
        let http = reqwest::Client::new();
        let request = json!({});
        let cancel = Arc::new(AtomicBool::new(false));
        let read = attempt(&http, &url, &request, &mut on_delta, &cancel);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), read)
            .await
            .expect("the reply waited for a socket that never closed");
        assert!(result.is_ok(), "the reply was refused");
        let [Some(stalls), None] = seen[..] else {
            panic!("{seen:?}");
        };
        assert!(stalls.longest_ms >= 250, "{stalls:?}");
        assert_eq!((stalls.over_250ms, stalls.over_50ms), (1, 1));
    }

    #[tokio::test]
    async fn a_dead_server_fails_preflight_in_one_line() {
        // Port 1 has nothing on it, so the connection is refused.
        let e = preflight(
            &reqwest::Client::new(),
            "http://127.0.0.1:1",
            "ollama:gemma4:e2b",
        )
        .await
        .unwrap_err();
        assert_eq!(
            format!("{e:#}"),
            "no Ollama server at http://127.0.0.1:1. Start one with `ollama serve`."
        );
    }

    #[test]
    fn history_becomes_chat_messages() {
        let messages = messages("be brief", &history());
        let roles: Vec<&str> = messages
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        // The reasoning item is dropped: its thinking belongs to the other backend.
        assert_eq!(roles, ["system", "user", "assistant", "tool", "assistant"]);
        assert_eq!(messages[0]["content"], "be brief");
        assert_eq!(messages[1]["content"], "list the files");
        // Arguments go over as an object, not the JSON string the items carry.
        assert_eq!(
            messages[2]["tool_calls"][0]["function"],
            json!({"name": "bash", "arguments": {"command": "ls"}})
        );
        // The result is paired with its tool by name, since Ollama has no call ids.
        assert_eq!(messages[3]["tool_name"], "bash");
        assert_eq!(messages[3]["content"], "Cargo.toml");
    }

    #[test]
    fn a_developer_message_goes_over_as_a_system_one() {
        let context =
            crate::environment::update(&[], &crate::environment::Environment::default()).unwrap();
        let messages = messages("be brief", &[context]);
        assert_eq!(messages[1]["role"], "system");
        assert!(
            messages[1]["content"]
                .as_str()
                .unwrap()
                .starts_with(crate::environment::OPEN)
        );
    }

    #[test]
    fn unparseable_arguments_go_over_as_none() {
        assert_eq!(arguments("not json"), json!({}));
        assert_eq!(arguments("[1, 2]"), json!({}));
        assert_eq!(arguments(""), json!({}));
    }

    #[test]
    fn tool_schemas_are_nested_under_function() {
        let flat = json!({
            "type": "function",
            "name": "read",
            "description": "Read a file.",
            "parameters": {"type": "object", "properties": {"path": {"type": "string"}}},
        });
        let defs = tool_defs(std::slice::from_ref(&flat));
        assert_eq!(defs[0]["type"], "function");
        assert_eq!(defs[0]["function"]["name"], "read");
        assert_eq!(defs[0]["function"]["description"], "Read a file.");
        assert_eq!(defs[0]["function"]["parameters"], flat["parameters"]);
        let search = json!({"type": "tool_search", "execution": "client"});
        assert_eq!(tool_defs(&[search, flat]).len(), 1);
    }

    #[test]
    fn a_tool_search_round_goes_over_as_the_mcp_call_it_was() {
        let input = [
            json!({"type": "tool_search_call", "call_id": "s1", "execution": "client",
                   "arguments": {"query": "issue"}}),
            json!({"type": "tool_search_output", "call_id": "s1", "execution": "client",
                   "status": "completed", "tools": []}),
            json!({"type": "function_call", "call_id": "c1", "namespace": "mcp__gh__",
                   "name": "get_issue", "arguments": "{\"n\":1}"}),
            json!({"type": "function_call_output", "call_id": "c1", "output": "open"}),
        ];
        let out = messages("", &input);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(
            out[0]["tool_calls"][0]["function"]["name"],
            "mcp__gh__get_issue"
        );
        assert_eq!(out[1]["tool_name"], "mcp__gh__get_issue");
    }

    #[test]
    fn a_custom_tool_round_goes_over_as_a_function_call() {
        let input = [
            json!({"type": "custom_tool_call", "call_id": "p1", "name": "apply_patch",
                   "input": "*** Begin Patch"}),
            json!({"type": "custom_tool_call_output", "call_id": "p1", "output": "Applied"}),
        ];
        let out = messages("", &input);
        assert_eq!(out.len(), 2, "{out:?}");
        let function = &out[0]["tool_calls"][0]["function"];
        assert_eq!(function["name"], "apply_patch");
        assert_eq!(function["arguments"]["input"], "*** Begin Patch");
        assert_eq!(out[1]["role"], "tool");
        assert_eq!(out[1]["tool_name"], "apply_patch");
        assert_eq!(out[1]["content"], "Applied");
        let custom = json!({"type": "custom", "name": "apply_patch"});
        assert!(
            tool_defs(&[custom]).is_empty(),
            "Ollama has no custom tools"
        );
    }

    #[test]
    fn an_image_goes_over_as_text_and_view_image_is_left_out() {
        use crate::tools::Tool as _;
        let image = crate::tools::Image::new("image/png", "iVBORw0K").unwrap();
        let input = [
            json!({"type": "function_call", "call_id": "c1", "name": "mcp_call",
                   "arguments": "{}"}),
            crate::tools::function_output("c1", "a screenshot", std::slice::from_ref(&image)),
            crate::tools::user_message("and [image #1]", &[image]),
        ];
        let out = messages("", &input);
        assert_eq!(out[1]["content"], "a screenshot\n[image image/png]");
        assert_eq!(out[2]["content"], "and [image #1]\n[image image/png]");
        let view = crate::tools::view_image::ViewImage.schema();
        let generate = crate::tools::image_gen::ImageGen::codex().schema();
        assert!(tool_defs(&[view, generate]).is_empty());
    }

    #[test]
    fn the_prefix_picks_the_backend_but_not_the_model_name() {
        assert_eq!(model_name("ollama:gemma4:e2b"), "gemma4:e2b");
        assert_eq!(model_name("gpt-5.5"), "gpt-5.5");
        let body = request_body("ollama:gemma4:e2b", "hi", &[], &[], 32_768);
        assert_eq!(body["model"], "gemma4:e2b");
        assert_eq!(body["stream"], true);
        // Without this the server applies its own 4096 and truncates the instructions.
        assert_eq!(body["options"]["num_ctx"], 32_768);
        // An empty tool list is left out rather than sent as one.
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn a_streamed_tool_call_becomes_a_function_call_item() {
        let call = json!({"function": {"name": "bash", "arguments": {"command": "ls"}}});
        let item = call_item(&call);
        assert_eq!(item["type"], "function_call");
        assert_eq!(item["name"], "bash");
        // The agent pairs a result by call id, so one is made up when Ollama sends none.
        assert!(!item["call_id"].as_str().unwrap().is_empty());
        // Arguments come back as the JSON string every tool parses.
        assert_eq!(item["arguments"], "{\"command\":\"ls\"}");
    }

    #[test]
    fn text_and_calls_come_back_as_responses_items() {
        let call = call_item(&json!({"function": {"name": "bash", "arguments": {}}}));
        let turn = items("thinking out loud".to_string(), vec![call]);
        assert_eq!(turn[0]["type"], "message");
        assert_eq!(turn[0]["role"], "assistant");
        assert_eq!(turn[0]["content"][0]["text"], "thinking out loud");
        assert_eq!(turn[1]["type"], "function_call");
        // A silent turn says nothing rather than sending an empty message.
        assert!(items(String::new(), Vec::new()).is_empty());
    }

    #[test]
    fn the_final_chunk_carries_the_counts() {
        let done = json!({"done": true, "prompt_eval_count": 812, "eval_count": 44});
        assert_eq!(
            usage(&done),
            Usage {
                input: 812,
                cached: 0,
                cache_write: 0,
                output: 44,
                reasoning: 0,
            }
        );
        assert_eq!(usage(&json!({"done": true})), Usage::default());
    }
}
