use serde_json::Value;

use crate::protocol::{is_truthy, repair_text};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub event: String,
    pub data: String,
}

#[derive(Default)]
pub struct SseFramer {
    buf: Vec<u8>,
    event: String,
    data: Vec<String>,
}

impl SseFramer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Vec<SseFrame> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some((line, consumed)) = next_line(&self.buf) {
            self.buf.drain(..consumed);
            let text = String::from_utf8_lossy(&line).into_owned();
            if text.is_empty() {
                self.dispatch(&mut out);
            } else if let Some(rest) = text.strip_prefix("event:") {
                self.event = rest.trim().to_string();
            } else if let Some(rest) = text.strip_prefix("data:") {
                self.data.push(rest.trim_start().to_string());
            }
        }
        out
    }

    pub fn finish(&mut self) -> Vec<SseFrame> {
        let mut out = Vec::new();
        if !self.buf.is_empty() {
            if self.buf.last() == Some(&b'\r') {
                self.buf.pop();
            }
            let tail = String::from_utf8_lossy(&self.buf).into_owned();
            self.buf.clear();
            if let Some(rest) = tail.strip_prefix("event:") {
                self.event = rest.trim().to_string();
            } else if let Some(rest) = tail.strip_prefix("data:") {
                self.data.push(rest.trim_start().to_string());
            }
        }
        self.dispatch(&mut out);
        out
    }

    fn dispatch(&mut self, out: &mut Vec<SseFrame>) {
        if self.data.is_empty() {
            self.event.clear();
            return;
        }
        let event = if self.event.is_empty() { "message".to_string() } else { std::mem::take(&mut self.event) };
        self.event.clear();
        let data = self.data.join("\n");
        self.data.clear();
        out.push(SseFrame { event, data });
    }
}

fn next_line(buf: &[u8]) -> Option<(Vec<u8>, usize)> {
    for i in 0..buf.len() {
        match buf[i] {
            b'\n' => return Some((buf[..i].to_vec(), i + 1)),
            b'\r' => {
                if i + 1 >= buf.len() {
                    return None;
                }
                if buf[i + 1] == b'\n' {
                    return Some((buf[..i].to_vec(), i + 2));
                }
                return Some((buf[..i].to_vec(), i + 1));
            }
            _ => {}
        }
    }
    None
}

#[derive(Default)]
pub struct DoubaoStreamParser {
    assistant_id: Option<String>,
    answer_block_id: Option<String>,
    finished: bool,
    emitted_bytes: usize,
    stream_error: Option<StreamErrorInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamErrorInfo {
    pub code: i64,
    pub message: String,
    pub verify_required: bool,
    pub rate_limited: bool,
}

impl DoubaoStreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn emitted_bytes(&self) -> usize {
        self.emitted_bytes
    }

    pub fn stream_error(&self) -> Option<&StreamErrorInfo> {
        self.stream_error.as_ref()
    }

    pub fn push_frame(&mut self, frame: &SseFrame) -> Vec<String> {
        let mut out = Vec::new();
        if self.finished {
            return out;
        }
        let payload: Value = match serde_json::from_str(&frame.data) {
            Ok(v) => v,
            Err(_) => return out,
        };
        match frame.event.as_str() {
            "STREAM_ERROR" => {
                let code = payload.get("error_code").and_then(Value::as_i64).unwrap_or(0);
                let message = payload
                    .get("error_msg")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown stream error")
                    .to_string();
                let decision = payload
                    .get("extra")
                    .and_then(|e| e.get("decision"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let verify_required = decision.contains("\"verify\"") || decision.contains("verify_scene");
                let lower_msg = message.to_ascii_lowercase();
                let rate_limited = code == 710022004
                    || lower_msg.contains("rate limited")
                    || message.contains("频繁")
                    || message.contains("限流");
                self.stream_error = Some(StreamErrorInfo { code, message, verify_required, rate_limited });
                self.finished = true;
            }
            "STREAM_MSG_NOTIFY" => {
                let user_type = payload.get("meta").and_then(|m| m.get("user_type")).and_then(Value::as_i64);
                if user_type != Some(2) {
                    return out;
                }
                if let Some(id) = payload.get("meta").and_then(|m| m.get("message_id")).and_then(Value::as_str) {
                    self.assistant_id = Some(id.to_string());
                }
                if let Some(blocks) = payload.get("content").and_then(|c| c.get("content_block")).and_then(Value::as_array) {
                    for block in blocks {
                        self.consume_block(block, &mut out);
                    }
                }
            }
            "STREAM_CHUNK" => {
                let msg_id = payload.get("message_id").and_then(Value::as_str);
                if self.assistant_id.as_deref() != msg_id {
                    return out;
                }
                if let Some(ops) = payload.get("patch_op").and_then(Value::as_array) {
                    for op in ops {
                        if let Some(blocks) = op.get("patch_value").and_then(|v| v.get("content_block")).and_then(Value::as_array) {
                            for block in blocks {
                                self.consume_block(block, &mut out);
                            }
                        }
                    }
                }
            }
            "CHUNK_DELTA" => {
                if self.answer_block_id.is_some() {
                    if let Some(text) = payload.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        let piece = repair_text(text);
                        self.emitted_bytes += piece.len();
                        out.push(piece);
                    }
                }
            }
            "SSE_REPLY_END" if payload.get("end_type").and_then(Value::as_i64) == Some(3) => {
                self.finished = true;
            }
            _ => {}
        }
        out
    }

    fn consume_block(&mut self, block: &Value, out: &mut Vec<String>) {
        if is_truthy(block.get("parent_id")) {
            return;
        }
        let text = block
            .get("content")
            .and_then(|c| c.get("text_block"))
            .and_then(|t| t.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !text.is_empty() {
            if let Some(bid) = block.get("block_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                self.answer_block_id = Some(bid.to_string());
            }
            let piece = repair_text(text);
            self.emitted_bytes += piece.len();
            out.push(piece);
        }
    }
}

pub fn parse_complete(body: &str) -> Result<String, String> {
    let mut framer = SseFramer::new();
    let mut parser = DoubaoStreamParser::new();
    let mut answer = String::new();
    let mut frames = framer.feed(body.as_bytes());
    frames.extend(framer.finish());
    for frame in frames {
        for piece in parser.push_frame(&frame) {
            answer.push_str(&piece);
        }
    }
    if let Some(se) = parser.stream_error() {
        return Err(format!("Doubao STREAM_ERROR {}: {}", se.code, se.message));
    }
    if !parser.is_finished() {
        return Err("Doubao stream ended without end_type=3".to_string());
    }
    if answer.is_empty() {
        return Err("Doubao returned no visible text".to_string());
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame(id: u32, event: &str, payload: Value) -> String {
        format!("id: {}\nevent: {}\ndata: {}\n\n", id, event, payload)
    }

    fn live_like_fixture() -> String {
        let mut s = String::new();
        s.push_str(&frame(1, "SSE_ACK", json!({"query_list": []})));
        s.push_str(&frame(2, "STREAM_MSG_NOTIFY", json!({
            "meta": {"user_type": 2, "message_id": "m1"},
            "content": {"content_block": [{"block_type": 10040, "block_id": "think1", "content": {"thinking_block": {"finish_title": "已思考"}}}]}
        })));
        s.push_str(&frame(3, "STREAM_CHUNK", json!({
            "message_id": "m1",
            "patch_op": [{"patch_value": {"content_block": [{"block_type": 10000, "block_id": "b_think", "parent_id": "think1", "content": {"text_block": {"text": "我应该直接回答"}}}]}}]
        })));
        s.push_str(&frame(4, "CHUNK_DELTA", json!({"text": "先思考，不应输出"})));
        s.push_str(&frame(5, "STREAM_CHUNK", json!({
            "message_id": "m1",
            "patch_op": [{"patch_value": {"content_block": [{"block_type": 10000, "block_id": "b_ans", "content": {"text_block": {"text": "PRO"}}}]}}]
        })));
        s.push_str(&frame(6, "STREAM_CHUNK", json!({
            "message_id": "other_msg",
            "patch_op": [{"patch_value": {"content_block": [{"block_type": 10000, "block_id": "x", "content": {"text_block": {"text": "串流错误文本"}}}]}}]
        })));
        s.push_str(&frame(7, "STREAM_CHUNK", json!({
            "message_id": "m1",
            "patch_value": null,
            "patch_op": [{"patch_value": {"content_block": [{"block_type": 10000, "block_id": "b_ans", "content": {"text_block": {"text": "XY"}}}]}}]
        })));
        s.push_str(&frame(8, "CHUNK_DELTA", json!({"text": "_TEST"})));
        s.push_str(&frame(9, "CHUNK_DELTA", json!({"text": "_OK"})));
        s.push_str(&frame(10, "SSE_REPLY_END", json!({"end_type": 1})));
        s.push_str(&frame(11, "SSE_REPLY_END", json!({"end_type": 3})));
        s
    }

    #[test]
    fn skips_thinking_and_wrong_message_and_stops_at_end3() {
        assert_eq!(parse_complete(&live_like_fixture()).unwrap(), "PROXY_TEST_OK");
    }

    #[test]
    fn clean_chinese_is_not_mangled_and_post_end1_tail_kept() {
        let essay = "我将以小学生的视角，描绘春日郊野的美景与春游的欢乐场景，语言清新自然，贴合500字作文的要求。\n\n需要我帮你**微调字数精准到500字**，同时保留全文美感吗？要不要用工作任务模式帮你优化得更贴合考场作文风格？";
        let mut s = String::new();
        s.push_str(&frame(1, "STREAM_MSG_NOTIFY", json!({
            "meta": {"user_type": 2, "message_id": "m1"},
            "content": {"content_block": [{"block_type": 10000, "block_id": "b1", "content": {"text_block": {"text": "我"}}}]}
        })));
        s.push_str(&frame(2, "CHUNK_DELTA", json!({"text": "将以小学生的视角，描绘春日郊野的美景与春游的欢乐场景，语言清新自然，贴合500字作文的要求。"})));
        s.push_str(&frame(3, "SSE_REPLY_END", json!({"end_type": 1})));
        s.push_str(&frame(4, "SSE_REPLY_END", json!({"end_type": 2})));
        s.push_str(&frame(5, "STREAM_CHUNK", json!({
            "message_id": "m1",
            "patch_op": [{"patch_value": {"content_block": [{"block_type": 10000, "block_id": "b2", "content": {"text_block": {"text": "\n\n"}}}]}}]
        })));
        let tail = "需要我帮你**微调字数精准到500字**，同时保留全文美感吗？要不要用工作任务模式帮你优化得更贴合考场作文风格？";
        s.push_str(&frame(6, "CHUNK_DELTA", json!({"text": tail})));
        s.push_str(&frame(7, "SSE_REPLY_END", json!({"end_type": 3})));
        assert_eq!(parse_complete(&s).unwrap(), essay);
    }

    #[test]
    fn byte_at_a_time_and_random_chunk_sizes_match() {
        let fixture = live_like_fixture().replace('\n', "\r\n");
        let expected = parse_complete(&fixture).unwrap();

        let mut framer = SseFramer::new();
        let mut parser = DoubaoStreamParser::new();
        let mut got = String::new();
        for b in fixture.as_bytes() {
            for f in framer.feed(&[*b]) {
                for p in parser.push_frame(&f) {
                    got.push_str(&p);
                }
            }
        }
        for f in framer.finish() {
            for p in parser.push_frame(&f) {
                got.push_str(&p);
            }
        }
        assert_eq!(got, expected);

        let mut seed: u64 = 123456789;
        for _ in 0..200 {
            let mut framer = SseFramer::new();
            let mut parser = DoubaoStreamParser::new();
            let mut got = String::new();
            let bytes = fixture.as_bytes();
            let mut pos = 0;
            while pos < bytes.len() {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let step = (seed % 37 + 1) as usize;
                let end = (pos + step).min(bytes.len());
                for f in framer.feed(&bytes[pos..end]) {
                    for p in parser.push_frame(&f) {
                        got.push_str(&p);
                    }
                }
                pos = end;
            }
            for f in framer.finish() {
                for p in parser.push_frame(&f) {
                    got.push_str(&p);
                }
            }
            assert_eq!(got, expected);
        }
    }

    #[test]
    fn missing_end_type_errors() {
        let body = frame(1, "CHUNK_DELTA", json!({"text": "hi"}));
        assert_eq!(parse_complete(&body).unwrap_err(), "Doubao stream ended without end_type=3");
    }

    #[test]
    fn multiline_data_joined_with_newline_like_sse_spec() {
        let raw = concat!(
            "event: STREAM_MSG_NOTIFY\n",
            "data: {\"meta\":{\"user_type\":2,\"message_id\":\"m\"},\"content\":{\"content_block\":[{\"block_id\":\"b1\",\"content\":{\"text_block\":{\"text\":\"A\"}}}]}}\n\n",
            "event: CHUNK_DELTA\n",
            "data: {\"text\":\n",
            "data: \"BC\"}\n\n",
            "event: SSE_REPLY_END\n",
            "data: {\"end_type\":3}"
        );
        assert_eq!(parse_complete(raw).unwrap(), "ABC");
    }

    #[test]
    fn stream_error_rate_limit_verify_is_reported() {
        let mut s = String::new();
        s.push_str(&frame(1, "STREAM_ERROR", json!({
            "error_code": 710022004,
            "error_msg": "rate limited",
            "extra": {"decision": "{\"code\":\"10000\",\"from\":\"shark_admin\",\"type\":\"verify\",\"verify_scene\":\"doubao_message_web\"}"}
        })));
        s.push_str(&frame(2, "SSE_REPLY_END", json!({"end_type": 3})));

        let mut framer = SseFramer::new();
        let mut parser = DoubaoStreamParser::new();
        for f in framer.feed(s.as_bytes()).into_iter().chain(framer.finish()) {
            parser.push_frame(&f);
        }
        let se = parser.stream_error().expect("stream error recorded");
        assert_eq!(se.code, 710022004);
        assert!(se.rate_limited);
        assert!(se.verify_required);
        assert!(parser.is_finished());
        assert_eq!(parser.emitted_bytes(), 0);
        assert_eq!(
            parse_complete(&s).unwrap_err(),
            "Doubao STREAM_ERROR 710022004: rate limited"
        );
    }

    #[test]
    fn stream_error_generic_is_not_marked_rate_limited() {
        let s = frame(1, "STREAM_ERROR", json!({"error_code": 50001, "error_msg": "model overloaded"}));
        assert_eq!(
            parse_complete(&s).unwrap_err(),
            "Doubao STREAM_ERROR 50001: model overloaded"
        );
        let mut framer = SseFramer::new();
        let mut parser = DoubaoStreamParser::new();
        for f in framer.feed(s.as_bytes()) {
            parser.push_frame(&f);
        }
        let se = parser.stream_error().unwrap();
        assert!(!se.rate_limited);
        assert!(!se.verify_required);
    }

    #[test]
    fn real_doubao_txt_and_mixed_image_pdf_sse_parse_cleanly() {
        let txt_sse = include_str!("../tests/fixtures/sse_real_txt_attachment.sse");
        assert_eq!(parse_complete(txt_sse).unwrap(), "量子蓝莓-8842-XZ");

        let mixed_sse = include_str!("../tests/fixtures/sse_real_mixed_image_pdf.sse");
        let parsed = parse_complete(mixed_sse).unwrap();
        assert_eq!(parsed, "IMG=ORANGE-7391；PDF=翡翠菠萝-6621-ALPHA|P77-QUARTZ");
        assert!(!parsed.contains("已阅读内容"));
        assert!(!parsed.contains("aka.doubaocdn.com"));
        assert!(!parsed.contains("正在"));
    }
}
