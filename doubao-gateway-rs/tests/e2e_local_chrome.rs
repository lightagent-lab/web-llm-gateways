use std::convert::Infallible;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use bytes::Bytes;
use doubao_gateway_rs::browser::BrowserHttp;
use doubao_gateway_rs::config::Config;
use doubao_gateway_rs::ids;
use doubao_gateway_rs::server::{build_router, AppState};
use doubao_gateway_rs::worker::Pool;
use futures_util::Stream;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

struct MockState {
    cur_inflight: AtomicUsize,
    max_inflight: AtomicUsize,
    prompts: Mutex<Vec<String>>,
    att_records: Mutex<Vec<Value>>,
}

struct TrackedBodyStream {
    inner: Pin<Box<dyn Stream<Item = Result<Bytes, Infallible>> + Send>>,
    _guard: InflightGuard,
}

impl Stream for TrackedBodyStream {
    type Item = Result<Bytes, Infallible>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

struct InflightGuard {
    shared: Arc<MockState>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.shared.cur_inflight.fetch_sub(1, Ordering::SeqCst);
    }
}

fn extract_tag(prompt: &str) -> String {
    if let Some(pos) = prompt.find("TAG_") {
        let rest = &prompt[pos..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len())
            .min(60);
        rest[..end].to_string()
    } else {
        "TAG_DEFAULT".to_string()
    }
}

fn expected_for(tag: &str) -> String {
    format!("回答[{}]：中文干净UTF-8🚀 第二段✨ 第三段\n尾注。", tag)
}

fn sse(id: u32, event: &str, payload: Value) -> String {
    format!("id: {}\nevent: {}\ndata: {}\n\n", id, event, payload)
}

fn sse_response_from_stream<S>(stream: S) -> Response
where
    S: Stream<Item = Result<Bytes, Infallible>> + Send + 'static,
{
    let mut res = Response::new(Body::from_stream(stream));
    *res.status_mut() = StatusCode::OK;
    res.headers_mut().insert(header::CONTENT_TYPE, axum::http::HeaderValue::from_static("text/event-stream; charset=utf-8"));
    res.headers_mut().insert(header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-cache"));
    res
}

async fn mock_page() -> Response {
    let html = r#"<!doctype html><html><head><meta charset="utf-8"><title>mock doubao</title></head>
<body style="padding:20px">
<button id="newchat" style="width:180px;height:32px;display:flex;flex-direction:column"><span>新对话</span><span>Ctrl Shift K</span></button>
<div><textarea id="t" style="width:640px;height:120px;margin-top:12px"></textarea></div>
<input type="file" id="f" multiple style="display:none">
<div id="attWrap"></div>
<button id="send" aria-label="发送" style="width:80px;height:32px">发送</button>
<script>
  window.__pageResults = [];
  window.__abortedCount = 0;
  window.__newChatClicks = 0;
  window.__convSeq = 0;
  window.__attReadyAt = 0;
  const t = document.getElementById('t');
  const fileInput = document.getElementById('f');
  function cardReady(el) {
    if (el.getAttribute('data-testid') === 'attachment-image-card') {
      return !el.querySelector('[class*="loadingMask"]') && !/%/.test(el.innerText || '');
    }
    return el.getAttribute('data-available') === 'true';
  }
  function checkAllReady() {
    const area = document.getElementById('attArea');
    if (!area) return;
    const cards = Array.from(area.querySelectorAll('[data-testid="attachment_file_item"], [data-testid="attachment-image-card"]'));
    if (cards.length > 0 && cards.every(cardReady)) window.__attReadyAt = Date.now();
  }
  fileInput.addEventListener('change', () => {
    let area = document.getElementById('attArea');
    if (!area) {
      area = document.createElement('div');
      area.id = 'attArea';
      area.setAttribute('data-testid', 'attachment_area');
      document.getElementById('attWrap').appendChild(area);
    }
    const files = Array.from(fileInput.files || []);
    files.forEach(f => {
      const isImg = /\.(png|jpe?g|webp)$/i.test(f.name);
      const card = document.createElement('div');
      card.setAttribute('data-testid', isImg ? 'attachment-image-card' : 'attachment_file_item');
      if (!isImg) card.setAttribute('data-available', 'false');
      if (isImg) card.setAttribute('data-kind', 'image');
      const span = document.createElement('span');
      span.className = 'ft';
      span.textContent = isImg ? '0%' : (f.name + ' 上传中... 0%');
      card.appendChild(span);
      if (isImg) {
        const mask = document.createElement('div');
        mask.className = 'loadingMask-mock';
        card.appendChild(mask);
      }
      const del = document.createElement('span');
      del.setAttribute('data-testid', isImg ? 'attachment-delete-btn' : 'message_nested_content_file_delete');
      card.appendChild(del);
      area.appendChild(card);
      setTimeout(() => {
        if (!card.isConnected) return;
        if (isImg) {
          const m = card.querySelector('[class*="loadingMask"]');
          if (m) m.remove();
          span.textContent = '';
        } else {
          card.setAttribute('data-available', 'true');
          span.textContent = f.name + ' · ok';
        }
        checkAllReady();
      }, isImg ? 160 : 220);
    });
  });
  document.addEventListener('click', e => {
    const b = e.target && e.target.closest ? e.target.closest('[data-testid="message_nested_content_file_delete"], [data-testid="attachment-delete-btn"]') : null;
    if (!b) return;
    const card = b.closest('[data-testid="attachment_file_item"], [data-testid="attachment-image-card"]');
    const area = document.getElementById('attArea');
    if (card) card.remove();
    if (area && !area.querySelector('[data-testid="attachment_file_item"], [data-testid="attachment-image-card"]')) area.remove();
  }, true);
  function clearComposer() {
    t.value = '';
    fileInput.value = '';
    const area = document.getElementById('attArea');
    if (area) area.remove();
    window.__attReadyAt = 0;
  }
  async function sendPrompt() {
    const val = t.value;
    const sentFiles = Array.from(fileInput.files || []).map(x => ({name: x.name, size: x.size}));
    const domChips = Array.from(document.querySelectorAll('[data-testid="attachment_area"] [data-testid="attachment_file_item"], [data-testid="attachment_area"] [data-testid="attachment-image-card"]')).map(el => (el.textContent || '').trim());
    if (!val && sentFiles.length === 0) return;
    const readyAgoMs = window.__attReadyAt ? (Date.now() - window.__attReadyAt) : -1;
    clearComposer();
    history.pushState({}, '', '/chat/' + (++window.__convSeq));
    try {
      const r = await fetch('/chat/completion?a_bogus=mock' + Date.now(), {
        method: 'POST',
        headers: {'content-type': 'application/json'},
        body: JSON.stringify({body: val, files: sentFiles, domChips, readyAgoMs})
      });
      const txt = await r.text();
      window.__pageResults.push({status: r.status, len: txt.length, text: txt.slice(0, 60)});
    } catch (e) {
      window.__abortedCount++;
      window.__pageResults.push({err: String(e)});
    }
  }
  t.addEventListener('keydown', e => {
    if (e.key === 'Enter' && !e.shiftKey) {
      e.preventDefault();
      sendPrompt();
    }
  });
  document.getElementById('send').addEventListener('click', () => sendPrompt());
  document.getElementById('newchat').addEventListener('click', () => {
    window.__newChatClicks++;
    clearComposer();
    history.pushState({}, '', '/');
  });
</script></body></html>"#;
    let mut res = Response::new(Body::from(html));
    res.headers_mut().insert(header::CONTENT_TYPE, axum::http::HeaderValue::from_static("text/html; charset=utf-8"));
    res
}

async fn mock_completion(
    axum::extract::State(shared): axum::extract::State<Arc<MockState>>,
    req: axum::extract::Request,
) -> Response {
    let bytes = axum::body::to_bytes(req.into_body(), 8 * 1024 * 1024).await.unwrap_or_default();
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
    let prompt = v.get("body").and_then(Value::as_str).unwrap_or("").to_string();
    let tag = extract_tag(&prompt);
    shared.prompts.lock().unwrap().push(prompt);
    let files_arr = v.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
    let att_suffix = if files_arr.is_empty() {
        String::new()
    } else {
        let sizes: Vec<String> = files_arr.iter().map(|f| f.get("size").and_then(Value::as_u64).unwrap_or(0).to_string()).collect();
        format!(" |ATT_COUNT={}|ATT_SIZES={}", files_arr.len(), sizes.join(","))
    };
    shared.att_records.lock().unwrap().push(json!({
        "prompt": v.get("body").and_then(Value::as_str).unwrap_or(""),
        "files": files_arr,
        "domChips": v.get("domChips").and_then(Value::as_array).cloned().unwrap_or_default(),
        "readyAgoMs": v.get("readyAgoMs").and_then(Value::as_i64).unwrap_or(-1),
    }));

    if tag == "TAG_HTTP_ERR" {
        let mut res = Response::new(Body::from(r#"{"error":"mock forbidden"}"#));
        *res.status_mut() = StatusCode::FORBIDDEN;
        res.headers_mut().insert(header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/json"));
        return res;
    }
    if tag == "TAG_RATE_LIMIT" {
        let body = sse(1, "STREAM_ERROR", json!({
            "error_code": 710022004,
            "error_msg": "rate limited",
            "extra": {"decision": "{\"code\":\"10000\",\"type\":\"verify\",\"verify_scene\":\"doubao_message_web\"}"}
        })) + &sse(2, "SSE_REPLY_END", json!({"end_type": 3}));
        return sse_response_from_stream(futures_util::stream::once(async move { Ok(Bytes::from(body)) }));
    }

    let cur = shared.cur_inflight.fetch_add(1, Ordering::SeqCst) + 1;
    loop {
        let prev_max = shared.max_inflight.load(Ordering::SeqCst);
        if cur <= prev_max {
            break;
        }
        if shared.max_inflight.compare_exchange(prev_max, cur, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            break;
        }
    }
    let guard = InflightGuard { shared: shared.clone() };

    let s = async_stream::stream! {
        let mut id = 1;
        match tag.as_str() {
            "TAG_NO_END" => {
                yield Ok(Bytes::from(sse(id, "STREAM_MSG_NOTIFY", json!({
                    "meta": {"user_type": 2, "message_id": format!("m_{}", tag)},
                    "content": {"content_block": [{"block_type": 10040, "block_id": "think", "content": {"thinking_block": {"finish_title": "思考中"}}}]}
                }))));
                id += 1;
                yield Ok(Bytes::from(sse(id, "CHUNK_DELTA", json!({"text": "纯思考内容没有正文"}))));
                tokio::time::sleep(Duration::from_millis(100)).await;
                return;
            }
            "TAG_EMPTY" => {
                yield Ok(Bytes::from(sse(id, "SSE_REPLY_END", json!({"end_type": 3}))));
                return;
            }
            _ => {}
        }

        let mid = format!("m_{}", tag);
        let pre_frames = vec![
            sse(id, "SSE_HEARTBEAT", json!({})),
            sse(id + 1, "STREAM_MSG_NOTIFY", json!({
                "meta": {"user_type": 1, "message_id": format!("u_{}", tag)},
                "content": {"content_block": [{"block_id": "u1", "content": {"text_block": {"text": "USER_ECHO_SHOULD_NOT_APPEAR"}}}]}
            })),
            sse(id + 2, "STREAM_MSG_NOTIFY", json!({
                "meta": {"user_type": 2, "message_id": mid},
                "content": {"content_block": [{"block_type": 10040, "block_id": "think", "content": {"thinking_block": {"finish_title": "已思考"}}}]}
            })),
            sse(id + 3, "STREAM_CHUNK", json!({
                "message_id": mid,
                "patch_op": [{"patch_value": {"content_block": [{"block_type": 10000, "block_id": "bt", "parent_id": "think", "content": {"text_block": {"text": "思考块正文不应混入"}}}]}}]
            })),
            sse(id + 4, "CHUNK_DELTA", json!({"text": "思考delta不应输出"})),
        ];
        for f in pre_frames {
            yield Ok(Bytes::from(f));
        }
        id += 5;

        if tag == "TAG_SLOW" {
            for i in 0..20 {
                let payload = if i == 0 {
                    sse(id, "STREAM_CHUNK", json!({
                        "message_id": mid,
                        "patch_op": [{"patch_value": {"content_block": [{"block_type": 10000, "block_id": "b1", "content": {"text_block": {"text": format!("回答[{}]：慢速0", tag)}}}]}}]
                    }))
                } else {
                    sse(id, "CHUNK_DELTA", json!({"text": format!(" {}", i)}))
                };
                id += 1;
                yield Ok(Bytes::from(payload));
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            yield Ok(Bytes::from(sse(id, "SSE_REPLY_END", json!({"end_type": 3}))));
            return;
        }

        tokio::time::sleep(Duration::from_millis(120)).await;
        yield Ok(Bytes::from(sse(id, "STREAM_CHUNK", json!({
            "message_id": "other_message_id",
            "patch_op": [{"patch_value": {"content_block": [{"block_type": 10000, "block_id": "bx", "content": {"text_block": {"text": "WRONG_MSG_ID_SHOULD_NOT_APPEAR"}}}]}}]
        }))));
        id += 1;
        yield Ok(Bytes::from(sse(id, "STREAM_CHUNK", json!({
            "message_id": mid,
            "patch_op": [{"patch_value": {"content_block": [{"block_type": 10000, "block_id": "b1", "content": {"text_block": {"text": format!("回答[{}]：中文干净UTF-8🚀{}", tag, att_suffix)}}}]}}]
        }))));
        id += 1;
        tokio::time::sleep(Duration::from_millis(120)).await;
        yield Ok(Bytes::from(sse(id, "CHUNK_DELTA", json!({"text": " 第二段✨"}))));
        id += 1;
        tokio::time::sleep(Duration::from_millis(120)).await;
        yield Ok(Bytes::from(sse(id, "CHUNK_DELTA", json!({"text": " 第三段"}))));
        id += 1;
        tokio::time::sleep(Duration::from_millis(120)).await;
        yield Ok(Bytes::from(sse(id, "SSE_REPLY_END", json!({"end_type": 1}))));
        id += 1;
        tokio::time::sleep(Duration::from_millis(120)).await;
        yield Ok(Bytes::from(sse(id, "SSE_REPLY_END", json!({"end_type": 2}))));
        id += 1;
        yield Ok(Bytes::from(sse(id, "CHUNK_DELTA", json!({"text": "\n尾注。"}))));
        id += 1;
        tokio::time::sleep(Duration::from_millis(120)).await;
        yield Ok(Bytes::from(sse(id, "SSE_REPLY_END", json!({"end_type": 3}))));
        tokio::time::sleep(Duration::from_millis(400)).await;
        yield Ok(Bytes::from(sse(id + 1, "SSE_HEARTBEAT", json!({}))));
    };

    let boxed: Pin<Box<dyn Stream<Item = Result<Bytes, Infallible>> + Send>> = Box::pin(s);
    sse_response_from_stream(TrackedBodyStream { inner: boxed, _guard: guard })
}

fn find_chrome() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("DOUBAO_TEST_CHROME_BIN") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    for candidate in [
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ] {
        let pb = PathBuf::from(candidate);
        if pb.exists() {
            return Some(pb);
        }
    }
    None
}

struct ChromeGuard {
    child: Child,
    profile_dir: PathBuf,
}

impl Drop for ChromeGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            let _ = Command::new("taskkill")
                .args(["/PID", &self.child.id().to_string(), "/T", "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        for _ in 0..5 {
            if std::fs::remove_dir_all(&self.profile_dir).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn base_test_config(cdp_url: String, start_url: String) -> Config {
    Config {
        host: "127.0.0.1".into(),
        port: 0,
        cdp_url,
        model_id: "doubao-web".into(),
        model_strict: true,
        model_aliases: vec![],
        request_timeout: Duration::from_secs(10),
        submit_timeout: Duration::from_secs(4),
        max_body_bytes: 2_000_000,
        start_url,
        gateway_key: None,
        max_concurrency: 2,
        queue_capacity: 16,
        queue_timeout: Duration::from_secs(30),
        busy_mode: "queue".into(),
        fresh_conversation: true,
        target_host: "127.0.0.1".into(),
        target_host_suffix: "127.0.0.1".into(),
        rate_limit_backoff: Duration::from_millis(50),
        min_submit_interval: Duration::from_millis(10),
        debug_sse_dir: None,
        attachment_timeout: Duration::from_secs(15),
        attachment_fetch_timeout: Duration::from_secs(10),
        max_attachments: 10,
        max_attachment_bytes: 100 * 1024 * 1024,
        max_image_bytes: 20 * 1024 * 1024,
    }
}

async fn serve_router(app: Router) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, handle)
}

struct RawResp {
    status: u16,
    raw: Vec<u8>,
    body: Vec<u8>,
    header_len: usize,
    is_chunked: bool,
    timeline: Vec<(u128, usize)>,
    total_ms: u128,
}

impl RawResp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("invalid JSON ({}) in {:?}: {}", e, self.status, self.text()))
    }

    fn body_arrival_ms(&self, byte_pos: usize) -> u128 {
        if !self.is_chunked {
            return t_at(&self.timeline, self.header_len + byte_pos);
        }
        let raw = &self.raw;
        let mut cursor = self.header_len;
        let mut decoded_before = 0usize;
        while cursor < raw.len() {
            let mut line_end = cursor;
            while line_end + 1 < raw.len() && !(raw[line_end] == b'\r' && raw[line_end + 1] == b'\n') {
                line_end += 1;
            }
            if line_end + 1 >= raw.len() {
                break;
            }
            let size_str = String::from_utf8_lossy(&raw[cursor..line_end]);
            let size_hex = size_str.split(';').next().unwrap_or("0").trim();
            let Ok(size) = usize::from_str_radix(size_hex, 16) else { break };
            cursor = line_end + 2;
            if size == 0 {
                break;
            }
            let data_end = (cursor + size).min(raw.len());
            if byte_pos < decoded_before + size {
                return t_at(&self.timeline, data_end);
            }
            decoded_before += size;
            cursor = (data_end + 2).min(raw.len());
        }
        self.total_ms
    }
}

fn t_at(timeline: &[(u128, usize)], raw_pos: usize) -> u128 {
    for &(t, cum) in timeline {
        if cum >= raw_pos {
            return t;
        }
    }
    timeline.last().map(|x| x.0).unwrap_or(0)
}

fn dechunk(raw: &[u8], header_len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cursor = header_len;
    while cursor < raw.len() {
        let mut line_end = cursor;
        while line_end + 1 < raw.len() && !(raw[line_end] == b'\r' && raw[line_end + 1] == b'\n') {
            line_end += 1;
        }
        if line_end + 1 >= raw.len() {
            break;
        }
        let size_str = String::from_utf8_lossy(&raw[cursor..line_end]);
        let size_hex = size_str.split(';').next().unwrap_or("0").trim();
        let Ok(size) = usize::from_str_radix(size_hex, 16) else { break };
        cursor = line_end + 2;
        if size == 0 {
            break;
        }
        let end = (cursor + size).min(raw.len());
        out.extend_from_slice(&raw[cursor..end]);
        cursor = (end + 2).min(raw.len());
    }
    out
}

async fn raw_request(addr: std::net::SocketAddr, method: &str, path: &str, body: &str, key: Option<&str>) -> RawResp {
    let auth_line = match key {
        Some(k) => format!("Authorization: Bearer {}\r\n", k),
        None => String::new(),
    };
    raw_request_auth(addr, method, path, body, &auth_line).await
}

async fn raw_request_xkey(addr: std::net::SocketAddr, method: &str, path: &str, body: &str, key: Option<&str>) -> RawResp {
    let auth_line = match key {
        Some(k) => format!("x-api-key: {}\r\n", k),
        None => String::new(),
    };
    raw_request_auth(addr, method, path, body, &auth_line).await
}

async fn raw_request_auth(addr: std::net::SocketAddr, method: &str, path: &str, body: &str, auth_line: &str) -> RawResp {
    let mut stream = TcpStream::connect(addr).await.expect("connect gateway");
    let req = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{}Connection: close\r\nContent-Length: {}\r\n\r\n{}",
        method,
        path,
        addr.port(),
        auth_line,
        body.len(),
        body
    );
    let t0 = Instant::now();
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    let mut timeline: Vec<(u128, usize)> = Vec::new();
    let mut buf = [0u8; 8192];
    let fut = async {
        loop {
            match stream.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    timeline.push((t0.elapsed().as_millis(), raw.len()));
                }
                Err(_) => break,
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(30), fut).await;
    let total_ms = t0.elapsed().as_millis();
    let header_pos = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("HTTP headers present");
    let header_len = header_pos + 4;
    let head_text = String::from_utf8_lossy(&raw[..header_pos]).into_owned();
    let status: u16 = head_text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let lower_head = head_text.to_ascii_lowercase();
    let is_chunked = lower_head.contains("transfer-encoding: chunked");
    let content_len = lower_head.lines().find_map(|l| {
        l.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok())
    });
    let body = if is_chunked {
        dechunk(&raw, header_len)
    } else if let Some(n) = content_len {
        raw[header_len..(header_len + n).min(raw.len())].to_vec()
    } else {
        raw[header_len..].to_vec()
    };
    RawResp { status, raw, body, header_len, is_chunked, timeline, total_ms }
}

fn parse_sse_events(raw_text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let normalized = raw_text.replace("\r\n", "\n");
    for block in normalized.split("\n\n") {
        let mut ev = String::new();
        let mut data = Vec::new();
        for line in block.lines() {
            if let Some(v) = line.strip_prefix("event:") {
                ev = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("data:") {
                data.push(v.trim_start().to_string());
            }
        }
        if !data.is_empty() {
            if ev.is_empty() {
                ev = "message".to_string();
            }
            out.push((ev, data.join("\n")));
        }
    }
    out
}

async fn spawn_pool(cfg: Config) -> (std::net::SocketAddr, Arc<Pool>, tokio::task::JoinHandle<()>) {
    let cfg = Arc::new(cfg);
    let browser = Arc::new(BrowserHttp::new(&cfg.cdp_url).unwrap());
    let pool = Pool::start(cfg.clone(), browser.clone());
    let app = build_router(AppState { pool: pool.clone(), cfg, browser });
    let (addr, handle) = serve_router(app).await;
    (addr, pool, handle)
}

fn chat_body(tag: &str, stream: bool) -> String {
    json!({
        "model": "doubao-web",
        "stream": stream,
        "messages": [{"role": "user", "content": format!("{} 请回答", tag)}],
    })
    .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_gateway_against_real_chrome() {
    let Some(chrome_bin) = find_chrome() else {
        eprintln!("SKIP e2e_local_chrome: Chrome/Chromium not found (set DOUBAO_TEST_CHROME_BIN)");
        return;
    };

    let mock_shared = Arc::new(MockState {
        cur_inflight: AtomicUsize::new(0),
        max_inflight: AtomicUsize::new(0),
        prompts: Mutex::new(Vec::new()),
        att_records: Mutex::new(Vec::new()),
    });
    const FIXTURE_PNG: &[u8] = b"\x89PNG\r\n\x1a\nMOCK_FIXTURE_PNG_BYTES";
    async fn mock_png() -> Response {
        let mut r = Response::new(Body::from(FIXTURE_PNG));
        r.headers_mut().insert(header::CONTENT_TYPE, axum::http::HeaderValue::from_static("image/png"));
        r
    }
    let mock_app = Router::new()
        .route("/", get(mock_page))
        .route("/chat/{id}", get(mock_page))
        .route("/chat/completion", post(mock_completion))
        .route("/fixture.png", get(mock_png))
        .with_state(mock_shared.clone());
    let (mock_addr, _mock_handle) = serve_router(mock_app).await;
    let start_url = format!("http://{}/", mock_addr);

    let profile_dir = std::env::temp_dir().join(format!("doubao-gw-e2e-{}", ids::new_uuid()));
    std::fs::create_dir_all(&profile_dir).unwrap();
    let child = Command::new(&chrome_bin)
        .args([
            "--headless=new",
            "--remote-debugging-port=0",
            &format!("--user-data-dir={}", profile_dir.display()),
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-gpu",
            "--disable-dev-shm-usage",
            "--disable-background-timer-throttling",
            "--disable-backgrounding-occluded-windows",
            "--disable-renderer-backgrounding",
            "--disable-features=CalculateNativeWinOcclusion",
            "--no-sandbox",
            "about:blank",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn local Chrome");
    let chrome_guard = ChromeGuard { child, profile_dir: profile_dir.clone() };

    let devtools_file = profile_dir.join("DevToolsActivePort");
    let mut cdp_port = None;
    for _ in 0..100 {
        if let Ok(txt) = std::fs::read_to_string(&devtools_file) {
            if let Some(line) = txt.lines().next() {
                if let Ok(p) = line.trim().parse::<u16>() {
                    cdp_port = Some(p);
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let cdp_port = cdp_port.expect("Chrome DevToolsActivePort written");
    let cdp_url = format!("http://127.0.0.1:{}", cdp_port);
    let cdp_http = BrowserHttp::new(&cdp_url).unwrap();
    for _ in 0..50 {
        if cdp_http.version_ok().await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(cdp_http.version_ok().await, "CDP /json/version reachable");
    let initial_pages = cdp_http.list_pages().await.unwrap();

    // ---- Pool A: main functional / streaming / concurrency pool (max_concurrency=2) ----
    let (addr_a, pool_a, handle_a) = spawn_pool(base_test_config(cdp_url.clone(), start_url.clone())).await;

    let models = raw_request(addr_a, "GET", "/v1/models", "", None).await;
    assert_eq!(models.status, 200);
    assert_eq!(models.json()["data"][0]["id"], "doubao-web");
    assert_eq!(models.json()["data"][0]["type"], "model");
    let model_retrieve = raw_request(addr_a, "GET", "/v1/models/doubao-web", "", None).await;
    assert_eq!(model_retrieve.status, 200);
    assert_eq!(model_retrieve.json()["id"], "doubao-web");
    assert_eq!(raw_request(addr_a, "GET", "/v1/models/nope", "", None).await.status, 404);
    let not_found = raw_request(addr_a, "GET", "/v1/chat/completions", "", None).await;
    assert_eq!(not_found.status, 404);
    assert_eq!(not_found.json()["error"]["message"], "not found");

    // Warm up 2 worker slots in parallel.
    let warm_a_body = chat_body("TAG_WARM_A", false);
    let warm_b_body = chat_body("TAG_WARM_B", false);
    let warm = tokio::join!(
        raw_request(addr_a, "POST", "/v1/chat/completions", &warm_a_body, None),
        raw_request(addr_a, "POST", "/v1/chat/completions", &warm_b_body, None),
    );
    assert_eq!(warm.0.status, 200, "warm A body: {}", warm.0.text());
    assert_eq!(warm.1.status, 200, "warm B body: {}", warm.1.text());
    assert_eq!(warm.0.json()["choices"][0]["message"]["content"], expected_for("TAG_WARM_A"));
    assert_eq!(warm.1.json()["choices"][0]["message"]["content"], expected_for("TAG_WARM_B"));

    let health = raw_request(addr_a, "GET", "/health", "", None).await.json();
    assert_eq!(health["engine"], "rust");
    assert_eq!(health["connected"], true);
    assert_eq!(health["streaming"], true);

    // Non-stream completes at end_type=3 (~720ms) without waiting the trailing 400ms heartbeat.
    let ns = raw_request(addr_a, "POST", "/v1/chat/completions", &chat_body("TAG_NONSTREAM", false), None).await;
    assert_eq!(ns.status, 200, "non-stream body: {}", ns.text());
    assert_eq!(ns.json()["object"], "chat.completion");
    assert_eq!(ns.json()["choices"][0]["message"]["content"], expected_for("TAG_NONSTREAM"));
    assert!(ns.json()["usage"]["prompt_tokens"].as_u64().unwrap_or(0) > 0);
    assert!(ns.json()["usage"]["completion_tokens"].as_u64().unwrap_or(0) > 0);
    assert!(ns.total_ms < 1080, "expected early completion at end_type=3, got {} ms", ns.total_ms);
    eprintln!("[metric] non-stream total = {} ms (upstream EOF ~1120ms, end_type=3 ~720ms)", ns.total_ms);

    // Streaming chat completions: real incremental deltas + clean UTF-8 + correct chunk object.
    let st = raw_request(addr_a, "POST", "/v1/chat/completions", &chat_body("TAG_STREAM", true), None).await;
    assert_eq!(st.status, 200, "stream status/body: {}", st.text());
    let st_text = st.text();
    assert!(st_text.contains("data: [DONE]"), "missing [DONE]: {}", st_text);
    let events = parse_sse_events(&st_text);
    let mut assembled = String::new();
    let mut content_chunks = 0usize;
    let mut first_delta_pos = None;
    let mut search_from = 0usize;
    for (_, data) in &events {
        if data == "[DONE]" {
            continue;
        }
        let v: Value = serde_json::from_str(data).unwrap();
        assert_eq!(v["object"], "chat.completion.chunk");
        let needle = format!("data: {}", data);
        let rel = st_text[search_from..].find(&needle).expect("find sse block");
        let pos_in_norm = search_from + rel;
        search_from = pos_in_norm + needle.len();
        if let Some(c) = v["choices"][0]["delta"]["content"].as_str().filter(|s| !s.is_empty()) {
            assembled.push_str(c);
            content_chunks += 1;
            if first_delta_pos.is_none() {
                first_delta_pos = Some(pos_in_norm + needle.len());
            }
        }
    }
    assert_eq!(assembled, expected_for("TAG_STREAM"));
    assert!(content_chunks >= 4, "expected >=4 content chunks, got {}", content_chunks);
    let first_ms = st.body_arrival_ms(first_delta_pos.unwrap());
    assert!(first_ms < st.total_ms.saturating_sub(200), "not incremental: first delta at {} ms, total {} ms", first_ms, st.total_ms);
    assert!(first_ms < 600, "first visible delta too late: {} ms (upstream takes ~720ms to end3)", first_ms);
    assert!(st.total_ms < 1080, "stream took too long (should stop at end_type=3): {} ms", st.total_ms);
    eprintln!("[metric] chat stream: first visible delta = {} ms, total = {} ms, content chunks = {}", first_ms, st.total_ms, content_chunks);

    // Responses API: non-stream + stream protocol checks.
    let resp_ns_body = json!({"model": "doubao-web", "input": "TAG_RESP_NS 你好"}).to_string();
    let resp_ns = raw_request(addr_a, "POST", "/v1/responses", &resp_ns_body, None).await;
    assert_eq!(resp_ns.status, 200);
    assert_eq!(resp_ns.json()["object"], "response");
    assert_eq!(resp_ns.json()["status"], "completed");
    assert_eq!(resp_ns.json()["output"][0]["content"][0]["text"], expected_for("TAG_RESP_NS"));

    let resp_st_body = json!({"model": "doubao-web", "input": "TAG_RESP_ST 你好", "stream": true}).to_string();
    let resp_st = raw_request(addr_a, "POST", "/v1/responses", &resp_st_body, None).await;
    assert_eq!(resp_st.status, 200);
    let rev = parse_sse_events(&resp_st.text());
    let mut delta_text = String::new();
    let mut delta_count = 0usize;
    let mut saw_created = false;
    let mut saw_completed = false;
    for (seq_expected, (ev, data)) in rev.iter().enumerate() {
        let v: Value = serde_json::from_str(data).unwrap();
        assert_eq!(v["sequence_number"].as_u64(), Some(seq_expected as u64));
        match ev.as_str() {
            "response.created" => {
                assert_eq!(delta_count, 0);
                saw_created = true;
            }
            "response.output_text.delta" => {
                delta_count += 1;
                delta_text.push_str(v["delta"].as_str().unwrap_or(""));
            }
            "response.completed" => {
                assert_eq!(v["response"]["output"][0]["content"][0]["text"].as_str(), Some(expected_for("TAG_RESP_ST").as_str()));
                saw_completed = true;
            }
            _ => {}
        }
    }
    assert!(saw_created && saw_completed);
    assert!(delta_count >= 4, "expected multiple response deltas, got {}", delta_count);
    assert_eq!(delta_text, expected_for("TAG_RESP_ST"));

    // stream_options.include_usage: emit choices=[] usage chunk right before [DONE].
    let inc_body = json!({
        "model": "doubao-web",
        "stream": true,
        "stream_options": {"include_usage": true},
        "messages": [{"role": "user", "content": "TAG_INC_USAGE 请回答"}],
    })
    .to_string();
    let inc = raw_request(addr_a, "POST", "/v1/chat/completions", &inc_body, None).await;
    assert_eq!(inc.status, 200, "include_usage body: {}", inc.text());
    let inc_events = parse_sse_events(&inc.text());
    let data_payloads: Vec<&str> = inc_events
        .iter()
        .map(|(_, d)| d.as_str())
        .filter(|d| *d != "[DONE]")
        .collect();
    assert_eq!(inc_events.last().map(|x| x.1.as_str()), Some("[DONE]"));
    let last_chunk: Value = serde_json::from_str(data_payloads.last().unwrap()).unwrap();
    assert_eq!(last_chunk["choices"].as_array().map(|a| a.len()), Some(0));
    assert!(last_chunk["usage"]["prompt_tokens"].as_u64().unwrap_or(0) > 0);
    assert!(last_chunk["usage"]["completion_tokens"].as_u64().unwrap_or(0) > 0);
    // Default stream (no include_usage) must not append a choices=[] usage chunk.
    for (_, d) in &events {
        if d == "[DONE]" {
            continue;
        }
        let v: Value = serde_json::from_str(d).unwrap();
        assert!(!v["choices"].as_array().map(|a| a.is_empty()).unwrap_or(false), "unexpected empty choices chunk");
    }

    // Anthropic /v1/messages: non-stream, ?beta=true stream, count_tokens, error envelope.
    let ant_ns_body = json!({
        "model": "doubao-web",
        "max_tokens": 128,
        "system": [{"type": "text", "text": "简短作答"}],
        "messages": [{"role": "user", "content": [{"type": "text", "text": "TAG_ANTH_NS 你好"}]}],
    })
    .to_string();
    let ant_ns = raw_request(addr_a, "POST", "/v1/messages", &ant_ns_body, None).await;
    assert_eq!(ant_ns.status, 200, "anthropic ns body: {}", ant_ns.text());
    assert_eq!(ant_ns.json()["type"], "message");
    assert_eq!(ant_ns.json()["role"], "assistant");
    assert_eq!(ant_ns.json()["content"][0]["type"], "text");
    assert_eq!(ant_ns.json()["content"][0]["text"], expected_for("TAG_ANTH_NS"));
    assert_eq!(ant_ns.json()["stop_reason"], "end_turn");
    assert!(ant_ns.json()["usage"]["input_tokens"].as_u64().unwrap_or(0) > 0);
    assert!(ant_ns.json()["usage"]["output_tokens"].as_u64().unwrap_or(0) > 0);

    let ant_st_body = json!({
        "model": "doubao-web",
        "max_tokens": 128,
        "stream": true,
        "messages": [{"role": "user", "content": "TAG_ANTH_ST 你好"}],
    })
    .to_string();
    let ant_st = raw_request(addr_a, "POST", "/v1/messages?beta=true", &ant_st_body, None).await;
    assert_eq!(ant_st.status, 200, "anthropic st body: {}", ant_st.text());
    let aev = parse_sse_events(&ant_st.text());
    assert_eq!(aev.first().map(|x| x.0.as_str()), Some("message_start"));
    assert_eq!(aev.last().map(|x| x.0.as_str()), Some("message_stop"));
    let mut ant_text = String::new();
    let mut ant_deltas = 0usize;
    let mut saw_block_stop = false;
    let mut saw_msg_delta = false;
    let mut first_ant_delta_pos = None;
    let mut search_ant = 0usize;
    for (ev, data) in &aev {
        let v: Value = serde_json::from_str(data).unwrap();
        assert_eq!(v["type"], ev.as_str(), "anthropic event type mismatch");
        if ev == "content_block_delta" {
            ant_deltas += 1;
            assert_eq!(v["delta"]["type"], "text_delta");
            ant_text.push_str(v["delta"]["text"].as_str().unwrap_or(""));
            if first_ant_delta_pos.is_none() {
                let needle = format!("event: {}\ndata: {}", ev, data);
                let pos = ant_st.text()[search_ant..].find(&needle).expect("find anthropic sse block");
                first_ant_delta_pos = Some(search_ant + pos + needle.len());
                search_ant += pos + needle.len();
            }
        } else if ev == "content_block_stop" {
            saw_block_stop = true;
        } else if ev == "message_delta" {
            assert_eq!(v["delta"]["stop_reason"], "end_turn");
            assert!(v["usage"]["output_tokens"].as_u64().unwrap_or(0) > 0);
            saw_msg_delta = true;
        }
    }
    assert!(saw_block_stop && saw_msg_delta);
    assert!(ant_deltas >= 4, "expected multiple anthropic deltas, got {}", ant_deltas);
    assert_eq!(ant_text, expected_for("TAG_ANTH_ST"));
    let ant_first_ms = ant_st.body_arrival_ms(first_ant_delta_pos.unwrap());
    assert!(ant_first_ms < ant_st.total_ms.saturating_sub(200), "anthropic stream not incremental: {} vs {}", ant_first_ms, ant_st.total_ms);

    let ct = raw_request(addr_a, "POST", "/v1/messages/count_tokens", &ant_ns_body, None).await;
    assert_eq!(ct.status, 200);
    assert!(ct.json()["input_tokens"].as_u64().unwrap_or(0) > 0);

    let ant_img = raw_request(addr_a, "POST", "/v1/messages", r#"{"model":"doubao-web","max_tokens":16,"messages":[{"role":"user","content":[{"type":"image"}]}]}"#, None).await;
    assert_eq!(ant_img.status, 400);
    assert_eq!(ant_img.json()["type"], "error");
    assert_eq!(ant_img.json()["error"]["type"], "invalid_request_error");

    let ant_rl = raw_request(
        addr_a,
        "POST",
        "/v1/messages",
        &json!({"model":"doubao-web","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"TAG_RATE_LIMIT"}]}).to_string(),
        None,
    )
    .await;
    assert_eq!(ant_rl.status, 429, "anthropic 429 body: {}", ant_rl.text());
    assert_eq!(ant_rl.json()["error"]["type"], "rate_limit_error");

    // Concurrency: 4 requests across 2 warm slots must overlap in browser and never cross-talk.
    mock_shared.max_inflight.store(0, Ordering::SeqCst);
    let c_start = Instant::now();
    let b_c0 = chat_body("TAG_C0", false);
    let b_c1 = chat_body("TAG_C1", false);
    let b_c2 = chat_body("TAG_C2", false);
    let b_c3 = chat_body("TAG_C3", false);
    let (c0, c1, c2, c3) = tokio::join!(
        raw_request(addr_a, "POST", "/v1/chat/completions", &b_c0, None),
        raw_request(addr_a, "POST", "/v1/chat/completions", &b_c1, None),
        raw_request(addr_a, "POST", "/v1/chat/completions", &b_c2, None),
        raw_request(addr_a, "POST", "/v1/chat/completions", &b_c3, None),
    );
    let concurrent_ms = c_start.elapsed().as_millis();
    for (idx, r) in [&c0, &c1, &c2, &c3].into_iter().enumerate() {
        assert_eq!(r.status, 200, "concurrent {} failed: {}", idx, r.text());
        let txt = r.json()["choices"][0]["message"]["content"].as_str().unwrap().to_string();
        assert_eq!(txt, expected_for(&format!("TAG_C{}", idx)));
        for other in 0..4 {
            if other != idx {
                assert!(!txt.contains(&format!("TAG_C{}", other)), "cross talk between C{} and C{}", idx, other);
            }
        }
        assert!(!txt.contains("思考") && !txt.contains("SHOULD_NOT_APPEAR"));
    }
    assert!(mock_shared.max_inflight.load(Ordering::SeqCst) >= 2, "requests did not run concurrently in browser");
    assert!(concurrent_ms < 2600, "4 requests on 2 slots took too long (looks serial): {} ms", concurrent_ms);
    eprintln!("[metric] 4 concurrent requests on 2 slots = {} ms, max_inflight = {}", concurrent_ms, mock_shared.max_inflight.load(Ordering::SeqCst));

    // Client page branch integrity: page itself still receives full SSE text through fetch tee.
    let pages = cdp_http.list_pages().await.unwrap();
    let mut page_results_count = 0u64;
    let mut worker_tabs = 0usize;
    for p in &pages {
        if p.url.starts_with(&start_url) || p.url.contains(&format!("127.0.0.1:{}", mock_addr.port())) {
            if let Some(ws) = &p.ws_url {
                if let Ok(cdp) = doubao_gateway_rs::cdp::CdpSession::connect(ws).await {
                    let val = cdp.eval("(window.__pageResults || []).length", false).await.unwrap_or(Value::from(0));
                    page_results_count += val.as_u64().unwrap_or(0);
                    let nc = cdp.eval("(window.__newChatClicks || 0)", false).await.unwrap_or(Value::from(0));
                    assert!(nc.as_u64().unwrap_or(0) >= 1, "SPA new-chat button was clicked between jobs");
                }
            }
            worker_tabs += 1;
        }
    }
    assert_eq!(worker_tabs, 2, "2 dedicated worker tabs expected");
    assert!(page_results_count >= 8, "page's own fetch consumer should have received responses: {}", page_results_count);

    // Error mapping: pre-first-byte errors return real HTTP status even when stream=true.
    for path in ["/v1/chat/completions", "/v1/responses"] {
        let b1 = if path.ends_with("responses") {
            json!({"input": "TAG_NO_END", "stream": false}).to_string()
        } else {
            chat_body("TAG_NO_END", false)
        };
        let b2 = if path.ends_with("responses") {
            json!({"input": "TAG_NO_END", "stream": true}).to_string()
        } else {
            chat_body("TAG_NO_END", true)
        };
        for body in [b1, b2] {
            let r = raw_request(addr_a, "POST", path, &body, None).await;
            assert_eq!(r.status, 502, "expected 502 on {} got {} body {}", path, r.status, r.text());
            assert_eq!(r.json()["error"]["message"], "Doubao stream ended without end_type=3");
        }
        let he = raw_request(addr_a, "POST", path, &chat_body("TAG_HTTP_ERR", true), None).await;
        assert_eq!(he.status, 502);
        assert_eq!(he.json()["error"]["message"], "Doubao upstream HTTP 403");
        let em = raw_request(addr_a, "POST", path, &chat_body("TAG_EMPTY", true), None).await;
        assert_eq!(em.status, 502);
        assert_eq!(em.json()["error"]["message"], "Doubao returned no visible text");

        let rl_ns = raw_request(
            addr_a,
            "POST",
            path,
            &if path.ends_with("responses") {
                json!({"input": "TAG_RATE_LIMIT", "stream": false}).to_string()
            } else {
                chat_body("TAG_RATE_LIMIT", false)
            },
            None,
        )
        .await;
        assert_eq!(rl_ns.status, 429, "rate limit status: {}", rl_ns.text());
        assert_eq!(rl_ns.json()["error"]["type"], "rate_limit_error");
        assert!(rl_ns.json()["error"]["message"].as_str().unwrap_or("").contains("Doubao rate limited (STREAM_ERROR 710022004: rate limited"));
    }

    // Validation errors match original messages.
    let wrong_model = raw_request(addr_a, "POST", "/v1/chat/completions", r#"{"model":"gpt-4","messages":[{"role":"user","content":"hi"}]}"#, None).await;
    assert_eq!(wrong_model.status, 400);
    assert_eq!(wrong_model.json()["error"]["message"], "model must be doubao-web");
    let bad_json = raw_request(addr_a, "POST", "/v1/chat/completions", "{not-json", None).await;
    assert_eq!(bad_json.status, 400);
    assert_eq!(bad_json.json()["error"]["message"], "invalid JSON");
    let prev_id = raw_request(addr_a, "POST", "/v1/responses", r#"{"input":"hi","previous_response_id":"resp_1"}"#, None).await;
    assert_eq!(prev_id.status, 400);
    assert_eq!(prev_id.json()["error"]["message"], "previous_response_id is not supported; send full input history");
    let img = raw_request(addr_a, "POST", "/v1/chat/completions", r#"{"messages":[{"role":"user","content":[{"type":"image_url"}]}]}"#, None).await;
    assert_eq!(img.status, 400);
    assert_eq!(img.json()["error"]["message"], "image_url content requires a non-empty image_url.url");

    // ---- Attachment uploads end-to-end through CDP DOM.setFileInputFiles ----
    use base64::Engine;
    let png_b64 = base64::engine::general_purpose::STANDARD.encode(FIXTURE_PNG);
    let pdf_bytes = b"%PDF-1.4\nmock pdf attachment payload";
    let pdf_b64 = base64::engine::general_purpose::STANDARD.encode(pdf_bytes);

    let oai_att = raw_request(
        addr_a,
        "POST",
        "/v1/chat/completions",
        &json!({
            "model": "doubao-web",
            "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{}", png_b64)}},
                {"type": "file", "file": {"filename": "report.pdf", "file_data": format!("data:application/pdf;base64,{}", pdf_b64)}},
                {"type": "text", "text": "TAG_ATT_OAI what is attached?"}
            ]}]
        })
        .to_string(),
        None,
    )
    .await;
    assert_eq!(oai_att.status, 200, "openai attachment body: {}", oai_att.text());
    let oai_text = oai_att.json()["choices"][0]["message"]["content"].as_str().unwrap_or("").to_string();
    assert!(oai_text.contains("TAG_ATT_OAI"), "att prompt echoed: {}", oai_text);
    assert!(oai_text.contains(&format!("|ATT_COUNT=2|ATT_SIZES={},{}", FIXTURE_PNG.len(), pdf_bytes.len())), "unexpected attachment files/sizes: {}", oai_text);
    {
        let recs = mock_shared.att_records.lock().unwrap();
        let rec = recs.iter().rev().find(|r| r.get("prompt").and_then(Value::as_str).unwrap_or("").contains("TAG_ATT_OAI")).expect("attachment mock record");
        let names: Vec<&str> = rec["files"].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap_or("")).collect();
        assert!(names.iter().any(|n| n.ends_with(".png")), "png uploaded: {:?}", names);
        assert!(names.iter().any(|n| n.ends_with("report.pdf")), "pdf uploaded: {:?}", names);
        assert!(rec["readyAgoMs"].as_i64().unwrap_or(0) >= 1000, "gateway sent before 1.2s stability window elapsed: readyAgoMs={}", rec["readyAgoMs"]);
    }

    // Anthropic image + base64 document + inline text document (text doc must be inlined, not uploaded).
    let ant_att_body = json!({
        "model": "doubao-web",
        "max_tokens": 128,
        "messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": png_b64}},
            {"type": "document", "title": "anthro_doc.pdf", "source": {"type": "base64", "media_type": "application/pdf", "data": pdf_b64}},
            {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "INLINE_DOC_SECRET_7788"}},
            {"type": "text", "text": "TAG_ATT_ANTH summarize"}
        ]}]
    })
    .to_string();
    let ant_att = raw_request(addr_a, "POST", "/v1/messages", &ant_att_body, None).await;
    assert_eq!(ant_att.status, 200, "anthropic attachment body: {}", ant_att.text());
    let ant_att_txt = ant_att.json()["content"][0]["text"].as_str().unwrap_or("").to_string();
    assert!(ant_att_txt.contains(&format!("|ATT_COUNT=2|ATT_SIZES={},{}", FIXTURE_PNG.len(), pdf_bytes.len())), "anthropic att count/sizes: {}", ant_att_txt);
    {
        let prompts = mock_shared.prompts.lock().unwrap();
        let p = prompts.iter().rev().find(|p| p.contains("TAG_ATT_ANTH")).expect("anth prompt recorded");
        assert!(p.contains("INLINE_DOC_SECRET_7788"), "anthropic text document should be inlined into prompt");
        assert!(p.contains("[附件: anthro_doc.pdf]"), "placeholder label present: {}", p);
    }

    // URL image download via gateway -> temp file -> browser upload.
    let url_att = raw_request(
        addr_a,
        "POST",
        "/v1/chat/completions",
        &json!({
            "model": "doubao-web",
            "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": format!("http://127.0.0.1:{}/fixture.png", mock_addr.port())}},
                {"type": "text", "text": "TAG_ATT_URL look"}
            ]}]
        })
        .to_string(),
        None,
    )
    .await;
    assert_eq!(url_att.status, 200, "url image body: {}", url_att.text());
    let url_att_txt = url_att.json()["choices"][0]["message"]["content"].as_str().unwrap_or("").to_string();
    assert!(url_att_txt.contains(&format!("|ATT_COUNT=1|ATT_SIZES={}", FIXTURE_PNG.len())), "url image size mismatch: {}", url_att_txt);

    // Responses API input_image.
    let resp_att = raw_request(
        addr_a,
        "POST",
        "/v1/responses",
        &json!({
            "model": "doubao-web",
            "input": [{"role": "user", "content": [
                {"type": "input_image", "image_url": format!("data:image/png;base64,{}", png_b64)},
                {"type": "input_text", "text": "TAG_ATT_RESP"}
            ]}]
        })
        .to_string(),
        None,
    )
    .await;
    assert_eq!(resp_att.status, 200, "responses image body: {}", resp_att.text());
    assert!(resp_att.json()["output"][0]["content"][0]["text"].as_str().unwrap_or("").contains("|ATT_COUNT=1|"));

    // Leftover chips on every worker page are deleted before sending plain requests.
    let pages_now = cdp_http.list_pages().await.unwrap();
    let mut injected_count = 0usize;
    for p in &pages_now {
        if p.url.contains(&format!("127.0.0.1:{}", mock_addr.port())) {
            if let Some(ws) = &p.ws_url {
                if let Ok(cdp) = doubao_gateway_rs::cdp::CdpSession::connect(ws).await {
                    let ok = cdp.eval(
                        r#"(() => {
                            let area = document.getElementById('attArea');
                            if (!area) { area = document.createElement('div'); area.id = 'attArea'; area.setAttribute('data-testid', 'attachment_area'); document.getElementById('attWrap').appendChild(area); }
                            const card = document.createElement('div');
                            card.setAttribute('data-testid', 'attachment_file_item');
                            card.setAttribute('data-available', 'true');
                            card.textContent = 'STALE_LEFTOVER.txt';
                            const del = document.createElement('span');
                            del.setAttribute('data-testid', 'message_nested_content_file_delete');
                            card.appendChild(del);
                            area.appendChild(card);
                            return area.querySelectorAll('[data-testid="attachment_file_item"]').length;
                        })()"#,
                        false,
                    ).await.unwrap_or(Value::from(0));
                    if ok.as_u64().unwrap_or(0) >= 1 {
                        injected_count += 1;
                    }
                }
            }
        }
    }
    assert!(injected_count >= 2, "injected stale chip on worker pages, got {}", injected_count);
    let leftover_body_a = chat_body("TAG_LEFTOVER_CLEAN_A", false);
    let leftover_body_b = chat_body("TAG_LEFTOVER_CLEAN_B", false);
    let (leftover_a, leftover_b) = tokio::join!(
        raw_request(addr_a, "POST", "/v1/chat/completions", &leftover_body_a, None),
        raw_request(addr_a, "POST", "/v1/chat/completions", &leftover_body_b, None),
    );
    for after_leftover in [leftover_a, leftover_b] {
        assert_eq!(after_leftover.status, 200, "after leftover body: {}", after_leftover.text());
        let leftover_txt = after_leftover.json()["choices"][0]["message"]["content"].as_str().unwrap_or("").to_string();
        assert!(!leftover_txt.contains("ATT_COUNT"), "stale attachment leaked into next job: {}", leftover_txt);
    }
    {
        let recs = mock_shared.att_records.lock().unwrap();
        for tag in ["TAG_LEFTOVER_CLEAN_A", "TAG_LEFTOVER_CLEAN_B"] {
            let rec = recs.iter().find(|r| r.get("prompt").and_then(Value::as_str).unwrap_or("").contains(tag)).unwrap_or_else(|| panic!("missing record for {}", tag));
            assert_eq!(rec["files"].as_array().map(|a| a.len()).unwrap_or(99), 0, "next job must upload zero files");
            assert_eq!(rec["domChips"].as_array().map(|a| a.len()).unwrap_or(99), 0, "DOM chips must be empty at send time for {}", tag);
        }
    }

    // Bad attachment inputs return clean 400 (and do not leak temp dirs).
    for (body, needle) in [
        (r#"{"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,!!!notb64!!!"}}]}]}"#, "base64"),
        (r#"{"messages":[{"role":"user","content":[{"type":"file","file":{"filename":"x.zip","file_data":"aGVsbG8="}}]}]}"#, "unsupported attachment file extension"),
        (r#"{"messages":[{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/gif","data":"AAAA"}}]}]}"#, "GIF"),
        (r#"{"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"http://127.0.0.1:1/missing.png"}}]}]}"#, "download"),
    ] {
        let r = raw_request(addr_a, "POST", "/v1/chat/completions", body, None).await;
        assert_eq!(r.status, 400, "expected 400 for {} got {} body {}", body, r.status, r.text());
        assert!(r.json()["error"]["message"].as_str().unwrap_or("").contains(needle), "expected '{}' in {}", needle, r.text());
    }

    // Max body size limit on dedicated config.
    let mut small_cfg = base_test_config(cdp_url.clone(), start_url.clone());
    small_cfg.max_body_bytes = 256;
    small_cfg.max_concurrency = 1;
    let (addr_small, pool_small, _h_small) = spawn_pool(small_cfg).await;
    let big_body = json!({"model": "doubao-web", "messages": [{"role": "user", "content": format!("TAG_BIG {}", "x".repeat(2000))}]}).to_string();
    let too_big = raw_request(addr_small, "POST", "/v1/chat/completions", &big_body, None).await;
    assert_eq!(too_big.status, 400);
    assert_eq!(too_big.json()["error"]["message"], "request body too large");
    pool_small.shutdown().await;

    // Client disconnect cancels upstream fetch and worker recovers for next job.
    assert_eq!(mock_shared.cur_inflight.load(Ordering::SeqCst), 0);
    {
        let mut s = TcpStream::connect(addr_a).await.unwrap();
        let body = chat_body("TAG_SLOW", true);
        let req = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
            addr_a.port(),
            body.len(),
            body
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut acc = Vec::new();
        let mut buf = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let n = tokio::time::timeout(Duration::from_secs(3), s.read(&mut buf)).await.unwrap().unwrap_or(0);
            if n == 0 {
                break;
            }
            acc.extend_from_slice(&buf[..n]);
            if String::from_utf8_lossy(&acc).contains("TAG_SLOW") {
                break;
            }
        }
        assert!(String::from_utf8_lossy(&acc).contains("TAG_SLOW"), "received initial stream chunk before disconnect");
        assert!(mock_shared.cur_inflight.load(Ordering::SeqCst) >= 1);
    } // TcpStream dropped -> HTTP client gone

    let mut cancelled_seen = false;
    for _ in 0..40 {
        if mock_shared.cur_inflight.load(Ordering::SeqCst) == 0 {
            cancelled_seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(cancelled_seen, "upstream fetch should be aborted after client disconnect");
    let after_cancel = raw_request(addr_a, "POST", "/v1/chat/completions", &chat_body("TAG_AFTER", false), None).await;
    assert_eq!(after_cancel.status, 200, "worker recovers after cancel: {}", after_cancel.text());
    assert_eq!(after_cancel.json()["choices"][0]["message"]["content"], expected_for("TAG_AFTER"));

    // ---- Pool B: auth + request timeout + reject busy ----
    let mut cfg_b = base_test_config(cdp_url.clone(), start_url.clone());
    cfg_b.max_concurrency = 1;
    cfg_b.gateway_key = Some("secret-key-for-local-e2e-0123456789".into());
    cfg_b.request_timeout = Duration::from_millis(1200);
    cfg_b.busy_mode = "reject".into();
    let key_b = cfg_b.gateway_key.clone().unwrap();
    let (addr_b, pool_b, _hb) = spawn_pool(cfg_b).await;

    let unauth = raw_request(addr_b, "GET", "/v1/models", "", None).await;
    assert_eq!(unauth.status, 401);
    assert_eq!(unauth.json()["error"]["message"], "Invalid API key");
    let wrong_key = raw_request(addr_b, "GET", "/v1/models", "", Some("wrong")).await;
    assert_eq!(wrong_key.status, 401);
    let ok_auth = raw_request(addr_b, "GET", "/v1/models", "", Some(&key_b)).await;
    assert_eq!(ok_auth.status, 200);
    // Anthropic clients / New API Claude channels authenticate via x-api-key.
    let xkey_models = raw_request_xkey(addr_b, "GET", "/v1/models", "", Some(&key_b)).await;
    assert_eq!(xkey_models.status, 200);
    let xkey_ant_ns = raw_request_xkey(
        addr_b,
        "POST",
        "/v1/messages",
        r#"{"model":"doubao-web","max_tokens":32,"messages":[{"role":"user","content":"TAG_XKEY_AUTH"}]}"#,
        Some(&key_b),
    )
    .await;
    assert_eq!(xkey_ant_ns.status, 200, "x-api-key auth failed: {}", xkey_ant_ns.text());
    assert_eq!(xkey_ant_ns.json()["content"][0]["text"], expected_for("TAG_XKEY_AUTH"));
    let unauth_ant = raw_request(addr_b, "POST", "/v1/messages", r#"{"model":"doubao-web","max_tokens":32,"messages":[{"role":"user","content":"hi"}]}"#, None).await;
    assert_eq!(unauth_ant.status, 401);
    assert_eq!(unauth_ant.json()["type"], "error");
    assert_eq!(unauth_ant.json()["error"]["type"], "authentication_error");

    let slow_req = tokio::spawn({
        let key_b = key_b.clone();
        async move { raw_request(addr_b, "POST", "/v1/chat/completions", &chat_body("TAG_SLOW", false), Some(&key_b)).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let busy = raw_request(addr_b, "POST", "/v1/chat/completions", &chat_body("TAG_BUSY", false), Some(&key_b)).await;
    assert_eq!(busy.status, 429, "busy reject status: {}", busy.text());
    assert_eq!(busy.json()["error"]["message"], "Browser busy; retry after completion");
    let slow_res = slow_req.await.unwrap();
    assert_eq!(slow_res.status, 502, "timeout status: {}", slow_res.text());
    assert_eq!(slow_res.json()["error"]["message"], "Doubao response timeout");

    let slow_stream = {
        let mut last = raw_request(addr_b, "POST", "/v1/chat/completions", &chat_body("TAG_SLOW", true), Some(&key_b)).await;
        for _ in 0..20 {
            if last.status != 429 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            last = raw_request(addr_b, "POST", "/v1/chat/completions", &chat_body("TAG_SLOW", true), Some(&key_b)).await;
        }
        last
    };
    assert_eq!(slow_stream.status, 200, "stream already started, returns 200 then error event");
    let slow_stream_text = slow_stream.text();
    assert!(slow_stream_text.contains("Doubao response timeout"), "stream error frame present: {}", slow_stream_text);
    assert!(slow_stream.total_ms < 2500, "stream timeout did not hang: {} ms", slow_stream.total_ms);

    let ant_mid_err = {
        let mut last = raw_request_xkey(
            addr_b,
            "POST",
            "/v1/messages",
            &json!({"model":"doubao-web","max_tokens":32,"stream":true,"messages":[{"role":"user","content":"TAG_SLOW"}]}).to_string(),
            Some(&key_b),
        )
        .await;
        for _ in 0..20 {
            if last.status != 429 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            last = raw_request_xkey(
                addr_b,
                "POST",
                "/v1/messages",
                &json!({"model":"doubao-web","max_tokens":32,"stream":true,"messages":[{"role":"user","content":"TAG_SLOW"}]}).to_string(),
                Some(&key_b),
            )
            .await;
        }
        last
    };
    assert_eq!(ant_mid_err.status, 200);
    let ant_err_ev = parse_sse_events(&ant_mid_err.text());
    let err_ev = ant_err_ev.iter().find(|(k, _)| k == "error").expect("anthropic mid-stream error event");
    let err_val: Value = serde_json::from_str(&err_ev.1).unwrap();
    assert_eq!(err_val["type"], "error");
    assert!(err_ev.1.contains("Doubao response timeout"));

    // ---- Pool C: queue capacity + queue wait timeout ----
    let mut cfg_c = base_test_config(cdp_url.clone(), start_url.clone());
    cfg_c.max_concurrency = 1;
    cfg_c.queue_capacity = 1;
    cfg_c.queue_timeout = Duration::from_millis(400);
    cfg_c.model_strict = false;
    let (addr_c, pool_c, _hc) = spawn_pool(cfg_c).await;

    // Flexible model mode: relay aliases (New API / Sub2API model mapping) accepted and echoed.
    let alias_chat = raw_request(
        addr_c,
        "POST",
        "/v1/chat/completions",
        r#"{"model":"my-relay-alias","messages":[{"role":"user","content":"TAG_ALIAS_CHAT"}]}"#,
        None,
    )
    .await;
    assert_eq!(alias_chat.status, 200, "alias chat: {}", alias_chat.text());
    assert_eq!(alias_chat.json()["model"], "my-relay-alias");
    let alias_ant = raw_request(
        addr_c,
        "POST",
        "/v1/messages",
        r#"{"model":"claude-3-5-sonnet-latest","max_tokens":32,"messages":[{"role":"user","content":"TAG_ALIAS_ANT"}]}"#,
        None,
    )
    .await;
    assert_eq!(alias_ant.status, 200, "alias anthropic: {}", alias_ant.text());
    assert_eq!(alias_ant.json()["model"], "claude-3-5-sonnet-latest");
    let alias_resp = raw_request(
        addr_c,
        "POST",
        "/v1/responses",
        r#"{"model":"gpt-5-codex","input":"TAG_ALIAS_RESP"}"#,
        None,
    )
    .await;
    assert_eq!(alias_resp.status, 200, "alias responses: {}", alias_resp.text());
    assert_eq!(alias_resp.json()["model"], "gpt-5-codex");
    let alias_retrieve = raw_request(addr_c, "GET", "/v1/models/my-relay-alias", "", None).await;
    assert_eq!(alias_retrieve.status, 200);

    let run1 = tokio::spawn(async move {
        raw_request(addr_c, "POST", "/v1/chat/completions", &chat_body("TAG_SLOW", false), None).await
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let run2 = tokio::spawn(async move {
        raw_request(addr_c, "POST", "/v1/chat/completions", &chat_body("TAG_SLOW", false), None).await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let overflow = raw_request(addr_c, "POST", "/v1/chat/completions", &chat_body("TAG_Q_OVERFLOW", false), None).await;
    assert_eq!(overflow.status, 429);
    assert_eq!(overflow.json()["error"]["message"], "Doubao queue is full; retry later");
    let r2 = run2.await.unwrap();
    assert_eq!(r2.status, 429, "queued job expired after queue_timeout: {}", r2.text());
    assert_eq!(r2.json()["error"]["message"], "Doubao queue wait timeout");
    let _ = run1.await;

    // Cleanup worker tabs (leave user's original tab untouched).
    pool_a.shutdown().await;
    pool_b.shutdown().await;
    pool_c.shutdown().await;
    handle_a.abort();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let remaining = cdp_http.list_pages().await.unwrap();
    assert_eq!(remaining.len(), initial_pages.len(), "all dedicated worker tabs closed cleanly");

    drop(chrome_guard);
}
