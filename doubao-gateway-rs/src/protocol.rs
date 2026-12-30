use serde_json::{json, Value};

use crate::attachment::{self, AttachmentSpec};
use crate::ids;

const PROMPT_PREFIX: &str = "以下是本次请求的完整指令和对话。遵循 system/developer 中的指令，结合历史，仅回答最后的用户消息；不要复述封装内容。\n";

pub fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().map(|x| x != 0.0).unwrap_or(true),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

fn cp1252_byte(ch: char) -> u8 {
    match ch {
        '€' => 0x80,
        '‚' => 0x82,
        'ƒ' => 0x83,
        '„' => 0x84,
        '…' => 0x85,
        '†' => 0x86,
        '‡' => 0x87,
        'ˆ' => 0x88,
        '‰' => 0x89,
        'Š' => 0x8A,
        '‹' => 0x8B,
        'Œ' => 0x8C,
        'Ž' => 0x8E,
        '‘' => 0x91,
        '’' => 0x92,
        '“' => 0x93,
        '”' => 0x94,
        '•' => 0x95,
        '–' => 0x96,
        '—' => 0x97,
        '˜' => 0x98,
        '™' => 0x99,
        'š' => 0x9A,
        '›' => 0x9B,
        'œ' => 0x9C,
        'ž' => 0x9E,
        'Ÿ' => 0x9F,
        other => {
            let cp = other as u32;
            if cp <= 255 { cp as u8 } else { 0x3F }
        }
    }
}

pub fn repair_text(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    if value.chars().any(|c| (c as u32) > 0x2122) {
        return value.to_string();
    }
    let bytes: Vec<u8> = value.chars().map(cp1252_byte).collect();
    match std::str::from_utf8(&bytes) {
        Ok(decoded) if !decoded.contains('\u{FFFD}') && decoded != value => decoded.to_string(),
        _ => value.to_string(),
    }
}

fn text_of(content: Option<&Value>, attachments: &mut Vec<AttachmentSpec>) -> Result<String, String> {
    match content {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Array(parts)) => {
            let mut out = Vec::new();
            for part in parts {
                out.push(part_text(part, attachments)?);
            }
            Ok(out.join("\n"))
        }
        _ => Err("unsupported message content".to_string()),
    }
}

fn part_text(part: &Value, attachments: &mut Vec<AttachmentSpec>) -> Result<String, String> {
    if let Some(s) = part.as_str() {
        return Ok(s.to_string());
    }
    if let Some(text_doc) = attachment::anthropic_text_document(part) {
        return Ok(text_doc);
    }
    if let Some(spec) = attachment::part_attachment_spec(part)? {
        let label = if !spec.filename.is_empty() {
            spec.filename.clone()
        } else if spec.is_image {
            "image.png".to_string()
        } else {
            "file".to_string()
        };
        attachments.push(spec);
        return Ok(format!("[附件: {}]", label));
    }
    let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "text" | "input_text" | "output_text" => {
            Ok(part.get("text").and_then(Value::as_str).unwrap_or("").to_string())
        }
        "" if part.get("text").and_then(Value::as_str).is_some() => {
            Ok(part.get("text").and_then(Value::as_str).unwrap_or("").to_string())
        }
        "tool_result" => {
            let inner = text_of(part.get("content"), attachments).unwrap_or_else(|_| {
                part.get("content").map(|v| v.to_string()).unwrap_or_default()
            });
            Ok(format!("[工具返回]\n{}", inner))
        }
        "tool_use" => {
            let name = part.get("name").and_then(Value::as_str).unwrap_or("");
            let input = part.get("input").map(|v| v.to_string()).unwrap_or_else(|| "{}".to_string());
            Ok(format!("[调用工具 {}] {}", name, input))
        }
        _ => Err("only text content is supported".to_string()),
    }
}

pub fn request_text(request: &Value) -> Result<String, String> {
    request_text_with_attachments(request).map(|(text, _)| text)
}

pub fn request_text_with_attachments(request: &Value) -> Result<(String, Vec<AttachmentSpec>), String> {
    let mut attachments: Vec<AttachmentSpec> = Vec::new();
    if is_truthy(request.get("previous_response_id")) {
        return Err("previous_response_id is not supported; send full input history".to_string());
    }
    let generated_messages;
    let messages = if let Some(Value::Array(arr)) = request.get("messages") {
        arr
    } else if let Some(Value::String(input)) = request.get("input") {
        generated_messages = vec![json!({"role": "user", "content": input})];
        &generated_messages
    } else if let Some(Value::Array(arr)) = request.get("input") {
        arr
    } else {
        return Err("messages or input must include a user message".to_string());
    };

    if !messages.iter().any(|m| m.get("role").and_then(Value::as_str) == Some("user")) {
        return Err("messages or input must include a user message".to_string());
    }

    let mut parts = Vec::new();
    let system_prompt = if is_truthy(request.get("instructions")) {
        request.get("instructions")
    } else if is_truthy(request.get("system")) {
        request.get("system")
    } else {
        None
    };
    if let Some(sys) = system_prompt {
        parts.push(json!({
            "role": "system",
            "content": text_of(Some(sys), &mut attachments)?
        }));
    }
    for message in messages {
        let kind = message.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(kind, "reasoning" | "item_reference") {
            continue;
        }
        if kind == "function_call" {
            let name = message.get("name").and_then(Value::as_str).unwrap_or("");
            let args = message.get("arguments").and_then(Value::as_str).unwrap_or("");
            parts.push(json!({"role": "assistant", "content": format!("[调用工具 {}] {}", name, args)}));
            continue;
        }
        if kind == "function_call_output" {
            let out_text = text_of(message.get("output"), &mut attachments).unwrap_or_else(|_| {
                message.get("output").map(|v| v.to_string()).unwrap_or_default()
            });
            parts.push(json!({"role": "tool", "content": out_text}));
            continue;
        }
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or(if kind == "message" { "user" } else { "" });
        if !matches!(role, "system" | "developer" | "user" | "assistant" | "tool") {
            return Err("unsupported message role or input item".to_string());
        }
        let content = if matches!(message.get("content"), None | Some(Value::Null))
            && message.get("tool_calls").and_then(Value::as_array).map(|a| !a.is_empty()).unwrap_or(false)
        {
            let calls = message.get("tool_calls").map(|v| v.to_string()).unwrap_or_default();
            format!("[调用工具记录] {}", calls)
        } else {
            text_of(message.get("content"), &mut attachments)?
        };
        parts.push(json!({
            "role": role,
            "content": content
        }));
    }
    let serialized = serde_json::to_string(&parts).map_err(|e| e.to_string())?;
    Ok((format!("{PROMPT_PREFIX}{serialized}"), attachments))
}

pub fn estimate_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let mut non_ascii = 0u64;
    let mut ascii = 0u64;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            non_ascii += 1;
        }
    }
    (non_ascii + ascii.div_ceil(4)).max(1)
}

pub fn chat_usage(prompt_tokens: u64, completion_tokens: u64) -> Value {
    json!({
        "prompt_tokens": prompt_tokens,
        "completion_tokens": completion_tokens,
        "total_tokens": prompt_tokens + completion_tokens,
        "prompt_tokens_details": { "cached_tokens": 0 },
        "completion_tokens_details": { "reasoning_tokens": 0 },
    })
}

pub fn responses_usage(input_tokens: u64, output_tokens: u64) -> Value {
    json!({
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "total_tokens": input_tokens + output_tokens,
        "input_tokens_details": { "cached_tokens": 0 },
        "output_tokens_details": { "reasoning_tokens": 0 },
    })
}

pub fn completion_response(model: &str, text: &str, prompt_tokens: u64) -> Value {
    json!({
        "id": format!("chatcmpl-doubao-{}", ids::new_uuid()),
        "object": "chat.completion",
        "created": ids::unix_secs(),
        "model": model,
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": text },
            "finish_reason": "stop",
        }],
        "usage": chat_usage(prompt_tokens, estimate_tokens(text)),
    })
}

pub fn chat_chunk_base(id: &str, created: u64, model: &str, delta: Value, finish: Option<&str>) -> String {
    json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish,
        }],
    })
    .to_string()
}

pub fn chat_usage_chunk(id: &str, created: u64, model: &str, prompt_tokens: u64, completion_tokens: u64) -> String {
    json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [],
        "usage": chat_usage(prompt_tokens, completion_tokens),
    })
    .to_string()
}

pub fn model_object(model_id: &str, created: u64) -> Value {
    json!({
        "id": model_id,
        "object": "model",
        "created": created,
        "owned_by": "doubao",
        "type": "model",
        "display_name": model_id,
        "created_at": ids::rfc3339_from_unix(created),
    })
}

pub fn responses_result(model: &str, text: &str, prompt_tokens: u64) -> Value {
    json!({
        "id": format!("resp_{}", ids::new_uuid()),
        "object": "response",
        "created_at": ids::unix_secs(),
        "status": "completed",
        "model": model,
        "error": null,
        "incomplete_details": null,
        "tools": [],
        "tool_choice": "auto",
        "output": [{
            "id": format!("msg_{}", ids::new_uuid()),
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{ "type": "output_text", "text": text, "annotations": [] }],
        }],
        "usage": responses_usage(prompt_tokens, estimate_tokens(text)),
    })
}

pub fn anthropic_message_response(model: &str, text: &str, input_tokens: u64) -> Value {
    json!({
        "id": ids::new_message_id(),
        "type": "message",
        "role": "assistant",
        "content": [{ "type": "text", "text": text }],
        "model": model,
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": { "input_tokens": input_tokens, "output_tokens": estimate_tokens(text).max(1) },
    })
}

pub struct ResponsesStreamBuilder {
    model: String,
    prompt_tokens: u64,
    completed: Value,
    pending: Value,
    item: Value,
    part: Value,
    text: String,
    sequence: u64,
}

impl ResponsesStreamBuilder {
    pub fn new(model: &str, prompt_tokens: u64) -> Self {
        let completed = responses_result(model, "", prompt_tokens);
        let item = completed["output"][0].clone();
        let part = item["content"][0].clone();
        let pending = json!({
            "id": completed["id"],
            "object": completed["object"],
            "created_at": completed["created_at"],
            "status": "in_progress",
            "model": completed["model"],
            "error": null,
            "incomplete_details": null,
            "tools": [],
            "tool_choice": "auto",
            "output": [],
            "usage": null,
        });
        Self { model: model.to_string(), prompt_tokens, completed, pending, item, part, text: String::new(), sequence: 0 }
    }

    fn emit(&mut self, kind: &str, extra: Value) -> String {
        let mut map = serde_json::Map::new();
        map.insert("type".into(), Value::String(kind.to_string()));
        map.insert("sequence_number".into(), Value::Number(self.sequence.into()));
        self.sequence += 1;
        if let Value::Object(obj) = extra {
            for (k, v) in obj {
                map.insert(k, v);
            }
        }
        Value::Object(map).to_string()
    }

    pub fn preamble(&mut self) -> Vec<String> {
        let item_in_progress = json!({
            "id": self.item["id"],
            "type": "message",
            "role": "assistant",
            "status": "in_progress",
            "content": [],
        });
        let mut part_empty = self.part.clone();
        part_empty["text"] = Value::String(String::new());
        let indices = json!({
            "item_id": self.item["id"],
            "output_index": 0,
            "content_index": 0,
        });
        let mut part_added = indices.clone();
        part_added["part"] = part_empty;
        vec![
            self.emit("response.created", json!({"response": self.pending})),
            self.emit("response.in_progress", json!({"response": self.pending})),
            self.emit("response.output_item.added", json!({"output_index": 0, "item": item_in_progress})),
            self.emit("response.content_part.added", part_added),
        ]
    }

    pub fn delta(&mut self, piece: &str) -> String {
        self.text.push_str(piece);
        self.emit("response.output_text.delta", json!({
            "item_id": self.item["id"],
            "output_index": 0,
            "content_index": 0,
            "delta": piece,
        }))
    }

    pub fn complete(&mut self) -> Vec<String> {
        self.completed["model"] = Value::String(self.model.clone());
        self.completed["output"][0]["content"][0]["text"] = Value::String(self.text.clone());
        self.completed["usage"] = responses_usage(self.prompt_tokens, estimate_tokens(&self.text).max(1));
        let item_done = self.completed["output"][0].clone();
        let part_done = item_done["content"][0].clone();
        vec![
            self.emit("response.output_text.done", json!({
                "item_id": self.item["id"],
                "output_index": 0,
                "content_index": 0,
                "text": self.text,
            })),
            self.emit("response.content_part.done", json!({
                "item_id": self.item["id"],
                "output_index": 0,
                "content_index": 0,
                "part": part_done,
            })),
            self.emit("response.output_item.done", json!({"output_index": 0, "item": item_done})),
            self.emit("response.completed", json!({"response": self.completed})),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_handles_clean_and_mojibake() {
        assert_eq!(repair_text("你好，世界"), "你好，世界");
        assert_eq!(repair_text("OK"), "OK");
        assert_eq!(repair_text("PROXY_TEST_OK"), "PROXY_TEST_OK");
        assert_eq!(repair_text("æˆ‘å°†"), "我将");
        assert_eq!(repair_text("æ˜¯ç®€å•ä»£ç†æµ‹è¯•ï¼Œ"), "是简单代理测试，");
        assert_eq!(repair_text(""), "");
    }

    #[test]
    fn request_text_matches_js_json_stringify() {
        let req = json!({
            "model": "doubao-web",
            "messages": [
                {"role": "system", "content": "用中文"},
                {"role": "user", "content": [{"type": "text", "text": "你好"}, {"type": "input_text", "text": "世界"}]}
            ]
        });
        let out = request_text(&req).unwrap();
        assert_eq!(
            out,
            "以下是本次请求的完整指令和对话。遵循 system/developer 中的指令，结合历史，仅回答最后的用户消息；不要复述封装内容。\n[{\"role\":\"system\",\"content\":\"用中文\"},{\"role\":\"user\",\"content\":\"你好\\n世界\"}]"
        );

        let resp = json!({
            "instructions": "Be brief",
            "input": "只回复 OK"
        });
        let out2 = request_text(&resp).unwrap();
        assert_eq!(
            out2,
            "以下是本次请求的完整指令和对话。遵循 system/developer 中的指令，结合历史，仅回答最后的用户消息；不要复述封装内容。\n[{\"role\":\"system\",\"content\":\"Be brief\"},{\"role\":\"user\",\"content\":\"只回复 OK\"}]"
        );
    }

    #[test]
    fn request_text_rejects_invalid_inputs_like_original() {
        assert_eq!(
            request_text(&json!({"previous_response_id": "resp_1", "input": "hi"})).unwrap_err(),
            "previous_response_id is not supported; send full input history"
        );
        assert_eq!(
            request_text(&json!({"messages": [{"role": "system", "content": "only system"}]})).unwrap_err(),
            "messages or input must include a user message"
        );
        assert_eq!(
            request_text(&json!({"input": [{"type": "function_call", "name": "x"}]})).unwrap_err(),
            "messages or input must include a user message"
        );
        assert_eq!(
            request_text(&json!({"messages": [{"role": "user", "content": [{"type": "image_url"}]}]})).unwrap_err(),
            "image_url content requires a non-empty image_url.url"
        );
        assert_eq!(
            request_text(&json!({"messages": [{"role": "user", "content": "hi"}, {"role": "unknown_role", "content": "x"}]})).unwrap_err(),
            "unsupported message role or input item"
        );
    }

    #[test]
    fn request_text_with_attachments_extracts_specs_and_keeps_placeholders() {
        let req = json!({
            "model": "doubao-web",
            "messages": [
                {"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
                    {"type": "file", "file": {"filename": "说明.txt", "file_data": "aGVsbG8="}},
                    {"type": "text", "text": "看看这两个附件"}
                ]}
            ]
        });
        let (text, atts) = request_text_with_attachments(&req).unwrap();
        assert_eq!(atts.len(), 2);
        assert!(atts[0].is_image);
        assert_eq!(atts[1].filename, "说明.txt");
        assert!(text.contains("[附件: image.png]"));
        assert!(text.contains("[附件: 说明.txt]"));
        assert!(text.contains("看看这两个附件"));

        let ant = json!({
            "model": "claude-3-5-sonnet-latest",
            "system": "简洁",
            "messages": [{"role": "user", "content": [
                {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "直接内联的正文"}},
                {"type": "text", "text": "总结"}
            ]}]
        });
        let (atext, aatts) = request_text_with_attachments(&ant).unwrap();
        assert!(aatts.is_empty());
        assert!(atext.contains("直接内联的正文"));
    }

    #[test]
    fn anthropic_system_and_tool_history_flatten_to_text() {
        let req = json!({
            "model": "doubao-web",
            "max_tokens": 64,
            "system": [{"type": "text", "text": "简洁回答"}],
            "messages": [
                {"role": "user", "content": "查一下天气"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "weather", "input": {"city": "北京"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text", "text": "晴，25度"}]}]},
                {"role": "user", "content": "总结一下"}
            ]
        });
        let out = request_text(&req).unwrap();
        assert!(out.contains("\"role\":\"system\",\"content\":\"简洁回答\""));
        assert!(out.contains("[调用工具 weather]"));
        assert!(out.contains("[工具返回]\\n晴，25度"));
        assert!(!out.contains("\"role\":\"tool\""));

        let resp_req = json!({
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "function_call", "name": "f", "arguments": "{\"a\":1}"},
                {"type": "function_call_output", "call_id": "c1", "output": "done"},
                {"type": "reasoning", "summary": []}
            ]
        });
        let out2 = request_text(&resp_req).unwrap();
        assert!(out2.contains("\"role\":\"tool\",\"content\":\"done\""));
    }

    #[test]
    fn usage_and_anthropic_shapes_are_well_formed() {
        assert!(estimate_tokens("你好世界") >= 4);
        assert!(estimate_tokens("hello world") >= 3);
        assert_eq!(estimate_tokens(""), 0);

        let m = model_object("doubao-web", 0);
        assert_eq!(m["object"], "model");
        assert_eq!(m["type"], "model");
        assert_eq!(m["created_at"], "1970-01-01T00:00:00Z");

        let am = anthropic_message_response("doubao-web", "你好", 5);
        assert_eq!(am["type"], "message");
        assert_eq!(am["stop_reason"], "end_turn");
        assert!(am["usage"]["input_tokens"].as_u64().unwrap() >= 5);
        assert!(am["usage"]["output_tokens"].as_u64().unwrap() >= 1);

        let mut b = ResponsesStreamBuilder::new("doubao-web", 12);
        b.preamble();
        b.delta("你好");
        let done = b.complete();
        let last: Value = serde_json::from_str(done.last().unwrap()).unwrap();
        assert_eq!(last["type"], "response.completed");
        assert_eq!(last["response"]["usage"]["input_tokens"], 12);
        assert!(last["response"]["usage"]["output_tokens"].as_u64().unwrap() >= 1);
    }
}
