//! Cloud backends (ADR-005). The request/response shaping is pure and always
//! compiled & tested. The HTTPS transport is gated behind the `cloud` feature
//! because TLS requires a dependency (native-tls / system OpenSSL), which the
//! default zero-dependency build deliberately omits.
//!
//! BYOK: API keys come from environment variables and are never logged (I5):
//!   OpenAI    -> PASTURE_OPENAI_API_KEY
//!   Anthropic -> PASTURE_ANTHROPIC_API_KEY
//!   Gemini    -> PASTURE_GEMINI_API_KEY

use crate::backend::{BackendError, CompletionRequest};
use crate::json::{escape_string, parse, JsonValue};

/// Supported cloud providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    OpenAI,
    Anthropic,
    /// Google Gemini (IMP-73, ADR-282) — ported from RekAI's provider set in
    /// the local-LLM consolidation. Gemini's API is not OpenAI-shaped: the
    /// model lives in the URL path and the body uses `contents`/`parts`, so
    /// this variant has its own body builder, response parser and auth header.
    Gemini,
}

/// Provider response text, optional tool calls, and optional reported usage.
/// `None` usage means the backend omitted that count, so the caller may use
/// its deterministic estimate; a reported zero remains authoritative.
type ParsedCloudCompletion = (String, Option<String>, Option<u64>, Option<u64>);

impl Provider {
    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "openai" => Some(Provider::OpenAI),
            "anthropic" | "claude" => Some(Provider::Anthropic),
            "gemini" | "google" => Some(Provider::Gemini),
            _ => None,
        }
    }

    pub fn host(self) -> &'static str {
        match self {
            Provider::OpenAI => "api.openai.com",
            Provider::Anthropic => "api.anthropic.com",
            Provider::Gemini => "generativelanguage.googleapis.com",
        }
    }

    pub fn path(self) -> &'static str {
        match self {
            Provider::OpenAI => "/v1/chat/completions",
            Provider::Anthropic => "/v1/messages",
            // Gemini embeds the model in the path; use `request_path`.
            Provider::Gemini => "/v1beta/models",
        }
    }

    /// Full request path for a specific model. Only Gemini's URL carries the
    /// model (`/v1beta/models/{model}:generateContent`); the other providers
    /// name the model in the body and keep a static path.
    pub fn request_path(self, model: &str) -> String {
        match self {
            Provider::Gemini => format!("/v1beta/models/{model}:generateContent"),
            _ => self.path().to_string(),
        }
    }

    pub fn env_key(self) -> &'static str {
        match self {
            Provider::OpenAI => "PASTURE_OPENAI_API_KEY",
            Provider::Anthropic => "PASTURE_ANTHROPIC_API_KEY",
            Provider::Gemini => "PASTURE_GEMINI_API_KEY",
        }
    }

    /// Build the JSON request body for this provider.
    pub fn build_body(self, req: &CompletionRequest) -> String {
        self.build_body_opts(req, false)
    }

    /// Like `build_body` but, when `cache_control` is true, injects an Anthropic
    /// prompt-caching hint (`cache_control: {"type": "ephemeral"}`) into the system
    /// content block (IMP-18). For OpenAI the flag is a no-op (OAI supports prefix
    /// caching automatically; no explicit annotation is required).
    ///
    /// For Anthropic the system message(s) are also separated from the messages
    /// array into the top-level `"system"` field, which is the canonical Anthropic
    /// Messages API form and enables provider-side prefix caching.
    pub fn build_body_opts(self, req: &CompletionRequest, cache_control: bool) -> String {
        match self {
            Provider::OpenAI => {
                let msgs: Vec<String> = req
                    .messages
                    .iter()
                    .map(|m| {
                        if let Some(tc) = &m.tool_calls_json {
                            // role:"assistant" with a prior tool call — content is
                            // null and tool_calls carries the array (ADR-183).
                            format!(
                                "{{\"role\":\"{}\",\"content\":null,\"tool_calls\":{}}}",
                                escape_string(&m.role),
                                tc
                            )
                        } else if let Some(tid) = &m.tool_call_id {
                            // role:"tool" result: tool_call_id required (ADR-182).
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
                format!(
                    "{{\"model\":\"{}\",\"messages\":[{}]{}}}",
                    escape_string(&req.model),
                    msgs.join(","),
                    req.sampling.openai_fields()
                )
            }
            Provider::Anthropic => {
                // Separate system messages from the conversation turns (IMP-18).
                // The Anthropic Messages API takes system as a top-level field;
                // putting it there (rather than as role="system" in the array)
                // is the recommended form and is required for prompt caching.
                let mut system_parts: Vec<&str> = Vec::new();
                let mut conv_msgs: Vec<String> = Vec::new();
                for m in &req.messages {
                    if m.role == "system" {
                        system_parts.push(m.content.as_str());
                    } else if m.role == "tool" {
                        // Translate OpenAI role:"tool" result messages to Anthropic's
                        // tool_result format (ADR-182).
                        let tool_use_id = m.tool_call_id.as_deref().unwrap_or("");
                        conv_msgs.push(format!(
                            "{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"{}\",\"content\":\"{}\"}}]}}",
                            escape_string(tool_use_id),
                            escape_string(&m.content)
                        ));
                    } else if m.role == "assistant" {
                        if let Some(tc_json) = &m.tool_calls_json {
                            // Translate OpenAI tool_calls array in an assistant message
                            // to Anthropic's content:[{type:tool_use,...}] form (ADR-183).
                            let blocks = translate_openai_tool_calls_to_anthropic_blocks(tc_json);
                            if blocks.is_empty() {
                                conv_msgs.push(format!(
                                    "{{\"role\":\"assistant\",\"content\":\"{}\"}}",
                                    escape_string(&m.content)
                                ));
                            } else {
                                // Include any text content alongside the tool_use blocks.
                                let mut parts: Vec<String> = Vec::new();
                                if !m.content.is_empty() {
                                    parts.push(format!(
                                        "{{\"type\":\"text\",\"text\":\"{}\"}}",
                                        escape_string(&m.content)
                                    ));
                                }
                                parts.extend(blocks);
                                conv_msgs.push(format!(
                                    "{{\"role\":\"assistant\",\"content\":[{}]}}",
                                    parts.join(",")
                                ));
                            }
                        } else {
                            conv_msgs.push(format!(
                                "{{\"role\":\"{}\",\"content\":\"{}\"}}",
                                escape_string(&m.role),
                                escape_string(&m.content)
                            ));
                        }
                    } else {
                        conv_msgs.push(format!(
                            "{{\"role\":\"{}\",\"content\":\"{}\"}}",
                            escape_string(&m.role),
                            escape_string(&m.content)
                        ));
                    }
                }

                // Build the "system" JSON fragment (omitted when there are no
                // system messages so the schema stays minimal).
                let system_json = if !system_parts.is_empty() {
                    let combined = system_parts.join("\n\n");
                    if cache_control {
                        // Structured content block with cache hint (IMP-18).
                        format!(
                            ",\"system\":[{{\"type\":\"text\",\"text\":\"{}\",\"cache_control\":{{\"type\":\"ephemeral\"}}}}]",
                            escape_string(&combined)
                        )
                    } else {
                        // Plain string form (Anthropic accepts both).
                        format!(",\"system\":\"{}\"", escape_string(&combined))
                    }
                } else {
                    String::new()
                };

                // Anthropic requires max_tokens; honour the client's value or
                // fall back to 1024. temperature/top_p/stop_sequences map across.
                let max_tokens = req.sampling.max_tokens.unwrap_or(1024);
                let mut extra = String::new();
                if let Some(t) = req.sampling.temperature {
                    extra.push_str(&format!(",\"temperature\":{t}"));
                }
                if let Some(p) = req.sampling.top_p {
                    extra.push_str(&format!(",\"top_p\":{p}"));
                }
                if !req.sampling.stop.is_empty() {
                    let items: Vec<String> = req
                        .sampling
                        .stop
                        .iter()
                        .map(|s| format!("\"{}\"", escape_string(s)))
                        .collect();
                    extra.push_str(&format!(",\"stop_sequences\":[{}]", items.join(",")));
                }
                // Translate OpenAI tool definitions to Anthropic format (ADR-179).
                if let Some(tools) = &req.sampling.tools {
                    extra.push_str(&translate_tools_to_anthropic(tools));
                }
                // Translate OpenAI tool_choice to Anthropic's enum (ADR-180).
                // Only emitted when tools are present (Anthropic requires both or neither).
                if req.sampling.tools.is_some() {
                    if let Some(tc) = &req.sampling.tool_choice {
                        extra.push_str(&translate_tool_choice_to_anthropic(tc));
                    }
                }
                format!(
                    "{{\"model\":\"{}\",\"max_tokens\":{max_tokens}{},\"messages\":[{}]{}}}",
                    escape_string(&req.model),
                    system_json,
                    conv_msgs.join(","),
                    extra
                )
            }
            Provider::Gemini => {
                // Gemini's generateContent shape: `contents` of role/parts,
                // system text in `systemInstruction`, sampling in
                // `generationConfig`. Roles: user -> "user", assistant ->
                // "model". Tool calls become `functionCall` parts and tool
                // results `functionResponse` parts; a functionResponse needs
                // the function *name*, which the internal tool message does
                // not carry — recover it from the matching assistant
                // tool_calls entry (falling back to the call id).
                let mut id_to_name: Vec<(String, String)> = Vec::new();
                for m in &req.messages {
                    if let Some(tc) = &m.tool_calls_json {
                        if let Ok(JsonValue::Array(calls)) = parse(tc) {
                            for c in &calls {
                                let id = c
                                    .get("id")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let name = c
                                    .get("function")
                                    .and_then(|f| f.get("name"))
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                if !id.is_empty() {
                                    id_to_name.push((id, name));
                                }
                            }
                        }
                    }
                }
                let mut system_parts: Vec<&str> = Vec::new();
                let mut contents: Vec<String> = Vec::new();
                for m in &req.messages {
                    if m.role == "system" {
                        system_parts.push(m.content.as_str());
                    } else if m.role == "tool" {
                        let tid = m.tool_call_id.as_deref().unwrap_or("");
                        let name = id_to_name
                            .iter()
                            .find(|(id, _)| id == tid)
                            .map(|(_, n)| n.clone())
                            .unwrap_or_else(|| tid.to_string());
                        let result_obj =
                            format!("{{\"result\":\"{}\"}}", escape_string(&m.content));
                        contents.push(format!(
                            "{{\"role\":\"user\",\"parts\":[{{\"functionResponse\":{{\"name\":\"{}\",\"response\":{}}}}}]}}",
                            escape_string(&name),
                            result_obj
                        ));
                    } else if m.role == "assistant" {
                        let mut parts: Vec<String> = Vec::new();
                        if !m.content.is_empty() {
                            parts.push(format!("{{\"text\":\"{}\"}}", escape_string(&m.content)));
                        }
                        if let Some(tc) = &m.tool_calls_json {
                            if let Ok(JsonValue::Array(calls)) = parse(tc) {
                                for c in &calls {
                                    let (name, args) = match c.get("function") {
                                        Some(f) => (
                                            f.get("name")
                                                .and_then(|x| x.as_str())
                                                .unwrap_or("")
                                                .to_string(),
                                            f.get("arguments")
                                                .and_then(|x| x.as_str())
                                                .unwrap_or("{}")
                                                .to_string(),
                                        ),
                                        None => (String::new(), "{}".to_string()),
                                    };
                                    let args_json = match parse(&args) {
                                        Ok(v @ JsonValue::Object(_)) => v.to_json_string(),
                                        _ => "{}".to_string(),
                                    };
                                    parts.push(format!(
                                        "{{\"functionCall\":{{\"name\":\"{}\",\"args\":{}}}}}",
                                        escape_string(&name),
                                        args_json
                                    ));
                                }
                            }
                        }
                        contents.push(format!(
                            "{{\"role\":\"model\",\"parts\":[{}]}}",
                            parts.join(",")
                        ));
                    } else {
                        contents.push(format!(
                            "{{\"role\":\"user\",\"parts\":[{{\"text\":\"{}\"}}]}}",
                            escape_string(&m.content)
                        ));
                    }
                }
                let system_json = if system_parts.is_empty() {
                    String::new()
                } else {
                    format!(
                        ",\"systemInstruction\":{{\"parts\":[{{\"text\":\"{}\"}}]}}",
                        escape_string(&system_parts.join("\n\n"))
                    )
                };
                // generationConfig: temperature / topP / maxOutputTokens /
                // stopSequences map across. Seed and penalties have no
                // generateContent equivalent and are not sent.
                let mut gen: Vec<String> = Vec::new();
                if let Some(t) = req.sampling.temperature {
                    gen.push(format!("\"temperature\":{t}"));
                }
                if let Some(p) = req.sampling.top_p {
                    gen.push(format!("\"topP\":{p}"));
                }
                if let Some(mt) = req.sampling.max_tokens {
                    gen.push(format!("\"maxOutputTokens\":{mt}"));
                }
                if !req.sampling.stop.is_empty() {
                    let items: Vec<String> = req
                        .sampling
                        .stop
                        .iter()
                        .map(|s| format!("\"{}\"", escape_string(s)))
                        .collect();
                    gen.push(format!("\"stopSequences\":[{}]", items.join(",")));
                }
                let gen_json = if gen.is_empty() {
                    String::new()
                } else {
                    format!(",\"generationConfig\":{{{}}}", gen.join(","))
                };
                let mut tools_json = String::new();
                if let Some(tools) = &req.sampling.tools {
                    tools_json.push_str(&translate_tools_to_gemini(tools));
                }
                if req.sampling.tools.is_some() {
                    if let Some(tc) = &req.sampling.tool_choice {
                        tools_json.push_str(&translate_tool_choice_to_gemini(tc));
                    }
                }
                format!(
                    "{{\"contents\":[{}]{system_json}{gen_json}{tools_json}}}",
                    contents.join(",")
                )
            }
        }
    }

    /// Like `build_body` but with `"stream": true` for SSE streaming.
    /// For OpenAI, also requests a final usage chunk via `stream_options.include_usage`
    /// (ADR-173). For Anthropic, that field is invalid — usage arrives naturally in
    /// `message_delta`; adding it would cause a 400 error (ADR-179).
    pub fn build_body_stream(self, req: &CompletionRequest) -> String {
        let mut s = self.build_body(req);
        debug_assert!(s.ends_with('}'));
        s.pop();
        match self {
            Provider::OpenAI => {
                s.push_str(",\"stream\":true,\"stream_options\":{\"include_usage\":true}}");
            }
            Provider::Anthropic => {
                s.push_str(",\"stream\":true}");
            }
            Provider::Gemini => {
                // Gemini streaming is a different endpoint
                // (:streamGenerateContent), not a body flag. The transport's
                // stream_complete serves Gemini from the buffered exchange,
                // so the body is returned unchanged.
                s.push('}');
            }
        }
        s
    }

    /// Like `build_body` but requesting per-token log-probabilities (OpenAI
    /// `logprobs`), used to score local-answer confidence for the cascade.
    pub fn build_body_logprobs(self, req: &CompletionRequest) -> String {
        let mut s = self.build_body(req);
        debug_assert!(s.ends_with('}'));
        s.pop();
        s.push_str(",\"logprobs\":true}");
        s
    }

    /// HTTP headers (name, value) for an authenticated request.
    pub fn headers(self, api_key: &str) -> Vec<(String, String)> {
        match self {
            Provider::OpenAI => vec![("Authorization".into(), format!("Bearer {api_key}"))],
            Provider::Anthropic => vec![
                ("x-api-key".into(), api_key.to_string()),
                ("anthropic-version".into(), "2023-06-01".into()),
            ],
            Provider::Gemini => vec![("x-goog-api-key".into(), api_key.to_string())],
        }
    }

    /// Extract (content, tool_calls, prompt_tokens, completion_tokens) from a
    /// success body. `tool_calls` is the raw JSON array string when the model
    /// chose to call a tool (ADR-177); `None` for an ordinary text completion.
    /// This long-standing crate-public form reports absent usage
    /// as zero; internal backends use `parse_response_usage` so they can tell
    /// absence apart from an authoritative zero and apply their documented
    /// estimate fallback.
    pub fn parse_response(
        self,
        body: &str,
    ) -> Result<(String, Option<String>, u64, u64), BackendError> {
        let (content, tool_calls, prompt, completion) = self.parse_response_usage(body)?;
        Ok((
            content,
            tool_calls,
            prompt.unwrap_or(0),
            completion.unwrap_or(0),
        ))
    }

    pub(crate) fn parse_response_usage(
        self,
        body: &str,
    ) -> Result<ParsedCloudCompletion, BackendError> {
        let v = parse(body).map_err(|e| BackendError::Protocol(e.to_string()))?;
        // Surface server-reported errors (e.g. LM Studio returns an error object
        // with a 500 when the model id does not match a loaded model).
        if let Some(err) = v.get("error") {
            let msg = err
                .get("message")
                .and_then(|m| m.as_str())
                .or_else(|| err.as_str())
                .unwrap_or("unknown error");
            return Err(BackendError::Protocol(format!("server error: {msg}")));
        }
        match self {
            Provider::OpenAI => {
                let message = v
                    .get("choices")
                    .and_then(JsonValue::as_array)
                    .and_then(|a| a.first())
                    .and_then(|c| c.get("message"));
                // A tool-call response has `content: null` and a `tool_calls`
                // array, so content alone cannot be required (ADR-177).
                let tool_calls = message
                    .and_then(|m| m.get("tool_calls"))
                    .filter(|tc| matches!(tc, JsonValue::Array(a) if !a.is_empty()))
                    .map(|tc| tc.to_json_string());
                let content = message
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_str())
                    .unwrap_or("")
                    .to_string();
                // Reject only when there is neither text nor a tool call — a
                // genuinely malformed response.
                if content.is_empty() && tool_calls.is_none() {
                    return Err(BackendError::Protocol(
                        "missing choices[0].message.content and tool_calls".into(),
                    ));
                }
                let (p, c) = usage_optional(&v, "prompt_tokens", "completion_tokens");
                Ok((content, tool_calls, p, c))
            }
            Provider::Anthropic => {
                // Walk the content array; collect text blocks and tool_use blocks
                // separately (ADR-179). A tool-use response may have no text block.
                let content_arr = v
                    .get("content")
                    .and_then(JsonValue::as_array)
                    .ok_or_else(|| BackendError::Protocol("missing content array".into()))?;
                let mut text_parts: Vec<&str> = Vec::new();
                let mut tool_items: Vec<String> = Vec::new();
                for block in content_arr {
                    match block.get("type").and_then(|t| t.as_str()) {
                        Some("text") => {
                            if let Some(t) = block.get("text").and_then(|t| t.as_str()) {
                                text_parts.push(t);
                            }
                        }
                        Some("tool_use") => {
                            let id = block.get("id").and_then(|v| v.as_str()).unwrap_or("");
                            let name = block.get("name").and_then(|v| v.as_str()).unwrap_or("");
                            // Anthropic input is a parsed object; re-serialise to a
                            // JSON string for OpenAI's arguments field (ADR-179).
                            let args = block
                                .get("input")
                                .map(|i| i.to_json_string())
                                .unwrap_or_else(|| "{}".to_string());
                            tool_items.push(format!(
                                "{{\"id\":\"{}\",\"type\":\"function\",\"function\":{{\"name\":\"{}\",\"arguments\":\"{}\"}}}}",
                                escape_string(id),
                                escape_string(name),
                                escape_string(&args)
                            ));
                        }
                        _ => {}
                    }
                }
                let content = text_parts.join("");
                let tool_calls = if tool_items.is_empty() {
                    None
                } else {
                    Some(format!("[{}]", tool_items.join(",")))
                };
                if content.is_empty() && tool_calls.is_none() {
                    return Err(BackendError::Protocol(
                        "missing content[0].text and no tool_use".into(),
                    ));
                }
                // ADR-254: cached prompt tokens live in separate fields.
                let p = anthropic_prompt_tokens_optional(v.get("usage"));
                let (_, c) = usage_optional(&v, "input_tokens", "output_tokens");
                Ok((content, tool_calls, p, c))
            }
            Provider::Gemini => {
                // generateContent reply: candidates[0].content.parts[] holds
                // text and functionCall parts. Gemini returns no call id, so
                // synthesize a stable one per call index — the client echoes
                // it back in later turns, where build_body's id->name lookup
                // resolves the functionResponse name from it.
                let cand = v
                    .get("candidates")
                    .and_then(JsonValue::as_array)
                    .and_then(|a| a.first())
                    .ok_or_else(|| BackendError::Protocol("missing candidates".into()))?;
                let parts = cand
                    .get("content")
                    .and_then(|c| c.get("parts"))
                    .and_then(JsonValue::as_array)
                    .ok_or_else(|| {
                        BackendError::Protocol("missing candidates[0].content.parts".into())
                    })?;
                let mut text_parts: Vec<&str> = Vec::new();
                let mut tool_items: Vec<String> = Vec::new();
                for (i, part) in parts.iter().enumerate() {
                    if let Some(t) = part.get("text").and_then(|t| t.as_str()) {
                        text_parts.push(t);
                    }
                    if let Some(fc) = part.get("functionCall") {
                        let name = fc.get("name").and_then(|x| x.as_str()).unwrap_or("");
                        let args = fc
                            .get("args")
                            .map(|a| a.to_json_string())
                            .unwrap_or_else(|| "{}".to_string());
                        tool_items.push(format!(
                            "{{\"id\":\"gemini_call_{i}\",\"type\":\"function\",\"function\":{{\"name\":\"{}\",\"arguments\":\"{}\"}}}}",
                            escape_string(name),
                            escape_string(&args)
                        ));
                    }
                }
                let content = text_parts.join("");
                let tool_calls = if tool_items.is_empty() {
                    None
                } else {
                    Some(format!("[{}]", tool_items.join(",")))
                };
                if content.is_empty() && tool_calls.is_none() {
                    return Err(BackendError::Protocol(
                        "missing candidates[0] text and no functionCall".into(),
                    ));
                }
                let um = v.get("usageMetadata");
                let p = um
                    .and_then(|u| u.get("promptTokenCount"))
                    .and_then(JsonValue::as_f64)
                    .map(|n| n as u64);
                let c = um
                    .and_then(|u| u.get("candidatesTokenCount"))
                    .and_then(JsonValue::as_f64)
                    .map(|n| n as u64);
                Ok((content, tool_calls, p, c))
            }
        }
    }
}

/// A parsed SSE line from an OpenAI-style streaming response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenAiStreamEvent {
    Delta(String),
    Done,
    /// Token usage from the final usage chunk (ADR-173).
    /// Present only when `stream_options.include_usage: true` was requested
    /// and the backend sent a usage-only chunk (`choices: []`).
    Usage(u64, u64),
    /// A `delta.tool_calls` fragment (raw JSON array string), streamed when the
    /// model is making a tool call (ADR-178). Accumulated across chunks by the
    /// caller into a complete `tool_calls` array.
    ToolCallDelta(String),
}

/// Mean per-token log-probability from an OpenAI chat-completions response
/// (`choices[0].logprobs.content[].logprob`). `None` if absent or empty.
/// A higher (closer to 0) value means the model was more confident.
pub fn mean_logprob_from_openai(body: &str) -> Option<f64> {
    let v = parse(body).ok()?;
    let tokens = v
        .get("choices")
        .and_then(JsonValue::as_array)
        .and_then(|a| a.first())
        .and_then(|c| c.get("logprobs"))
        .and_then(|l| l.get("content"))
        .and_then(JsonValue::as_array)?;
    let lps: Vec<f64> = tokens
        .iter()
        .filter_map(|t| t.get("logprob").and_then(|x| x.as_f64()))
        .collect();
    if lps.is_empty() {
        return None;
    }
    Some(lps.iter().sum::<f64>() / lps.len() as f64)
}

/// Parse one SSE `data:` line from an OpenAI-compatible streaming response.
pub fn parse_openai_stream_line(line: &str) -> Option<OpenAiStreamEvent> {
    let data = line.trim().strip_prefix("data:")?.trim();
    if data == "[DONE]" {
        return Some(OpenAiStreamEvent::Done);
    }
    let v = parse(data).ok()?;
    // Usage-only chunk: `{"choices":[],"usage":{"prompt_tokens":N,"completion_tokens":M}}`
    // Sent by OpenAI-compatible backends when stream_options.include_usage is true (ADR-173).
    if let Some(choices) = v.get("choices").and_then(JsonValue::as_array) {
        if choices.is_empty() {
            let (p, c) = usage(&v, "prompt_tokens", "completion_tokens");
            if p > 0 || c > 0 {
                return Some(OpenAiStreamEvent::Usage(p, c));
            }
            return None;
        }
    }
    let delta = v
        .get("choices")
        .and_then(JsonValue::as_array)
        .and_then(|a| a.first())
        .and_then(|c| c.get("delta"));
    // A tool-call fragment: `delta.tool_calls` is a (partial) array (ADR-178).
    if let Some(tc) = delta
        .and_then(|d| d.get("tool_calls"))
        .filter(|tc| matches!(tc, JsonValue::Array(a) if !a.is_empty()))
    {
        return Some(OpenAiStreamEvent::ToolCallDelta(tc.to_json_string()));
    }
    let content = delta
        .and_then(|d| d.get("content"))
        .and_then(|c| c.as_str());
    match content {
        Some(c) if !c.is_empty() => Some(OpenAiStreamEvent::Delta(c.to_string())),
        _ => None,
    }
}

/// Accumulates OpenAI streamed `tool_calls` delta fragments into a complete
/// `tool_calls` array (ADR-178). Fragments are merged by `index`: `id`, `type`,
/// and `function.name` are set from the first fragment that carries them;
/// `function.arguments` strings are concatenated across fragments.
#[derive(Default)]
pub struct ToolCallAccumulator {
    slots: Vec<ToolCallSlot>,
}

#[derive(Default)]
struct ToolCallSlot {
    id: String,
    name: String,
    arguments: String,
}

impl ToolCallAccumulator {
    /// Ingest one `delta.tool_calls` array (the raw JSON string from a
    /// `ToolCallDelta` event).
    pub fn push(&mut self, delta_json: &str) {
        let Ok(arr) = parse(delta_json) else { return };
        let Some(items) = arr.as_array() else { return };
        for (pos, item) in items.iter().enumerate() {
            let idx = item
                .get("index")
                .and_then(|v| match v {
                    JsonValue::Number(n) => Some(*n as usize),
                    _ => None,
                })
                .unwrap_or(pos);
            while self.slots.len() <= idx {
                self.slots.push(ToolCallSlot::default());
            }
            let slot = &mut self.slots[idx];
            if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                if !id.is_empty() {
                    slot.id = id.to_string();
                }
            }
            if let Some(func) = item.get("function") {
                if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
                    if !name.is_empty() {
                        slot.name = name.to_string();
                    }
                }
                if let Some(args) = func.get("arguments").and_then(|v| v.as_str()) {
                    slot.arguments.push_str(args);
                }
            }
        }
    }

    /// Build the complete `tool_calls` array JSON, or `None` if nothing was
    /// accumulated. Each call is `{"id","type":"function","function":{"name","arguments"}}`.
    pub fn finish(self) -> Option<String> {
        if self.slots.is_empty() {
            return None;
        }
        let calls: Vec<String> = self
            .slots
            .into_iter()
            .map(|s| {
                format!(
                    "{{\"id\":\"{}\",\"type\":\"function\",\"function\":{{\"name\":\"{}\",\"arguments\":\"{}\"}}}}",
                    escape_string(&s.id),
                    escape_string(&s.name),
                    escape_string(&s.arguments)
                )
            })
            .collect();
        Some(format!("[{}]", calls.join(",")))
    }
}

/// Parse one SSE `data:` line from an Anthropic Messages streaming response.
/// Text arrives as `content_block_delta` events with `delta.type="text_delta"`;
/// `message_stop` signals the end. Token usage is split across two events
/// (ADR-175): `message_start` carries `message.usage.input_tokens`, and the
/// final `message_delta` carries `usage.output_tokens`.
///
/// Tool-use streaming (ADR-179): `content_block_start` with
/// `content_block.type="tool_use"` carries the call id and name; subsequent
/// `content_block_delta` events with `delta.type="input_json_delta"` carry
/// `partial_json` fragments. Both are emitted as `ToolCallDelta` events
/// (OpenAI-shaped index-keyed delta arrays) so `ToolCallAccumulator` can
/// assemble them provider-agnostically.
pub fn parse_anthropic_stream_line(line: &str) -> Option<OpenAiStreamEvent> {
    let data = line.trim().strip_prefix("data:")?.trim();
    let v = parse(data).ok()?;
    match v.get("type").and_then(|t| t.as_str()) {
        // content_block_start with tool_use → emit ToolCallDelta with id + name
        // so ToolCallAccumulator seeds the slot (ADR-179).
        Some("content_block_start") => {
            let block = v.get("content_block")?;
            if block.get("type").and_then(|t| t.as_str()) != Some("tool_use") {
                return None; // text blocks have no delta-level signal here
            }
            let idx = v.get("index").and_then(json_u64).unwrap_or(0);
            let id = block.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let name = block.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let frag = format!(
                "[{{\"index\":{idx},\"id\":\"{}\",\"type\":\"function\",\"function\":{{\"name\":\"{}\",\"arguments\":\"\"}}}}]",
                escape_string(id),
                escape_string(name)
            );
            Some(OpenAiStreamEvent::ToolCallDelta(frag))
        }
        Some("content_block_delta") => {
            let delta = v.get("delta")?;
            let idx = v.get("index").and_then(json_u64).unwrap_or(0);
            match delta.get("type").and_then(|t| t.as_str()) {
                Some("text_delta") => delta
                    .get("text")
                    .and_then(|t| t.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| OpenAiStreamEvent::Delta(s.to_string())),
                // input_json_delta: partial_json is a raw JSON fragment; escape it
                // into an arguments string delta for ToolCallAccumulator (ADR-179).
                Some("input_json_delta") => {
                    let partial = delta
                        .get("partial_json")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let frag = format!(
                        "[{{\"index\":{idx},\"function\":{{\"arguments\":\"{}\"}}}}]",
                        escape_string(partial)
                    );
                    Some(OpenAiStreamEvent::ToolCallDelta(frag))
                }
                _ => None,
            }
        }
        // message_start.message.usage.input_tokens — prompt tokens (output is a
        // placeholder here, filled by the later message_delta).
        Some("message_start") => {
            // ADR-254: include cache_creation/cache_read, else a cached prompt
            // reports a fraction of its real size on the streaming path too.
            let u = v.get("message").and_then(|m| m.get("usage"));
            let input = anthropic_prompt_tokens(u);
            // Only emit when a usage object was actually present.
            u.map(|_| OpenAiStreamEvent::Usage(input, 0))
        }
        // message_delta.usage.output_tokens — final cumulative completion tokens.
        Some("message_delta") => {
            let output = v
                .get("usage")
                .and_then(|u| u.get("output_tokens"))
                .and_then(json_u64);
            output.map(|c| OpenAiStreamEvent::Usage(0, c))
        }
        Some("message_stop") => Some(OpenAiStreamEvent::Done),
        _ => None,
    }
}

/// Read a JSON number as u64 (truncating), or None for non-numbers.
fn json_u64(v: &JsonValue) -> Option<u64> {
    match v {
        JsonValue::Number(f) => Some(*f as u64),
        _ => None,
    }
}

impl Provider {
    /// Parse an SSE line in this provider's streaming dialect.
    pub fn parse_stream_line(self, line: &str) -> Option<OpenAiStreamEvent> {
        match self {
            Provider::OpenAI => parse_openai_stream_line(line),
            Provider::Anthropic => parse_anthropic_stream_line(line),
            // Gemini never reaches the SSE reader (stream_complete serves it
            // from the buffered exchange, IMP-73).
            Provider::Gemini => None,
        }
    }
}

/// Map a non-2xx HTTP status to a backend error. A 5xx is a server-side,
/// typically transient failure → `Transport` (retryable, IMP-9); other codes
/// (e.g. 4xx auth/bad-request) are not retryable → `Protocol`.
pub fn http_status_error(status: u16, message: String) -> BackendError {
    if (500..600).contains(&status) {
        BackendError::Transport(message)
    } else {
        BackendError::Protocol(message)
    }
}

/// Maximum bytes read from a non-2xx response body to build its error snippet.
/// Only the first 200 chars are used; even 200 four-byte UTF-8 chars fit in
/// 800 bytes, so 4 KiB preserves the snippet while keeping the read small and
/// bounded for a hostile or broken backend.
pub(crate) const MAX_ERROR_SNIPPET_READ_BYTES: usize = 4 * 1024;

/// Maximum bytes read from a successful SSE response body. Matches the
/// non-streaming cloud response cap; unlike that constant this one is always
/// compiled because `read_sse_body` is part of the provider logic that is
/// tested without the `cloud` transport feature.
pub(crate) const MAX_SSE_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Read an HTTP SSE response from `reader`, invoking `on_delta` for each text
/// delta as it arrives, and return the assembled content. Provider-agnostic and
/// transport-agnostic (works over any `Read`, so the same logic is unit-tested
/// offline and reused over the real TLS stream). Chunked-transfer size lines are
/// ignored because they never start with `data:`; this assumes one SSE event per
/// chunk, which OpenAI and Anthropic both honour.
/// The assembled content, optional usage, and any accumulated `tool_calls`
/// array from a streamed SSE response (ADR-173/178).
#[derive(Debug)]
pub struct SseStreamResult {
    pub content: String,
    pub usage: Option<(u64, u64)>,
    pub tool_calls: Option<String>,
}

/// Read an HTTP SSE response from `reader`, invoking `on_delta` for each text
/// delta as it arrives, and return the assembled content, any usage reported in
/// the final usage chunk (ADR-173), and any streamed `tool_calls` (ADR-178).
/// Provider-agnostic and transport-agnostic.
pub fn read_sse_body<R: std::io::Read>(
    reader: &mut R,
    provider: Provider,
    on_delta: &mut dyn FnMut(&str),
) -> Result<SseStreamResult, BackendError> {
    use std::io::Read as _;

    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    // Read until the headers terminator.
    let header_end = loop {
        if let Some(p) = find_crlf2(&buf) {
            break p;
        }
        let n = reader
            .read(&mut chunk)
            .map_err(|e| BackendError::Transport(e.to_string()))?;
        if n == 0 {
            return Err(BackendError::Protocol("stream ended before headers".into()));
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > 65_536 {
            return Err(BackendError::Protocol("oversized response headers".into()));
        }
    };
    let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let status = header_text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);

    let pending = buf[header_end + 4..].to_vec();
    if !(200..300).contains(&status) {
        let mut rest = pending;
        rest.truncate(MAX_ERROR_SNIPPET_READ_BYTES);
        let remaining = (MAX_ERROR_SNIPPET_READ_BYTES - rest.len()) as u64;
        let _ = (&mut *reader).take(remaining).read_to_end(&mut rest);
        let snippet: String = String::from_utf8_lossy(&rest).chars().take(200).collect();
        return Err(http_status_error(
            status,
            format!("HTTP {status}: {snippet}"),
        ));
    }

    let mut content = String::new();
    let mut line_buf: Vec<u8> = Vec::new();
    let mut stream_usage: Option<(u64, u64)> = None;
    let mut tool_acc = ToolCallAccumulator::default();
    let mut saw_done = false;
    let mut body_bytes_read = pending.len();
    if body_bytes_read > MAX_SSE_RESPONSE_BYTES {
        return Err(BackendError::Protocol(format!(
            "streamed response exceeds the {MAX_SSE_RESPONSE_BYTES}-byte read cap"
        )));
    }
    saw_done |= emit_sse_lines(
        provider,
        &mut line_buf,
        &pending,
        &mut content,
        on_delta,
        &mut stream_usage,
        &mut tool_acc,
    )?;
    loop {
        let n = reader
            .read(&mut chunk)
            .map_err(|e| BackendError::Transport(e.to_string()))?;
        if n == 0 {
            break;
        }
        body_bytes_read += n;
        if body_bytes_read > MAX_SSE_RESPONSE_BYTES {
            return Err(BackendError::Protocol(format!(
                "streamed response exceeds the {MAX_SSE_RESPONSE_BYTES}-byte read cap"
            )));
        }
        saw_done |= emit_sse_lines(
            provider,
            &mut line_buf,
            &chunk[..n],
            &mut content,
            on_delta,
            &mut stream_usage,
            &mut tool_acc,
        )?;
    }
    let tool_calls = tool_acc.finish();
    // A pure tool-call stream has empty content but a tool_calls array, so the
    // emptiness check must consider both (ADR-178).
    if content.is_empty() && tool_calls.is_none() {
        return Err(BackendError::Protocol("empty stream".into()));
    }
    if !saw_done {
        return Err(BackendError::Protocol(
            "stream ended before completion".into(),
        ));
    }
    Ok(SseStreamResult {
        content,
        usage: stream_usage,
        tool_calls,
    })
}

fn emit_sse_lines(
    provider: Provider,
    line_buf: &mut Vec<u8>,
    incoming: &[u8],
    content: &mut String,
    on_delta: &mut dyn FnMut(&str),
    stream_usage: &mut Option<(u64, u64)>,
    tool_acc: &mut ToolCallAccumulator,
) -> Result<bool, BackendError> {
    let mut saw_done = false;
    line_buf.extend_from_slice(incoming);
    while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
        let line: Vec<u8> = line_buf.drain(..=pos).collect();
        let s = std::str::from_utf8(&line)
            .map_err(|_| BackendError::Protocol("stream line is not valid UTF-8".to_string()))?;
        match provider.parse_stream_line(s.trim()) {
            Some(OpenAiStreamEvent::Delta(d)) => {
                content.push_str(&d);
                on_delta(&d);
            }
            Some(OpenAiStreamEvent::Done) => saw_done = true,
            Some(OpenAiStreamEvent::Usage(p, c)) => {
                // Merge partial usage: a non-zero field overwrites. OpenAI sends
                // both counts in one event; Anthropic splits them across
                // message_start (input) and message_delta (output) (ADR-175).
                let (ep, ec) = stream_usage.unwrap_or((0, 0));
                *stream_usage = Some((if p > 0 { p } else { ep }, if c > 0 { c } else { ec }));
            }
            Some(OpenAiStreamEvent::ToolCallDelta(frag)) => {
                tool_acc.push(&frag); // accumulate streamed tool_calls (ADR-178)
            }
            _ => {}
        }
    }
    Ok(saw_done)
}

fn find_crlf2(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Translate an OpenAI `tool_calls` array from an assistant message into a list of
/// Anthropic `tool_use` content block JSON strings (ADR-183).
/// OpenAI: `[{"id":"call_1","type":"function","function":{"name":"f","arguments":"{...}"}}]`
/// Anthropic: `[{"type":"tool_use","id":"call_1","name":"f","input":{...}}]`
/// The `arguments` string (JSON-stringified object) is parsed back to an object for `input`.
/// Returns an empty vec if the JSON is malformed or the array is empty.
fn translate_openai_tool_calls_to_anthropic_blocks(tool_calls_json: &str) -> Vec<String> {
    let Ok(arr_val) = parse(tool_calls_json) else {
        return Vec::new();
    };
    let Some(arr) = arr_val.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|tc| {
            let id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let func = tc.get("function")?;
            let name = func.get("name").and_then(|v| v.as_str()).unwrap_or("");
            // `arguments` is a JSON-stringified object; parse it back so Anthropic
            // receives a proper object in `input` (not a string).
            let args_str = func
                .get("arguments")
                .and_then(|v| v.as_str())
                .unwrap_or("{}");
            let input_json = if let Ok(parsed) = parse(args_str) {
                parsed.to_json_string()
            } else {
                "{}".to_string() // malformed args → safe fallback
            };
            Some(format!(
                "{{\"type\":\"tool_use\",\"id\":\"{}\",\"name\":\"{}\",\"input\":{}}}",
                escape_string(id),
                escape_string(name),
                input_json
            ))
        })
        .collect()
}

/// Translate an OpenAI `tool_choice` value to Anthropic's `tool_choice` object (ADR-180).
/// OpenAI → Anthropic:
///   `"auto"`                                         → `{"type":"auto"}`
///   `"required"`                                     → `{"type":"any"}`
///   `{"type":"function","function":{"name":"f"}}`   → `{"type":"tool","name":"f"}`
///   `"none"` and `null` are handled upstream (not forwarded); absent value → omit field.
/// Returns a comma-prefixed `,"tool_choice":{...}` fragment or empty string.
fn translate_tool_choice_to_anthropic(tc: &JsonValue) -> String {
    match tc {
        JsonValue::Str(s) => match s.as_str() {
            "auto" => ",\"tool_choice\":{\"type\":\"auto\"}".to_string(),
            "required" => ",\"tool_choice\":{\"type\":\"any\"}".to_string(),
            _ => String::new(), // unknown string → omit (default auto)
        },
        JsonValue::Object(_) => {
            // OpenAI named-function: {"type":"function","function":{"name":"f"}}
            let name = tc
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("");
            if name.is_empty() {
                return String::new();
            }
            format!(
                ",\"tool_choice\":{{\"type\":\"tool\",\"name\":\"{}\"}}",
                escape_string(name)
            )
        }
        _ => String::new(),
    }
}

/// Translate an OpenAI-format `tools` array to Gemini's schema (IMP-73).
/// OpenAI: `[{"type":"function","function":{"name","description","parameters":{...}}}]`
/// Gemini: `[{"functionDeclarations":[{"name","description","parameters":{...}}]}]`
/// Returns a comma-prefixed `,"tools":[...]` fragment or empty if no valid tools.
fn translate_tools_to_gemini(tools: &JsonValue) -> String {
    let Some(arr) = tools.as_array() else {
        return String::new();
    };
    let items: Vec<String> = arr
        .iter()
        .filter_map(|t| {
            let func = t.get("function")?;
            let name = func.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let desc = func
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let schema_json = func
                .get("parameters")
                .map(|s| s.to_json_string())
                .unwrap_or_else(|| "{\"type\":\"object\"}".to_string());
            Some(format!(
                "{{\"name\":\"{}\",\"description\":\"{}\",\"parameters\":{}}}",
                escape_string(name),
                escape_string(desc),
                schema_json
            ))
        })
        .collect();
    if items.is_empty() {
        return String::new();
    }
    format!(
        ",\"tools\":[{{\"functionDeclarations\":[{}]}}]",
        items.join(",")
    )
}

/// Translate an OpenAI `tool_choice` to Gemini's `toolConfig` (IMP-73).
/// Returns a comma-prefixed fragment or empty for the default (AUTO).
fn translate_tool_choice_to_gemini(tc: &JsonValue) -> String {
    match tc {
        JsonValue::Str(s) => match s.as_str() {
            "required" => {
                ",\"toolConfig\":{\"functionCallingConfig\":{\"mode\":\"ANY\"}}".to_string()
            }
            "none" => ",\"toolConfig\":{\"functionCallingConfig\":{\"mode\":\"NONE\"}}".to_string(),
            _ => String::new(), // "auto"/unknown → omit (Gemini default is AUTO)
        },
        JsonValue::Object(_) => {
            let name = tc
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("");
            if name.is_empty() {
                return String::new();
            }
            format!(
                ",\"toolConfig\":{{\"functionCallingConfig\":{{\"mode\":\"ANY\",\"allowedFunctionNames\":[\"{}\"]}}}}",
                escape_string(name)
            )
        }
        _ => String::new(),
    }
}

/// Translate an OpenAI-format `tools` array to Anthropic's schema (ADR-179).
/// OpenAI: `[{"type":"function","function":{"name","description","parameters":{...}}}]`
/// Anthropic: `[{"name","description","input_schema":{...}}]`
/// Returns a comma-prefixed `,"tools":[...]` fragment or empty if no valid tools.
fn translate_tools_to_anthropic(tools: &JsonValue) -> String {
    let Some(arr) = tools.as_array() else {
        return String::new();
    };
    let items: Vec<String> = arr
        .iter()
        .filter_map(|t| {
            let func = t.get("function")?;
            let name = func.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let desc = func
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // OpenAI `parameters` → Anthropic `input_schema` (same JSON Schema object).
            let schema_json = func
                .get("parameters")
                .map(|s| s.to_json_string())
                .unwrap_or_else(|| "{\"type\":\"object\"}".to_string());
            Some(format!(
                "{{\"name\":\"{}\",\"description\":\"{}\",\"input_schema\":{}}}",
                escape_string(name),
                escape_string(desc),
                schema_json
            ))
        })
        .collect();
    if items.is_empty() {
        return String::new();
    }
    format!(",\"tools\":[{}]", items.join(","))
}

/// Sum every prompt-side token field Anthropic reports (ADR-254).
///
/// With prompt caching active — which Pasture itself enables via
/// `PASTURE_CACHE_CONTROL=1` (IMP-18) — Anthropic bills the bulk of the prompt
/// under `cache_creation_input_tokens` / `cache_read_input_tokens` and leaves
/// only the uncached remainder in `input_tokens`. Reading `input_tokens` alone
/// therefore undercounts the prompt by orders of magnitude on a large cached
/// system prompt, which silently defeats `PASTURE_BUDGET_DAILY_TOKENS` (a
/// token-denominated spend cap) and understates the cost log.
///
/// Cached tokens are counted at face value: the budget guard is denominated in
/// tokens, so the true count is exactly what it needs. Their differing *prices*
/// (cache writes cost more than base input, cache reads far less) are not
/// modelled by the current flat per-1M rate — see the ADR for that follow-up.
fn anthropic_prompt_tokens_optional(u: Option<&JsonValue>) -> Option<u64> {
    let values: Vec<u64> = [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ]
    .iter()
    .filter_map(|k| u.and_then(|x| x.get(k)).and_then(json_u64))
    .collect();
    (!values.is_empty()).then(|| values.iter().sum())
}

pub(crate) fn anthropic_prompt_tokens(u: Option<&JsonValue>) -> u64 {
    anthropic_prompt_tokens_optional(u).unwrap_or(0)
}

fn usage_optional(v: &JsonValue, pk: &str, ck: &str) -> (Option<u64>, Option<u64>) {
    let u = v.get("usage");
    let get = |key: &str| {
        u.and_then(|x| x.get(key)).and_then(|n| match n {
            JsonValue::Number(f) => Some(*f as u64),
            _ => None,
        })
    };
    (get(pk), get(ck))
}

fn usage(v: &JsonValue, pk: &str, ck: &str) -> (u64, u64) {
    let (p, c) = usage_optional(v, pk, ck);
    (p.unwrap_or(0), c.unwrap_or(0))
}

/// Parse a raw HTTP response into (status, body), handling Content-Length and
/// chunked transfer encoding. Pure and unit-tested.
pub fn parse_http_response(raw: &str) -> Result<(u16, String), BackendError> {
    parse_http_response_bytes(raw.as_bytes())
}

/// Byte-oriented form used by the TLS transport. HTTP framing is byte-based:
/// a chunk boundary may split a multibyte UTF-8 character, so the response
/// cannot be validated as one string before transfer decoding.
fn parse_http_response_bytes(raw: &[u8]) -> Result<(u16, String), BackendError> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| BackendError::Protocol("no header separator".into()))?;
    // Header parsing only needs ASCII status/field values. Lossy decoding of
    // unrelated obs-text bytes cannot change digits or header names; the body
    // itself is decoded strictly after framing below.
    let head = String::from_utf8_lossy(&raw[..split]);
    let body_bytes = &raw[split + 4..];
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| BackendError::Protocol("bad status line".into()))?;
    let mut content_lengths = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("content-length") {
            continue;
        }
        for part in value.split(',') {
            let part = part.trim();
            if part.is_empty() {
                return Err(BackendError::Protocol(
                    "malformed cloud response Content-Length".into(),
                ));
            }
            content_lengths.push(part.parse::<usize>().map_err(|_| {
                BackendError::Protocol("malformed cloud response Content-Length".into())
            })?);
        }
    }
    let content_length = content_lengths.first().copied();
    if content_lengths.iter().any(|n| Some(*n) != content_length) {
        return Err(BackendError::Protocol(
            "conflicting cloud response Content-Length headers".into(),
        ));
    }
    let chunked = head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked");
    let body = if chunked {
        if content_length.is_some() {
            return Err(BackendError::Protocol(
                "cloud response uses both Transfer-Encoding and Content-Length".into(),
            ));
        }
        dechunk_bytes(body_bytes)?
    } else {
        if let Some(declared) = content_length {
            if body_bytes.len() != declared {
                return Err(BackendError::Protocol(format!(
                    "cloud response Content-Length mismatch: declared {declared} bytes, got {}",
                    body_bytes.len()
                )));
            }
        }
        String::from_utf8(body_bytes.to_vec()).map_err(|_| {
            BackendError::Protocol("cloud backend response body is not valid UTF-8".to_string())
        })?
    };
    Ok((status, body))
}

/// Decode a chunked transfer-encoding body (RFC 7230 §4.1) as bytes. Returns
/// Err if a declared chunk size exceeds available bytes — that means the
/// response was truncated in transit and the data would be silently wrong.
/// Only the reassembled entity is required to be valid UTF-8; individual
/// chunks may split a multibyte character at their boundary.
fn dechunk_bytes(body: &[u8]) -> Result<String, BackendError> {
    let mut out = Vec::new();
    let mut rest = body;
    loop {
        let Some(line_end) = rest.windows(2).position(|w| w == b"\r\n") else {
            return Err(BackendError::Protocol(
                "chunked body missing chunk-size line".into(),
            ));
        };
        let size_line = std::str::from_utf8(&rest[..line_end])
            .map_err(|_| BackendError::Protocol("malformed chunk-size line".to_string()))?;
        let size_text = size_line.trim().split(';').next().unwrap_or("").trim();
        if size_text.is_empty() || !size_text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(BackendError::Protocol("malformed chunk size".to_string()));
        }
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| BackendError::Protocol("malformed chunk size".to_string()))?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        // ADR-107: truncated chunk → protocol error, not silent data loss.
        if rest.len() < size || rest.len() - size < 2 {
            return Err(BackendError::Protocol(format!(
                "chunked body truncated: declared {size} bytes, got {}",
                rest.len()
            )));
        }
        out.extend_from_slice(&rest[..size]);
        if &rest[size..size + 2] != b"\r\n" {
            return Err(BackendError::Protocol(
                "chunk data missing terminating CRLF".to_string(),
            ));
        }
        rest = &rest[size + 2..];
    }
    String::from_utf8(out).map_err(|_| {
        BackendError::Protocol("cloud backend response body is not valid UTF-8".to_string())
    })
}

/// Resolve the API key for a provider from the environment. The value is
/// trimmed so keys set via `export KEY=$(cat file)` or shell substitution
/// (which often append a trailing newline) still work correctly.
pub fn api_key_from_env(provider: Provider) -> Option<String> {
    std::env::var(provider.env_key())
        .ok()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
}

#[cfg(feature = "cloud")]
const MAX_CLOUD_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

#[cfg(any(feature = "cloud", test))]
fn read_capped<R: std::io::Read>(reader: R, limit: usize) -> Result<Vec<u8>, BackendError> {
    use std::io::Read;

    let mut limited = reader.take((limit + 1) as u64);
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|e| BackendError::Transport(e.to_string()))?;
    if out.len() > limit {
        return Err(BackendError::Protocol(format!(
            "cloud backend response exceeds the {limit}-byte read cap"
        )));
    }
    Ok(out)
}

#[cfg(feature = "cloud")]
pub use transport::HttpsCloudBackend;

#[cfg(feature = "cloud")]
mod transport {
    use super::*;
    use crate::backend::{Backend, CompletionResponse};
    use std::io::Write;
    use std::net::TcpStream;

    /// Cloud backend that performs real HTTPS requests (feature = "cloud").
    pub struct HttpsCloudBackend {
        provider: Provider,
        api_key: String,
        model: String,
        /// When true, inject Anthropic prompt-cache hints (IMP-18).
        cache_control: bool,
    }

    impl HttpsCloudBackend {
        pub fn new(provider: Provider, api_key: &str, model: &str) -> Self {
            Self {
                provider,
                api_key: api_key.to_string(),
                model: model.to_string(),
                cache_control: false,
            }
        }

        /// Build from environment; returns None if the API key is unset.
        pub fn from_env(provider: Provider, model: &str) -> Option<Self> {
            api_key_from_env(provider).map(|k| Self::new(provider, &k, model))
        }

        /// Enable Anthropic prompt-cache hints (IMP-18).
        pub fn with_cache_control(mut self, enabled: bool) -> Self {
            self.cache_control = enabled;
            self
        }
    }

    impl Backend for HttpsCloudBackend {
        fn name(&self) -> &str {
            "cloud"
        }

        fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, BackendError> {
            let host = self.provider.host();
            let path = self.provider.request_path(&self.model);
            let body = self.provider.build_body_opts(req, self.cache_control);
            let mut header_lines = String::new();
            for (k, v) in self.provider.headers(&self.api_key) {
                header_lines.push_str(&format!("{k}: {v}\r\n"));
            }
            let request = format!(
                "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\n{header_lines}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let raw = https_exchange(host, request.as_bytes())?;
            let (status, resp_body) = parse_http_response_bytes(&raw)?;
            if !(200..300).contains(&status) {
                let snippet: String = resp_body.chars().take(200).collect();
                return Err(http_status_error(
                    status,
                    format!("HTTP {status}: {snippet}"),
                ));
            }
            let (content, tool_calls, reported_prompt, reported_completion) =
                self.provider.parse_response_usage(&resp_body)?;
            let (prompt_tokens, completion_tokens) = crate::backend::usage_or_estimate(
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

        fn stream_complete(
            &self,
            req: &CompletionRequest,
            on_delta: &mut dyn FnMut(&str),
        ) -> Result<CompletionResponse, BackendError> {
            // Gemini streaming is a separate endpoint with its own event
            // shape; serve it from the buffered exchange and emit the full
            // text as one delta (IMP-73). The reply stays correct — clients
            // see one content chunk instead of many.
            if self.provider == Provider::Gemini {
                let resp = self.complete(req)?;
                if !resp.content.is_empty() {
                    on_delta(&resp.content);
                }
                return Ok(resp);
            }
            let host = self.provider.host();
            let path = self.provider.request_path(&self.model);
            // build_body_opts + stream flag; OpenAI also gets stream_options so
            // the backend sends a final usage chunk (ADR-173); Anthropic already
            // sends usage in message_delta and rejects stream_options (ADR-179).
            // cache_control hints apply here too (IMP-18).
            let mut body = self.provider.build_body_opts(req, self.cache_control);
            debug_assert!(body.ends_with('}'));
            body.pop();
            match self.provider {
                Provider::OpenAI => {
                    body.push_str(",\"stream\":true,\"stream_options\":{\"include_usage\":true}}");
                }
                Provider::Anthropic => {
                    body.push_str(",\"stream\":true}");
                }
                // Gemini returned early above (buffered exchange).
                Provider::Gemini => unreachable!(),
            }
            let body = body;
            let mut header_lines = String::new();
            for (k, v) in self.provider.headers(&self.api_key) {
                header_lines.push_str(&format!("{k}: {v}\r\n"));
            }
            let request = format!(
                "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\n{header_lines}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let mut stream = tls_send(host, request.as_bytes())?;
            let result = read_sse_body(&mut stream, self.provider, on_delta)?;
            // Use actual usage from the stream; fall back to estimate only if
            // the backend did not send a usage chunk (ADR-173).
            let (prompt_tokens, completion_tokens) = result.usage.unwrap_or_else(|| {
                (
                    crate::routing::estimate_tokens(&req.estimation_text()) as u64,
                    crate::routing::estimate_tokens(&result.content) as u64,
                )
            });
            Ok(CompletionResponse {
                content: result.content,
                model: self.model.clone(),
                prompt_tokens,
                completion_tokens,
                // Streamed tool_calls accumulated by read_sse_body (ADR-178).
                tool_calls: result.tool_calls,
            })
        }
    }

    /// Open a TLS connection to `host:443` and send `request`, returning the
    /// stream positioned to read the response. Shared by the buffered and
    /// streaming HTTPS paths so connect/handshake error handling exists once.
    fn tls_send(
        host: &str,
        request: &[u8],
    ) -> Result<native_tls::TlsStream<TcpStream>, BackendError> {
        let connector = native_tls::TlsConnector::new()
            .map_err(|e| BackendError::Transport(format!("tls init: {e}")))?;
        let tcp = TcpStream::connect((host, 443)).map_err(|e| {
            // Log the full hostname for the operator; sanitize the client-
            // facing message to avoid leaking internal topology (ADR-157).
            eprintln!("pasture: cloud backend connect {host}: {e}");
            BackendError::Transport(format!("cloud backend unreachable ({e})"))
        })?;
        let mut stream = connector
            .connect(host, tcp)
            .map_err(|e| BackendError::Transport(format!("tls handshake: {e}")))?;
        stream
            .write_all(request)
            .map_err(|e| BackendError::Transport(e.to_string()))?;
        Ok(stream)
    }

    /// Perform an HTTPS request over TLS, returning the raw framed response bytes.
    fn https_exchange(host: &str, request: &[u8]) -> Result<Vec<u8>, BackendError> {
        let stream = tls_send(host, request)?;
        read_capped(stream, MAX_CLOUD_RESPONSE_BYTES)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn test_anthropic_cached_prompt_tokens_are_counted() {
        // ADR-254: with prompt caching active (which PASTURE_CACHE_CONTROL=1
        // turns on), Anthropic bills most of the prompt under
        // cache_creation/cache_read and leaves only the remainder in
        // input_tokens. Counting input_tokens alone undercounted this example
        // by 1025x, silently defeating the token-denominated budget guard.
        let body = r#"{"content":[{"type":"text","text":"hi"}],
          "usage":{"input_tokens":12,"cache_creation_input_tokens":4096,
                   "cache_read_input_tokens":8192,"output_tokens":40}}"#;
        let (_c, _t, p, c) = Provider::Anthropic.parse_response(body).unwrap();
        assert_eq!(
            p,
            12 + 4096 + 8192,
            "all prompt-side tokens must be counted"
        );
        assert_eq!(c, 40);
    }

    #[test]
    fn test_anthropic_usage_without_cache_fields_unchanged() {
        // No caching in play: behaviour must be exactly as before.
        let body = r#"{"content":[{"type":"text","text":"hi"}],
          "usage":{"input_tokens":31,"output_tokens":7}}"#;
        let (_c, _t, p, c) = Provider::Anthropic.parse_response(body).unwrap();
        assert_eq!((p, c), (31, 7));
    }

    #[test]
    fn test_anthropic_stream_counts_cached_prompt_tokens() {
        // Same fix on the streaming path (message_start carries the usage).
        let line = r#"data: {"type":"message_start","message":{"usage":{"input_tokens":5,"cache_creation_input_tokens":100,"cache_read_input_tokens":900}}}"#;
        match Provider::Anthropic.parse_stream_line(line) {
            Some(OpenAiStreamEvent::Usage(p, c)) => {
                assert_eq!(p, 1005, "cached prompt tokens must be included");
                assert_eq!(c, 0);
            }
            other => panic!("expected Usage, got {other:?}"),
        }
    }
    use super::*;
    use crate::backend::Message;

    fn req() -> CompletionRequest {
        CompletionRequest {
            model: "test-model".to_string(),
            messages: vec![Message {
                role: "user".to_string(),
                content: "hi".to_string(),
                ..Default::default()
            }],
            stream: false,
            has_tools: false,
            sampling: Default::default(),
        }
    }

    #[test]
    fn test_provider_from_str() {
        assert_eq!(Provider::from_name("openai"), Some(Provider::OpenAI));
        assert_eq!(Provider::from_name("claude"), Some(Provider::Anthropic));
        assert_eq!(Provider::from_name("bogus"), None);
    }

    #[test]
    fn test_openai_body_and_headers() {
        let b = Provider::OpenAI.build_body(&req());
        assert!(b.contains("\"model\":\"test-model\""));
        assert!(b.contains("\"role\":\"user\""));
        let h = Provider::OpenAI.headers("KEY");
        assert_eq!(h[0].0, "Authorization");
        assert_eq!(h[0].1, "Bearer KEY");
    }

    #[test]
    fn test_anthropic_body_and_headers() {
        let b = Provider::Anthropic.build_body(&req());
        assert!(b.contains("\"max_tokens\""));
        let h = Provider::Anthropic.headers("KEY");
        assert!(h.iter().any(|(k, v)| k == "x-api-key" && v == "KEY"));
        assert!(h.iter().any(|(k, _)| k == "anthropic-version"));
    }

    #[test]
    fn test_gemini_name_path_and_headers() {
        assert_eq!(Provider::from_name("gemini"), Some(Provider::Gemini));
        assert_eq!(Provider::from_name("google"), Some(Provider::Gemini));
        assert_eq!(Provider::Gemini.host(), "generativelanguage.googleapis.com");
        assert_eq!(
            Provider::Gemini.request_path("gemini-2.0-flash"),
            "/v1beta/models/gemini-2.0-flash:generateContent"
        );
        // The other providers keep their static paths.
        assert_eq!(
            Provider::OpenAI.request_path("gpt-4o"),
            "/v1/chat/completions"
        );
        let h = Provider::Gemini.headers("KEY");
        assert!(h.iter().any(|(k, v)| k == "x-goog-api-key" && v == "KEY"));
        assert_eq!(Provider::Gemini.env_key(), "PASTURE_GEMINI_API_KEY");
    }

    #[test]
    fn test_gemini_body_shape() {
        let b = Provider::Gemini.build_body(&req());
        let v = parse(&b).expect("gemini body is valid JSON");
        let contents = v.get("contents").and_then(|c| c.as_array()).unwrap();
        assert_eq!(contents.len(), 1);
        assert_eq!(
            contents[0].get("role").and_then(|r| r.as_str()),
            Some("user")
        );
        assert_eq!(
            contents[0]
                .get("parts")
                .and_then(|p| p.as_array())
                .and_then(|a| a.first())
                .and_then(|p| p.get("text"))
                .and_then(|t| t.as_str()),
            Some("hi")
        );
        // The model is in the URL for Gemini, never in the body.
        assert!(v.get("model").is_none(), "{b}");
    }

    #[test]
    fn test_gemini_body_system_and_sampling() {
        let mut r = req();
        r.messages.insert(
            0,
            Message {
                role: "system".to_string(),
                content: "be terse".to_string(),
                ..Default::default()
            },
        );
        r.sampling.temperature = Some(0.5);
        r.sampling.max_tokens = Some(77);
        r.sampling.stop = vec!["halt".to_string()];
        let b = Provider::Gemini.build_body(&r);
        let v = parse(&b).expect("valid JSON");
        assert_eq!(
            v.get("systemInstruction")
                .and_then(|s| s.get("parts"))
                .and_then(|p| p.as_array())
                .and_then(|a| a.first())
                .and_then(|p| p.get("text"))
                .and_then(|t| t.as_str()),
            Some("be terse")
        );
        let gen = v.get("generationConfig").expect("generationConfig");
        assert_eq!(
            gen.get("maxOutputTokens").and_then(|x| x.as_f64()),
            Some(77.0)
        );
        assert_eq!(gen.get("temperature").and_then(|x| x.as_f64()), Some(0.5));
        assert!(b.contains("\"stopSequences\":[\"halt\"]"), "{b}");
    }

    #[test]
    fn test_gemini_body_tools_translation() {
        let mut r = req();
        r.has_tools = true;
        r.sampling.tools = parse(
            r#"[{"type":"function","function":{"name":"get_weather","description":"d","parameters":{"type":"object","properties":{"city":{"type":"string"}}}}}]"#,
        )
        .ok();
        r.sampling.tool_choice =
            parse(r#"{"type":"function","function":{"name":"get_weather"}}"#).ok();
        let b = Provider::Gemini.build_body(&r);
        let v = parse(&b).expect("valid JSON");
        let decl = v
            .get("tools")
            .and_then(|t| t.as_array())
            .and_then(|a| a.first())
            .and_then(|t| t.get("functionDeclarations"))
            .and_then(|d| d.as_array())
            .and_then(|a| a.first())
            .expect("functionDeclarations[0]");
        assert_eq!(
            decl.get("name").and_then(|x| x.as_str()),
            Some("get_weather")
        );
        assert!(
            decl.get("parameters").is_some(),
            "parameters carried across"
        );
        let cfg = v
            .get("toolConfig")
            .and_then(|t| t.get("functionCallingConfig"))
            .expect("functionCallingConfig");
        assert_eq!(cfg.get("mode").and_then(|x| x.as_str()), Some("ANY"));
    }

    #[test]
    fn test_gemini_body_tool_history() {
        // Assistant functionCall + user functionResponse, with the response's
        // function name recovered from the earlier call (Gemini requires it).
        let mut r = req();
        r.messages = vec![
            Message {
                role: "user".to_string(),
                content: "weather?".to_string(),
                ..Default::default()
            },
            Message {
                role: "assistant".to_string(),
                content: String::new(),
                tool_calls_json: Some(
                    r#"[{"id":"gemini_call_0","type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"Osaka\"}"}}]"#
                        .to_string(),
                ),
                ..Default::default()
            },
            Message {
                role: "tool".to_string(),
                content: "sunny".to_string(),
                tool_call_id: Some("gemini_call_0".to_string()),
                ..Default::default()
            },
        ];
        let b = Provider::Gemini.build_body(&r);
        let v = parse(&b).expect("valid JSON");
        let contents = v.get("contents").and_then(|c| c.as_array()).unwrap();
        assert_eq!(contents.len(), 3);
        assert_eq!(
            contents[1].get("role").and_then(|x| x.as_str()),
            Some("model")
        );
        let fc = contents[1]
            .get("parts")
            .and_then(|p| p.as_array())
            .and_then(|a| a.first())
            .and_then(|p| p.get("functionCall"))
            .expect("functionCall part");
        assert_eq!(fc.get("name").and_then(|x| x.as_str()), Some("get_weather"));
        assert_eq!(
            fc.get("args")
                .and_then(|a| a.get("city"))
                .and_then(|x| x.as_str()),
            Some("Osaka")
        );
        let fr = contents[2]
            .get("parts")
            .and_then(|p| p.as_array())
            .and_then(|a| a.first())
            .and_then(|p| p.get("functionResponse"))
            .expect("functionResponse part");
        assert_eq!(fr.get("name").and_then(|x| x.as_str()), Some("get_weather"));
        assert_eq!(
            fr.get("response")
                .and_then(|x| x.get("result"))
                .and_then(|x| x.as_str()),
            Some("sunny")
        );
    }

    #[test]
    fn test_parse_gemini_response() {
        let body = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"hello"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":3,"totalTokenCount":8}}"#;
        let (c, tc, p, comp) = Provider::Gemini.parse_response(body).unwrap();
        assert_eq!(c, "hello");
        assert_eq!(tc, None);
        assert_eq!((p, comp), (5, 3));
    }

    #[test]
    fn test_parse_gemini_response_function_call() {
        let body = r#"{"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"get_weather","args":{"city":"Osaka"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":9,"candidatesTokenCount":4}}"#;
        let (c, tc, p, comp) = Provider::Gemini.parse_response(body).unwrap();
        assert_eq!(c, "");
        let tc = tc.expect("tool_calls must be extracted");
        assert!(tc.contains("\"name\":\"get_weather\""), "{tc}");
        assert!(tc.contains("\"id\":\"gemini_call_0\""), "{tc}");
        assert!(tc.contains("Osaka"), "{tc}");
        assert_eq!((p, comp), (9, 4));
    }

    #[test]
    fn test_parse_openai_response() {
        let body = r#"{"choices":[{"message":{"role":"assistant","content":"hello"}}],"usage":{"prompt_tokens":5,"completion_tokens":3}}"#;
        let (c, tc, p, comp) = Provider::OpenAI.parse_response(body).unwrap();
        assert_eq!(c, "hello");
        assert_eq!(tc, None);
        assert_eq!((p, comp), (5, 3));
    }

    #[test]
    fn test_parse_openai_response_missing_usage_is_absent_not_zero() {
        // Absence and a measured zero must remain distinguishable: absence
        // falls back to the deterministic estimate, while a reported zero is
        // authoritative and must not be overwritten.
        let body = r#"{"choices":[{"message":{"role":"assistant","content":"hello"}}]}"#;
        let (_c, _tc, p, comp) = Provider::OpenAI.parse_response_usage(body).unwrap();
        assert_eq!((p, comp), (None, None));
    }

    #[test]
    fn test_parse_openai_response_tool_calls() {
        // ADR-177: a tool-call response has content:null and a tool_calls array.
        let body = r#"{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"{}"}}]}}],"usage":{"prompt_tokens":8,"completion_tokens":4}}"#;
        let (c, tc, p, comp) = Provider::OpenAI.parse_response(body).unwrap();
        assert_eq!(c, "", "content is empty for a pure tool call");
        assert!(tc.is_some(), "tool_calls must be surfaced");
        assert!(tc.unwrap().contains("get_weather"));
        assert_eq!((p, comp), (8, 4));
    }

    #[test]
    fn test_parse_anthropic_response() {
        let body = r#"{"content":[{"type":"text","text":"hi there"}],"usage":{"input_tokens":7,"output_tokens":2}}"#;
        let (c, tc, p, comp) = Provider::Anthropic.parse_response(body).unwrap();
        assert_eq!(c, "hi there");
        assert_eq!(tc, None);
        assert_eq!((p, comp), (7, 2));
    }

    #[test]
    fn test_parse_anthropic_response_tool_use() {
        // ADR-179: a pure tool_use response has no text block; tool_calls must
        // be extracted and serialised in OpenAI format.
        let body = r#"{"content":[{"type":"tool_use","id":"toolu_01","name":"get_weather","input":{"location":"SF"}}],"usage":{"input_tokens":10,"output_tokens":5}}"#;
        let (c, tc, p, comp) = Provider::Anthropic.parse_response(body).unwrap();
        assert_eq!(c, "", "no text block → empty content");
        let tc = tc.expect("tool_calls must be extracted");
        assert!(tc.contains("\"name\":\"get_weather\""), "{tc}");
        assert!(tc.contains("\"id\":\"toolu_01\""), "{tc}");
        assert!(tc.contains("\"type\":\"function\""), "{tc}");
        // input is re-serialised as the arguments JSON string
        assert!(tc.contains("location"), "{tc}");
        assert_eq!((p, comp), (10, 5));
    }

    #[test]
    fn test_parse_anthropic_response_mixed_text_and_tool_use() {
        // ADR-179: a mixed response has both text and tool_use blocks.
        let body = r#"{"content":[{"type":"text","text":"Let me check."},{"type":"tool_use","id":"toolu_02","name":"search","input":{"q":"rust"}}],"usage":{"input_tokens":8,"output_tokens":6}}"#;
        let (c, tc, _p, _comp) = Provider::Anthropic.parse_response(body).unwrap();
        assert_eq!(c, "Let me check.");
        let tc = tc.expect("tool_calls present in mixed response");
        assert!(tc.contains("\"name\":\"search\""), "{tc}");
    }

    #[test]
    fn test_anthropic_body_translates_tools_to_anthropic_format() {
        // ADR-179: when sampling.tools is set, the Anthropic body must contain
        // "input_schema" (Anthropic format), not "parameters" (OpenAI format).
        let mut r = req();
        r.sampling.tools = Some(crate::json::parse(
            r#"[{"type":"function","function":{"name":"get_weather","description":"Get the weather","parameters":{"type":"object","properties":{"location":{"type":"string"}}}}}]"#,
        ).unwrap());
        let b = Provider::Anthropic.build_body(&r);
        assert!(
            b.contains("\"input_schema\""),
            "Anthropic format uses input_schema, not parameters: {b}"
        );
        assert!(
            !b.contains("\"parameters\""),
            "parameters must be renamed to input_schema: {b}"
        );
        assert!(b.contains("\"name\":\"get_weather\""), "{b}");
        assert!(b.contains("\"description\":\"Get the weather\""), "{b}");
        assert!(crate::json::parse(&b).is_ok(), "valid JSON: {b}");
    }

    #[test]
    fn test_anthropic_body_no_tools_when_absent() {
        // ADR-179: no tools in sampling → no tools field in Anthropic body.
        let b = Provider::Anthropic.build_body(&req());
        assert!(!b.contains("\"tools\""), "{b}");
    }

    #[test]
    fn test_build_body_stream_anthropic_no_stream_options() {
        // ADR-179: Anthropic rejects stream_options; only "stream":true should be added.
        let b = Provider::Anthropic.build_body_stream(&req());
        assert!(b.contains("\"stream\":true"), "{b}");
        assert!(
            !b.contains("stream_options"),
            "stream_options is OpenAI-only: {b}"
        );
        assert!(crate::json::parse(&b).is_ok(), "valid JSON: {b}");
    }

    #[test]
    fn test_build_body_stream_openai_still_includes_stream_options() {
        // ADR-179: OpenAI path must not regress — it still needs stream_options.include_usage.
        let b = Provider::OpenAI.build_body_stream(&req());
        assert!(b.contains("\"stream\":true"), "{b}");
        assert!(b.contains("\"stream_options\""), "{b}");
        assert!(b.contains("\"include_usage\":true"), "{b}");
        assert!(crate::json::parse(&b).is_ok(), "valid JSON: {b}");
    }

    #[test]
    fn test_parse_anthropic_stream_line_tool_use_start() {
        // ADR-179: content_block_start with tool_use emits a ToolCallDelta with id+name.
        let line = r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_01","name":"get_weather","input":{}}}"#;
        match parse_anthropic_stream_line(line) {
            Some(OpenAiStreamEvent::ToolCallDelta(frag)) => {
                assert!(frag.contains("\"name\":\"get_weather\""), "{frag}");
                assert!(frag.contains("\"id\":\"toolu_01\""), "{frag}");
                assert!(frag.contains("\"index\":0"), "{frag}");
                assert!(crate::json::parse(&frag).is_ok(), "valid JSON: {frag}");
            }
            other => panic!("expected ToolCallDelta, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_anthropic_stream_line_input_json_delta() {
        // ADR-179: content_block_delta with input_json_delta emits a ToolCallDelta
        // with the partial_json fragment as the arguments value.
        let line = r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"loc"}}"#;
        match parse_anthropic_stream_line(line) {
            Some(OpenAiStreamEvent::ToolCallDelta(frag)) => {
                assert!(frag.contains("\"arguments\""), "{frag}");
                assert!(frag.contains("\"index\":0"), "{frag}");
                assert!(crate::json::parse(&frag).is_ok(), "valid JSON: {frag}");
            }
            other => panic!("expected ToolCallDelta, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_anthropic_stream_line_text_block_start_ignored() {
        // ADR-179: content_block_start with type=text yields None (text arrives in delta).
        let line = r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#;
        assert_eq!(parse_anthropic_stream_line(line), None);
    }

    #[test]
    fn test_anthropic_body_translates_tool_choice_auto() {
        // ADR-180: tool_choice:"auto" → {"type":"auto"}
        let mut r = req();
        r.sampling.tools = Some(
            crate::json::parse(r#"[{"type":"function","function":{"name":"f","parameters":{}}}]"#)
                .unwrap(),
        );
        r.sampling.tool_choice = Some(crate::json::parse(r#""auto""#).unwrap());
        let b = Provider::Anthropic.build_body(&r);
        assert!(b.contains("\"tool_choice\":{\"type\":\"auto\"}"), "{b}");
        assert!(crate::json::parse(&b).is_ok(), "valid JSON: {b}");
    }

    #[test]
    fn test_anthropic_body_translates_tool_choice_required() {
        // ADR-180: tool_choice:"required" → {"type":"any"}
        let mut r = req();
        r.sampling.tools = Some(
            crate::json::parse(r#"[{"type":"function","function":{"name":"f","parameters":{}}}]"#)
                .unwrap(),
        );
        r.sampling.tool_choice = Some(crate::json::parse(r#""required""#).unwrap());
        let b = Provider::Anthropic.build_body(&r);
        assert!(b.contains("\"tool_choice\":{\"type\":\"any\"}"), "{b}");
        assert!(crate::json::parse(&b).is_ok(), "valid JSON: {b}");
    }

    #[test]
    fn test_anthropic_body_translates_tool_choice_named_function() {
        // ADR-180: {"type":"function","function":{"name":"get_weather"}} → {"type":"tool","name":"get_weather"}
        let mut r = req();
        r.sampling.tools = Some(
            crate::json::parse(
                r#"[{"type":"function","function":{"name":"get_weather","parameters":{}}}]"#,
            )
            .unwrap(),
        );
        r.sampling.tool_choice = Some(
            crate::json::parse(r#"{"type":"function","function":{"name":"get_weather"}}"#).unwrap(),
        );
        let b = Provider::Anthropic.build_body(&r);
        assert!(
            b.contains("\"tool_choice\":{\"type\":\"tool\",\"name\":\"get_weather\"}"),
            "{b}"
        );
        assert!(crate::json::parse(&b).is_ok(), "valid JSON: {b}");
    }

    #[test]
    fn test_anthropic_body_no_tool_choice_when_no_tools() {
        // ADR-180: tool_choice is only emitted when tools are also present (Anthropic requires both).
        let mut r = req();
        r.sampling.tool_choice = Some(crate::json::parse(r#""auto""#).unwrap());
        // No tools set
        let b = Provider::Anthropic.build_body(&r);
        assert!(!b.contains("\"tool_choice\""), "{b}");
    }

    #[test]
    fn test_read_sse_body_anthropic_tool_use_stream() {
        // ADR-179: full Anthropic tool-use SSE stream assembles tool_calls correctly.
        let resp = "HTTP/1.1 200 OK\r\n\r\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":1}}}\n\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01\",\"name\":\"get_weather\",\"input\":{}}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"location\\\"\"}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\": \\\"SF\\\"}\" }}\n\n\
data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":15}}\n\n\
data: {\"type\":\"message_stop\"}\n\n";
        let mut cur = std::io::Cursor::new(resp.as_bytes().to_vec());
        let r = read_sse_body(&mut cur, Provider::Anthropic, &mut |_| {}).unwrap();
        assert_eq!(r.content, "", "pure tool_use has empty text content");
        let tc = r
            .tool_calls
            .expect("tool_calls accumulated from Anthropic stream");
        assert!(tc.contains("\"name\":\"get_weather\""), "{tc}");
        assert!(tc.contains("\"id\":\"toolu_01\""), "{tc}");
        // arguments: the two partial_json fragments concatenated
        assert!(tc.contains("location"), "{tc}");
        assert_eq!(
            r.usage,
            Some((20, 15)),
            "usage from message_start+message_delta"
        );
    }

    #[test]
    fn test_parse_response_missing_content_errors() {
        assert!(Provider::OpenAI
            .parse_response(r#"{"choices":[]}"#)
            .is_err());
    }

    #[test]
    fn test_parse_response_surfaces_server_error() {
        let body =
            r#"{"error":{"message":"model 'foo' not found","type":"invalid_request_error"}}"#;
        let err = Provider::OpenAI.parse_response(body).unwrap_err();
        assert!(err.to_string().contains("model 'foo' not found"), "{err}");
    }

    #[test]
    fn test_parse_response_surfaces_string_error() {
        let body = r#"{"error":"bad request"}"#;
        let err = Provider::Anthropic.parse_response(body).unwrap_err();
        assert!(err.to_string().contains("bad request"), "{err}");
    }

    #[test]
    fn test_build_body_logprobs_sets_flag() {
        let b = Provider::OpenAI.build_body_logprobs(&req());
        assert!(b.contains("\"logprobs\":true"), "{b}");
        assert!(crate::json::parse(&b).is_ok());
    }

    #[test]
    fn test_mean_logprob_from_openai() {
        let body = r#"{"choices":[{"logprobs":{"content":[{"logprob":-0.1},{"logprob":-0.3}]}}]}"#;
        let m = mean_logprob_from_openai(body).unwrap();
        assert!((m - (-0.2)).abs() < 1e-9, "{m}");
        // Absent logprobs -> None.
        assert_eq!(
            mean_logprob_from_openai(r#"{"choices":[{"message":{"content":"hi"}}]}"#),
            None
        );
    }

    #[test]
    fn test_build_body_stream_sets_flag() {
        let b = Provider::OpenAI.build_body_stream(&req());
        assert!(b.contains("\"stream\":true"), "{b}");
        assert!(b.contains("\"model\":\"test-model\""));
        // Still valid JSON.
        assert!(crate::json::parse(&b).is_ok());
    }

    #[test]
    fn test_openai_body_threads_sampling() {
        let mut r = req();
        r.sampling = crate::backend::SamplingParams {
            temperature: Some(0.0),
            max_tokens: Some(256),
            ..Default::default()
        };
        let b = Provider::OpenAI.build_body(&r);
        assert!(b.contains("\"temperature\":0"), "{b}");
        assert!(b.contains("\"max_tokens\":256"), "{b}");
        assert!(crate::json::parse(&b).is_ok(), "{b}");
    }

    #[test]
    fn test_anthropic_body_honors_max_tokens_override() {
        let mut r = req();
        r.sampling = crate::backend::SamplingParams {
            max_tokens: Some(50),
            temperature: Some(0.3),
            stop: vec!["END".to_string()],
            ..Default::default()
        };
        let b = Provider::Anthropic.build_body(&r);
        assert!(b.contains("\"max_tokens\":50"), "{b}");
        assert!(!b.contains("\"max_tokens\":1024"), "{b}");
        assert!(b.contains("\"temperature\":0.3"), "{b}");
        // Anthropic uses stop_sequences, not stop.
        assert!(b.contains("\"stop_sequences\":[\"END\"]"), "{b}");
        assert!(crate::json::parse(&b).is_ok(), "{b}");
    }

    #[test]
    fn test_anthropic_body_default_max_tokens_when_absent() {
        let b = Provider::Anthropic.build_body(&req());
        assert!(b.contains("\"max_tokens\":1024"), "{b}");
    }

    #[test]
    fn test_parse_openai_stream_line() {
        let d = r#"data: {"choices":[{"delta":{"content":"He"}}]}"#;
        assert_eq!(
            parse_openai_stream_line(d),
            Some(OpenAiStreamEvent::Delta("He".to_string()))
        );
        assert_eq!(
            parse_openai_stream_line("data: [DONE]"),
            Some(OpenAiStreamEvent::Done)
        );
        assert_eq!(parse_openai_stream_line(""), None);
        assert_eq!(
            parse_openai_stream_line(r#"data: {"choices":[{"delta":{}}]}"#),
            None
        );
    }

    #[test]
    fn test_parse_anthropic_stream_line() {
        let d = r#"data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"Hi"}}"#;
        assert_eq!(
            parse_anthropic_stream_line(d),
            Some(OpenAiStreamEvent::Delta("Hi".to_string()))
        );
        assert_eq!(
            parse_anthropic_stream_line(r#"data: {"type":"message_stop"}"#),
            Some(OpenAiStreamEvent::Done)
        );
        assert_eq!(
            parse_anthropic_stream_line(r#"data: {"type":"message_start"}"#),
            None
        );
    }

    #[test]
    fn test_read_sse_body_openai() {
        let resp =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n\
data: {\"choices\":[{\"delta\":{\"content\":\", world\"}}]}\n\n\
data: [DONE]\n\n";
        let mut cur = std::io::Cursor::new(resp.as_bytes().to_vec());
        let mut got = String::new();
        let r = read_sse_body(&mut cur, Provider::OpenAI, &mut |d| got.push_str(d)).unwrap();
        assert_eq!(r.content, "Hello, world");
        assert_eq!(got, "Hello, world"); // deltas were delivered incrementally
        assert_eq!(r.usage, None); // no usage chunk in this stream
        assert_eq!(r.tool_calls, None);
    }

    #[test]
    fn test_read_sse_body_openai_usage_chunk() {
        // ADR-173: usage chunk with empty choices carries prompt+completion tokens.
        let resp =
            "HTTP/1.1 200 OK\r\n\r\n\
data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"total_tokens\":7}}\n\n\
data: [DONE]\n\n";
        let mut cur = std::io::Cursor::new(resp.as_bytes().to_vec());
        let r = read_sse_body(&mut cur, Provider::OpenAI, &mut |_| {}).unwrap();
        assert_eq!(r.content, "hi");
        assert_eq!(r.usage, Some((5, 2)));
    }

    #[test]
    fn test_read_sse_body_eof_before_done_is_protocol_error() {
        let resp = "HTTP/1.1 200 OK\r\n\r\n\
data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
        let mut cur = std::io::Cursor::new(resp.as_bytes().to_vec());
        let mut got = String::new();
        let err = read_sse_body(&mut cur, Provider::OpenAI, &mut |d| got.push_str(d)).unwrap_err();
        assert_eq!(got, "partial");
        match err {
            crate::backend::BackendError::Protocol(m) => {
                assert!(m.contains("stream ended before completion"), "{m}")
            }
            other => panic!("expected protocol error, got {other}"),
        }
    }

    #[test]
    fn test_read_sse_body_openai_tool_calls() {
        // ADR-178: streamed tool_call fragments accumulate into a complete array;
        // content is empty for a pure tool call.
        let resp = "HTTP/1.1 200 OK\r\n\r\n\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"\"}}]}}]}\n\n\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"loc\"}}]}}]}\n\n\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\":\\\"SF\\\"}\"}}]}}]}\n\n\
data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
data: [DONE]\n\n";
        let mut cur = std::io::Cursor::new(resp.as_bytes().to_vec());
        let r = read_sse_body(&mut cur, Provider::OpenAI, &mut |_| {}).unwrap();
        assert_eq!(r.content, "", "pure tool call has empty content");
        let tc = r.tool_calls.expect("tool_calls accumulated");
        assert!(tc.contains("\"name\":\"get_weather\""), "{tc}");
        assert!(tc.contains("\"id\":\"call_1\""), "{tc}");
        // arguments concatenated across fragments
        assert!(tc.contains("{\\\"loc\\\":\\\"SF\\\"}"), "{tc}");
    }

    #[test]
    fn test_read_sse_body_anthropic_and_chunk_lines_ignored() {
        // Interleave a chunked-size line ("1a") to prove non-data lines are skipped.
        let resp = "HTTP/1.1 200 OK\r\n\r\n\
1a\n\
data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"A\"}}\n\n\
data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"B\"}}\n\n\
data: {\"type\":\"message_stop\"}\n\n";
        let mut cur = std::io::Cursor::new(resp.as_bytes().to_vec());
        let r = read_sse_body(&mut cur, Provider::Anthropic, &mut |_| {}).unwrap();
        assert_eq!(r.content, "AB");
    }

    #[test]
    fn test_read_sse_body_anthropic_usage_split_across_events() {
        // ADR-175: input_tokens arrives in message_start, output_tokens in the
        // final message_delta. The two partial Usage events must merge to (in, out).
        let resp = "HTTP/1.1 200 OK\r\n\r\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\n\
data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":42}}\n\n\
data: {\"type\":\"message_stop\"}\n\n";
        let mut cur = std::io::Cursor::new(resp.as_bytes().to_vec());
        let r = read_sse_body(&mut cur, Provider::Anthropic, &mut |_| {}).unwrap();
        assert_eq!(r.content, "hi");
        // input from message_start; output from message_delta (NOT the placeholder 1).
        assert_eq!(r.usage, Some((25, 42)));
    }

    #[test]
    fn test_tool_call_accumulator_empty_and_merge() {
        // Empty → None.
        assert_eq!(ToolCallAccumulator::default().finish(), None);
        // Two indexed calls, arguments split across fragments.
        let mut acc = ToolCallAccumulator::default();
        acc.push(r#"[{"index":0,"id":"a","type":"function","function":{"name":"f","arguments":"{\"x\":"}}]"#);
        acc.push(r#"[{"index":0,"function":{"arguments":"1}"}}]"#);
        acc.push(
            r#"[{"index":1,"id":"b","type":"function","function":{"name":"g","arguments":"{}"}}]"#,
        );
        let out = acc.finish().unwrap();
        let v = parse(&out).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 2, "{out}");
        assert_eq!(arr[0].get("id").and_then(|x| x.as_str()), Some("a"));
        assert!(out.contains("\"name\":\"f\""), "{out}");
        // arguments concatenated in order
        assert!(out.contains("{\\\"x\\\":1}"), "{out}");
        assert_eq!(arr[1].get("id").and_then(|x| x.as_str()), Some("b"));
    }

    #[test]
    fn test_tool_call_delta_event_parsed() {
        // ADR-178: a delta.tool_calls line is surfaced as a ToolCallDelta event.
        let line = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"f","arguments":""}}]}}]}"#;
        match parse_openai_stream_line(line) {
            Some(OpenAiStreamEvent::ToolCallDelta(frag)) => {
                assert!(frag.contains("\"name\":\"f\""), "{frag}");
            }
            other => panic!("expected ToolCallDelta, got {other:?}"),
        }
    }

    #[test]
    fn test_anthropic_stream_line_usage_events() {
        // message_start → Usage(input, 0); message_delta → Usage(0, output).
        assert_eq!(
            parse_anthropic_stream_line(
                "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7,\"output_tokens\":1}}}"
            ),
            Some(OpenAiStreamEvent::Usage(7, 0))
        );
        assert_eq!(
            parse_anthropic_stream_line(
                "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":13}}"
            ),
            Some(OpenAiStreamEvent::Usage(0, 13))
        );
    }

    #[test]
    fn test_read_sse_body_error_status() {
        let resp = "HTTP/1.1 401 Unauthorized\r\n\r\n{\"error\":{\"message\":\"bad key\"}}";
        let mut cur = std::io::Cursor::new(resp.as_bytes().to_vec());
        let err = read_sse_body(&mut cur, Provider::OpenAI, &mut |_| {}).unwrap_err();
        assert!(err.to_string().contains("401"), "{err}");
    }

    #[test]
    fn test_read_sse_body_error_body_read_is_capped() {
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
        let body = "x".repeat(MAX_ERROR_SNIPPET_READ_BYTES * 3);
        let response = format!("{headers}{body}");
        let mut reader = CountingCursor {
            inner: std::io::Cursor::new(response.into_bytes()),
            bytes_read: 0,
        };

        let err = read_sse_body(&mut reader, Provider::OpenAI, &mut |_| {}).unwrap_err();
        assert_eq!(
            reader.bytes_read,
            headers.len() + MAX_ERROR_SNIPPET_READ_BYTES,
            "the error body read must stop at the cap"
        );
        let prefix = "transport error: HTTP 500: ";
        let msg = err.to_string();
        assert!(msg.starts_with(prefix), "{msg}");
        assert_eq!(msg[prefix.len()..].chars().count(), 200);
    }

    #[test]
    fn test_http_status_error_5xx_is_retryable() {
        use crate::backend::is_retryable;
        // 5xx -> Transport (retryable, IMP-9); 4xx -> Protocol (not).
        assert!(is_retryable(&http_status_error(503, "x".into())));
        assert!(is_retryable(&http_status_error(500, "x".into())));
        assert!(!is_retryable(&http_status_error(401, "x".into())));
        assert!(!is_retryable(&http_status_error(400, "x".into())));
    }

    #[test]
    fn test_read_sse_body_5xx_is_transport() {
        use crate::backend::is_retryable;
        let resp = "HTTP/1.1 503 Service Unavailable\r\n\r\n{\"error\":\"busy\"}";
        let mut cur = std::io::Cursor::new(resp.as_bytes().to_vec());
        let err = read_sse_body(&mut cur, Provider::OpenAI, &mut |_| {}).unwrap_err();
        assert!(is_retryable(&err), "503 should be retryable: {err}");
    }

    #[test]
    fn test_parse_http_response_content_length() {
        let raw = "HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"ok\":true}";
        let (status, body) = parse_http_response(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, "{\"ok\":true}");
    }

    #[test]
    fn test_parse_http_response_content_length_mismatch_is_protocol_error() {
        for declared in [12, 10] {
            let raw =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {declared}\r\n\r\n{{\"ok\":true}}");
            match parse_http_response(&raw) {
                Err(BackendError::Protocol(m)) => {
                    assert!(m.contains("Content-Length mismatch"), "{m}")
                }
                other => panic!("expected Content-Length protocol error, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_parse_http_response_close_delimited_without_length_still_succeeds() {
        let raw = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"ok\":true}";
        let (status, body) = parse_http_response(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, "{\"ok\":true}");
    }

    #[test]
    fn test_parse_http_response_indeterminate_length_framing_is_protocol_error() {
        for raw in [
            "HTTP/1.1 200 OK\r\nContent-Length: nope\r\n\r\n{\"ok\":true}",
            "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nContent-Length: 12\r\n\r\n{\"ok\":true}",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 4\r\n\r\n0\r\n\r\n",
        ] {
            match parse_http_response(raw) {
                Err(BackendError::Protocol(_)) => {}
                other => panic!("expected framing protocol error, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_parse_http_response_chunked() {
        // Two chunks: "Hello" (5) and " world" (6), then terminating 0 chunk.
        let raw = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nHello\r\n6\r\n world\r\n0\r\n\r\n";
        let (status, body) = parse_http_response(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, "Hello world");
    }

    #[test]
    fn test_parse_http_response_bytes_chunked_multibyte_split() {
        // Chunk boundaries are byte positions and may split a UTF-8 sequence.
        // The reassembled entity, not either chunk alone, is the Unicode text.
        let eacute = "é".as_bytes();
        assert_eq!(eacute.len(), 2);
        let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n".to_vec();
        raw.push(eacute[0]);
        raw.extend_from_slice(b"\r\n1\r\n");
        raw.push(eacute[1]);
        raw.extend_from_slice(b"\r\n0\r\n\r\n");
        let (status, body) = parse_http_response_bytes(&raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, "é");
    }

    #[test]
    fn test_parse_http_response_bytes_invalid_utf8_body_is_protocol_error() {
        let mut body = br#"{"ok":"#.to_vec();
        body.push(0xff);
        body.push(b'}');
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
        let mut raw = head.into_bytes();
        raw.extend_from_slice(&body);
        match parse_http_response_bytes(&raw) {
            Err(BackendError::Protocol(m)) => assert!(m.contains("UTF-8"), "{m}"),
            other => panic!("expected invalid-UTF-8 protocol error, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_http_response_status_error() {
        let raw = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\n\r\n{}";
        let (status, _) = parse_http_response(raw).unwrap();
        assert_eq!(status, 401);
    }

    #[test]
    fn test_dechunk_single() {
        let raw =
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nb\r\nhello world\r\n0\r\n\r\n";
        let (_, body) = parse_http_response(raw).unwrap();
        assert_eq!(body, "hello world");
    }

    #[test]
    fn test_dechunk_truncated_returns_error() {
        // ADR-107: a chunked body that declares more bytes than are present must
        // return a protocol error, not silently return partial data.
        // "a\r\n" declares 10 bytes but only 5 ("hello") follow.
        let raw = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\na\r\nhello";
        let err = parse_http_response(raw);
        assert!(
            err.is_err(),
            "truncated chunk must be an error, not silent partial data"
        );
    }

    #[test]
    fn test_api_key_from_env_trims_whitespace() {
        // api_key_from_env must strip surrounding whitespace so keys written via
        // `export KEY=$(cat file)` (which appends a newline) still work.
        std::env::set_var("PASTURE_OPENAI_API_KEY", "sk-test\n");
        let k = api_key_from_env(Provider::OpenAI).unwrap();
        assert_eq!(k, "sk-test", "trailing newline should be trimmed");
        std::env::remove_var("PASTURE_OPENAI_API_KEY");

        std::env::set_var("PASTURE_OPENAI_API_KEY", "  sk-padded  ");
        let k2 = api_key_from_env(Provider::OpenAI).unwrap();
        assert_eq!(k2, "sk-padded", "surrounding spaces should be trimmed");
        std::env::remove_var("PASTURE_OPENAI_API_KEY");

        std::env::set_var("PASTURE_ANTHROPIC_API_KEY", "   \n  ");
        assert!(
            api_key_from_env(Provider::Anthropic).is_none(),
            "all-whitespace key should be None after trimming"
        );
        std::env::remove_var("PASTURE_ANTHROPIC_API_KEY");
    }

    // ---- ADR-182 tests ----

    #[test]
    fn test_openai_body_emits_tool_call_id_for_tool_message() {
        // ADR-182: role:"tool" with tool_call_id → "tool_call_id" field in the message object.
        // OpenAI requires this field; without it the API returns 400.
        let mut r = req();
        r.messages = vec![
            crate::backend::Message {
                role: "user".to_string(),
                content: "What is the weather?".to_string(),
                ..Default::default()
            },
            crate::backend::Message {
                role: "tool".to_string(),
                content: "72°F".to_string(),
                tool_call_id: Some("call_1".to_string()),
                ..Default::default()
            },
        ];
        let b = Provider::OpenAI.build_body(&r);
        assert!(b.contains("\"tool_call_id\":\"call_1\""), "{b}");
        assert!(b.contains("\"role\":\"tool\""), "{b}");
        assert!(crate::json::parse(&b).is_ok(), "valid JSON: {b}");
    }

    #[test]
    fn test_anthropic_body_translates_tool_result_message() {
        // ADR-182: Anthropic requires tool result messages as role:"user" with a
        // tool_result content block — NOT role:"tool".
        let mut r = req();
        r.messages = vec![
            crate::backend::Message {
                role: "user".to_string(),
                content: "What is the weather?".to_string(),
                ..Default::default()
            },
            crate::backend::Message {
                role: "tool".to_string(),
                content: "72°F".to_string(),
                tool_call_id: Some("toolu_01".to_string()),
                ..Default::default()
            },
        ];
        let b = Provider::Anthropic.build_body(&r);
        // Must be role:"user" (Anthropic form), not role:"tool"
        assert!(
            !b.contains("\"role\":\"tool\""),
            "Anthropic must not emit role:tool: {b}"
        );
        assert!(b.contains("\"role\":\"user\""), "{b}");
        assert!(b.contains("\"type\":\"tool_result\""), "{b}");
        assert!(b.contains("\"tool_use_id\":\"toolu_01\""), "{b}");
        assert!(b.contains("72"), "{b}"); // content value
        assert!(crate::json::parse(&b).is_ok(), "valid JSON: {b}");
    }

    #[test]
    fn test_openai_body_plain_messages_unchanged_by_adr182() {
        // ADR-182 regression: ordinary user/assistant messages must NOT gain tool_call_id.
        let b = Provider::OpenAI.build_body(&req());
        assert!(!b.contains("tool_call_id"), "{b}");
    }

    // ---- ADR-183 tests ----

    #[test]
    fn test_openai_body_emits_tool_calls_for_assistant_history() {
        // ADR-183: assistant message with tool_calls_json → "content":null,"tool_calls":[...]
        let mut r = req();
        r.messages = vec![
            crate::backend::Message {
                role: "user".to_string(),
                content: "What's the weather?".to_string(),
                ..Default::default()
            },
            crate::backend::Message {
                role: "assistant".to_string(),
                content: "".to_string(),
                tool_calls_json: Some(r#"[{"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"{\"loc\":\"SF\"}"}}]"#.to_string()),
                ..Default::default()
            },
        ];
        let b = Provider::OpenAI.build_body(&r);
        assert!(
            b.contains("\"content\":null"),
            "content must be null for tool-call assistant: {b}"
        );
        assert!(b.contains("\"tool_calls\":["), "{b}");
        assert!(b.contains("get_weather"), "{b}");
        assert!(crate::json::parse(&b).is_ok(), "valid JSON: {b}");
    }

    #[test]
    fn test_anthropic_body_translates_assistant_tool_calls_to_tool_use_blocks() {
        // ADR-183: Anthropic needs content:[{type:tool_use,...}] for assistant tool-call history.
        let mut r = req();
        r.messages = vec![
            crate::backend::Message {
                role: "user".to_string(),
                content: "What's the weather?".to_string(),
                ..Default::default()
            },
            crate::backend::Message {
                role: "assistant".to_string(),
                content: "".to_string(),
                tool_calls_json: Some(r#"[{"id":"toolu_01","type":"function","function":{"name":"get_weather","arguments":"{\"location\":\"SF\"}"}}]"#.to_string()),
                ..Default::default()
            },
        ];
        let b = Provider::Anthropic.build_body(&r);
        assert!(b.contains("\"type\":\"tool_use\""), "{b}");
        assert!(b.contains("\"id\":\"toolu_01\""), "{b}");
        assert!(b.contains("\"name\":\"get_weather\""), "{b}");
        // arguments should be parsed back to an object (not a string)
        assert!(b.contains("\"location\""), "{b}");
        assert!(crate::json::parse(&b).is_ok(), "valid JSON: {b}");
    }

    fn padded_sse_response(prefix: &str, body_len: usize) -> Vec<u8> {
        let mut response = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        let mut body = prefix.as_bytes().to_vec();
        assert!(body.len() <= body_len);
        // Non-data 1KiB lines exercise raw-byte counting without JSON parsing
        // or repeatedly rescanning a long partial line.
        let mut filler_line = vec![b':'; 1_023];
        filler_line.push(b'\n');
        while body.len() + filler_line.len() <= body_len {
            body.extend_from_slice(&filler_line);
        }
        body.resize(body_len, b'x');
        response.extend_from_slice(&body);
        response
    }

    fn small_valid_sse_prefix() -> &'static str {
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
         data: [DONE]\n\n"
    }

    #[test]
    fn test_read_sse_body_over_read_cap_errors() {
        let response = padded_sse_response(small_valid_sse_prefix(), MAX_SSE_RESPONSE_BYTES + 1);
        let mut cur = std::io::Cursor::new(response);
        let err = read_sse_body(&mut cur, Provider::OpenAI, &mut |_| {}).unwrap_err();
        assert!(
            matches!(err, crate::backend::BackendError::Protocol(_)),
            "cap overflow must fail closed as a protocol error: {err}"
        );
        assert!(
            err.to_string().contains(&format!(
                "streamed response exceeds the {MAX_SSE_RESPONSE_BYTES}-byte read cap"
            )),
            "error must name the read cap: {err}"
        );
    }

    #[test]
    fn test_read_sse_body_exact_read_cap_is_accepted() {
        let response = padded_sse_response(small_valid_sse_prefix(), MAX_SSE_RESPONSE_BYTES);
        let mut cur = std::io::Cursor::new(response);
        let r = read_sse_body(&mut cur, Provider::OpenAI, &mut |_| {}).unwrap();
        assert_eq!(r.content, "hi");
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
    fn test_emit_sse_lines_rejects_invalid_utf8() {
        // SSE events are JSON text. A replacement character here would silently
        // alter streamed content before it reaches the client.
        let mut line_buf = Vec::new();
        let mut content = String::new();
        let mut usage = None;
        let mut tools = ToolCallAccumulator::default();
        let mut incoming = b"data: ".to_vec();
        incoming.push(0xff);
        incoming.push(b'\n');
        let err = emit_sse_lines(
            Provider::OpenAI,
            &mut line_buf,
            &incoming,
            &mut content,
            &mut |_| {},
            &mut usage,
            &mut tools,
        )
        .unwrap_err();
        match err {
            BackendError::Protocol(m) => assert!(m.contains("UTF-8"), "{m}"),
            other => panic!("expected invalid-UTF-8 protocol error, got {other}"),
        }
    }
}
