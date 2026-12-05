// SPDX-License-Identifier: MIT
//! Pluggable `LlmProvider` (`OpenAiCompatProvider` & `GeminiProvider`) with text + PNG multimodal
//! input, MCP tool-calling translation, and bounded multi-turn orchestration.
use crate::{
    b64::PngAttachment,
    config::SecretApiKey,
    http::post_json,
    mcp_client::{McpClient, McpToolDef},
};
use serde_json::{json, Value};
use std::{future::Future, io, pin::Pin, time::Duration};
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const SYSTEM_PROMPT: &str = "你是联想 Yoga Pad Pro 12.7（TB520FU）平板本地桌面助手。需要读取或调整平板状态时请调用提供的 MCP 工具，并用简洁准确的中文回答。";
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatMessage {
    System(String),
    User { text: String, image_png_b64: Option<String> },
    Assistant { text: Option<String>, tool_calls: Vec<ToolCall> },
    ToolResult { call_id: String, name: String, content: String, is_error: bool },
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmTurnOutput {
    FinalText(String),
    ToolCalls { assistant_text: Option<String>, calls: Vec<ToolCall> },
}
pub type LlmFuture<'a, T> = Pin<Box<dyn Future<Output = io::Result<T>> + Send + 'a>>;
pub trait LlmProvider: Send + Sync {
    fn complete<'a>(&'a self, messages: &'a [ChatMessage], tools: &'a [McpToolDef]) -> LlmFuture<'a, LlmTurnOutput>;
}
fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() { text.to_string() } else { text.replace(secret, "[REDACTED]") }
}
#[derive(Debug, Clone)]
pub struct OpenAiCompatProvider {
    endpoint: String,
    model: String,
    api_key: SecretApiKey,
    timeout: Duration,
}
impl OpenAiCompatProvider {
    pub fn new(endpoint: impl Into<String>, model: impl Into<String>, api_key: SecretApiKey) -> Self {
        let raw = endpoint.into();
        let t = raw.trim_end_matches('/');
        let full = if t.ends_with("/chat/completions") {
            t.to_string()
        } else if t.ends_with("/v1") {
            format!("{t}/chat/completions")
        } else {
            format!("{t}/v1/chat/completions")
        };
        Self { endpoint: full, model: model.into(), api_key, timeout: DEFAULT_HTTP_TIMEOUT }
    }
    pub fn build_request_json(&self, messages: &[ChatMessage], tools: &[McpToolDef]) -> Value {
        let msgs: Vec<Value> = messages.iter().map(|m| match m {
            ChatMessage::System(s) => json!({ "role": "system", "content": s }),
            ChatMessage::User { text, image_png_b64: None } => json!({ "role": "user", "content": text }),
            ChatMessage::User { text, image_png_b64: Some(b64) } => json!({
                "role": "user",
                "content": [
                    { "type": "text", "text": text },
                    { "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{b64}") } }
                ]
            }),
            ChatMessage::Assistant { text, tool_calls } => {
                let tcs: Vec<Value> = tool_calls.iter().map(|tc| json!({
                    "id": tc.id, "type": "function",
                    "function": { "name": tc.name, "arguments": tc.arguments.to_string() }
                })).collect();
                json!({ "role": "assistant", "content": text, "tool_calls": tcs })
            }
            ChatMessage::ToolResult { call_id, content, .. } => json!({
                "role": "tool", "tool_call_id": call_id, "content": content
            }),
        }).collect();
        let mut body = json!({ "model": self.model, "messages": msgs });
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools.iter().map(|t| json!({
                "type": "function",
                "function": { "name": t.name, "description": t.description, "parameters": t.input_schema }
            })).collect());
        }
        body
    }
    pub fn parse_response_json(v: &Value) -> io::Result<LlmTurnOutput> {
        let msg = v.get("choices").and_then(Value::as_array).and_then(|a| a.first()).and_then(|c| c.get("message"))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing choices[0].message"))?;
        let text_opt = msg.get("content").and_then(Value::as_str).map(str::to_string).filter(|s| !s.is_empty());
        if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array).filter(|a| !a.is_empty()) {
            let mut calls = Vec::with_capacity(tcs.len());
            for (idx, tc) in tcs.iter().enumerate() {
                let id = tc.get("id").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| format!("call_{idx}"));
                let func = tc.get("function").ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing tool_call.function"))?;
                let name = func.get("name").and_then(Value::as_str)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing function.name"))?.to_string();
                let args = match func.get("arguments") {
                    Some(Value::String(s)) if s.trim().is_empty() => json!({}),
                    Some(Value::String(s)) => serde_json::from_str(s)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad tool args JSON: {e}")))?,
                    Some(obj @ Value::Object(_)) => obj.clone(),
                    _ => json!({}),
                };
                calls.push(ToolCall { id, name, arguments: args });
            }
            return Ok(LlmTurnOutput::ToolCalls { assistant_text: text_opt, calls });
        }
        Ok(LlmTurnOutput::FinalText(text_opt.unwrap_or_default()))
    }
}
impl LlmProvider for OpenAiCompatProvider {
    fn complete<'a>(&'a self, messages: &'a [ChatMessage], tools: &'a [McpToolDef]) -> LlmFuture<'a, LlmTurnOutput> {
        Box::pin(async move {
            let req_body = serde_json::to_vec(&self.build_request_json(messages, tools))
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            let bearer = format!("Bearer {}", self.api_key.expose());
            let (status, resp_bytes) = post_json(&self.endpoint, &[("Authorization", &bearer)], &req_body, self.timeout)
                .await
                .map_err(|e| io::Error::new(e.kind(), redact_secret(&e.to_string(), self.api_key.expose())))?;
            if !(200..300).contains(&status) {
                let snip = redact_secret(&String::from_utf8_lossy(&resp_bytes[..resp_bytes.len().min(256)]), self.api_key.expose());
                return Err(io::Error::other(format!("OpenAI HTTP {status}: {snip}")));
            }
            let val: Value = serde_json::from_slice(&resp_bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid OpenAI JSON: {e}")))?;
            Self::parse_response_json(&val)
        })
    }
}
#[derive(Debug, Clone)]
pub struct GeminiProvider {
    endpoint: String,
    api_key: SecretApiKey,
    timeout: Duration,
}
fn sanitize_gemini_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if !matches!(k.as_str(), "$schema" | "additionalProperties" | "default") {
                    out.insert(k.clone(), sanitize_gemini_schema(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_gemini_schema).collect()),
        other => other.clone(),
    }
}
impl GeminiProvider {
    pub fn new(base_endpoint: impl Into<String>, model: impl Into<String>, api_key: SecretApiKey) -> Self {
        let base = base_endpoint.into();
        let t = base.trim_end_matches('/');
        let m = model.into();
        let full = if t.contains(":generateContent") {
            t.to_string()
        } else if t.ends_with("/v1beta") {
            format!("{t}/models/{m}:generateContent")
        } else {
            format!("{t}/v1beta/models/{m}:generateContent")
        };
        Self { endpoint: full, api_key, timeout: DEFAULT_HTTP_TIMEOUT }
    }
    pub fn build_request_json(&self, messages: &[ChatMessage], tools: &[McpToolDef]) -> Value {
        let (mut sys_parts, mut contents) = (Vec::new(), Vec::new());
        for m in messages {
            match m {
                ChatMessage::System(s) => sys_parts.push(json!({ "text": s })),
                ChatMessage::User { text, image_png_b64 } => {
                    let mut parts = vec![json!({ "text": text })];
                    if let Some(b64) = image_png_b64 {
                        parts.push(json!({ "inlineData": { "mimeType": "image/png", "data": b64 } }));
                    }
                    contents.push(json!({ "role": "user", "parts": parts }));
                }
                ChatMessage::Assistant { text, tool_calls } => {
                    let mut parts = Vec::new();
                    if let Some(t) = text.as_deref().filter(|s| !s.is_empty()) {
                        parts.push(json!({ "text": t }));
                    }
                    for tc in tool_calls {
                        parts.push(json!({ "functionCall": { "name": tc.name, "args": tc.arguments } }));
                    }
                    contents.push(json!({ "role": "model", "parts": parts }));
                }
                ChatMessage::ToolResult { name, content, is_error, .. } => {
                    let resp_val = serde_json::from_str::<Value>(content)
                        .unwrap_or_else(|_| json!({ "output": content, "isError": is_error }));
                    let wrapped = if resp_val.is_object() { resp_val } else { json!({ "result": resp_val }) };
                    contents.push(json!({ "role": "user", "parts": [{ "functionResponse": { "name": name, "response": wrapped } }] }));
                }
            }
        }
        let mut body = json!({ "contents": contents });
        if !sys_parts.is_empty() {
            body["systemInstruction"] = json!({ "parts": sys_parts });
        }
        if !tools.is_empty() {
            let decls: Vec<Value> = tools.iter().map(|t| json!({
                "name": t.name, "description": t.description, "parameters": sanitize_gemini_schema(&t.input_schema),
            })).collect();
            body["tools"] = json!([{ "functionDeclarations": decls }]);
        }
        body
    }
    pub fn parse_response_json(v: &Value) -> io::Result<LlmTurnOutput> {
        let parts = v.get("candidates").and_then(Value::as_array).and_then(|a| a.first())
            .and_then(|c| c.get("content")).and_then(|c| c.get("parts")).and_then(Value::as_array)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing candidates[0].content.parts"))?;
        let (mut texts, mut calls) = (Vec::new(), Vec::new());
        for (idx, p) in parts.iter().enumerate() {
            if let Some(t) = p.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                texts.push(t);
            }
            if let Some(fc) = p.get("functionCall") {
                let name = fc.get("name").and_then(Value::as_str)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing functionCall.name"))?.to_string();
                let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                calls.push(ToolCall { id: format!("gemini_call_{idx}"), name, arguments: args });
            }
        }
        let joined = (!texts.is_empty()).then(|| texts.join(""));
        if !calls.is_empty() {
            Ok(LlmTurnOutput::ToolCalls { assistant_text: joined, calls })
        } else {
            Ok(LlmTurnOutput::FinalText(joined.unwrap_or_default()))
        }
    }
}
impl LlmProvider for GeminiProvider {
    fn complete<'a>(&'a self, messages: &'a [ChatMessage], tools: &'a [McpToolDef]) -> LlmFuture<'a, LlmTurnOutput> {
        Box::pin(async move {
            let req_body = serde_json::to_vec(&self.build_request_json(messages, tools))
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            let (status, resp_bytes) = post_json(&self.endpoint, &[("x-goog-api-key", self.api_key.expose())], &req_body, self.timeout)
                .await
                .map_err(|e| io::Error::new(e.kind(), redact_secret(&e.to_string(), self.api_key.expose())))?;
            if !(200..300).contains(&status) {
                let snip = redact_secret(&String::from_utf8_lossy(&resp_bytes[..resp_bytes.len().min(256)]), self.api_key.expose());
                return Err(io::Error::other(format!("Gemini HTTP {status}: {snip}")));
            }
            let val: Value = serde_json::from_slice(&resp_bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid Gemini JSON: {e}")))?;
            Self::parse_response_json(&val)
        })
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistantResult {
    pub answer: String,
    pub tool_turns: usize,
    pub executed_tools: Vec<String>,
}
pub async fn run_conversation(
    provider: &dyn LlmProvider,
    mcp: &mut McpClient,
    user_prompt: String,
    screenshot: Option<PngAttachment>,
    max_tool_turns: usize,
) -> io::Result<AssistantResult> {
    if user_prompt.trim().is_empty() && screenshot.is_none() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty prompt and no screenshot provided"));
    }
    let tools = mcp.list_tools().await?;
    let mut messages = vec![
        ChatMessage::System(SYSTEM_PROMPT.into()),
        ChatMessage::User {
            text: if user_prompt.trim().is_empty() { "请结合这张屏幕截图回答。".into() } else { user_prompt },
            image_png_b64: screenshot.map(|s| s.base64_data),
        },
    ];
    let mut executed_tools = Vec::new();
    for turn in 0..=max_tool_turns {
        match provider.complete(&messages, &tools).await? {
            LlmTurnOutput::FinalText(answer) => return Ok(AssistantResult { answer, tool_turns: turn, executed_tools }),
            LlmTurnOutput::ToolCalls { assistant_text, calls } => {
                if turn >= max_tool_turns {
                    return Err(io::Error::other(format!("exceeded max tool-call turns ({max_tool_turns})")));
                }
                messages.push(ChatMessage::Assistant { text: assistant_text, tool_calls: calls.clone() });
                for call in calls {
                    let out = mcp.call_tool(&call.name, call.arguments).await?;
                    executed_tools.push(call.name.clone());
                    messages.push(ChatMessage::ToolResult {
                        call_id: call.id, name: call.name, content: out.content_text, is_error: out.is_error,
                    });
                }
            }
        }
    }
    Err(io::Error::other(format!("exceeded max tool-call turns ({max_tool_turns})")))
}
