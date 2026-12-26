//! OpenAI, Anthropic, Ollama, and custom OpenAI-compatible providers, plus a
//! scripted mock for tests.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use rand::Rng as _;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use url::Url;

use crate::config::{AiConfig, Secret, endpoint_base, validate_url};
use crate::provider::{
    AiProvider, AiRequest, AiResponse, ChatMessage, Role, StopReason, StreamEvent, TokenUsage,
    ToolCall,
};
use crate::{Error, Result};

const TIMEOUT: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const LIST_TIMEOUT: Duration = Duration::from_secs(30);
const ANTHROPIC_VERSION: &str = "2023-06-01";
const MAX_ATTEMPTS: usize = 3;
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Validates `raw` and makes sure its path ends in `/`, so that
/// `https://host/v1` joins `chat/completions` to `https://host/v1/chat/completions`
/// instead of replacing the last path segment.
fn normalized_base(raw: &str) -> Result<Url> {
    let mut url = validate_url(raw.trim())?;
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(url)
}

/// Tool-call arguments, sent as a JSON string by OpenAI or as an object by
/// Ollama and some compatible servers. Anything else becomes `null`.
fn tool_arguments(v: &Value) -> Value {
    match v {
        Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
        Value::Object(_) => v.clone(),
        _ => Value::Null,
    }
}

fn client(https_only: bool, timeout: Duration) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .https_only(https_only)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .user_agent(concat!("xsh/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 529)
}

fn is_retryable_error(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect() || err.is_request()
}

fn is_retryable_body_error(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_body() || err.is_decode() || err.is_connect() || err.is_request()
}

fn backoff_delay(attempt: usize) -> Duration {
    let shift = u32::try_from(attempt).unwrap_or(0).min(10);
    let base_ms = u64::try_from(INITIAL_BACKOFF.as_millis())
        .unwrap_or(250)
        .saturating_mul(1u64 << shift);
    let jitter_max = (base_ms / 2).max(1);
    let jitter = rand::thread_rng().gen_range(0..=jitter_max);
    Duration::from_millis(base_ms.saturating_add(jitter)).min(MAX_RETRY_AFTER)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn parse_month(s: &str) -> Option<u32> {
    match s {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

/// Parses an RFC 7231 IMF-fixdate (`Day, DD Mon YYYY HH:MM:SS GMT`).
fn parse_http_date(raw: &str) -> Option<SystemTime> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() != 6 || parts[5] != "GMT" {
        return None;
    }
    let day: u32 = parts[1].parse().ok()?;
    let month = parse_month(parts[2])?;
    let year: i64 = parts[3].parse().ok()?;
    let mut hms = parts[4].split(':');
    let hour: u64 = hms.next()?.parse().ok()?;
    let min: u64 = hms.next()?.parse().ok()?;
    let sec: u64 = hms.next()?.parse().ok()?;
    if hms.next().is_some()
        || !(1..=31).contains(&day)
        || hour > 23
        || min > 59
        || sec > 60
        || year < 1970
    {
        return None;
    }
    let days = u64::try_from(days_from_civil(year, month, day)).ok()?;
    let total_secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + min * 60 + sec)?;
    Some(UNIX_EPOCH + Duration::from_secs(total_secs))
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    if let Some(raw) = headers.get("retry-after-ms").and_then(|v| v.to_str().ok()) {
        let trimmed = raw.trim();
        if let Ok(ms) = trimmed.parse::<u64>() {
            return Some(Duration::from_millis(ms).min(MAX_RETRY_AFTER));
        }
        if let Ok(ms_f) = trimmed.parse::<f64>()
            && ms_f.is_finite()
            && ms_f >= 0.0
        {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "bounded to MAX_RETRY_AFTER milliseconds and checked finite non-negative"
            )]
            let ms = ms_f.min(30_000.0).round() as u64;
            return Some(Duration::from_millis(ms).min(MAX_RETRY_AFTER));
        }
    }
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER));
    }
    let target = parse_http_date(raw)?;
    let delta = target
        .duration_since(SystemTime::now())
        .unwrap_or(Duration::ZERO);
    Some(delta.min(MAX_RETRY_AFTER))
}

fn notify_retry(
    on_event: Option<&mpsc::UnboundedSender<StreamEvent>>,
    attempt: usize,
    delay: Duration,
) {
    if let Some(tx) = on_event {
        let attempt_num = u32::try_from(attempt.saturating_add(1)).unwrap_or(u32::MAX);
        let wait_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
        let _ = tx.send(StreamEvent::Retry {
            attempt: attempt_num,
            wait_ms,
        });
    }
}

fn emit_delta(on_event: Option<&mpsc::UnboundedSender<StreamEvent>>, chunk: &str) {
    if !chunk.is_empty()
        && let Some(tx) = on_event
    {
        let _ = tx.send(StreamEvent::TextDelta(chunk.to_owned()));
    }
}

fn provider_error_from_body(provider: &str, status: reqwest::StatusCode, text: &str) -> Error {
    let message = serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| {
            v.pointer("/error/message")
                .or_else(|| v.get("error"))
                .map(|m| m.as_str().map_or_else(|| m.to_string(), str::to_owned))
        })
        .unwrap_or_else(|| crate::provider::tail(text, 300).to_owned());
    Error::Provider {
        provider: provider.to_owned(),
        status: status.as_u16(),
        message,
    }
}

async fn read_body_bytes(res: &mut reqwest::Response) -> Result<Vec<u8>> {
    if let Some(len) = res.content_length()
        && usize::try_from(len).is_ok_and(|n| n > MAX_RESPONSE_BYTES)
    {
        return Err(Error::BadResponse(format!(
            "response exceeded {MAX_RESPONSE_BYTES} bytes"
        )));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(Error::BadResponse(format!(
                "response exceeded {MAX_RESPONSE_BYTES} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn send_with_retry<F>(
    provider: &str,
    on_event: Option<&mpsc::UnboundedSender<StreamEvent>>,
    mut build: F,
) -> Result<Value>
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    for attempt in 0..MAX_ATTEMPTS {
        let last = attempt + 1 >= MAX_ATTEMPTS;
        match build().send().await {
            Ok(res) => {
                if is_retryable_status(res.status()) && !last {
                    let delay =
                        retry_after(res.headers()).unwrap_or_else(|| backoff_delay(attempt));
                    notify_retry(on_event, attempt, delay);
                    tokio::time::sleep(delay).await;
                    continue;
                }
                match read_json(provider, res).await {
                    Ok(v) => return Ok(v),
                    Err(Error::Http(err)) if is_retryable_body_error(&err) && !last => {
                        let delay = backoff_delay(attempt);
                        notify_retry(on_event, attempt, delay);
                        tokio::time::sleep(delay).await;
                    }
                    Err(err) => return Err(err),
                }
            }
            Err(err) => {
                if is_retryable_error(&err) && !last {
                    let delay = backoff_delay(attempt);
                    notify_retry(on_event, attempt, delay);
                    tokio::time::sleep(delay).await;
                    continue;
                }
                return Err(err.into());
            }
        }
    }
    Err(Error::BadResponse("request exhausted retries".into()))
}

async fn send_stream_response<F>(
    provider: &str,
    on_event: Option<&mpsc::UnboundedSender<StreamEvent>>,
    mut build: F,
) -> Result<reqwest::Response>
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    for attempt in 0..MAX_ATTEMPTS {
        let last = attempt + 1 >= MAX_ATTEMPTS;
        match build().send().await {
            Ok(mut res) => {
                let status = res.status();
                if is_retryable_status(status) && !last {
                    let delay =
                        retry_after(res.headers()).unwrap_or_else(|| backoff_delay(attempt));
                    notify_retry(on_event, attempt, delay);
                    tokio::time::sleep(delay).await;
                    continue;
                }
                if !status.is_success() {
                    let buf = read_body_bytes(&mut res).await?;
                    let text = String::from_utf8_lossy(&buf);
                    return Err(provider_error_from_body(provider, status, &text));
                }
                return Ok(res);
            }
            Err(err) => {
                if is_retryable_error(&err) && !last {
                    let delay = backoff_delay(attempt);
                    notify_retry(on_event, attempt, delay);
                    tokio::time::sleep(delay).await;
                    continue;
                }
                return Err(err.into());
            }
        }
    }
    Err(Error::BadResponse("request exhausted retries".into()))
}

async fn read_json(provider: &str, mut res: reqwest::Response) -> Result<Value> {
    let status = res.status();
    let buf = read_body_bytes(&mut res).await?;
    let text = String::from_utf8_lossy(&buf);
    if !status.is_success() {
        return Err(provider_error_from_body(provider, status, &text));
    }
    Ok(serde_json::from_str(&text)?)
}

/// Incremental UTF-8-safe byte-buffered line splitter bounded by [`MAX_RESPONSE_BYTES`].
#[derive(Default)]
struct LineBuffer {
    buf: Vec<u8>,
    total_bytes: usize,
}

impl LineBuffer {
    fn push_chunk(&mut self, chunk: &[u8]) -> Result<Vec<String>> {
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
        if self.total_bytes > MAX_RESPONSE_BYTES {
            return Err(Error::BadResponse(format!(
                "response exceeded {MAX_RESPONSE_BYTES} bytes"
            )));
        }
        self.buf.extend_from_slice(chunk);
        let mut lines = Vec::new();
        let mut start = 0;
        while let Some(rel) = self.buf[start..].iter().position(|&b| b == b'\n') {
            let end = start + rel;
            let raw = self.buf[start..end]
                .strip_suffix(b"\r")
                .unwrap_or(&self.buf[start..end]);
            lines.push(String::from_utf8_lossy(raw).into_owned());
            start = end + 1;
        }
        if start > 0 {
            self.buf.drain(..start);
        }
        Ok(lines)
    }

    fn finish(&mut self) -> Option<String> {
        if self.buf.is_empty() {
            return None;
        }
        let raw = self.buf.strip_suffix(b"\r").unwrap_or(&self.buf);
        let line = String::from_utf8_lossy(raw).into_owned();
        self.buf.clear();
        Some(line)
    }
}

fn is_json_content_type(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            let mime = ct.split(';').next().unwrap_or_default().trim();
            mime.eq_ignore_ascii_case("application/json")
        })
}

fn parse_openai_usage(v: &Value) -> Option<TokenUsage> {
    let u = v.get("usage")?;
    if !u.is_object() {
        return None;
    }
    let has_in = u.get("prompt_tokens").is_some();
    let has_out = u.get("completion_tokens").is_some();
    if !has_in && !has_out {
        return None;
    }
    Some(TokenUsage {
        input_tokens: u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
        output_tokens: u
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    })
}

fn parse_anthropic_usage(v: &Value) -> Option<TokenUsage> {
    let u = v.get("usage")?;
    if !u.is_object() {
        return None;
    }
    let has_in = u.get("input_tokens").is_some();
    let has_out = u.get("output_tokens").is_some();
    if !has_in && !has_out {
        return None;
    }
    Some(TokenUsage {
        input_tokens: u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
        output_tokens: u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
    })
}

fn parse_ollama_usage(v: &Value) -> Option<TokenUsage> {
    let has_in = v.get("prompt_eval_count").is_some();
    let has_out = v.get("eval_count").is_some();
    if !has_in && !has_out {
        return None;
    }
    Some(TokenUsage {
        input_tokens: v
            .get("prompt_eval_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: v.get("eval_count").and_then(Value::as_u64).unwrap_or(0),
    })
}

fn map_openai_finish(reason: Option<&str>) -> StopReason {
    match reason {
        Some("stop") => StopReason::End,
        Some("tool_calls") => StopReason::ToolUse,
        Some("length") => StopReason::Length,
        _ => StopReason::Other,
    }
}

fn map_anthropic_stop(reason: Option<&str>) -> StopReason {
    match reason {
        Some("end_turn" | "stop_sequence") => StopReason::End,
        Some("tool_use") => StopReason::ToolUse,
        Some("max_tokens") => StopReason::Length,
        _ => StopReason::Other,
    }
}

fn openai_content_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            let mut out = String::new();
            for p in parts {
                if let Some(s) = p.as_str() {
                    out.push_str(s);
                } else if let Some(s) = p["text"].as_str() {
                    out.push_str(s);
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn parse_openai_response(v: &Value) -> Result<AiResponse> {
    let choice = v
        .pointer("/choices/0")
        .ok_or_else(|| Error::BadResponse("no choices".into()))?;
    let msg = &choice["message"];
    let tool_calls = msg["tool_calls"]
        .as_array()
        .map(|calls| {
            calls
                .iter()
                .map(|c| ToolCall {
                    id: c["id"].as_str().unwrap_or_default().to_owned(),
                    name: c["function"]["name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    arguments: tool_arguments(&c["function"]["arguments"]),
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(AiResponse {
        content: openai_content_text(&msg["content"]),
        tool_calls,
        stop: map_openai_finish(choice["finish_reason"].as_str()),
        usage: parse_openai_usage(v),
    })
}

fn parse_anthropic_response(v: &Value) -> Result<AiResponse> {
    let blocks = v["content"]
        .as_array()
        .ok_or_else(|| Error::BadResponse("no content".into()))?;
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    for b in blocks {
        match b["type"].as_str() {
            Some("text") => content.push_str(b["text"].as_str().unwrap_or_default()),
            Some("tool_use") => tool_calls.push(ToolCall {
                id: b["id"].as_str().unwrap_or_default().to_owned(),
                name: b["name"].as_str().unwrap_or_default().to_owned(),
                arguments: b["input"].clone(),
            }),
            _ => {}
        }
    }
    Ok(AiResponse {
        content,
        tool_calls,
        stop: map_anthropic_stop(v["stop_reason"].as_str()),
        usage: parse_anthropic_usage(v),
    })
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments_json: String,
    initial_arguments: Option<Value>,
}

impl PartialToolCall {
    fn into_tool_call(self) -> ToolCall {
        let arguments = if self.arguments_json.is_empty() {
            self.initial_arguments.unwrap_or(Value::Null)
        } else {
            serde_json::from_str(&self.arguments_json).unwrap_or(Value::Null)
        };
        ToolCall {
            id: self.id,
            name: self.name,
            arguments,
        }
    }
}

#[derive(Default)]
struct OpenAiStreamState {
    content: String,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    stop: Option<StopReason>,
    usage: Option<TokenUsage>,
}

impl OpenAiStreamState {
    fn push_line(
        &mut self,
        line: &str,
        on_event: Option<&mpsc::UnboundedSender<StreamEvent>>,
    ) -> Result<bool> {
        let Some(data) = line.strip_prefix("data:") else {
            return Ok(false);
        };
        let payload = data.trim();
        if payload.is_empty() {
            return Ok(false);
        }
        if payload == "[DONE]" {
            return Ok(true);
        }
        let v: Value = serde_json::from_str(payload)?;
        if let Some(error) = v.get("error").filter(|e| !e.is_null()) {
            let message = error["message"]
                .as_str()
                .or_else(|| error.as_str())
                .unwrap_or("stream error");
            return Err(Error::BadResponse(message.to_owned()));
        }
        if let Some(u) = parse_openai_usage(&v) {
            self.usage = Some(u);
        }
        let Some(choice) = v.pointer("/choices/0") else {
            return Ok(false);
        };
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.stop = Some(map_openai_finish(Some(reason)));
        }
        let delta = &choice["delta"];
        let text = openai_content_text(&delta["content"]);
        if !text.is_empty() {
            self.content.push_str(&text);
            emit_delta(on_event, &text);
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            for tc in calls {
                let idx = usize::try_from(tc["index"].as_u64().unwrap_or(0)).unwrap_or(0);
                let entry = self.tool_calls.entry(idx).or_default();
                if let Some(id) = tc["id"].as_str()
                    && !id.is_empty()
                {
                    id.clone_into(&mut entry.id);
                }
                if let Some(name) = tc["function"]["name"].as_str()
                    && !name.is_empty()
                {
                    entry.name.push_str(name);
                }
                match &tc["function"]["arguments"] {
                    Value::String(s) => entry.arguments_json.push_str(s),
                    obj @ Value::Object(_) => entry.initial_arguments = Some(obj.clone()),
                    _ => {}
                }
            }
        }
        Ok(false)
    }

    fn finish(self) -> AiResponse {
        let tool_calls: Vec<ToolCall> = self
            .tool_calls
            .into_values()
            .map(PartialToolCall::into_tool_call)
            .collect();
        let stop = self.stop.unwrap_or(if tool_calls.is_empty() {
            StopReason::End
        } else {
            StopReason::ToolUse
        });
        AiResponse {
            content: self.content,
            tool_calls,
            stop,
            usage: self.usage,
        }
    }
}

#[derive(Default)]
struct AnthropicStreamState {
    content: String,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    stop: Option<StopReason>,
    usage: TokenUsage,
    has_usage: bool,
}

impl AnthropicStreamState {
    fn push_line(
        &mut self,
        line: &str,
        on_event: Option<&mpsc::UnboundedSender<StreamEvent>>,
    ) -> Result<()> {
        let Some(data) = line.strip_prefix("data:") else {
            return Ok(());
        };
        let payload = data.trim();
        if payload.is_empty() {
            return Ok(());
        }
        let v: Value = serde_json::from_str(payload)?;
        match v["type"].as_str() {
            Some("message_start") => self.apply_usage_obj(v.pointer("/message/usage")),
            Some("content_block_start") => self.apply_block_start(&v, on_event),
            Some("content_block_delta") => self.apply_block_delta(&v, on_event),
            Some("message_delta") => {
                if let Some(reason) = v.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop = Some(map_anthropic_stop(Some(reason)));
                }
                self.apply_usage_obj(v.get("usage"));
            }
            Some("error") => {
                let msg = v
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("stream error")
                    .to_owned();
                return Err(Error::Provider {
                    provider: "anthropic".to_owned(),
                    status: 200,
                    message: msg,
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_usage_obj(&mut self, obj: Option<&Value>) {
        let Some(u) = obj else {
            return;
        };
        if let Some(inp) = u["input_tokens"].as_u64() {
            self.usage.input_tokens = inp;
            self.has_usage = true;
        }
        if let Some(out) = u["output_tokens"].as_u64() {
            self.usage.output_tokens = out;
            self.has_usage = true;
        }
    }

    fn apply_block_start(
        &mut self,
        v: &Value,
        on_event: Option<&mpsc::UnboundedSender<StreamEvent>>,
    ) {
        let idx = usize::try_from(v["index"].as_u64().unwrap_or(0)).unwrap_or(0);
        let block = &v["content_block"];
        match block["type"].as_str() {
            Some("text") => {
                if let Some(text) = block["text"].as_str()
                    && !text.is_empty()
                {
                    self.content.push_str(text);
                    emit_delta(on_event, text);
                }
            }
            Some("tool_use") => {
                let initial = block
                    .get("input")
                    .filter(|val| !val.is_null())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                self.tool_calls.insert(
                    idx,
                    PartialToolCall {
                        id: block["id"].as_str().unwrap_or_default().to_owned(),
                        name: block["name"].as_str().unwrap_or_default().to_owned(),
                        arguments_json: String::new(),
                        initial_arguments: Some(initial),
                    },
                );
            }
            _ => {}
        }
    }

    fn apply_block_delta(
        &mut self,
        v: &Value,
        on_event: Option<&mpsc::UnboundedSender<StreamEvent>>,
    ) {
        let idx = usize::try_from(v["index"].as_u64().unwrap_or(0)).unwrap_or(0);
        let delta = &v["delta"];
        match delta["type"].as_str() {
            Some("text_delta") => {
                if let Some(text) = delta["text"].as_str()
                    && !text.is_empty()
                {
                    self.content.push_str(text);
                    emit_delta(on_event, text);
                }
            }
            Some("input_json_delta") => {
                if let Some(part) = delta["partial_json"].as_str() {
                    self.tool_calls
                        .entry(idx)
                        .or_default()
                        .arguments_json
                        .push_str(part);
                }
            }
            _ => {}
        }
    }

    fn finish(self) -> AiResponse {
        let tool_calls: Vec<ToolCall> = self
            .tool_calls
            .into_values()
            .map(PartialToolCall::into_tool_call)
            .collect();
        let stop = self.stop.unwrap_or(if tool_calls.is_empty() {
            StopReason::End
        } else {
            StopReason::ToolUse
        });
        AiResponse {
            content: self.content,
            tool_calls,
            stop,
            usage: self.has_usage.then_some(self.usage),
        }
    }
}

/// Model names from `{data: [...]}`, `{models: [...]}`, or a bare list, where
/// each item is a string or an object with `id`, `name`, or `model`.
fn model_names(v: &Value) -> Vec<String> {
    let list = v.as_array().or_else(|| {
        ["data", "models"]
            .into_iter()
            .find_map(|k| v.get(k)?.as_array())
    });
    let mut names: Vec<String> = list
        .into_iter()
        .flatten()
        .filter_map(|m| {
            m.as_str().or_else(|| {
                ["id", "name", "model"]
                    .into_iter()
                    .find_map(|k| m.get(k)?.as_str())
            })
        })
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Fetches the model names from `<endpoint>/models`.
///
/// # Errors
///
/// Fails on a disallowed URL, a failed request, or a reply with no models.
pub async fn list_models(endpoint: &str, key: Option<&Secret>) -> Result<Vec<String>> {
    let base = endpoint_base(endpoint).ok_or_else(|| Error::Url(endpoint.to_owned()))?;
    let base = validate_url(base.as_str())?;
    let url = base
        .join("models")
        .map_err(|_| Error::Url(endpoint.to_owned()))?;
    let http = client(url.scheme() == "https", LIST_TIMEOUT)?;
    let v = send_with_retry("custom", None, || {
        let mut req = http.get(url.clone()).timeout(LIST_TIMEOUT);
        if let Some(k) = key {
            req = req.bearer_auth(k.expose());
        }
        req
    })
    .await?;
    let names = model_names(&v);
    if names.is_empty() {
        return Err(Error::BadResponse("the address lists no models".into()));
    }
    Ok(names)
}

fn split_system(messages: &[ChatMessage]) -> (String, Vec<&ChatMessage>) {
    let system = messages
        .iter()
        .filter(|m| m.role == Role::System)
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let rest = messages.iter().filter(|m| m.role != Role::System).collect();
    (system, rest)
}

fn openai_tools(req: &AiRequest) -> Value {
    Value::Array(
        req.tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {"name": t.name, "description": t.description, "parameters": t.parameters}
                })
            })
            .collect(),
    )
}

/// OpenAI Chat Completions, at OpenAI or at a compatible service.
pub struct OpenAiProvider {
    name: &'static str,
    http: reqwest::Client,
    base: Url,
    key: Option<Secret>,
    model: String,
}

impl std::fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiProvider")
            .field("base", &self.base.as_str())
            .field("model", &self.model)
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl OpenAiProvider {
    /// Provider for `model` at `base_url` (default `https://api.openai.com/v1/`).
    ///
    /// # Errors
    ///
    /// Fails on a disallowed URL or client setup error.
    pub fn new(key: Secret, model: impl Into<String>, base_url: Option<&str>) -> Result<Self> {
        Self::new_with_timeout(key, model, base_url, TIMEOUT)
    }

    /// Provider for `model` at `base_url` with a custom HTTP timeout.
    ///
    /// # Errors
    ///
    /// Fails on a disallowed URL or client setup error.
    pub fn new_with_timeout(
        key: Secret,
        model: impl Into<String>,
        base_url: Option<&str>,
        timeout: Duration,
    ) -> Result<Self> {
        let base = normalized_base(base_url.unwrap_or("https://api.openai.com/v1/"))?;
        Ok(Self {
            name: "openai",
            http: client(base.scheme() == "https", timeout)?,
            base,
            key: Some(key),
            model: model.into(),
        })
    }

    /// Provider for `model` at a compatible service. The key is optional
    /// because a local server often needs none.
    ///
    /// # Errors
    ///
    /// Fails on a disallowed URL or client setup error.
    pub fn custom(key: Option<Secret>, model: impl Into<String>, base_url: &str) -> Result<Self> {
        Self::custom_with_timeout(key, model, base_url, TIMEOUT)
    }

    /// Provider for `model` at a compatible service with a custom HTTP timeout.
    ///
    /// # Errors
    ///
    /// Fails on a disallowed URL or client setup error.
    pub fn custom_with_timeout(
        key: Option<Secret>,
        model: impl Into<String>,
        base_url: &str,
        timeout: Duration,
    ) -> Result<Self> {
        let base = normalized_base(base_url)?;
        Ok(Self {
            name: "custom",
            http: client(base.scheme() == "https", timeout)?,
            base,
            key,
            model: model.into(),
        })
    }

    /// Request body for `req`.
    #[must_use]
    pub fn body(&self, req: &AiRequest) -> Value {
        let messages: Vec<Value> = req
            .messages
            .iter()
            .map(|m| match m.role {
                Role::Tool => json!({
                    "role": "tool",
                    "tool_call_id": m.tool_call_id,
                    "content": m.content,
                }),
                Role::Assistant if !m.tool_calls.is_empty() => json!({
                    "role": "assistant",
                    "content": m.content,
                    "tool_calls": m.tool_calls.iter().map(|c| json!({
                        "id": c.id,
                        "type": "function",
                        "function": {"name": c.name, "arguments": c.arguments.to_string()},
                    })).collect::<Vec<_>>(),
                }),
                role => json!({"role": role, "content": m.content}),
            })
            .collect();
        let mut body = if is_reasoning_model(&self.model) {
            json!({
                "model": self.model,
                "messages": messages,
                "max_completion_tokens": req.max_tokens,
            })
        } else {
            json!({
                "model": self.model,
                "messages": messages,
                "temperature": req.temperature,
                "max_tokens": req.max_tokens,
            })
        };
        if !req.tools.is_empty() {
            body["tools"] = openai_tools(req);
        }
        body
    }

    async fn run_stream(
        &self,
        req: &AiRequest,
        on_event: Option<&mpsc::UnboundedSender<StreamEvent>>,
    ) -> Result<AiResponse> {
        let url = self
            .base
            .join("chat/completions")
            .map_err(|_| Error::Url(self.base.to_string()))?;
        let mut body = self.body(req);
        body["stream"] = json!(true);
        if self.name == "openai" {
            body["stream_options"] = json!({"include_usage": true});
        }
        let mut res = send_stream_response(self.name, on_event, || {
            let mut http = self.http.post(url.clone()).json(&body);
            if let Some(k) = &self.key {
                http = http.bearer_auth(k.expose());
            }
            http
        })
        .await?;
        if is_json_content_type(res.headers()) {
            let buf = read_body_bytes(&mut res).await?;
            let v: Value = serde_json::from_slice(&buf)?;
            let parsed = parse_openai_response(&v)?;
            emit_delta(on_event, &parsed.content);
            return Ok(parsed);
        }

        let mut line_buf = LineBuffer::default();
        let mut state = OpenAiStreamState::default();
        let mut done = false;

        while !done {
            let Some(chunk) = res.chunk().await? else {
                break;
            };
            for line in line_buf.push_chunk(&chunk)? {
                if state.push_line(&line, on_event)? {
                    done = true;
                    break;
                }
            }
        }
        if !done && let Some(line) = line_buf.finish() {
            done = state.push_line(&line, on_event)?;
        }
        if !done && state.stop.is_none() {
            return Err(Error::BadResponse("incomplete chat stream".into()));
        }
        Ok(state.finish())
    }
}

fn is_reasoning_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    ["o1", "o3", "o4", "gpt-5"].iter().any(|p| {
        lower == *p
            || lower
                .strip_prefix(p)
                .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('.'))
    })
}

#[async_trait]
impl AiProvider for OpenAiProvider {
    async fn complete(&self, req: AiRequest) -> Result<AiResponse> {
        let url = self
            .base
            .join("chat/completions")
            .map_err(|_| Error::Url(self.base.to_string()))?;
        let body = self.body(&req);
        let v = send_with_retry(self.name, None, || {
            let mut http = self.http.post(url.clone()).json(&body);
            if let Some(k) = &self.key {
                http = http.bearer_auth(k.expose());
            }
            http
        })
        .await?;
        parse_openai_response(&v)
    }

    async fn complete_stream(
        &self,
        req: AiRequest,
        on_delta: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<AiResponse> {
        let Some(delta_tx) = on_delta else {
            return self.complete(req).await;
        };
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let fwd = tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                if let StreamEvent::TextDelta(s) = ev
                    && delta_tx.send(s).is_err()
                {
                    break;
                }
            }
        });
        let res = self.run_stream(&req, Some(&ev_tx)).await;
        drop(ev_tx);
        let _ = fwd.await;
        res
    }

    async fn complete_events(
        &self,
        req: AiRequest,
        on_event: Option<mpsc::UnboundedSender<StreamEvent>>,
    ) -> Result<AiResponse> {
        if on_event.is_some() {
            self.run_stream(&req, on_event.as_ref()).await
        } else {
            self.complete(req).await
        }
    }

    fn name(&self) -> &'static str {
        self.name
    }
}

/// Anthropic Messages API.
pub struct AnthropicProvider {
    http: reqwest::Client,
    base: Url,
    key: Secret,
    model: String,
}

impl std::fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("base", &self.base.as_str())
            .field("model", &self.model)
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl AnthropicProvider {
    /// Provider for `model` at `base_url` (default `https://api.anthropic.com/v1/`).
    ///
    /// # Errors
    ///
    /// Fails on a disallowed URL or client setup error.
    pub fn new(key: Secret, model: impl Into<String>, base_url: Option<&str>) -> Result<Self> {
        Self::new_with_timeout(key, model, base_url, TIMEOUT)
    }

    /// Provider for `model` at `base_url` with a custom HTTP timeout.
    ///
    /// # Errors
    ///
    /// Fails on a disallowed URL or client setup error.
    pub fn new_with_timeout(
        key: Secret,
        model: impl Into<String>,
        base_url: Option<&str>,
        timeout: Duration,
    ) -> Result<Self> {
        let base = normalized_base(base_url.unwrap_or("https://api.anthropic.com/v1/"))?;
        Ok(Self {
            http: client(base.scheme() == "https", timeout)?,
            base,
            key,
            model: model.into(),
        })
    }

    /// Request body for `req`. Consecutive tool results merge into one user turn.
    #[must_use]
    pub fn body(&self, req: &AiRequest) -> Value {
        let (system, rest) = split_system(&req.messages);
        let mut messages: Vec<Value> = Vec::new();
        for m in rest {
            match m.role {
                Role::Tool => {
                    let block = json!({
                        "type": "tool_result",
                        "tool_use_id": m.tool_call_id,
                        "content": m.content,
                    });
                    let merged = messages.last_mut().is_some_and(|last| {
                        let is_results = last["role"] == "user"
                            && last["content"]
                                .as_array()
                                .and_then(|a| a.first())
                                .is_some_and(|b| b["type"] == "tool_result");
                        if is_results {
                            if let Some(a) = last["content"].as_array_mut() {
                                a.push(block.clone());
                            }
                        }
                        is_results
                    });
                    if !merged {
                        messages.push(json!({"role": "user", "content": [block]}));
                    }
                }
                Role::Assistant => {
                    let mut blocks = Vec::new();
                    if !m.content.is_empty() {
                        blocks.push(json!({"type": "text", "text": m.content}));
                    }
                    blocks.extend(m.tool_calls.iter().map(|c| {
                        json!({"type": "tool_use", "id": c.id, "name": c.name, "input": c.arguments})
                    }));
                    if !blocks.is_empty() {
                        messages.push(json!({"role": "assistant", "content": blocks}));
                    }
                }
                _ => messages.push(json!({"role": "user", "content": m.content})),
            }
        }
        let mut body = json!({
            "model": self.model,
            "max_tokens": req.max_tokens,
            "temperature": req.temperature,
            "messages": messages,
        });
        if !system.is_empty() {
            body["system"] = json!([{
                "type": "text",
                "text": system,
                "cache_control": {"type": "ephemeral"},
            }]);
        }
        if !req.tools.is_empty() {
            let last_idx = req.tools.len() - 1;
            body["tools"] = Value::Array(
                req.tools
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let mut spec = json!({
                            "name": t.name,
                            "description": t.description,
                            "input_schema": t.parameters,
                        });
                        if i == last_idx {
                            spec["cache_control"] = json!({"type": "ephemeral"});
                        }
                        spec
                    })
                    .collect(),
            );
        }
        body
    }

    async fn run_stream(
        &self,
        req: &AiRequest,
        on_event: Option<&mpsc::UnboundedSender<StreamEvent>>,
    ) -> Result<AiResponse> {
        let url = self
            .base
            .join("messages")
            .map_err(|_| Error::Url(self.base.to_string()))?;
        let mut body = self.body(req);
        body["stream"] = json!(true);
        let mut res = send_stream_response("anthropic", on_event, || {
            self.http
                .post(url.clone())
                .header("x-api-key", self.key.expose())
                .header("anthropic-version", ANTHROPIC_VERSION)
                .json(&body)
        })
        .await?;
        if is_json_content_type(res.headers()) {
            let buf = read_body_bytes(&mut res).await?;
            let v: Value = serde_json::from_slice(&buf)?;
            let parsed = parse_anthropic_response(&v)?;
            emit_delta(on_event, &parsed.content);
            return Ok(parsed);
        }

        let mut line_buf = LineBuffer::default();
        let mut state = AnthropicStreamState::default();

        while let Some(chunk) = res.chunk().await? {
            for line in line_buf.push_chunk(&chunk)? {
                state.push_line(&line, on_event)?;
            }
        }
        if let Some(line) = line_buf.finish() {
            state.push_line(&line, on_event)?;
        }
        if state.stop.is_none() {
            return Err(Error::BadResponse("incomplete Anthropic stream".into()));
        }
        Ok(state.finish())
    }
}

#[async_trait]
impl AiProvider for AnthropicProvider {
    async fn complete(&self, req: AiRequest) -> Result<AiResponse> {
        let url = self
            .base
            .join("messages")
            .map_err(|_| Error::Url(self.base.to_string()))?;
        let body = self.body(&req);
        let v = send_with_retry("anthropic", None, || {
            self.http
                .post(url.clone())
                .header("x-api-key", self.key.expose())
                .header("anthropic-version", ANTHROPIC_VERSION)
                .json(&body)
        })
        .await?;
        parse_anthropic_response(&v)
    }

    async fn complete_stream(
        &self,
        req: AiRequest,
        on_delta: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<AiResponse> {
        let Some(delta_tx) = on_delta else {
            return self.complete(req).await;
        };
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let fwd = tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                if let StreamEvent::TextDelta(s) = ev
                    && delta_tx.send(s).is_err()
                {
                    break;
                }
            }
        });
        let res = self.run_stream(&req, Some(&ev_tx)).await;
        drop(ev_tx);
        let _ = fwd.await;
        res
    }

    async fn complete_events(
        &self,
        req: AiRequest,
        on_event: Option<mpsc::UnboundedSender<StreamEvent>>,
    ) -> Result<AiResponse> {
        if on_event.is_some() {
            self.run_stream(&req, on_event.as_ref()).await
        } else {
            self.complete(req).await
        }
    }

    fn name(&self) -> &'static str {
        "anthropic"
    }
}

/// Local Ollama server.
#[derive(Debug)]
pub struct OllamaProvider {
    http: reqwest::Client,
    base: Url,
    model: String,
    next_call_id: AtomicU64,
}

impl OllamaProvider {
    /// Provider for `model` at `base_url` (default `http://localhost:11434/`).
    ///
    /// # Errors
    ///
    /// Fails on a disallowed URL or client setup error.
    pub fn new(model: impl Into<String>, base_url: Option<&str>) -> Result<Self> {
        Self::new_with_timeout(model, base_url, TIMEOUT)
    }

    /// Provider for `model` at `base_url` with a custom HTTP timeout.
    ///
    /// # Errors
    ///
    /// Fails on a disallowed URL or client setup error.
    pub fn new_with_timeout(
        model: impl Into<String>,
        base_url: Option<&str>,
        timeout: Duration,
    ) -> Result<Self> {
        let base = normalized_base(base_url.unwrap_or("http://localhost:11434/"))?;
        Ok(Self {
            http: client(base.scheme() == "https", timeout)?,
            base,
            model: model.into(),
            next_call_id: AtomicU64::new(0),
        })
    }

    /// Request body for `req`.
    #[must_use]
    pub fn body(&self, req: &AiRequest) -> Value {
        let messages: Vec<Value> = req
            .messages
            .iter()
            .map(|m| {
                let mut v = json!({"role": m.role, "content": m.content});
                if !m.tool_calls.is_empty() {
                    v["tool_calls"] = m
                        .tool_calls
                        .iter()
                        .map(|c| json!({"function": {"name": c.name, "arguments": c.arguments}}))
                        .collect();
                }
                v
            })
            .collect();
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "stream": false,
            "options": {"temperature": req.temperature, "num_predict": req.max_tokens},
        });
        if !req.tools.is_empty() {
            body["tools"] = openai_tools(req);
        }
        body
    }

    fn parse_tool_calls(&self, msg: &Value) -> Vec<ToolCall> {
        msg["tool_calls"]
            .as_array()
            .map(|calls| {
                calls
                    .iter()
                    .map(|c| {
                        let id = self.next_call_id.fetch_add(1, Ordering::Relaxed);
                        ToolCall {
                            id: format!("call_{id}"),
                            name: c["function"]["name"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned(),
                            arguments: tool_arguments(&c["function"]["arguments"]),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn parse_response(&self, v: &Value) -> Result<AiResponse> {
        if !v["message"].is_object() || v["done"] == false {
            return Err(Error::BadResponse("incomplete Ollama response".into()));
        }
        let msg = &v["message"];
        let tool_calls = self.parse_tool_calls(msg);
        let stop = match v["done_reason"].as_str() {
            Some("length") => StopReason::Length,
            _ if tool_calls.is_empty() => StopReason::End,
            _ => StopReason::ToolUse,
        };
        Ok(AiResponse {
            content: msg["content"].as_str().unwrap_or_default().to_owned(),
            stop,
            tool_calls,
            usage: parse_ollama_usage(v),
        })
    }

    async fn run_stream(
        &self,
        req: &AiRequest,
        on_event: Option<&mpsc::UnboundedSender<StreamEvent>>,
    ) -> Result<AiResponse> {
        let url = self
            .base
            .join("api/chat")
            .map_err(|_| Error::Url(self.base.to_string()))?;
        let mut body = self.body(req);
        body["stream"] = json!(true);
        let mut res = send_stream_response("ollama", on_event, || {
            self.http.post(url.clone()).json(&body)
        })
        .await?;

        if is_json_content_type(res.headers()) {
            let buf = read_body_bytes(&mut res).await?;
            let parsed = self.parse_response(&serde_json::from_slice(&buf)?)?;
            emit_delta(on_event, &parsed.content);
            return Ok(parsed);
        }

        let mut line_buf = LineBuffer::default();
        let mut content = String::new();
        let mut tool_calls = Vec::new();
        let mut usage: Option<TokenUsage> = None;
        let mut stop: Option<StopReason> = None;
        let mut done = false;

        let mut handle_line = |line: &str| -> Result<bool> {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return Ok(false);
            }
            let v: Value = serde_json::from_str(trimmed)?;
            if let Some(err_msg) = v.get("error").and_then(Value::as_str) {
                return Err(Error::BadResponse(err_msg.to_owned()));
            }
            let msg = &v["message"];
            if let Some(text) = msg["content"].as_str()
                && !text.is_empty()
            {
                content.push_str(text);
                emit_delta(on_event, text);
            }
            tool_calls.extend(self.parse_tool_calls(msg));
            if let Some(u) = parse_ollama_usage(&v) {
                usage = Some(u);
            }
            if v["done"].as_bool() == Some(true) {
                stop = Some(match v["done_reason"].as_str() {
                    Some("length") => StopReason::Length,
                    _ if !tool_calls.is_empty() => StopReason::ToolUse,
                    _ => StopReason::End,
                });
                return Ok(true);
            }
            Ok(false)
        };

        while !done {
            let Some(chunk) = res.chunk().await? else {
                break;
            };
            for line in line_buf.push_chunk(&chunk)? {
                if handle_line(&line)? {
                    done = true;
                    break;
                }
            }
        }
        if !done && let Some(line) = line_buf.finish() {
            let _ = handle_line(&line)?;
        }

        let stop = stop.ok_or_else(|| Error::BadResponse("incomplete Ollama stream".into()))?;
        Ok(AiResponse {
            content,
            tool_calls,
            stop,
            usage,
        })
    }
}

#[async_trait]
impl AiProvider for OllamaProvider {
    async fn complete(&self, req: AiRequest) -> Result<AiResponse> {
        let url = self
            .base
            .join("api/chat")
            .map_err(|_| Error::Url(self.base.to_string()))?;
        let body = self.body(&req);
        let v = send_with_retry("ollama", None, || self.http.post(url.clone()).json(&body)).await?;
        self.parse_response(&v)
    }

    async fn complete_stream(
        &self,
        req: AiRequest,
        on_delta: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<AiResponse> {
        let Some(delta_tx) = on_delta else {
            return self.complete(req).await;
        };
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let fwd = tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                if let StreamEvent::TextDelta(s) = ev
                    && delta_tx.send(s).is_err()
                {
                    break;
                }
            }
        });
        let res = self.run_stream(&req, Some(&ev_tx)).await;
        drop(ev_tx);
        let _ = fwd.await;
        res
    }

    async fn complete_events(
        &self,
        req: AiRequest,
        on_event: Option<mpsc::UnboundedSender<StreamEvent>>,
    ) -> Result<AiResponse> {
        if on_event.is_some() {
            self.run_stream(&req, on_event.as_ref()).await
        } else {
            self.complete(req).await
        }
    }

    fn name(&self) -> &'static str {
        "ollama"
    }
}

/// A provider that replays scripted responses and records requests.
#[derive(Debug, Default)]
pub struct MockProvider {
    replies: Mutex<VecDeque<Result<AiResponse>>>,
    requests: Mutex<Vec<AiRequest>>,
}

impl MockProvider {
    /// A mock that returns `replies` in order, then empty text.
    #[must_use]
    pub fn new(replies: impl IntoIterator<Item = AiResponse>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().map(Ok).collect()),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// A mock that returns scripted `Result<AiResponse>` values (allowing error injection).
    #[must_use]
    pub fn with_results(replies: impl IntoIterator<Item = Result<AiResponse>>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// A text reply.
    #[must_use]
    pub fn text(content: &str) -> AiResponse {
        AiResponse {
            content: content.to_owned(),
            tool_calls: Vec::new(),
            stop: StopReason::End,
            usage: None,
        }
    }

    /// A text reply with token usage.
    #[must_use]
    pub fn text_with_usage(content: &str, input_tokens: u64, output_tokens: u64) -> AiResponse {
        AiResponse {
            content: content.to_owned(),
            tool_calls: Vec::new(),
            stop: StopReason::End,
            usage: Some(TokenUsage {
                input_tokens,
                output_tokens,
            }),
        }
    }

    /// A `run_command` tool call.
    #[must_use]
    pub fn run(id: &str, command: &str) -> AiResponse {
        AiResponse {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: id.to_owned(),
                name: "run_command".to_owned(),
                arguments: json!({"command": command, "reason": "test"}),
            }],
            stop: StopReason::ToolUse,
            usage: None,
        }
    }

    /// Requests received so far.
    #[must_use]
    pub fn requests(&self) -> Vec<AiRequest> {
        self.requests.lock().map(|r| r.clone()).unwrap_or_default()
    }
}

#[async_trait]
impl AiProvider for MockProvider {
    async fn complete(&self, req: AiRequest) -> Result<AiResponse> {
        if let Ok(mut r) = self.requests.lock() {
            r.push(req);
        }
        let next = self.replies.lock().ok().and_then(|mut q| q.pop_front());
        next.unwrap_or_else(|| Ok(Self::text("")))
    }

    fn name(&self) -> &'static str {
        "mock"
    }
}

/// Builds the provider named by `[default].provider`, reading environment
/// variables from the current process environment.
///
/// # Errors
///
/// Fails for unknown providers, missing keys, or bad URLs.
pub fn from_config(cfg: &AiConfig) -> Result<Box<dyn AiProvider>> {
    from_config_with_env(cfg, None, |k| std::env::var(k).ok())
}

/// Builds the provider named by `[default].provider`, optionally overriding
/// the model and resolving environment variables via `env_lookup` (for example,
/// `ShellState` variables in `xsh` before falling back to `std::env::var`).
///
/// # Errors
///
/// Fails for unknown providers, missing keys, or bad URLs.
pub fn from_config_with_env<F>(
    cfg: &AiConfig,
    model_override: Option<&str>,
    mut env_lookup: F,
) -> Result<Box<dyn AiProvider>>
where
    F: FnMut(&str) -> Option<String>,
{
    let name = cfg.default.provider.as_str();
    let p = cfg.provider(name);
    let model = model_override
        .filter(|m| !m.is_empty())
        .map_or_else(|| cfg.model(name), str::to_owned);
    let timeout = Duration::from_secs(cfg.default.timeout_secs.max(1));
    let mut resolve_key = |default_env: &str| {
        match p.api_key.as_ref() {
        Some(spec) => spec.resolve_with_env(name, &mut env_lookup),
        None => env_lookup(default_env)
            .filter(|v| !v.is_empty())
            .map(Secret::new)
            .ok_or_else(|| {
                Error::NoApiKey(format!(
                    "{name}; set `{default_env}`, or configure `[providers.{name}].api_key` in ai.toml or the OS keychain"
                ))
            }),
    }
    };
    Ok(match name {
        "openai" => Box::new(OpenAiProvider::new_with_timeout(
            resolve_key("OPENAI_API_KEY")?,
            model,
            p.base_url.as_deref(),
            timeout,
        )?),
        "anthropic" => Box::new(AnthropicProvider::new_with_timeout(
            resolve_key("ANTHROPIC_API_KEY")?,
            model,
            p.base_url.as_deref(),
            timeout,
        )?),
        "ollama" => Box::new(OllamaProvider::new_with_timeout(
            model,
            p.base_url.as_deref(),
            timeout,
        )?),
        "custom" => {
            if model.is_empty() {
                return Err(Error::CustomProvider("no model is selected"));
            }
            let base = p
                .chat_base()
                .ok_or(Error::CustomProvider("no valid endpoint is set"))?;
            let key = p
                .api_key
                .as_ref()
                .map(|s| s.resolve_with_env(name, &mut env_lookup))
                .transpose()?;
            Box::new(OpenAiProvider::custom_with_timeout(
                key, model, &base, timeout,
            )?)
        }
        other => return Err(Error::UnknownProvider(other.to_owned())),
    })
}

/// Builds a separate provider for `[default].review_model` when configured,
/// using the current process environment.
///
/// # Errors
///
/// Fails if provider construction fails.
pub fn review_provider_from_config(cfg: &AiConfig) -> Result<Option<Box<dyn AiProvider>>> {
    review_provider_from_config_with_env(cfg, |k| std::env::var(k).ok())
}

/// Builds a separate provider for `[default].review_model` when configured,
/// resolving environment variables via `env_lookup`.
///
/// # Errors
///
/// Fails if provider construction fails.
pub fn review_provider_from_config_with_env<F>(
    cfg: &AiConfig,
    env_lookup: F,
) -> Result<Option<Box<dyn AiProvider>>>
where
    F: FnMut(&str) -> Option<String>,
{
    let Some(review_model) = cfg
        .default
        .review_model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    else {
        return Ok(None);
    };
    Ok(Some(from_config_with_env(
        cfg,
        Some(review_model),
        env_lookup,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_require_tls_except_localhost() {
        assert!(validate_url("https://api.openai.com/v1/").is_ok());
        assert!(validate_url("http://localhost:11434/").is_ok());
        assert!(validate_url("http://example.com/").is_err());
        assert!(validate_url("ftp://localhost/").is_err());
    }

    #[test]
    fn base_urls_keep_their_path() -> Result<()> {
        for raw in ["https://proxy.example/v1", "https://proxy.example/v1/"] {
            let p = OpenAiProvider::new(Secret::new("k"), "m", Some(raw))?;
            let url = p
                .base
                .join("chat/completions")
                .map_err(|_| Error::Url(raw.into()))?;
            assert_eq!(url.as_str(), "https://proxy.example/v1/chat/completions");
        }
        let a = AnthropicProvider::new(
            Secret::new("k"),
            "m",
            Some("https://gw.example/anthropic/v1"),
        )?;
        assert_eq!(a.base.as_str(), "https://gw.example/anthropic/v1/");
        let o = OllamaProvider::new("m", Some("http://localhost:11434"))?;
        assert_eq!(o.base.as_str(), "http://localhost:11434/");
        Ok(())
    }

    #[test]
    fn tool_arguments_accept_strings_and_objects() {
        assert_eq!(
            tool_arguments(&json!("{\"command\":\"ls\"}")),
            json!({"command": "ls"})
        );
        assert_eq!(
            tool_arguments(&json!({"command": "ls"})),
            json!({"command": "ls"})
        );
        assert_eq!(tool_arguments(&json!("{not json")), Value::Null);
        assert_eq!(tool_arguments(&Value::Null), Value::Null);
        assert_eq!(tool_arguments(&json!("[1]")), json!([1]));
    }

    #[test]
    fn model_names_accept_every_shape() {
        assert_eq!(
            model_names(&json!({"data": [{"id": "b"}, {"id": "a"}, {"id": "a"}]})),
            ["a", "b"]
        );
        assert_eq!(
            model_names(&json!({"models": [{"name": "x"}, {"model": ""}]})),
            ["x"]
        );
        assert_eq!(model_names(&json!(["m", 3])), ["m"]);
        assert!(model_names(&json!({"error": "no"})).is_empty());
    }

    #[test]
    fn debug_redacts_keys() -> Result<()> {
        let p = OpenAiProvider::new(Secret::new("sk-very-secret"), "m", None)?;
        let a = AnthropicProvider::new(Secret::new("sk-ant-secret"), "m", None)?;
        let dbg = format!("{p:?} {a:?}");
        assert!(!dbg.contains("sk-very") && !dbg.contains("sk-ant"));
        Ok(())
    }

    #[test]
    fn openai_reasoning_models_use_max_completion_tokens() -> Result<()> {
        let req = AiRequest {
            messages: vec![ChatMessage::user("hi")],
            tools: Vec::new(),
            temperature: 0.2,
            max_tokens: 512,
        };
        for model in ["o1", "o3-mini", "o4-mini", "gpt-5", "gpt-5-mini"] {
            let p = OpenAiProvider::new(Secret::new("k"), model, None)?;
            let body = p.body(&req);
            assert_eq!(body["max_completion_tokens"], 512, "{model}");
            assert!(body.get("max_tokens").is_none(), "{model}");
            assert!(body.get("temperature").is_none(), "{model}");
        }
        let p = OpenAiProvider::new(Secret::new("k"), "gpt-4o-mini", None)?;
        let body = p.body(&req);
        assert_eq!(body["max_tokens"], 512);
        assert!(body.get("temperature").is_some());
        Ok(())
    }

    #[test]
    fn anthropic_omits_empty_assistant_messages() -> Result<()> {
        let req = AiRequest {
            messages: vec![
                ChatMessage::user("hi"),
                ChatMessage::assistant("", Vec::new()),
                ChatMessage::user("next"),
            ],
            tools: Vec::new(),
            temperature: 0.2,
            max_tokens: 256,
        };
        let a = AnthropicProvider::new(Secret::new("k"), crate::config::ANTHROPIC_MODEL, None)?;
        let body = a.body(&req);
        let msgs = body["messages"]
            .as_array()
            .ok_or_else(|| Error::BadResponse("missing messages".into()))?;
        assert_eq!(msgs.len(), 2);
        assert!(msgs.iter().all(|m| m["role"] == "user"));
        Ok(())
    }

    #[test]
    fn retry_after_parses_ms_seconds_and_http_date() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("retry-after-ms", "450".parse().expect("header"));
        assert_eq!(retry_after(&h), Some(Duration::from_millis(450)));

        let mut h2 = reqwest::header::HeaderMap::new();
        h2.insert(reqwest::header::RETRY_AFTER, "3".parse().expect("header"));
        assert_eq!(retry_after(&h2), Some(Duration::from_secs(3)));

        let mut h3 = reqwest::header::HeaderMap::new();
        h3.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().expect("header"),
        );
        assert_eq!(retry_after(&h3), Some(Duration::ZERO));

        assert_eq!(
            parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(UNIX_EPOCH + Duration::from_secs(1_445_412_480))
        );
    }

    #[test]
    fn line_buffer_handles_split_utf8_and_crlf() -> Result<()> {
        let mut lb = LineBuffer::default();
        let line = "hello 🚀\r\nworld";
        let bytes = line.as_bytes();
        // Split right inside the 4-byte rocket emoji.
        let part1 = &bytes[..8];
        let part2 = &bytes[8..];
        assert!(lb.push_chunk(part1)?.is_empty());
        assert_eq!(lb.push_chunk(part2)?, vec!["hello 🚀"]);
        assert_eq!(lb.finish(), Some("world".to_owned()));
        Ok(())
    }

    #[test]
    fn from_config_with_env_uses_custom_lookup_and_clear_error() -> Result<()> {
        let cfg = AiConfig::default();
        let err = from_config_with_env(&cfg, None, |_| None).expect_err("missing key");
        assert!(err.to_string().contains("OPENAI_API_KEY"), "{err}");

        let p = from_config_with_env(&cfg, Some("gpt-4.1"), |k| {
            (k == "OPENAI_API_KEY").then(|| "sk-test-1234567890".into())
        })?;
        assert_eq!(p.name(), "openai");
        Ok(())
    }

    async fn spawn_scripted_http(
        responses: Vec<Vec<Vec<u8>>>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            let mut captured = Vec::new();
            for chunks in responses {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&req_buf[..pos]);
                        for line in hdr.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && req_buf.len() >= end + content_len
                    {
                        break;
                    }
                }
                captured.push(String::from_utf8_lossy(&req_buf).into_owned());
                for chunk in chunks {
                    let _ = sock.write_all(&chunk).await;
                    let _ = sock.flush().await;
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                let _ = sock.shutdown().await;
            }
            captured
        });
        (format!("http://{addr}/v1"), handle)
    }

    fn simple_req() -> AiRequest {
        AiRequest {
            messages: vec![ChatMessage::user("hi")],
            tools: Vec::new(),
            temperature: 0.2,
            max_tokens: 128,
        }
    }

    #[tokio::test]
    async fn openai_streams_sse_deltas_tool_calls_and_usage() -> Result<()> {
        let sse1 = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo 🚀\"},\"finish_reason\":null}]}\n",
        );
        let sse2 = concat!(
            "\ndata: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"run_command\",\"arguments\":\"{\\\"comm\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"and\\\":\\\"ls\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7}}\n\n",
            "data: [DONE]\n\n",
        );
        let (base, server) = spawn_scripted_http(vec![vec![
            sse1.as_bytes().to_vec(),
            sse2.as_bytes().to_vec(),
        ]])
        .await;
        let provider = OpenAiProvider::new(Secret::new("k"), "gpt-4o-mini", Some(&base))?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let res = provider.complete_stream(simple_req(), Some(tx)).await?;
        let mut deltas = Vec::new();
        while let Ok(d) = rx.try_recv() {
            deltas.push(d);
        }
        assert_eq!(deltas, vec!["Hel", "lo 🚀"]);
        assert_eq!(res.content, "Hello 🚀");
        assert_eq!(res.stop, StopReason::ToolUse);
        assert_eq!(res.tool_calls.len(), 1);
        assert_eq!(res.tool_calls[0].id, "c1");
        assert_eq!(res.tool_calls[0].name, "run_command");
        assert_eq!(res.tool_calls[0].arguments, json!({"command": "ls"}));
        assert_eq!(
            res.usage,
            Some(TokenUsage {
                input_tokens: 11,
                output_tokens: 7
            })
        );
        let captured = server.await.expect("server");
        assert!(captured[0].contains("\"stream\":true"));
        assert!(captured[0].contains("\"include_usage\":true"));
        Ok(())
    }

    #[tokio::test]
    async fn anthropic_streams_sse_text_tool_use_and_usage() -> Result<()> {
        let sse = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Check \"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"files.\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"run_command\",\"input\":{}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"pwd\\\"}\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":14}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        // Split mid-stream to verify chunk reassembly.
        let bytes = sse.as_bytes();
        let mid = bytes.len() / 2;
        let (base, server) =
            spawn_scripted_http(vec![vec![bytes[..mid].to_vec(), bytes[mid..].to_vec()]]).await;
        let provider = AnthropicProvider::new(Secret::new("k"), "claude-sonnet-4", Some(&base))?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let res = provider.complete_stream(simple_req(), Some(tx)).await?;
        let mut deltas = Vec::new();
        while let Ok(d) = rx.try_recv() {
            deltas.push(d);
        }
        assert_eq!(deltas, vec!["Check ", "files."]);
        assert_eq!(res.content, "Check files.");
        assert_eq!(res.stop, StopReason::ToolUse);
        assert_eq!(res.tool_calls.len(), 1);
        assert_eq!(res.tool_calls[0].id, "tu_1");
        assert_eq!(res.tool_calls[0].arguments, json!({"command": "pwd"}));
        assert_eq!(
            res.usage,
            Some(TokenUsage {
                input_tokens: 25,
                output_tokens: 14
            })
        );
        let captured = server.await.expect("server");
        assert!(captured[0].contains("\"stream\":true"));
        Ok(())
    }

    #[tokio::test]
    async fn ollama_streams_ndjson_and_parses_usage() -> Result<()> {
        let ndjson = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n",
            "{\"message\":{\"role\":\"assistant\",\"content\":\"Hi \"},\"done\":false}\n",
            "{\"message\":{\"role\":\"assistant\",\"content\":\"there\"},\"done\":false}\n",
            "{\"message\":{\"role\":\"assistant\",\"content\":\"\",\"tool_calls\":[{\"function\":{\"name\":\"run_command\",\"arguments\":{\"command\":\"ls\"}}}]},\"done\":true,\"prompt_eval_count\":9,\"eval_count\":4}\n",
        );
        let (base, server) = spawn_scripted_http(vec![vec![ndjson.as_bytes().to_vec()]]).await;
        let ollama_base = base.trim_end_matches("/v1");
        let provider = OllamaProvider::new("llama3.1:8b", Some(ollama_base))?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let res = provider.complete_stream(simple_req(), Some(tx)).await?;
        let mut deltas = Vec::new();
        while let Ok(d) = rx.try_recv() {
            deltas.push(d);
        }
        assert_eq!(deltas, vec!["Hi ", "there"]);
        assert_eq!(res.content, "Hi there");
        assert_eq!(res.stop, StopReason::ToolUse);
        assert_eq!(res.tool_calls.len(), 1);
        assert_eq!(res.tool_calls[0].arguments, json!({"command": "ls"}));
        assert_eq!(
            res.usage,
            Some(TokenUsage {
                input_tokens: 9,
                output_tokens: 4
            })
        );
        let captured = server.await.expect("server");
        assert!(captured[0].contains("\"stream\":true"));
        Ok(())
    }

    #[tokio::test]
    async fn retries_on_429_with_retry_after_ms_and_emits_event() -> Result<()> {
        let rate_limited = concat!(
            "HTTP/1.1 429 Too Many Requests\r\n",
            "retry-after-ms: 10\r\n",
            "Content-Length: 2\r\nConnection: close\r\n\r\n{}",
        );
        let ok = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (base, _server) = spawn_scripted_http(vec![
            vec![rate_limited.as_bytes().to_vec()],
            vec![ok.as_bytes().to_vec()],
        ])
        .await;
        let provider = OpenAiProvider::new(Secret::new("k"), "gpt-4o-mini", Some(&base))?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let res = provider.complete_events(simple_req(), Some(tx)).await?;
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert_eq!(res.content, "ok");
        assert_eq!(
            events,
            vec![
                StreamEvent::Retry {
                    attempt: 1,
                    wait_ms: 10
                },
                StreamEvent::TextDelta("ok".into()),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn retries_on_truncated_json_body_read_error() -> Result<()> {
        let truncated = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 500\r\nConnection: close\r\n\r\n{\"ch";
        let body = r#"{"choices":[{"message":{"content":"recovered"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#;
        let ok = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (base, _server) = spawn_scripted_http(vec![
            vec![truncated.as_bytes().to_vec()],
            vec![ok.into_bytes()],
        ])
        .await;
        let provider = OpenAiProvider::new(Secret::new("k"), "gpt-4o-mini", Some(&base))?;
        let res = provider.complete(simple_req()).await?;
        assert_eq!(res.content, "recovered");
        assert_eq!(
            res.usage,
            Some(TokenUsage {
                input_tokens: 3,
                output_tokens: 2
            })
        );
        Ok(())
    }
}
