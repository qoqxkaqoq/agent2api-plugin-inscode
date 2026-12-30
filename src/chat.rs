//! 对话转发：OpenAI 兼容 SSE 透传 + `X-Tt` 签名。
//!
//! 宿主契约：`body` 已是 OpenAI Chat 格式（`model` 为路由改写后的模型名，`stream: true`），
//! 插件经 `chat.stream.v1` 输出原始 SSE 字节与 `[DONE]`。
//! 首个空 role chunk 不会提前调用 `stream_head(200)`：在出现真实正文/思考/工具调用（`meaningful`）
//! 或缓冲超过 64 KiB 前先暂存于 `pending`，使头部发出前的业务错误/审核拦截/提前断流仍能正常换号或刷新。

use agent2api_wasm_sdk::{self as sdk, http, json, sse::SseDecoder, Error, Result, Value};

use super::{account, errors, models, sign, upstream};

const MAX_NON_STREAM_BYTES: usize = 16 * 1024 * 1024;
const PENDING_FLUSH_BYTES: usize = 64 * 1024;

#[derive(Debug, Default, PartialEq)]
pub(crate) struct ChunkSignals {
    pub meaningful: bool,
    pub normal_finish: bool,
}

#[derive(Debug, PartialEq)]
pub(crate) enum EofAction {
    AlreadyComplete,
    FinishWithDone,
    Truncated,
}

pub(crate) fn eof_action(complete: bool, normal_finish: bool, meaningful: bool) -> EofAction {
    if complete { EofAction::AlreadyComplete }
    else if normal_finish && meaningful { EofAction::FinishWithDone }
    else { EofAction::Truncated }
}

pub(crate) fn inspect_chunk(value: &Value) -> Result<ChunkSignals> {
    if errors::business_error(value) {
        return Err(errors::http_error(errors::status(value).unwrap_or(502), value));
    }
    let choices = value["choices"].as_array()
        .ok_or_else(|| Error::http(502, "InsCode 流式事件缺少 choices").with_code("inscode_upstream"))?;
    let mut signals = ChunkSignals::default();
    for choice in choices {
        if let Some(reason) = choice["finish_reason"].as_str() {
            if matches!(reason, "content_filter" | "safety") {
                return Err(errors::http_error(403, &json!({ "error": { "code": reason, "message": "content filter" } })));
            }
            signals.normal_finish = true;
        }
        let delta = &choice["delta"];
        signals.meaningful |= delta["content"].as_str().is_some_and(|text| !text.is_empty())
            || delta["reasoning_content"].as_str().is_some_and(|text| !text.is_empty())
            || delta["reasoning"].as_str().is_some_and(|text| !text.is_empty())
            || delta["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty());
    }
    Ok(signals)
}

pub(crate) fn completion_to_chunk(value: &Value) -> Result<Value> {
    let choices = value["choices"].as_array()
        .ok_or_else(|| Error::http(502, "InsCode 响应缺少 choices").with_code("inscode_upstream"))?;

    let mut chunk = value.clone();
    chunk["object"] = json!("chat.completion.chunk");
    chunk["choices"] = Value::Array(choices.iter().map(|choice| {
        let mut choice = choice.clone();
        choice["delta"] = if choice["message"].is_null() { json!({}) } else { choice["message"].clone() };
        if let Some(obj) = choice.as_object_mut() { obj.remove("message"); }
        choice
    }).collect());
    Ok(chunk)
}

fn error_body_value(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(bytes).chars().take(8000).collect()))
}

#[derive(Default)]
struct Output {
    pending: Vec<Vec<u8>>,
    pending_size: usize,
    started: bool,
    complete: bool,
    normal_finish: bool,
    meaningful: bool,
}

impl Output {
    fn start(&mut self) -> Result<()> {
        if !self.started {
            sdk::stream_head(200)?;
            self.started = true;
        }
        for bytes in self.pending.drain(..) {
            sdk::stream_bytes(&bytes)?;
        }
        self.pending_size = 0;
        Ok(())
    }

    fn emit_event(&mut self, data: &str) -> Result<()> {
        if self.complete { return Ok(()); }
        let trimmed = data.trim();
        if trimmed.is_empty() { return Ok(()); }
        if trimmed == "[DONE]" {
            if !self.meaningful {
                return Err(Error::http(502, "InsCode 未返回有效内容、思考或工具调用").with_code("inscode_upstream"));
            }
            self.start()?;
            sdk::stream_bytes(b"data: [DONE]\n\n")?;
            self.complete = true;
            return Ok(());
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|_| Error::http(502, "InsCode 流式事件格式无效").with_code("inscode_upstream"))?;
        let signals = inspect_chunk(&value)?;
        self.meaningful |= signals.meaningful;
        self.normal_finish |= signals.normal_finish;
        let bytes = format!("data: {data}\n\n").into_bytes();
        if self.started {
            return sdk::stream_bytes(&bytes);
        }
        self.pending_size = self.pending_size.saturating_add(bytes.len());
        self.pending.push(bytes);
        if self.meaningful || self.pending_size > PENDING_FLUSH_BYTES {
            self.start()?;
        }
        Ok(())
    }

    fn consume_json_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        let value: Value = serde_json::from_slice(bytes)
            .map_err(|_| Error::http(502, "InsCode JSON 响应格式无效").with_code("inscode_upstream"))?;
        if errors::business_error(&value) {
            let st = errors::status(&value).unwrap_or(502);
            let e = errors::http_error(st, &value);
            return Err(e);
        }
        let chunk = completion_to_chunk(&value)?;
        self.emit_event(&chunk.to_string())?;
        self.emit_event("[DONE]")
    }

    fn consume(&mut self, mut response: http::Response) -> Result<()> {
        let content_type = response.headers["content-type"].as_str().unwrap_or("").to_ascii_lowercase();
        if content_type.contains("text/html") {
            return Err(Error::http(502, "InsCode 返回了网页而不是模型回答").with_code("inscode_upstream"));
        }
        if content_type.contains("application/json") {
            let bytes = response.bytes(MAX_NON_STREAM_BYTES)?;
            return self.consume_json_bytes(&bytes);
        }

        let mut decoder = SseDecoder::default();
        if !content_type.contains("text/event-stream") {
            // content-type 缺失或非标准时嗅探首个分片：若是 JSON 对象则按非流式 JSON/业务错误处理。
            let Some(first) = response.read()? else {
                return Err(Error::http(502, "InsCode 上游流提前中断，未返回任何内容").with_code("inscode_upstream"));
            };
            let offset = first.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(first.len());
            if first.get(offset..).is_some_and(|rest| rest.starts_with(b"{")) {
                let mut buf = first;
                while let Some(chunk) = response.read()? {
                    if buf.len().saturating_add(chunk.len()) > MAX_NON_STREAM_BYTES {
                        return Err(Error::http(502, "InsCode JSON 响应超过大小限制").with_code("inscode_upstream"));
                    }
                    buf.extend_from_slice(&chunk);
                }
                return self.consume_json_bytes(&buf);
            }
            for event in decoder.push(&first)? {
                self.emit_event(&event)?;
                if self.complete { return Ok(()); }
            }
        }

        while let Some(bytes) = response.read()? {
            for event in decoder.push(&bytes)? {
                self.emit_event(&event)?;
                if self.complete { return Ok(()); }
            }
        }
        // SseDecoder 只在空行产出事件；EOF 时补空行冲刷残留的最后一帧。
        for event in decoder.push(b"\n\n")? {
            self.emit_event(&event)?;
        }
        match eof_action(self.complete, self.normal_finish, self.meaningful) {
            EofAction::AlreadyComplete => Ok(()),
            EofAction::FinishWithDone => {
                self.start()?;
                sdk::stream_bytes(b"data: [DONE]\n\n")?;
                self.complete = true;
                Ok(())
            }
            EofAction::Truncated => {
                let msg = if !self.started && !self.meaningful {
                    "InsCode 上游流提前中断，未返回有效内容"
                } else {
                    "InsCode 上游流提前中断，未收到完整结束标记"
                };
                Err(Error::http(502, msg).with_code("inscode_upstream"))
            }
        }
    }
}

/// 上游因「模型需要有效 Coding Plan」拒绝时，判断能否按账号级别名安全重试。
///
/// 仅当本次模型 id 是插件历史内置的旧 id（如 `deepseek-v4-flash`）、且账号自身
/// `supportModels` 明确包含官方 id `deepseek-flash` 时才成立；用户显式选择的其它
/// 模型不做静默替换。
fn plan_retry_alias(model: &str, secret: &Value) -> Option<String> {
    let alias = models::legacy_alias_id(model)?;
    if alias == model { return None; }
    let ids = secret["models"].as_array().map(|values| account::clean_model_ids(values)).unwrap_or_default();
    // 账号声明了 supportModels 时必须包含别名模型；未声明（空快照）时才可回退。
    if ids.is_empty() || ids.iter().any(|id| id == alias) {
        Some(alias.to_string())
    } else {
        None
    }
}

fn is_plan_required_error(error: &Error) -> bool {
    if error.code.as_deref() != Some("inscode_model_unavailable") { return false; }
    let lower = error.message.to_ascii_lowercase();
    lower.contains("requires") && lower.contains("active") && lower.contains("plan")
}

/// 发送一次对话请求；返回错误时附带是否可由模型别名重试。
fn forward_once(
    body: &mut Value,
    token: &str,
    session_id: Option<&str>,
) -> Result<()> {
    let url = upstream::CHAT_URL;
    let bytes = serde_json::to_vec(body).map_err(|_| Error::http(400, "InsCode 请求体无法编码"))?;
    let mut base_headers = upstream::headers(Some(token));
    base_headers["accept"] = json!("text/event-stream");
    base_headers["content-type"] = json!("application/json");
    if let Some(sid) = session_id {
        base_headers["x-atomcode-session-id"] = json!(sid);
    }
    // canonical path 显式使用官方写死的 `/coding/v1/chat/completions`（同时与请求 URL path 一致）。
    let headers = sign::headers(upstream::CHAT_CANONICAL_PATH, &bytes, base_headers)?;
    let response = http::open_raw("POST", &url, headers, Some(&bytes))?;
    drop(bytes);
    if !(200..300).contains(&response.status) {
        let status = response.status;
        let bytes = response.bytes(2 * 1024 * 1024).unwrap_or_default();
        let error_body = if bytes.is_empty() { Value::Null } else { error_body_value(&bytes) };
        return Err(errors::http_error(status, &error_body));
    }
    let mut output = Output::default();
    match output.consume(response) {
        Ok(()) => Ok(()),
        Err(error) if output.started => {
            // 已下发内容后只报告中断，不能从头悄悄重发。
            sdk::stream_event(&errors::error_event(&error))?;
            Err(error)
        }
        Err(error) => Err(error),
    }
}

pub fn forward(mut params: Value) -> Result<()> {
    let mut body = sdk::take_body(&mut params).unwrap_or(Value::Null);
    // 宿主在 `conversation` 参数中下发 `session`（rpc.rs），对应官方条件发送的 `x-atomcode-session-id`。
    let session_id = params["session"].as_str()
        .map(|s| s.chars().filter(|c| !c.is_control()).take(128).collect::<String>())
        .map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    drop(params);
    if !body.is_object() { return Err(Error::http(400, "请求体必须是 JSON 对象")); }
    let requested = body["model"].as_str().filter(|name| !name.trim().is_empty())
        .ok_or_else(|| Error::http(400, "请求缺少模型名称"))?;
    body["model"] = json!(models::wire_id(requested));
    // 宿主 `conversation` 契约固定走流式并自行聚合非流式结果。
    body["stream"] = json!(true);
    // 不注入 stream_options：官方二进制中不存在该字段（已证实），与官方保持一致。

    let token = account::ensure()?;
    let session_ref = session_id.as_deref();
    let requested_model = body["model"].as_str().unwrap_or("").to_string();
    let secret_for_retry = sdk::account().ok().map(|record| record["secret"].clone()).unwrap_or(Value::Null);
    let result = forward_once(&mut body, &token, session_ref);
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            // 仅「历史内置旧模型 id 被上游要求有效 Coding Plan」时按账号 supportModels 别名重试一次；
            // 其余错误原样返回，绝不掩盖真实失败。
            if !is_plan_required_error(&error) { return Err(error); }
            let Some(alias) = plan_retry_alias(&requested_model, &secret_for_retry) else {
                return Err(error);
            };
            body["model"] = json!(alias);
            forward_once(&mut body, &token, session_ref)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_role_and_usage_chunks_are_not_meaningful() {
        let role = inspect_chunk(&json!({ "choices": [{ "index": 0, "delta": { "role": "assistant", "content": "" } }] })).unwrap();
        assert_eq!(role, ChunkSignals { meaningful: false, normal_finish: false });
        let usage = inspect_chunk(&json!({ "choices": [], "usage": { "prompt_tokens": 10 } })).unwrap();
        assert_eq!(usage.meaningful, false);
        let empty_stop = inspect_chunk(&json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] })).unwrap();
        assert!(empty_stop.normal_finish && !empty_stop.meaningful);
    }

    #[test]
    fn content_reasoning_and_tools_are_meaningful() {
        for delta in [
            json!({ "content": "hi" }),
            json!({ "reasoning_content": "think" }),
            json!({ "reasoning": "think" }),
            json!({ "tool_calls": [{ "id": "c1", "type": "function" }] }),
        ] {
            assert!(inspect_chunk(&json!({ "choices": [{ "delta": delta }] })).unwrap().meaningful);
        }
    }

    #[test]
    fn embedded_business_and_content_errors_fail_before_meaningful() {
        let err = inspect_chunk(&json!({ "error": { "code": 429, "message": "rate" }, "choices": [] })).unwrap_err();
        assert_eq!(err.status, Some(429));
        assert_eq!(err.code.as_deref(), Some("inscode_quota_limited"));

        let filter = inspect_chunk(&json!({ "choices": [{ "delta": {}, "finish_reason": "content_filter" }] })).unwrap_err();
        assert_eq!(filter.status, Some(403));
        assert_eq!(filter.code.as_deref(), Some("content_filter"));

        let string_code = inspect_chunk(&json!({ "code": "some_business_error", "msg": "oops" })).unwrap_err();
        assert_eq!(string_code.code.as_deref(), Some("inscode_upstream"));
    }

    #[test]
    fn non_stream_json_completion_converts_to_chunk_and_keeps_finish() {
        let value = json!({
            "id": "x", "object": "chat.completion",
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": "答案" }, "finish_reason": "stop" }]
        });
        let chunk = completion_to_chunk(&value).unwrap();
        assert_eq!(chunk["object"], "chat.completion.chunk");
        assert!(chunk["choices"][0].get("message").is_none());
        assert_eq!(chunk["choices"][0]["delta"]["content"], "答案");
        assert_eq!(chunk["choices"][0]["finish_reason"], "stop");
        assert!(inspect_chunk(&chunk).unwrap().meaningful);
    }

    #[test]
    fn eof_only_accepts_complete_or_normal_finished_meaningful_stream() {
        assert_eq!(eof_action(true, false, false), EofAction::AlreadyComplete);
        assert_eq!(eof_action(false, true, true), EofAction::FinishWithDone);
        assert_eq!(eof_action(false, false, true), EofAction::Truncated);
        assert_eq!(eof_action(false, true, false), EofAction::Truncated);
    }
}
