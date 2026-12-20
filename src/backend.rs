//! Inference backends.
//!
//! A `Backend` turns a chat request into a completion. The trait keeps the
//! routing layer decoupled and testable (mockable). The local Ollama backend
//! speaks plain HTTP over `std::net` to `localhost` (no TLS needed). The cloud
//! backend requires HTTPS and is gated until a vetted TLS dependency is added
//! (ADR-005); for now it reports `Unsupported` clearly rather than failing
//! silently (US-3).

use crate::cloud::Provider;
use crate::json::{escape_string, parse, JsonValue};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

/// A single chat message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Message {
    pub role: String,
    pub content: String,
    /// The `tool_call_id` field from a `role:"tool"` result message (ADR-182).
    /// Required by OpenAI when forwarding tool-result turns; mapped to
    /// `tool_use_id` in the Anthropic `tool_result` block.
    pub tool_call_id: Option<String>,
    /// The `tool_calls` array from a `role:"assistant"` message that called a
    /// tool (ADR-183). Stored as the raw JSON array string from the incoming
    /// request; forwarded verbatim to OpenAI/Ollama and translated to Anthropic's
    /// `content:[{type:tool_use,...}]` form.
    pub tool_calls_json: Option<String>,
}

/// A normalised chat-completion request.
#[derive(Debug, Clone)]
pub struct CompletionRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub stream: bool,
    /// True when the request carries tool/function-calling fields
    /// (`tools` / `functions` / a non-"none" `tool_choice`). Used as a hard
    /// routing signal — tool use is reliable on the stronger model (IMP-10).
    pub has_tools: bool,
    /// Sampling parameters the client supplied (temperature, max_tokens, …).
    /// Forwarded to the backend so client intent (determinism, length, stop
    /// sequences) is honoured rather than silently dropped — parity with peer
    /// gateways (LiteLLM/OpenRouter/Ollama/LM Studio/vLLM).
    pub sampling: SamplingParams,
}

/// Client-supplied sampling parameters. All optional; absent fields are left to
/// the backend's own defaults. Non-finite numbers are rejected at parse time, so
/// builders may assume every present value serialises to valid JSON.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SamplingParams {
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub max_tokens: Option<u64>,
    pub stop: Vec<String>,
    pub seed: Option<i64>,
    pub presence_penalty: Option<f64>,
    pub frequency_penalty: Option<f64>,
    /// Structured-output request (`response_format`), forwarded so JSON mode /
    /// JSON-schema output works through the proxy. Stored as the raw JSON value.
    pub response_format: Option<JsonValue>,
    /// Tool/function definitions (`tools`), forwarded verbatim so the backend can
    /// emit tool calls (IMP-10 / ADR-177). Stored as the raw JSON array value.
    /// Kept here (alongside `response_format`) so every CompletionRequest carries
    /// it without touching the many request-construction sites; `has_tools` on the
    /// request is the derived routing signal, this is the payload that is forwarded.
    pub tools: Option<JsonValue>,
    /// Tool-selection control (`tool_choice`), forwarded verbatim (ADR-177).
    pub tool_choice: Option<JsonValue>,
}

impl SamplingParams {
    /// True when no parameter is set (so builders can omit the wrapper entirely).
    pub fn is_empty(&self) -> bool {
        self.temperature.is_none()
            && self.top_p.is_none()
            && self.max_tokens.is_none()
            && self.stop.is_empty()
            && self.seed.is_none()
            && self.presence_penalty.is_none()
            && self.frequency_penalty.is_none()
    }

    /// OpenAI-style top-level fields, each prefixed with a comma (empty if none).
    /// Suitable to splice before the closing brace of a request object.
    pub fn openai_fields(&self) -> String {
        let mut out = String::new();
        if let Some(t) = self.temperature {
            out.push_str(&format!(",\"temperature\":{t}"));
        }
        if let Some(p) = self.top_p {
            out.push_str(&format!(",\"top_p\":{p}"));
        }
        if let Some(m) = self.max_tokens {
            out.push_str(&format!(",\"max_tokens\":{m}"));
        }
        if let Some(s) = self.seed {
            out.push_str(&format!(",\"seed\":{s}"));
        }
        if let Some(pp) = self.presence_penalty {
            out.push_str(&format!(",\"presence_penalty\":{pp}"));
        }
        if let Some(fp) = self.frequency_penalty {
            out.push_str(&format!(",\"frequency_penalty\":{fp}"));
        }
        if !self.stop.is_empty() {
            out.push_str(&format!(",\"stop\":{}", json_string_array(&self.stop)));
        }
        if let Some(rf) = &self.response_format {
            out.push_str(&format!(",\"response_format\":{}", rf.to_json_string()));
        }
        // Forward tool definitions and selection verbatim so the backend can make
        // tool calls (ADR-177). The proxy already escalated to the stronger model
        // (IMP-10); dropping the payload here would make tool calls impossible.
        if let Some(tools) = &self.tools {
            out.push_str(&format!(",\"tools\":{}", tools.to_json_string()));
        }
        if let Some(tc) = &self.tool_choice {
            out.push_str(&format!(",\"tool_choice\":{}", tc.to_json_string()));
        }
        out
    }

    /// Ollama puts structured-output control in a top-level `format` field (not
    /// in `options`). Map OpenAI's `response_format` onto it, comma-prefixed
    /// (empty when absent or unrecognized):
    /// `{"type":"json_object"}` → `"json"`; `{"type":"json_schema",...}` → the schema.
    pub fn ollama_format_field(&self) -> String {
        let Some(rf) = &self.response_format else {
            return String::new();
        };
        match rf.get("type").and_then(JsonValue::as_str) {
            Some("json_object") => ",\"format\":\"json\"".to_string(),
            Some("json_schema") => rf
                .get("json_schema")
                .and_then(|j| j.get("schema"))
                .map(|schema| format!(",\"format\":{}", schema.to_json_string()))
                .unwrap_or_default(),
            _ => String::new(),
        }
    }

    /// Ollama top-level `tools` field, comma-prefixed (empty if none). Ollama's
    /// `/api/chat` accepts the same `tools` array shape as OpenAI (ADR-177); it
    /// has no `tool_choice`, so only `tools` is forwarded here.
    pub fn ollama_tools_field(&self) -> String {
        match &self.tools {
            Some(tools) => format!(",\"tools\":{}", tools.to_json_string()),
            None => String::new(),
        }
    }

    /// Ollama `options` object, comma-prefixed (empty if none). Ollama nests
    /// sampling under `options` and calls the length cap `num_predict`.
    pub fn ollama_options(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        let mut parts: Vec<String> = Vec::new();
        if let Some(t) = self.temperature {
            parts.push(format!("\"temperature\":{t}"));
        }
        if let Some(p) = self.top_p {
            parts.push(format!("\"top_p\":{p}"));
        }
        if let Some(m) = self.max_tokens {
            parts.push(format!("\"num_predict\":{m}"));
        }
        if let Some(s) = self.seed {
            parts.push(format!("\"seed\":{s}"));
        }
        if let Some(pp) = self.presence_penalty {
            parts.push(format!("\"presence_penalty\":{pp}"));
        }
        if let Some(fp) = self.frequency_penalty {
            parts.push(format!("\"frequency_penalty\":{fp}"));
        }
        if !self.stop.is_empty() {
            parts.push(format!("\"stop\":{}", json_string_array(&self.stop)));
        }
        format!(",\"options\":{{{}}}", parts.join(","))
    }
}

/// Serialise a string slice as a JSON array of escaped strings.
fn json_string_array(items: &[String]) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|s| format!("\"{}\"", escape_string(s)))
        .collect();
    format!("[{}]", parts.join(","))
}

/// Resolve backend-reported token counts against Pasture's deterministic
/// estimate. `None` means the backend omitted the field; zero is preserved
/// because it is a real reported measurement. The completion fallback uses the
/// tool-call payload when there is no text content, since those arguments are
/// generated output tokens too.
pub(crate) fn usage_or_estimate(
    req: &CompletionRequest,
    content: &str,
    tool_calls: Option<&str>,
    reported_prompt: Option<u64>,
    reported_completion: Option<u64>,
) -> (u64, u64) {
    let output_text = if content.is_empty() {
        tool_calls.unwrap_or(content)
    } else {
        content
    };
    (
        reported_prompt
            .unwrap_or_else(|| crate::routing::estimate_tokens(&req.estimation_text()) as u64),
        reported_completion.unwrap_or_else(|| crate::routing::estimate_tokens(output_text) as u64),
    )
}

impl CompletionRequest {
    /// The concatenated user-visible text, used for routing decisions.
    pub fn routing_text(&self) -> String {
        self.messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Text used for *token-count estimation* — the cost-log fallback (when a
    /// backend sends no usage chunk) and the budget/spike pre-reservation. It
    /// extends `routing_text()` with the serialised `tools`/`tool_choice`
    /// definitions and any assistant `tool_calls` payloads, because those bytes
    /// are really sent to and billed by the backend (ADR-184). `routing_text()`
    /// deliberately excludes them: tool presence already forces escalation via
    /// `has_tools`, and privacy `classify()` must see only user-visible content.
    pub fn estimation_text(&self) -> String {
        let mut text = self.routing_text();
        if let Some(tools) = &self.sampling.tools {
            text.push('\n');
            text.push_str(&tools.to_json_string());
        }
        if let Some(tc) = &self.sampling.tool_choice {
            text.push('\n');
            text.push_str(&tc.to_json_string());
        }
        for m in &self.messages {
            if let Some(tc) = &m.tool_calls_json {
                text.push('\n');
                text.push_str(tc);
            }
        }
        text
    }

    /// Text scanned by the privacy classifier (I3, ADR-187). Extends
    /// `routing_text()` with the model-generated tool-call arguments
    /// (`tool_calls_json`): those are serialised into the outbound request body
    /// and can carry PII derived from the conversation (e.g. a credit-card number
    /// passed to a `charge_card` tool), yet `routing_text()` is content-only and
    /// would miss them — letting a request whose only sensitive value lives in a
    /// tool call escalate to cloud (`has_tools` is a hard signal) and leak it.
    /// Tool *definitions* (`sampling.tools`) are deliberately excluded: they are
    /// developer-authored schema, not conversation PII, and classifying them would
    /// false-positive every request that merely declares a tool whose description
    /// mentions a privacy keyword, forcing it local for no privacy gain.
    /// Text scanned by the prompt-injection guard (IMP-52, ADR-247). Same
    /// surface as `privacy_text()`, and for the same reason ADR-187 gave for
    /// PII: an injection payload can live *solely* in `tool_calls_json`.
    ///
    /// Multi-turn agent conversations round-trip prior `tool_calls` back to the
    /// proxy (ADR-183), so the arguments the model produced last turn arrive as
    /// client-supplied text this turn. That is precisely the indirect-injection
    /// path — content fetched from an untrusted page lands in a tool *result*,
    /// the model reflects it into the next tool *call*, and the payload rides in
    /// the arguments. Scanning `routing_text()` alone (content-only) walks right
    /// past it, which is the documented blind spot of gateways that inspect only
    /// prompts and completions while the exploit lives in the tool calls.
    ///
    /// Tool *definitions* (`sampling.tools`) stay excluded for the same reason as
    /// in `privacy_text()`: developer-authored schema, not attacker-controlled
    /// conversation text.
    pub fn guard_text(&self) -> String {
        self.privacy_text()
    }

    pub fn privacy_text(&self) -> String {
        let mut text = self.routing_text();
        for m in &self.messages {
            if let Some(tc) = &m.tool_calls_json {
                text.push('\n');
                text.push_str(tc);
            }
        }
        text
    }
}

/// A completed response plus token accounting.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompletionResponse {
    pub content: String,
    pub model: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Raw `tool_calls` JSON array from the assistant message, when the model
    /// chose to call a tool instead of (or alongside) emitting text (ADR-177).
    /// `None` for an ordinary text completion. Forwarded verbatim to the client.
    pub tool_calls: Option<String>,
}

/// Embedding vectors for one or more inputs, plus token accounting (IMP-8).
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddingsResponse {
    pub model: String,
    pub vectors: Vec<Vec<f64>>,
    pub prompt_tokens: u64,
}

/// Extract a `Vec<f64>` from a JSON array of numbers. Every item must be a
/// finite number: silently dropping a bad item would shift every following
/// dimension and change the embedding that cache/difficulty similarity uses.
fn json_f64_vec(v: &JsonValue) -> Result<Vec<f64>, BackendError> {
    let arr = v.as_array().ok_or_else(|| {
        BackendError::Protocol("malformed embedding vector: not an array".to_string())
    })?;
    if arr.is_empty() {
        return Err(BackendError::Protocol(
            "malformed embedding vector: empty".to_string(),
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        match item.as_f64() {
            Some(n) if n.is_finite() => out.push(n),
            _ => {
                return Err(BackendError::Protocol(
                    "malformed embedding vector: non-numeric item".to_string(),
                ))
            }
        }
    }
    Ok(out)
}

/// Embeddings responses are positional. The backend must return exactly one
/// vector per input; a short response cannot be zipped back onto the input
/// list without shifting or dropping the caller's items.
fn validate_embedding_vectors(
    vectors: Vec<Vec<f64>>,
    expected_count: usize,
) -> Result<Vec<Vec<f64>>, BackendError> {
    if vectors.is_empty() {
        return Err(BackendError::Protocol("empty embeddings".to_string()));
    }
    if vectors.len() != expected_count {
        return Err(BackendError::Protocol(format!(
            "embedding count mismatch: got {}, expected {expected_count}",
            vectors.len()
        )));
    }
    Ok(vectors)
}

/// Map an OpenAI-compatible chat path to its sibling embeddings path
/// (`…/chat/completions` → `…/embeddings`), defaulting to `/v1/embeddings`.
fn embeddings_path(chat_path: &str) -> String {
    match chat_path.strip_suffix("/chat/completions") {
        Some(base) => format!("{base}/embeddings"),
        None => "/v1/embeddings".to_string(),
    }
}

/// Build an embeddings request body: `{"model":..,"input":[strings]}`.
fn embeddings_body(model: &str, inputs: &[String]) -> String {
    let arr: Vec<String> = inputs
        .iter()
        .map(|s| format!("\"{}\"", escape_string(s)))
        .collect();
    format!(
        "{{\"model\":\"{}\",\"input\":[{}]}}",
        escape_string(model),
        arr.join(",")
    )
}

/// Why a backend could not produce a completion.
#[derive(Debug)]
pub enum BackendError {
    /// Transport/IO failure talking to the backend.
    Transport(String),
    /// The backend returned a malformed or error response.
    Protocol(String),
    /// The backend is not implemented in this build (e.g. cloud needs TLS).
    Unsupported(String),
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackendError::Transport(m) => write!(f, "transport error: {m}"),
            BackendError::Protocol(m) => write!(f, "protocol error: {m}"),
            BackendError::Unsupported(m) => write!(f, "unsupported: {m}"),
        }
    }
}

impl std::error::Error for BackendError {}

/// Whether a backend failure is worth retrying (IMP-9). Transport/IO failures
/// are typically transient (timeouts, connection resets, 5xx); protocol errors
/// and unsupported-build errors are not — retrying them just wastes time.
pub fn is_retryable(err: &BackendError) -> bool {
    matches!(err, BackendError::Transport(_))
}

/// An inference backend.
pub trait Backend: Send + Sync {
    fn name(&self) -> &str;
    fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, BackendError>;

    /// Stream a completion, invoking `on_delta` for each content chunk.
    /// The default implementation calls `complete` and emits the whole answer
    /// as a single chunk, so non-streaming backends still work transparently.
    fn stream_complete(
        &self,
        req: &CompletionRequest,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<CompletionResponse, BackendError> {
        let resp = self.complete(req)?;
        if !resp.content.is_empty() {
            on_delta(&resp.content);
        }
        Ok(resp)
    }

    /// Like `complete`, but also returns a confidence signal when the backend
    /// can provide one: the mean token log-probability of the answer (<= 0;
    /// higher = more confident). Used by the cascade to decide escalation
    /// (arXiv 2605.02241 finds mean log-prob a strong training-free signal).
    /// Default: delegate to `complete` with no signal.
    fn complete_scored(
        &self,
        req: &CompletionRequest,
    ) -> Result<(CompletionResponse, Option<f64>), BackendError> {
        Ok((self.complete(req)?, None))
    }

    /// Produce embeddings for `inputs` (IMP-8). Default: unsupported — backends
    /// that expose an embeddings endpoint override this.
    fn embeddings(&self, _inputs: &[String]) -> Result<EmbeddingsResponse, BackendError> {
        Err(BackendError::Unsupported(
            "embeddings not supported by this backend".to_string(),
        ))
    }
}

/// A parsed line from an Ollama streaming response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OllamaStreamEvent {
    Delta(String),
    Done,
}

/// Parse one NDJSON line from Ollama's streaming `/api/chat` response.
pub fn parse_ollama_stream_line(line: &str) -> Option<OllamaStreamEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let v = parse(trimmed).ok()?;
    if v.get("done").and_then(JsonValue::as_bool).unwrap_or(false) {
        return Some(OllamaStreamEvent::Done);
    }
    let content = v
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str());
    match content {
        Some(c) if !c.is_empty() => Some(OllamaStreamEvent::Delta(c.to_string())),
        _ => None,
    }
}

/// A deterministic in-memory backend for tests.
pub struct MockBackend {
    name: String,
    reply: String,
}

impl MockBackend {
    pub fn new(name: &str, reply: &str) -> Self {
        Self {
            name: name.to_string(),
            reply: reply.to_string(),
        }
    }
}

impl Backend for MockBackend {
    fn name(&self) -> &str {
        &self.name
    }

    fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, BackendError> {
        let prompt_tokens = crate::routing::estimate_tokens(&req.routing_text()) as u64;
        Ok(CompletionResponse {
            content: self.reply.clone(),
            model: req.model.clone(),
            prompt_tokens,
            completion_tokens: crate::routing::estimate_tokens(&self.reply) as u64,
            tool_calls: None,
        })
    }

    fn embeddings(&self, inputs: &[String]) -> Result<EmbeddingsResponse, BackendError> {
        // Deterministic stand-in vectors for tests: [char_count, 0.0] per input.
        let vectors = inputs
            .iter()
            .map(|s| vec![s.chars().count() as f64, 0.0])
            .collect();
        Ok(EmbeddingsResponse {
            model: self.name.clone(),
            vectors,
            prompt_tokens: inputs.len() as u64,
        })
    }
}

/// Local backend that talks to an Ollama server over plain HTTP.
pub struct OllamaBackend {
    host: String,
    port: u16,
    model: String,
    timeout: Duration,
}

impl OllamaBackend {
    pub fn new(host: &str, port: u16, model: &str, timeout: Duration) -> Self {
        Self {
            host: host.to_string(),
            port,
            model: model.to_string(),
            timeout,
        }
    }

    /// Build the Ollama `/api/chat` request body (non-streaming).
    pub fn build_body(req: &CompletionRequest) -> String {
        Self::build_body_inner(req, false, false)
    }

    /// Build the Ollama `/api/chat` request body with streaming enabled.
    pub fn build_body_streaming(req: &CompletionRequest) -> String {
        Self::build_body_inner(req, true, false)
    }

    /// Build the `/api/chat` body asking Ollama to return per-token log
    /// probabilities (ADR-273). Ollama has honoured `"logprobs": true` since
    /// v0.12.11 (2025-11-12, PR #12899); older builds ignore the unknown field and simply
    /// omit `logprobs` from the response, which `parse_mean_logprob` reads as
    /// `None` — the pre-existing text-heuristic fallback. Only `complete_scored`
    /// sends it; plain and streaming bodies are byte-identical to before.
    pub fn build_body_scored(req: &CompletionRequest) -> String {
        Self::build_body_inner(req, false, true)
    }

    fn build_body_inner(req: &CompletionRequest, stream: bool, logprobs: bool) -> String {
        let msgs: Vec<String> = req
            .messages
            .iter()
            .map(|m| {
                if let Some(tc) = &m.tool_calls_json {
                    // role:"assistant" with prior tool calls — same format as OpenAI (ADR-183).
                    format!(
                        "{{\"role\":\"{}\",\"content\":null,\"tool_calls\":{}}}",
                        escape_string(&m.role),
                        tc
                    )
                } else if let Some(tid) = &m.tool_call_id {
                    // Ollama /api/chat accepts tool_call_id for tool-result messages (ADR-182).
                    format!(
                        "{{\"role\":\"{}\",\"tool_call_id\":\"{}\",\"content\":\"{}\"}}",
                        escape_string(&m.role),
                        escape_string(tid),
                        escape_string(&m.content)
                    )
                } else {
                    format!(
                        "{{\"role\":\"{}\",\"content\":\"{}\"}}",
                        escape_string(&m.role),
                        escape_string(&m.content)
                    )
                }
            })
            .collect();
        let logprobs_field = if logprobs { ",\"logprobs\":true" } else { "" };
        format!(
            "{{\"model\":\"{}\",\"stream\":{stream},\"messages\":[{}]{}{}{}{logprobs_field}}}",
            escape_string(&req.model),
            msgs.join(","),
            req.sampling.ollama_format_field(),
            req.sampling.ollama_tools_field(),
            req.sampling.ollama_options()
        )
    }

    /// Mean per-token log probability from an Ollama `/api/chat` response
    /// (ADR-273). Ollama's wire shape (api/types.go `ChatResponse.Logprobs`)
    /// is a top-level array: `"logprobs":[{"token":"Par","logprob":-0.05,
    /// "bytes":[80,97,114],"top_logprobs":[…]},…]`. Returns `None` when the
    /// field is absent (Ollama older than v0.12.11, or a runner that omits it)
    /// or carries no finite values, so callers fall back to the text heuristic
    /// exactly as before. Mirrors `cloud::mean_logprob_from_openai`, which
    /// reads the same signal in OpenAI shape.
    pub fn parse_mean_logprob(body: &str) -> Option<f64> {
        let v = parse(body).ok()?;
        let lps: Vec<f64> = v
            .get("logprobs")
            .and_then(JsonValue::as_array)?
            .iter()
            .filter_map(|t| t.get("logprob").and_then(|x| x.as_f64()))
            .filter(|x| x.is_finite())
            .collect();
        if lps.is_empty() {
            return None;
        }
        Some(lps.iter().sum::<f64>() / lps.len() as f64)
    }

    /// Read Ollama's authoritative token counts from a response or final stream
    /// frame (ADR-255): `prompt_eval_count` / `eval_count`. Returns `None` per
    /// field when absent, so callers fall back to the length estimate.
    ///
    /// Ollama reports what it actually processed. Estimating from the reply text
    /// instead is not merely imprecise — it is wrong by orders of magnitude for a
    /// **thinking model**, whose reasoning trace arrives in `message.thinking`
    /// and never appears in `content`. A response that generated 250 tokens to
    /// answer "42" estimates as 1, so `/v1/stats`, the cost log and the
    /// local-savings figure (IMP-37) all understate the work done ~250x.
    pub fn parse_usage(body: &str) -> (Option<u64>, Option<u64>) {
        let Ok(v) = parse(body) else {
            return (None, None);
        };
        let get = |k: &str| {
            v.get(k).and_then(|n| match n {
                JsonValue::Number(f) if *f >= 0.0 => Some(*f as u64),
                _ => None,
            })
        };
        (get("prompt_eval_count"), get("eval_count"))
    }

    /// Extract the assistant content from an Ollama `/api/chat` response body.
    pub fn parse_response(body: &str) -> Result<String, BackendError> {
        let v = parse(body).map_err(|e| BackendError::Protocol(e.to_string()))?;
        v.get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| BackendError::Protocol("missing message.content".to_string()))
    }
}

impl Backend for OllamaBackend {
    fn name(&self) -> &str {
        "ollama"
    }

    fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, BackendError> {
        let body = Self::build_body(req);
        let response = http_post(&self.host, self.port, "/api/chat", &body, self.timeout)?;
        let content = Self::parse_response(&response)?;
        // ADR-255: prefer Ollama's own counts; estimate only when it omits them.
        let (rp, rc) = Self::parse_usage(&response);
        let prompt_tokens =
            rp.unwrap_or_else(|| crate::routing::estimate_tokens(&req.estimation_text()) as u64);
        let completion_tokens =
            rc.unwrap_or_else(|| crate::routing::estimate_tokens(&content) as u64);
        Ok(CompletionResponse {
            content,
            model: self.model.clone(),
            prompt_tokens,
            completion_tokens,
            tool_calls: None,
        })
    }

    /// ADR-273: ask Ollama for logprobs and return the mean as the confidence
    /// signal. Until this existed, the default backend used the trait default
    /// (`None`), so the cascade fell back to a text heuristic that ADR-272
    /// measured as no better than a constant `false`, and `pasture label`
    /// skipped every answer as unscored — while Ollama had been reporting the
    /// signal since v0.12.11 (2025-11-12). Same shape as `complete`; only the body differs.
    fn complete_scored(
        &self,
        req: &CompletionRequest,
    ) -> Result<(CompletionResponse, Option<f64>), BackendError> {
        let body = Self::build_body_scored(req);
        let response = http_post(&self.host, self.port, "/api/chat", &body, self.timeout)?;
        let content = Self::parse_response(&response)?;
        let (rp, rc) = Self::parse_usage(&response);
        let prompt_tokens =
            rp.unwrap_or_else(|| crate::routing::estimate_tokens(&req.estimation_text()) as u64);
        let completion_tokens =
            rc.unwrap_or_else(|| crate::routing::estimate_tokens(&content) as u64);
        let confidence = Self::parse_mean_logprob(&response);
        Ok((
            CompletionResponse {
                content,
                model: self.model.clone(),
                prompt_tokens,
                completion_tokens,
                tool_calls: None,
            },
            confidence,
        ))
    }

    fn stream_complete(
        &self,
        req: &CompletionRequest,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<CompletionResponse, BackendError> {
        let body = Self::build_body_streaming(req);
        let mut content = String::new();
        let mut reported: (Option<u64>, Option<u64>) = (None, None);
        let mut saw_done = false;
        http_post_streaming(
            &self.host,
            self.port,
            "/api/chat",
            &body,
            self.timeout,
            &mut |line| {
                match parse_ollama_stream_line(line) {
                    Some(OllamaStreamEvent::Delta(d)) => {
                        content.push_str(&d);
                        on_delta(&d);
                    }
                    Some(OllamaStreamEvent::Done) => saw_done = true,
                    None => {}
                }
                // ADR-255: the final frame (done:true) carries the real counts.
                let (p, c) = Self::parse_usage(line);
                if p.is_some() || c.is_some() {
                    reported = (p.or(reported.0), c.or(reported.1));
                }
            },
        )?;
        if content.is_empty() {
            return Err(BackendError::Protocol("empty stream".to_string()));
        }
        if !saw_done {
            return Err(BackendError::Protocol(
                "stream ended before completion".to_string(),
            ));
        }
        let prompt_tokens = reported
            .0
            .unwrap_or_else(|| crate::routing::estimate_tokens(&req.estimation_text()) as u64);
        let completion_tokens = reported
            .1
            .unwrap_or_else(|| crate::routing::estimate_tokens(&content) as u64);
        Ok(CompletionResponse {
            content,
            model: self.model.clone(),
            prompt_tokens,
            completion_tokens,
            tool_calls: None,
        })
    }

    fn embeddings(&self, inputs: &[String]) -> Result<EmbeddingsResponse, BackendError> {
        // Ollama `/api/embed`: {"model","input":[..]} -> {"embeddings":[[..]]}.
        let body = embeddings_body(&self.model, inputs);
        let resp = http_post(&self.host, self.port, "/api/embed", &body, self.timeout)?;
        let v = parse(&resp).map_err(|e| BackendError::Protocol(e.to_string()))?;
        let raw_vectors = v
            .get("embeddings")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| BackendError::Protocol("missing embeddings".to_string()))?;
        let mut vectors = Vec::with_capacity(raw_vectors.len());
        for item in raw_vectors {
            vectors.push(json_f64_vec(item)?);
        }
        let vectors = validate_embedding_vectors(vectors, inputs.len())?;
        let prompt_tokens = inputs
            .iter()
            .map(|s| crate::routing::estimate_tokens(s) as u64)
            .sum();
        Ok(EmbeddingsResponse {
            model: self.model.clone(),
            vectors,
            prompt_tokens,
        })
    }
}

/// Cloud backend placeholder. Real HTTPS support requires a vetted TLS
/// dependency (ADR-005); until then it fails loudly instead of silently.
pub struct CloudBackend {
    provider: String,
}

impl CloudBackend {
    pub fn new(provider: &str) -> Self {
        Self {
            provider: provider.to_string(),
        }
    }
}

impl Backend for CloudBackend {
    fn name(&self) -> &str {
        "cloud"
    }

    fn complete(&self, _req: &CompletionRequest) -> Result<CompletionResponse, BackendError> {
        Err(BackendError::Unsupported(format!(
            "cloud provider '{}' needs HTTPS/TLS, planned for the next iteration (ADR-005)",
            self.provider
        )))
    }
}

/// Minimal blocking HTTP/1.1 POST over a raw TCP socket (plain HTTP only).
/// A generic OpenAI-compatible local backend: LM Studio, llama.cpp server,
/// vLLM, LocalAI, etc. Plain HTTP (localhost), reusing the OpenAI request and
/// response shaping. The configured model id is always sent (some servers,
/// e.g. LM Studio, reject a mismatched model name).
pub struct OpenAiCompatBackend {
    host: String,
    port: u16,
    path: String,
    model: String,
    timeout: Duration,
}

impl OpenAiCompatBackend {
    pub fn new(host: &str, port: u16, path: &str, model: &str, timeout: Duration) -> Self {
        Self {
            host: host.to_string(),
            port,
            path: path.to_string(),
            model: model.to_string(),
            timeout,
        }
    }
}

impl Backend for OpenAiCompatBackend {
    fn name(&self) -> &str {
        "local"
    }

    fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, BackendError> {
        let mut shaped = req.clone();
        shaped.model = self.model.clone();
        let body = Provider::OpenAI.build_body(&shaped);
        let resp_body = http_post(&self.host, self.port, &self.path, &body, self.timeout)?;
        let (content, tool_calls, reported_prompt, reported_completion) =
            Provider::OpenAI.parse_response_usage(&resp_body)?;
        let (prompt_tokens, completion_tokens) = usage_or_estimate(
            req,
            &content,
            tool_calls.as_deref(),
            reported_prompt,
            reported_completion,
        );
        Ok(CompletionResponse {
            content,
            model: self.model.clone(),
            prompt_tokens,
            completion_tokens,
            tool_calls,
        })
    }

    fn complete_scored(
        &self,
        req: &CompletionRequest,
    ) -> Result<(CompletionResponse, Option<f64>), BackendError> {
        let mut shaped = req.clone();
        shaped.model = self.model.clone();
        let body = Provider::OpenAI.build_body_logprobs(&shaped);
        let resp_body = http_post(&self.host, self.port, &self.path, &body, self.timeout)?;
        let (content, tool_calls, reported_prompt, reported_completion) =
            Provider::OpenAI.parse_response_usage(&resp_body)?;
        let (prompt_tokens, completion_tokens) = usage_or_estimate(
            req,
            &content,
            tool_calls.as_deref(),
            reported_prompt,
            reported_completion,
        );
        let confidence = crate::cloud::mean_logprob_from_openai(&resp_body);
        Ok((
            CompletionResponse {
                content,
                model: self.model.clone(),
                prompt_tokens,
                completion_tokens,
                tool_calls,
            },
            confidence,
        ))
    }

    fn stream_complete(
        &self,
        req: &CompletionRequest,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<CompletionResponse, BackendError> {
        let mut shaped = req.clone();
        shaped.model = self.model.clone();
        // build_body_stream now includes stream_options.include_usage so
        // backends that support it send a final usage chunk (ADR-173).
        let body = Provider::OpenAI.build_body_stream(&shaped);
        let mut content = String::new();
        let mut stream_usage: Option<(u64, u64)> = None;
        let mut tool_acc = crate::cloud::ToolCallAccumulator::default();
        let mut saw_done = false;
        http_post_streaming(
            &self.host,
            self.port,
            &self.path,
            &body,
            self.timeout,
            &mut |line| {
                match crate::cloud::parse_openai_stream_line(line) {
                    Some(crate::cloud::OpenAiStreamEvent::Delta(d)) => {
                        content.push_str(&d);
                        on_delta(&d);
                    }
                    Some(crate::cloud::OpenAiStreamEvent::Done) => saw_done = true,
                    Some(crate::cloud::OpenAiStreamEvent::Usage(p, c)) => {
                        stream_usage = Some((p, c));
                    }
                    Some(crate::cloud::OpenAiStreamEvent::ToolCallDelta(frag)) => {
                        tool_acc.push(&frag); // accumulate streamed tool_calls (ADR-178)
                    }
                    None => {}
                }
            },
        )?;
        let tool_calls = tool_acc.finish();
        // A pure tool-call stream has empty content but a tool_calls array (ADR-178).
        if content.is_empty() && tool_calls.is_none() {
            return Err(BackendError::Protocol("empty stream".to_string()));
        }
        if !saw_done {
            return Err(BackendError::Protocol(
                "stream ended before completion".to_string(),
            ));
        }
        // Use actual usage from the stream; fall back to estimate only if the
        // backend did not send a usage chunk (ADR-173).
        let (prompt_tokens, completion_tokens) = stream_usage.unwrap_or_else(|| {
            (
                crate::routing::estimate_tokens(&req.estimation_text()) as u64,
                crate::routing::estimate_tokens(&content) as u64,
            )
        });
        Ok(CompletionResponse {
            content,
            model: self.model.clone(),
            prompt_tokens,
            completion_tokens,
            tool_calls,
        })
    }

    fn embeddings(&self, inputs: &[String]) -> Result<EmbeddingsResponse, BackendError> {
        // OpenAI-compatible `/v1/embeddings`: {"data":[{"embedding":[..]},..]}.
        let path = embeddings_path(&self.path);
        let body = embeddings_body(&self.model, inputs);
        let resp = http_post(&self.host, self.port, &path, &body, self.timeout)?;
        let v = parse(&resp).map_err(|e| BackendError::Protocol(e.to_string()))?;
        if let Some(err) = v.get("error") {
            let msg = err
                .get("message")
                .and_then(|m| m.as_str())
                .or_else(|| err.as_str())
                .unwrap_or("unknown error");
            return Err(BackendError::Protocol(format!("server error: {msg}")));
        }
        let data = v
            .get("data")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| BackendError::Protocol("missing data[]".to_string()))?;
        let mut vectors = Vec::with_capacity(data.len());
        for entry in data {
            let embedding = entry
                .get("embedding")
                .ok_or_else(|| BackendError::Protocol("missing embedding in data[]".to_string()))?;
            vectors.push(json_f64_vec(embedding)?);
        }
        let vectors = validate_embedding_vectors(vectors, inputs.len())?;
        let prompt_tokens = inputs
            .iter()
            .map(|s| crate::routing::estimate_tokens(s) as u64)
            .sum();
        Ok(EmbeddingsResponse {
            model: self.model.clone(),
            vectors,
            prompt_tokens,
        })
    }
}

/// Connect with read/write timeouts and send a JSON POST, returning the
/// stream positioned to read the response. Shared by the buffered and
/// streaming HTTP paths so the request wire format has one source of truth.
fn send_json_post(
    host: &str,
    port: u16,
    path: &str,
    body: &str,
    timeout: Duration,
) -> Result<TcpStream, BackendError> {
    let addr = format!("{host}:{port}");
    let mut stream = TcpStream::connect(&addr).map_err(|e| {
        // Log the full address for the operator; omit it from the client-
        // facing message to avoid leaking internal network topology (ADR-157).
        eprintln!("pasture: local backend connect {addr}: {e}");
        BackendError::Transport(format!("local backend unreachable ({e})"))
    })?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| BackendError::Transport(e.to_string()))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| BackendError::Transport(e.to_string()))?;
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| BackendError::Transport(e.to_string()))?;
    Ok(stream)
}

const MAX_LOCAL_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum total bytes read from a streaming local-backend response, headers
/// included. Same value as `MAX_LOCAL_RESPONSE_BYTES`, the buffered local
/// response cap.
const MAX_LOCAL_STREAM_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

fn read_capped<R: Read>(reader: R, limit: usize) -> Result<Vec<u8>, BackendError> {
    let mut limited = reader.take((limit + 1) as u64);
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|e| BackendError::Transport(e.to_string()))?;
    if out.len() > limit {
        return Err(BackendError::Protocol(format!(
            "local backend response exceeds the {limit}-byte read cap"
        )));
    }
    Ok(out)
}

fn http_post(
    host: &str,
    port: u16,
    path: &str,
    body: &str,
    timeout: Duration,
) -> Result<String, BackendError> {
    let stream = send_json_post(host, port, path, body, timeout)?;
    let raw = read_capped(stream, MAX_LOCAL_RESPONSE_BYTES)?;
    let body = parse_local_response_body(&raw)?;
    String::from_utf8(body).map_err(|_| {
        BackendError::Protocol("local backend response body is not valid UTF-8".to_string())
    })
}

/// Parse the body of a buffered local-backend HTTP response according to its
/// framing headers. The request asks for `Connection: close`; even so, a
/// response framed by Content-Length or chunked transfer encoding must end
/// exactly where that framing says it ends. Treating every byte through EOF as
/// body both rejects valid chunked responses and accepts truncated or overlong
/// Content-Length responses.
fn parse_local_response_body(raw: &[u8]) -> Result<Vec<u8>, BackendError> {
    let mut message = raw;
    loop {
        let split = find_subslice(message, b"\r\n\r\n")
            .ok_or_else(|| BackendError::Protocol("no HTTP body separator found".to_string()))?;
        let head = String::from_utf8_lossy(&message[..split]);
        let mut lines = head.split("\r\n");
        let status_line = lines.next().unwrap_or("");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| BackendError::Protocol("bad HTTP status line".to_string()))?;
        let mut headers = Vec::new();
        for line in lines {
            let (name, value) = line.split_once(':').ok_or_else(|| {
                BackendError::Protocol("malformed HTTP response header line".to_string())
            })?;
            let name = name.trim();
            if name.is_empty() {
                return Err(BackendError::Protocol(
                    "malformed HTTP response header line".to_string(),
                ));
            }
            headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
        }
        let body = &message[split + 4..];
        // Interim responses are header-only; the final response follows them.
        if (100..200).contains(&status) {
            message = body;
            continue;
        }
        return framed_response_body(&headers, body);
    }
}

fn framed_response_body(
    headers: &[(String, String)],
    body: &[u8],
) -> Result<Vec<u8>, BackendError> {
    let has_transfer_encoding = headers.iter().any(|(k, _)| k == "transfer-encoding");
    let transfer_codings: Vec<String> = headers
        .iter()
        .filter(|(k, _)| k == "transfer-encoding")
        .flat_map(|(_, v)| v.split(','))
        .map(|coding| coding.trim().to_ascii_lowercase())
        .filter(|coding| !coding.is_empty())
        .collect();
    if has_transfer_encoding && transfer_codings.is_empty() {
        return Err(BackendError::Protocol(
            "malformed upstream response Transfer-Encoding".to_string(),
        ));
    }

    let mut content_lengths = Vec::new();
    for (_, value) in headers.iter().filter(|(k, _)| k == "content-length") {
        for part in value.split(',') {
            let part = part.trim();
            if part.is_empty() {
                return Err(BackendError::Protocol(
                    "malformed upstream response Content-Length".to_string(),
                ));
            }
            content_lengths.push(part.parse::<usize>().map_err(|_| {
                BackendError::Protocol("malformed upstream response Content-Length".to_string())
            })?);
        }
    }
    let content_length = content_lengths.first().copied();
    if content_lengths.iter().any(|n| Some(*n) != content_length) {
        return Err(BackendError::Protocol(
            "conflicting upstream response Content-Length headers".to_string(),
        ));
    }

    if !transfer_codings.is_empty() {
        if content_length.is_some() {
            return Err(BackendError::Protocol(
                "upstream response uses both Transfer-Encoding and Content-Length".to_string(),
            ));
        }
        if transfer_codings.len() != 1 || transfer_codings[0] != "chunked" {
            return Err(BackendError::Protocol(
                "unsupported upstream response Transfer-Encoding".to_string(),
            ));
        }
        return decode_chunked_response_body(body);
    }

    if let Some(declared) = content_length {
        if body.len() != declared {
            return Err(BackendError::Protocol(format!(
                "upstream response Content-Length mismatch: declared {declared} bytes, got {}",
                body.len()
            )));
        }
    }
    Ok(body.to_vec())
}

/// Decode a chunked upstream response body, requiring the terminal zero chunk
/// and its final CRLF. EOF anywhere inside the frame is a protocol error rather
/// than a close-delimited completion.
fn decode_chunked_response_body(body: &[u8]) -> Result<Vec<u8>, BackendError> {
    let mut out = Vec::new();
    let mut rest = body;
    loop {
        let eol = find_subslice(rest, b"\r\n").ok_or_else(|| {
            BackendError::Protocol("chunked response missing chunk size line".to_string())
        })?;
        let size_line = std::str::from_utf8(&rest[..eol]).map_err(|_| {
            BackendError::Protocol("chunked response has malformed chunk size".to_string())
        })?;
        let size_text = size_line.split(';').next().unwrap_or("").trim();
        if size_text.is_empty() {
            return Err(BackendError::Protocol(
                "chunked response has malformed chunk size".to_string(),
            ));
        }
        let size = usize::from_str_radix(size_text, 16).map_err(|_| {
            BackendError::Protocol("chunked response has malformed chunk size".to_string())
        })?;
        rest = &rest[eol + 2..];
        if size == 0 {
            // Consume optional trailer fields line by line until the empty
            // line that terminates the chunked body.
            loop {
                if rest.len() < 2 {
                    return Err(BackendError::Protocol(
                        "chunked response missing terminal CRLF".to_string(),
                    ));
                }
                if rest.starts_with(b"\r\n") {
                    rest = &rest[2..];
                    break;
                }
                let trailer_eol = find_subslice(rest, b"\r\n").ok_or_else(|| {
                    BackendError::Protocol("chunked response missing terminal CRLF".to_string())
                })?;
                rest = &rest[trailer_eol + 2..];
            }
            if !rest.is_empty() {
                return Err(BackendError::Protocol(
                    "chunked response has trailing bytes after terminal chunk".to_string(),
                ));
            }
            return Ok(out);
        }
        let needed = size.checked_add(2).ok_or_else(|| {
            BackendError::Protocol("chunked response chunk size overflow".to_string())
        })?;
        if rest.len() < needed {
            return Err(BackendError::Protocol(format!(
                "chunked response truncated: declared {size} bytes, got {}",
                rest.len()
            )));
        }
        out.extend_from_slice(&rest[..size]);
        if &rest[size..size + 2] != b"\r\n" {
            return Err(BackendError::Protocol(
                "chunked response chunk missing trailing CRLF".to_string(),
            ));
        }
        rest = &rest[size + 2..];
    }
}

/// Minimal streaming HTTP POST: invokes `on_line` for each `\n`-terminated body
/// line as it arrives (plain HTTP, localhost). Used for Ollama NDJSON streams.
fn http_post_streaming(
    host: &str,
    port: u16,
    path: &str,
    body: &str,
    timeout: Duration,
    on_line: &mut dyn FnMut(&str),
) -> Result<(), BackendError> {
    let stream = send_json_post(host, port, path, body, timeout)?;
    read_streaming_response(stream, on_line)
}

/// Read a streaming response from an already-open connection. Split from
/// `http_post_streaming` so the non-2xx snippet path is testable without a socket.
fn read_streaming_response<R: Read>(
    mut stream: R,
    on_line: &mut dyn FnMut(&str),
) -> Result<(), BackendError> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_done = false;
    let mut total_bytes_read = 0usize;

    loop {
        let n = stream
            .read(&mut chunk)
            .map_err(|e| BackendError::Transport(e.to_string()))?;
        if n == 0 {
            break;
        }
        total_bytes_read += n;
        if total_bytes_read > MAX_LOCAL_STREAM_RESPONSE_BYTES {
            return Err(BackendError::Protocol(format!(
                "streamed response exceeds the {MAX_LOCAL_STREAM_RESPONSE_BYTES}-byte read cap"
            )));
        }
        buf.extend_from_slice(&chunk[..n]);
        let mut should_emit_lines = chunk[..n].contains(&b'\n');

        if !header_done {
            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                // Parse and validate the HTTP status code (ADR-174):
                // without this check a non-2xx response silently becomes
                // Protocol("empty stream") — the wrong error for a 4xx/5xx.
                let header_text = String::from_utf8_lossy(&buf[..pos]);
                let status: u16 = header_text
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                if !(200..300).contains(&status) {
                    let body_bytes = buf[pos + 4..].to_vec();
                    let mut rest = body_bytes;
                    rest.truncate(crate::cloud::MAX_ERROR_SNIPPET_READ_BYTES);
                    let remaining =
                        (crate::cloud::MAX_ERROR_SNIPPET_READ_BYTES - rest.len()) as u64;
                    let _ = (&mut stream).take(remaining).read_to_end(&mut rest);
                    let snippet: String =
                        String::from_utf8_lossy(&rest).chars().take(200).collect();
                    return Err(crate::cloud::http_status_error(
                        status,
                        format!("HTTP {status}: {snippet}"),
                    ));
                }
                // Drop headers; keep only the body bytes onward.
                buf.drain(..pos + 4);
                header_done = true;
                should_emit_lines = true;
            } else {
                if buf.len() > 65_536 {
                    return Err(BackendError::Protocol("oversized response headers".into()));
                }
                continue;
            }
        }
        if should_emit_lines {
            emit_lines(&mut buf, on_line)?;
        }
    }
    // Flush any trailing partial line (no newline at stream end).
    if header_done && !buf.is_empty() {
        let text = std::str::from_utf8(&buf)
            .map_err(|_| BackendError::Protocol("stream line is not valid UTF-8".to_string()))?;
        on_line(text);
    }
    Ok(())
}

/// Emit and remove every complete `\n`-terminated line from `buf`.
fn emit_lines(buf: &mut Vec<u8>, on_line: &mut dyn FnMut(&str)) -> Result<(), BackendError> {
    while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
        let line: Vec<u8> = buf.drain(..=nl).collect();
        let text = std::str::from_utf8(&line)
            .map_err(|_| BackendError::Protocol("stream line is not valid UTF-8".to_string()))?;
        on_line(text.trim_end_matches(['\r', '\n']));
    }
    Ok(())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {

    #[test]
    fn test_ollama_parse_usage_reads_reported_counts() {
        // ADR-255: Ollama reports what it actually processed.
        let body = r#"{"message":{"role":"assistant","content":"42"},"done":true,
                       "prompt_eval_count":10,"eval_count":250}"#;
        assert_eq!(OllamaBackend::parse_usage(body), (Some(10), Some(250)));
        // Absent fields fall back to None so the caller estimates.
        let bare = r#"{"message":{"role":"assistant","content":"42"},"done":true}"#;
        assert_eq!(OllamaBackend::parse_usage(bare), (None, None));
        // Malformed / negative values are ignored rather than trusted.
        let bad = r#"{"prompt_eval_count":"ten","eval_count":-5}"#;
        assert_eq!(OllamaBackend::parse_usage(bad), (None, None));
        assert_eq!(OllamaBackend::parse_usage("not json"), (None, None));
    }

    #[test]
    fn test_thinking_model_usage_is_not_estimated_from_content() {
        // A thinking model puts its reasoning in message.thinking, so `content`
        // is just the short answer. Estimating from content counted 1 token for
        // a response that really generated 250 — a ~250x undercount that flowed
        // into /v1/stats, the cost log and the local-savings figure (IMP-37).
        let body = r#"{"message":{"role":"assistant",
            "thinking":"Let me work through this carefully.","content":"42"},
            "done":true,"prompt_eval_count":10,"eval_count":250}"#;
        // Content parsing is unaffected: the reasoning trace is correctly excluded.
        assert_eq!(OllamaBackend::parse_response(body).unwrap(), "42");
        let (p, c) = OllamaBackend::parse_usage(body);
        assert_eq!(c, Some(250), "must use the reported count, not estimate 1");
        assert_eq!(p, Some(10));
        assert!(
            crate::routing::estimate_tokens("42") < 5,
            "estimate really is tiny"
        );
    }
    use super::*;

    fn req() -> CompletionRequest {
        CompletionRequest {
            model: "test".to_string(),
            messages: vec![
                Message {
                    role: "system".to_string(),
                    content: "be brief".to_string(),
                    ..Default::default()
                },
                Message {
                    role: "user".to_string(),
                    content: "hello".to_string(),
                    ..Default::default()
                },
            ],
            stream: false,
            has_tools: false,
            sampling: Default::default(),
        }
    }

    #[test]
    fn test_routing_text_joins_messages() {
        assert_eq!(req().routing_text(), "be brief\nhello");
    }

    #[test]
    fn test_estimation_text_includes_tools_and_tool_calls() {
        // A plain request: estimation_text == routing_text (no tool payload).
        assert_eq!(req().estimation_text(), req().routing_text());

        // With a tools definition and an assistant tool_calls payload, the
        // estimation text must carry those billed bytes (ADR-184) while
        // routing_text stays user-content-only.
        let mut r = req();
        let tools = crate::json::parse(
            r#"[{"type":"function","function":{"name":"get_weather","description":"Get the weather for a city","parameters":{"type":"object","properties":{"city":{"type":"string"}}}}}]"#,
        )
        .unwrap();
        r.sampling.tools = Some(tools);
        r.messages.push(Message {
            role: "assistant".to_string(),
            content: String::new(),
            tool_calls_json: Some(
                r#"[{"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"Paris\"}"}}]"#
                    .to_string(),
            ),
            ..Default::default()
        });

        let routing = r.routing_text();
        let estimation = r.estimation_text();
        assert!(estimation.len() > routing.len());
        assert!(estimation.contains("get_weather"));
        assert!(estimation.contains("city"));
        // routing_text must NOT carry the tool definition (privacy/decision text).
        assert!(!routing.contains("description"));
        // The estimate over estimation_text exceeds the estimate over routing_text.
        assert!(
            crate::routing::estimate_tokens(&estimation)
                > crate::routing::estimate_tokens(&routing)
        );
    }

    #[test]
    fn test_privacy_text_includes_tool_calls_but_not_tool_definitions() {
        // A plain request: privacy_text == routing_text (no tool payload).
        assert_eq!(req().privacy_text(), req().routing_text());

        // tool_calls arguments (model-generated, may carry PII) must appear so
        // classify() can see them (ADR-187); tool *definitions* must not, to avoid
        // false-positive sensitivity on developer-authored schema.
        let mut r = req();
        r.sampling.tools = Some(
            crate::json::parse(
                r#"[{"type":"function","function":{"name":"charge","description":"SECRETSCHEMA"}}]"#,
            )
            .unwrap(),
        );
        r.messages.push(Message {
            role: "assistant".to_string(),
            content: String::new(),
            tool_calls_json: Some(
                r#"[{"id":"c1","function":{"name":"charge","arguments":"{\"card\":\"4111111111111111\"}"}}]"#
                    .to_string(),
            ),
            ..Default::default()
        });
        let privacy = r.privacy_text();
        assert!(
            privacy.contains("4111111111111111"),
            "tool-call args must be scanned"
        );
        assert!(
            !privacy.contains("SECRETSCHEMA"),
            "tool definitions must be excluded"
        );
        // The credit card is now visible to the classifier.
        assert!(crate::privacy::classify(&privacy).is_sensitive());
        assert!(!crate::privacy::classify(&r.routing_text()).is_sensitive());
    }

    #[test]
    fn test_mock_backend_returns_reply_and_tokens() {
        let b = MockBackend::new("mock", "hi there");
        let r = b.complete(&req()).unwrap();
        assert_eq!(r.content, "hi there");
        assert_eq!(r.model, "test");
        assert!(r.prompt_tokens > 0);
        assert!(r.completion_tokens > 0);
    }

    #[test]
    fn test_ollama_build_body_contains_model_and_messages() {
        let body = OllamaBackend::build_body(&req());
        assert!(body.contains("\"model\":\"test\""));
        assert!(body.contains("\"stream\":false"));
        assert!(body.contains("\"role\":\"user\""));
        assert!(body.contains("\"content\":\"hello\""));
    }

    #[test]
    fn test_ollama_build_body_escapes_content() {
        let mut r = req();
        r.messages[1].content = "quote \" and \\ slash".to_string();
        let body = OllamaBackend::build_body(&r);
        assert!(body.contains("quote \\\" and \\\\ slash"));
    }

    #[test]
    fn test_ollama_build_body_scored_sets_logprobs_flag() {
        // ADR-273: only the scored body asks for logprobs.
        let scored = OllamaBackend::build_body_scored(&req());
        assert!(scored.ends_with(",\"logprobs\":true}"), "{scored}");
        assert!(crate::json::parse(&scored).is_ok(), "must stay valid JSON");
    }

    #[test]
    fn test_ollama_build_body_unchanged_without_scoring() {
        // Plain and streaming requests must be byte-identical to before: the
        // flag is harmless on old Ollama, but there is no reason to send it on
        // every request, and a diff here would mean a silent wire change.
        assert!(!OllamaBackend::build_body(&req()).contains("logprobs"));
        assert!(!OllamaBackend::build_body_streaming(&req()).contains("logprobs"));
    }

    #[test]
    fn test_ollama_parse_mean_logprob_wire_shape() {
        // The exact shape from ollama/api/types.go (ChatResponse.Logprobs:
        // []Logprob, Logprob embeds TokenLogprob{token, logprob, bytes} and
        // adds top_logprobs). Pinned verbatim because real Ollama cannot run
        // in this sandbox; the first live run is the integration test.
        let body = r#"{"model":"llama3.2","message":{"role":"assistant","content":"Paris"},
            "logprobs":[
              {"token":"Par","logprob":-0.1,"bytes":[80,97,114],"top_logprobs":[{"token":"Par","logprob":-0.1,"bytes":[80,97,114]}]},
              {"token":"is","logprob":-0.3,"bytes":[105,115],"top_logprobs":[]}
            ],
            "done":true,"prompt_eval_count":7,"eval_count":2}"#;
        let m = OllamaBackend::parse_mean_logprob(body).unwrap();
        assert!((m - (-0.2)).abs() < 1e-9, "mean of -0.1 and -0.3, got {m}");
    }

    #[test]
    fn test_ollama_parse_mean_logprob_absent_is_none() {
        // Ollama older than v0.12.11 ignores the request flag and omits the
        // field entirely; that must read as "no signal", not as an error.
        let body = r#"{"message":{"role":"assistant","content":"Paris"},"done":true}"#;
        assert_eq!(OllamaBackend::parse_mean_logprob(body), None);
        let empty = r#"{"message":{"role":"assistant","content":"x"},"logprobs":[],"done":true}"#;
        assert_eq!(OllamaBackend::parse_mean_logprob(empty), None);
    }

    #[test]
    fn test_ollama_parse_mean_logprob_ignores_non_finite() {
        // A NaN/inf token would poison the mean and make the cascade compare
        // garbage against its threshold; skip such tokens, and treat an
        // all-garbage array as no signal.
        let body = r#"{"message":{"content":"x"},"logprobs":[{"logprob":-0.5},{"logprob":null},{"token":"?"}],"done":true}"#;
        let m = OllamaBackend::parse_mean_logprob(body).unwrap();
        assert!((m + 0.5).abs() < 1e-9);
        let none = r#"{"message":{"content":"x"},"logprobs":[{"logprob":null}],"done":true}"#;
        assert_eq!(OllamaBackend::parse_mean_logprob(none), None);
    }

    #[test]
    fn test_ollama_parse_response_extracts_content() {
        let body = r#"{"model":"x","message":{"role":"assistant","content":"answer"}}"#;
        assert_eq!(OllamaBackend::parse_response(body).unwrap(), "answer");
    }

    #[test]
    fn test_ollama_parse_response_missing_content_errors() {
        let body = r#"{"model":"x"}"#;
        assert!(OllamaBackend::parse_response(body).is_err());
    }

    #[test]
    fn test_cloud_backend_reports_unsupported() {
        let b = CloudBackend::new("openai");
        match b.complete(&req()) {
            Err(BackendError::Unsupported(_)) => {}
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_local_response_body_after_headers() {
        let resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}";
        assert_eq!(parse_local_response_body(resp).unwrap(), b"{\"ok\":true}");
    }

    #[test]
    fn test_parse_local_response_body_errors_when_no_break() {
        assert!(parse_local_response_body(b"HTTP/1.1 200 OK").is_err());
    }

    #[test]
    fn test_parse_ollama_stream_delta() {
        let line = r#"{"model":"x","message":{"role":"assistant","content":"He"},"done":false}"#;
        assert_eq!(
            parse_ollama_stream_line(line),
            Some(OllamaStreamEvent::Delta("He".to_string()))
        );
    }

    #[test]
    fn test_parse_ollama_stream_done() {
        let line = r#"{"model":"x","done":true}"#;
        assert_eq!(
            parse_ollama_stream_line(line),
            Some(OllamaStreamEvent::Done)
        );
    }

    #[test]
    fn test_parse_ollama_stream_empty_and_blank() {
        assert_eq!(parse_ollama_stream_line(""), None);
        let line = r#"{"message":{"content":""},"done":false}"#;
        assert_eq!(parse_ollama_stream_line(line), None);
    }

    #[test]
    fn test_parse_ollama_stream_malformed() {
        assert_eq!(parse_ollama_stream_line("{not json"), None);
    }

    #[test]
    fn test_mock_default_stream_emits_once() {
        let b = MockBackend::new("mock", "hello world");
        let mut chunks: Vec<String> = Vec::new();
        let resp = b
            .stream_complete(&req(), &mut |d| chunks.push(d.to_string()))
            .unwrap();
        assert_eq!(chunks, vec!["hello world".to_string()]);
        assert_eq!(resp.content, "hello world");
    }

    #[test]
    fn test_emit_lines_splits_and_keeps_remainder() {
        let mut buf = b"a\nb\npartial".to_vec();
        let mut lines: Vec<String> = Vec::new();
        emit_lines(&mut buf, &mut |l| lines.push(l.to_string())).unwrap();
        assert_eq!(lines, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(buf, b"partial");
    }

    fn read_http_request(sock: &mut std::net::TcpStream) {
        use std::io::Read as _;
        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = find_subslice(&data, b"\r\n\r\n") {
                break pos;
            }
            match sock.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => data.extend_from_slice(&buf[..n]),
            }
        };
        let headers = String::from_utf8_lossy(&data[..header_end]).into_owned();
        let content_len = headers
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .and_then(|v| v.trim().parse::<usize>().ok())
            })
            .unwrap_or(0);
        while data.len() < header_end + 4 + content_len {
            match sock.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => data.extend_from_slice(&buf[..n]),
            }
        }
    }

    fn spawn_raw_response_bytes(response: Vec<u8>) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            read_http_request(&mut sock);
            std::io::Write::write_all(&mut sock, &response).unwrap();
        });
        port
    }

    fn spawn_raw_response(response: String) -> u16 {
        spawn_raw_response_bytes(response.into_bytes())
    }

    fn ollama_response_payload() -> &'static str {
        r#"{"message":{"role":"assistant","content":"framed"},"done":true,"prompt_eval_count":7,"eval_count":3}"#
    }

    fn complete_against_raw_response(response: String) -> Result<CompletionResponse, BackendError> {
        let port = spawn_raw_response(response);
        let backend = OllamaBackend::new("127.0.0.1", port, "m", std::time::Duration::from_secs(2));
        backend.complete(&req())
    }

    #[test]
    fn test_ollama_nonstream_invalid_utf8_body_is_protocol_error() {
        // Backend JSON is Unicode text. Replacing an invalid byte with U+FFFD
        // would silently change the model answer before it reaches the client.
        let mut payload = br#"{"message":{"content":"hi"#.to_vec();
        payload.push(0xff);
        payload.extend_from_slice(br#"","done":true}}"#);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        let mut response = head.into_bytes();
        response.extend_from_slice(&payload);
        let port = spawn_raw_response_bytes(response);
        let backend = OllamaBackend::new("127.0.0.1", port, "m", std::time::Duration::from_secs(2));
        match backend.complete(&req()) {
            Err(BackendError::Protocol(m)) => assert!(m.contains("UTF-8"), "{m}"),
            other => panic!("expected invalid-UTF-8 protocol error, got {other:?}"),
        }
    }

    #[test]
    fn test_ollama_stream_invalid_utf8_line_is_protocol_error() {
        let mut response = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        response.extend_from_slice(br#"{"message":{"content":"hi"#);
        response.push(0xff);
        response.extend_from_slice(
            br#"","done":false}}
{"done":true}
"#,
        );
        let mut lines = 0usize;
        match read_streaming_response(&response[..], &mut |_| lines += 1) {
            Err(BackendError::Protocol(m)) => assert!(m.contains("UTF-8"), "{m}"),
            other => panic!("expected invalid-UTF-8 protocol error, got {other:?}"),
        }
    }

    #[test]
    fn test_ollama_nonstream_exact_content_length_succeeds() {
        let payload = ollama_response_payload();
        let resp = complete_against_raw_response(format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        ))
        .unwrap();
        assert_eq!(resp.content, "framed");
        assert_eq!((resp.prompt_tokens, resp.completion_tokens), (7, 3));
    }

    #[test]
    fn test_ollama_nonstream_close_delimited_response_still_succeeds() {
        let payload = ollama_response_payload();
        let resp = complete_against_raw_response(format!(
            "HTTP/1.0 200 OK\r\nConnection: close\r\n\r\n{payload}"
        ))
        .unwrap();
        assert_eq!(resp.content, "framed");
    }

    #[test]
    fn test_ollama_nonstream_valid_chunked_response_is_decoded() {
        let payload = ollama_response_payload();
        let split = 31;
        let (first, second) = payload.split_at(split);
        let chunked = format!(
            "{:x}\r\n{first}\r\n{:x}\r\n{second}\r\n0\r\n\r\n",
            first.len(),
            second.len()
        );
        let resp = complete_against_raw_response(format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{chunked}"
        ))
        .unwrap();
        assert_eq!(resp.content, "framed");
        assert_eq!((resp.prompt_tokens, resp.completion_tokens), (7, 3));
    }

    #[test]
    fn test_ollama_nonstream_content_length_mismatch_is_protocol_error() {
        let payload = ollama_response_payload();
        for declared in [payload.len() + 5, payload.len() - 5] {
            let err = complete_against_raw_response(format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n{payload}"
            ))
            .unwrap_err();
            match err {
                BackendError::Protocol(m) => {
                    assert!(m.contains("Content-Length"), "{m}")
                }
                other => panic!("expected protocol error, got {other}"),
            }
        }
    }

    #[test]
    fn test_ollama_nonstream_incomplete_chunked_response_is_protocol_error() {
        let payload = ollama_response_payload();
        let missing_zero_chunk = format!("{:x}\r\n{payload}\r\n", payload.len());
        let truncated_chunk = format!("{:x}\r\nshort\r\n0\r\n\r\n", payload.len());
        for chunked in [missing_zero_chunk, truncated_chunk] {
            let err = complete_against_raw_response(format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{chunked}"
            ))
            .unwrap_err();
            match err {
                BackendError::Protocol(m) => {
                    assert!(m.contains("chunked response"), "{m}")
                }
                other => panic!("expected protocol error, got {other}"),
            }
        }
    }

    #[test]
    fn test_ollama_stream_eof_before_done_is_protocol_error() {
        let delta = r#"{"message":{"role":"assistant","content":"partial"},"done":false}"#;
        let port = spawn_raw_response(format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{delta}\n"
        ));
        let backend = OllamaBackend::new("127.0.0.1", port, "m", std::time::Duration::from_secs(2));
        let mut chunks = Vec::new();
        let err = backend
            .stream_complete(&req(), &mut |d| chunks.push(d.to_string()))
            .unwrap_err();
        assert_eq!(chunks, vec!["partial".to_string()]);
        match err {
            BackendError::Protocol(m) => {
                assert!(m.contains("stream ended before completion"), "{m}")
            }
            other => panic!("expected protocol error, got {other}"),
        }
    }

    #[test]
    fn test_ollama_stream_with_done_frame_still_succeeds() {
        let delta = r#"{"message":{"role":"assistant","content":"partial"},"done":false}"#;
        let done = r#"{"done":true,"prompt_eval_count":5,"eval_count":2}"#;
        let port = spawn_raw_response(format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{delta}\n{done}\n"
        ));
        let backend = OllamaBackend::new("127.0.0.1", port, "m", std::time::Duration::from_secs(2));
        let mut chunks = Vec::new();
        let resp = backend
            .stream_complete(&req(), &mut |d| chunks.push(d.to_string()))
            .unwrap();
        assert_eq!(chunks, vec!["partial".to_string()]);
        assert_eq!(resp.content, "partial");
        assert_eq!((resp.prompt_tokens, resp.completion_tokens), (5, 2));
    }

    #[test]
    fn test_usage_or_estimate_preserves_reported_zero() {
        // The fallback is only for omitted usage. A backend that explicitly
        // reports zero has made a measurement; replacing it with an estimate
        // would be the same silent-substitution defect in reverse.
        let (p, c) = usage_or_estimate(&req(), "answer", None, Some(0), Some(0));
        assert_eq!((p, c), (0, 0));
    }

    #[test]
    fn test_openai_compat_missing_usage_falls_back_to_estimates() {
        // OpenAI-compatible local servers are not uniform about sending a
        // `usage` object. Treating its absence as zero silently erased the
        // request from stats and local-savings accounting; Ollama has fallen
        // back to the deterministic estimate since ADR-255, and this path must
        // meet the same contract.
        let payload = r#"{"choices":[{"message":{"role":"assistant","content":"usage missing"}}]}"#;
        let port = spawn_raw_response(format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        ));
        let backend = OpenAiCompatBackend::new(
            "127.0.0.1",
            port,
            "/v1/chat/completions",
            "m",
            std::time::Duration::from_secs(2),
        );
        let resp = backend.complete(&req()).unwrap();
        assert_eq!(resp.content, "usage missing");
        assert!(resp.prompt_tokens > 0, "prompt tokens must not be zero");
        assert!(
            resp.completion_tokens > 0,
            "completion tokens must not be zero"
        );
    }

    fn embedding_inputs() -> Vec<String> {
        vec!["alpha".to_string(), "beta".to_string()]
    }

    #[test]
    fn test_openai_compat_malformed_embedding_vector_is_protocol_error() {
        // A non-numeric array item is not a missing dimension. Dropping it
        // silently changes the vector used for cache/difficulty similarity.
        let payload = r#"{"data":[{"embedding":[0.1,0.2]},{"embedding":[0.3,"bad",0.4]}]}"#;
        let port = spawn_raw_response(format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        ));
        let backend = OpenAiCompatBackend::new(
            "127.0.0.1",
            port,
            "/v1/chat/completions",
            "m",
            std::time::Duration::from_secs(2),
        );
        match backend.embeddings(&embedding_inputs()) {
            Err(BackendError::Protocol(m)) => assert!(m.contains("malformed embedding"), "{m}"),
            other => panic!("expected malformed-vector protocol error, got {other:?}"),
        }
    }

    #[test]
    fn test_openai_compat_embedding_count_mismatch_is_protocol_error() {
        // Embeddings are positional: a sparse/short response must not be
        // zipped back onto the input list as if item N belonged to input N.
        let payload = r#"{"data":[{"embedding":[0.1,0.2]}]}"#;
        let port = spawn_raw_response(format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        ));
        let backend = OpenAiCompatBackend::new(
            "127.0.0.1",
            port,
            "/v1/chat/completions",
            "m",
            std::time::Duration::from_secs(2),
        );
        match backend.embeddings(&embedding_inputs()) {
            Err(BackendError::Protocol(m)) => assert!(m.contains("count mismatch"), "{m}"),
            other => panic!("expected count-mismatch protocol error, got {other:?}"),
        }
    }

    #[test]
    fn test_ollama_malformed_embedding_vector_is_protocol_error() {
        let payload = r#"{"embeddings":[[0.1,0.2],[null,0.4]]}"#;
        let port = spawn_raw_response(format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        ));
        let backend = OllamaBackend::new("127.0.0.1", port, "m", std::time::Duration::from_secs(2));
        match backend.embeddings(&embedding_inputs()) {
            Err(BackendError::Protocol(m)) => assert!(m.contains("malformed embedding"), "{m}"),
            other => panic!("expected malformed-vector protocol error, got {other:?}"),
        }
    }

    #[test]
    fn test_openai_compat_stream_eof_before_done_is_protocol_error() {
        let delta = r#"data: {"choices":[{"delta":{"content":"partial"}}]}"#;
        let port = spawn_raw_response(format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{delta}\n\n"
        ));
        let backend = OpenAiCompatBackend::new(
            "127.0.0.1",
            port,
            "/v1/chat/completions",
            "m",
            std::time::Duration::from_secs(2),
        );
        let mut chunks = Vec::new();
        let err = backend
            .stream_complete(&req(), &mut |d| chunks.push(d.to_string()))
            .unwrap_err();
        assert_eq!(chunks, vec!["partial".to_string()]);
        match err {
            BackendError::Protocol(m) => {
                assert!(m.contains("stream ended before completion"), "{m}")
            }
            other => panic!("expected protocol error, got {other}"),
        }
    }

    #[test]
    fn test_build_body_streaming_sets_stream_true() {
        assert!(OllamaBackend::build_body_streaming(&req()).contains("\"stream\":true"));
        assert!(OllamaBackend::build_body(&req()).contains("\"stream\":false"));
    }

    #[test]
    fn test_ollama_body_no_options_when_sampling_empty() {
        // Default (empty) sampling must not add an options object.
        assert!(!OllamaBackend::build_body(&req()).contains("\"options\""));
    }

    #[test]
    fn test_ollama_body_threads_sampling_into_options() {
        let mut r = req();
        r.sampling = SamplingParams {
            temperature: Some(0.0),
            max_tokens: Some(128),
            stop: vec!["STOP".to_string()],
            ..Default::default()
        };
        let body = OllamaBackend::build_body(&r);
        assert!(body.contains("\"options\":{"), "{body}");
        assert!(body.contains("\"temperature\":0"), "{body}");
        // Ollama names the length cap num_predict, not max_tokens.
        assert!(body.contains("\"num_predict\":128"), "{body}");
        assert!(body.contains("\"stop\":[\"STOP\"]"), "{body}");
        assert!(!body.contains("\"max_tokens\""), "{body}");
    }

    #[test]
    fn test_ollama_format_json_object() {
        let mut r = req();
        r.sampling.response_format = Some(crate::json::parse(r#"{"type":"json_object"}"#).unwrap());
        let body = OllamaBackend::build_body(&r);
        assert!(body.contains("\"format\":\"json\""), "{body}");
    }

    #[test]
    fn test_ollama_format_json_schema() {
        let mut r = req();
        r.sampling.response_format = Some(
            crate::json::parse(
                r#"{"type":"json_schema","json_schema":{"schema":{"type":"object"}}}"#,
            )
            .unwrap(),
        );
        let body = OllamaBackend::build_body(&r);
        assert!(body.contains("\"format\":{\"type\":\"object\"}"), "{body}");
    }

    #[test]
    fn test_ollama_no_format_when_absent() {
        assert!(!OllamaBackend::build_body(&req()).contains("\"format\""));
    }

    #[test]
    fn test_openai_fields_includes_response_format() {
        let s = SamplingParams {
            response_format: Some(crate::json::parse(r#"{"type":"json_object"}"#).unwrap()),
            ..Default::default()
        };
        let f = s.openai_fields();
        assert!(
            f.contains("\"response_format\":{\"type\":\"json_object\"}"),
            "{f}"
        );
    }

    #[test]
    fn test_sampling_openai_fields_finite_only() {
        let s = SamplingParams {
            temperature: Some(0.7),
            top_p: Some(0.9),
            max_tokens: Some(64),
            seed: Some(42),
            ..Default::default()
        };
        let f = s.openai_fields();
        assert!(f.contains("\"temperature\":0.7"));
        assert!(f.contains("\"top_p\":0.9"));
        assert!(f.contains("\"max_tokens\":64"));
        assert!(f.contains("\"seed\":42"));
        // Empty sampling produces no fields.
        assert_eq!(SamplingParams::default().openai_fields(), "");
    }

    #[test]
    fn test_openai_fields_forwards_tools_and_tool_choice() {
        // ADR-177: tools and tool_choice are forwarded verbatim so the backend
        // can make tool calls.
        let s = SamplingParams {
            tools: Some(
                crate::json::parse(r#"[{"type":"function","function":{"name":"f"}}]"#).unwrap(),
            ),
            tool_choice: Some(crate::json::parse(r#""auto""#).unwrap()),
            ..Default::default()
        };
        let f = s.openai_fields();
        // (the JSON serializer sorts object keys, so match on stable substrings)
        assert!(f.contains("\"tools\":["), "{f}");
        assert!(f.contains("\"name\":\"f\""), "{f}");
        assert!(f.contains("\"tool_choice\":\"auto\""), "{f}");
        // Absent → not emitted.
        assert_eq!(SamplingParams::default().openai_fields(), "");
    }

    #[test]
    fn test_ollama_forwards_tools() {
        // ADR-177: Ollama's /api/chat accepts the same tools shape (no tool_choice).
        let mut r = req();
        r.sampling.tools =
            Some(crate::json::parse(r#"[{"type":"function","function":{"name":"f"}}]"#).unwrap());
        r.sampling.tool_choice = Some(crate::json::parse(r#""auto""#).unwrap());
        let body = OllamaBackend::build_body(&r);
        assert!(body.contains("\"tools\":["), "{body}");
        assert!(body.contains("\"name\":\"f\""), "{body}");
        // Ollama has no tool_choice; it must not be injected.
        assert!(!body.contains("tool_choice"), "{body}");
        assert!(crate::json::parse(&body).is_ok(), "valid JSON: {body}");
    }

    #[test]
    fn test_read_capped_under_limit_reads_all() {
        let data = b"abc";
        assert_eq!(read_capped(&data[..], 4).unwrap(), data.to_vec());
    }

    #[test]
    fn test_read_capped_exact_limit_reads_all() {
        let data = b"abc";
        assert_eq!(read_capped(&data[..], 3).unwrap(), data.to_vec());
    }

    #[test]
    fn test_read_capped_over_limit_errors() {
        let data = b"abc";
        assert!(read_capped(&data[..], 2).is_err());
    }

    #[test]
    fn test_streaming_error_body_read_is_capped() {
        struct CountingCursor {
            inner: std::io::Cursor<Vec<u8>>,
            bytes_read: usize,
        }

        impl std::io::Read for CountingCursor {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = std::io::Read::read(&mut self.inner, buf)?;
                self.bytes_read += n;
                Ok(n)
            }
        }

        let headers = "HTTP/1.1 500 Internal Server Error\r\n\r\n";
        let body = "x".repeat(crate::cloud::MAX_ERROR_SNIPPET_READ_BYTES * 3);
        let response = format!("{headers}{body}");
        let mut reader = CountingCursor {
            inner: std::io::Cursor::new(response.into_bytes()),
            bytes_read: 0,
        };
        let mut lines = 0;

        let err = read_streaming_response(&mut reader, &mut |_| lines += 1).unwrap_err();
        assert_eq!(lines, 0, "error bodies must not be emitted as stream lines");
        assert_eq!(
            reader.bytes_read,
            headers.len() + crate::cloud::MAX_ERROR_SNIPPET_READ_BYTES,
            "the error body read must stop at the cap"
        );
        let prefix = "transport error: HTTP 500: ";
        let msg = err.to_string();
        assert!(msg.starts_with(prefix), "{msg}");
        assert_eq!(msg[prefix.len()..].chars().count(), 200);
    }

    #[test]
    fn test_streaming_headers_over_65536_bytes_error() {
        let response = vec![b'x'; 65_537];
        let mut lines = 0;
        let err = read_streaming_response(&response[..], &mut |_| lines += 1).unwrap_err();
        assert_eq!(lines, 0, "header bytes must not be emitted as stream lines");
        assert!(
            matches!(err, BackendError::Protocol(_)),
            "oversized headers must fail closed as a protocol error: {err}"
        );
        assert!(
            err.to_string().contains("oversized response headers"),
            "error must name the header cap: {err}"
        );
    }

    #[test]
    fn test_streaming_response_over_read_cap_errors() {
        let mut response = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        response.resize(response.len() + MAX_LOCAL_STREAM_RESPONSE_BYTES, b'x');
        let mut lines = 0;
        let err = read_streaming_response(&response[..], &mut |_| lines += 1).unwrap_err();
        assert_eq!(
            lines, 0,
            "an unterminated over-cap line must not be emitted"
        );
        assert!(
            matches!(err, BackendError::Protocol(_)),
            "cap overflow must fail closed as a protocol error: {err}"
        );
        assert!(
            err.to_string().contains(&format!(
                "streamed response exceeds the {MAX_LOCAL_STREAM_RESPONSE_BYTES}-byte read cap"
            )),
            "error must name the read cap: {err}"
        );
    }

    #[test]
    fn test_streaming_response_emits_complete_lines_and_trailing_partial_line() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\r\n\
            {\"message\":\"one\"}\n{\"message\":\"two\"}\n{\"message\":\"tail\"}";
        let mut lines = Vec::new();
        read_streaming_response(&response[..], &mut |line| lines.push(line.to_string())).unwrap();
        assert_eq!(
            lines,
            vec![
                "{\"message\":\"one\"}".to_string(),
                "{\"message\":\"two\"}".to_string(),
                "{\"message\":\"tail\"}".to_string(),
            ]
        );
    }
}
