use std::collections::HashSet;
use std::io::Write;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use tokio::time::Instant;

use crate::attachment::PreparedUploads;
use crate::browser::BrowserHttp;
use crate::cdp::CdpSession;
use crate::config::Config;
use crate::error::GatewayError;
use crate::ids;
use crate::sse::{DoubaoStreamParser, SseFramer, StreamErrorInfo};

pub const BINDING_NAME: &str = "__gwPush";

pub struct Job {
    pub prompt: String,
    pub uploads: Option<PreparedUploads>,
    pub out_tx: mpsc::Sender<Result<String, GatewayError>>,
    pub enqueued_at: Instant,
}

#[derive(Default)]
pub struct PoolStats {
    pub active: AtomicUsize,
    pub queued: AtomicUsize,
    pub completed: AtomicU64,
    pub failed: AtomicU64,
}

pub struct Pool {
    cfg: Arc<Config>,
    tx: mpsc::Sender<Job>,
    pub stats: Arc<PoolStats>,
    owned_targets: Arc<Mutex<HashSet<String>>>,
    browser: Arc<BrowserHttp>,
}

fn hook_js(host_suffix: &str) -> String {
    let suffix = serde_json::to_string(host_suffix).unwrap_or_else(|_| "\"doubao.com\"".to_string());
    r#"(() => {
  if (window.__gwHookVer === 4) return true;
  const origFetch = window.fetch;
  const suffix = __GW_SUFFIX__;
  let seq = 0;
  const hostOk = (h) => suffix === "doubao.com"
    ? (h === "doubao.com" || h.endsWith(".doubao.com"))
    : h === suffix;
  const b64encode = (bytes) => {
    const parts = [];
    for (let i = 0; i < bytes.length; i += 0x8000) {
      parts.push(String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000)));
    }
    return btoa(parts.join(""));
  };
  const push = (obj) => {
    try {
      if (typeof window.__gwPush === "function") window.__gwPush(JSON.stringify(obj));
    } catch (_) {}
  };
  window.__gwAborters = window.__gwAborters || {};
  window.fetch = function(input, init) {
    const rawUrl = typeof input === "string" ? input : (input && input.url) || "";
    let job = null;
    try {
      const u = new URL(rawUrl, location.href);
      const j = window.__gwJobToken;
      if (j && u.pathname.endsWith("/chat/completion") && hostOk(u.hostname)) {
        job = j;
      }
    } catch (_) {}
    if (!job) return origFetch.apply(this, arguments);
    window.__gwJobToken = null;
    const aborters = window.__gwAborters;
    const ctl = new AbortController();
    aborters[job] = ctl;
    const doneWithAborter = () => {
      try { if (aborters[job] === ctl) delete aborters[job]; } catch (_) {}
    };
    const sid = "s" + Date.now() + "_" + (++seq);
    push({kind: "start", job, sid});
    const nextInit = Object.assign({}, init || {}, {signal: ctl.signal});
    return origFetch.call(this, input, nextInit).then(resp => {
      push({kind: "meta", job, sid, status: resp.status});
      if (!resp.ok || !resp.body) {
        doneWithAborter();
        return resp;
      }
      try {
        const [pageBranch, tapBranch] = resp.body.tee();
        (async () => {
          const reader = tapBranch.getReader();
          try {
            while (true) {
              const { value, done } = await reader.read();
              if (done) break;
              if (value && value.length) {
                push({kind: "data", job, sid, b64: b64encode(value)});
              }
            }
            doneWithAborter();
            push({kind: "eof", job, sid});
          } catch (e) {
            doneWithAborter();
            push({kind: "err", job, sid, msg: String((e && e.message) || e)});
          }
        })();
        return new Response(pageBranch, { status: resp.status, statusText: resp.statusText, headers: resp.headers });
      } catch (e) {
        doneWithAborter();
        push({kind: "err", job, sid, msg: String((e && e.message) || e)});
        return resp;
      }
    }, err => {
      doneWithAborter();
      push({kind: "err", job, sid, msg: String((err && err.message) || err)});
      throw err;
    });
  };
  window.__gwHookInstalled = true;
  window.__gwHookVer = 4;
  return true;
})()"#
    .replace("__GW_SUFFIX__", &suffix)
}

const TEXTBOX_READY_JS: &str = r#"(() => {
  const els = Array.from(document.querySelectorAll('textarea, [contenteditable="true"]'));
  return els.some(el => {
    const r = el.getBoundingClientRect();
    const st = getComputedStyle(el);
    return r.width >= 10 && r.height >= 10 && st.display !== 'none' && st.visibility !== 'hidden' && st.opacity !== '0' && !el.disabled && !el.readOnly;
  });
})()"#;

fn quick_ready_js(host_suffix: &str) -> String {
    let suffix = serde_json::to_string(host_suffix).unwrap_or_else(|_| "\"doubao.com\"".to_string());
    format!(
        r#"(() => {{
  const h = location.hostname;
  const sfx = {suffix};
  const hostOk = sfx === "doubao.com" ? (h === "doubao.com" || h.endsWith(".doubao.com")) : h === sfx;
  if (!hostOk) return false;
  if (window.__gwHookVer !== 4 || typeof window.__gwPush !== "function") return false;
  const els = document.querySelectorAll('textarea, [contenteditable="true"]');
  for (const el of els) {{
    const r = el.getBoundingClientRect();
    const st = getComputedStyle(el);
    if (r.width >= 10 && r.height >= 10 && st.display !== "none" && st.visibility !== "hidden" && st.opacity !== "0" && !el.disabled && !el.readOnly) return true;
  }}
  return false;
}})()"#
    )
}

const CAPTCHA_OPEN_JS: &str = r#"(() => {
  const c = document.getElementById('captcha_container');
  if (c && getComputedStyle(c).display !== 'none') return true;
  return Array.from(document.querySelectorAll('iframe[src*="verifycenter"], iframe[src*="captcha"]')).some(f => {
    const r = f.getBoundingClientRect();
    const st = getComputedStyle(f);
    return r.width > 50 && r.height > 50 && st.display !== 'none' && st.visibility !== 'hidden';
  });
})()"#;

const COMPOSER_CHIPS_COUNT_JS: &str = r#"(() => {
  const area = document.querySelector('[data-testid="attachment_area"]');
  if (!area) return 0;
  return area.querySelectorAll('[data-testid="attachment_file_item"], [data-testid="attachment-image-card"]').length;
})()"#;

const CLEAR_COMPOSER_CHIPS_JS: &str = r#"(() => {
  const area = document.querySelector('[data-testid="attachment_area"]');
  if (!area) return 0;
  const n = area.querySelectorAll('[data-testid="attachment_file_item"], [data-testid="attachment-image-card"]').length;
  const btns = area.querySelectorAll('[data-testid="message_nested_content_file_delete"], [data-testid="attachment-delete-btn"]');
  for (const b of btns) {
    try { b.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, view: window })); } catch (_) {}
  }
  return n;
})()"#;

const ATTACHMENT_STATE_JS: &str = r#"(() => {
  const cap = document.getElementById('captcha_container');
  const capOpen = !!(cap && getComputedStyle(cap).display !== 'none') ||
    Array.from(document.querySelectorAll('iframe[src*="verifycenter"], iframe[src*="captcha"]')).some(f => {
      const r = f.getBoundingClientRect();
      const st = getComputedStyle(f);
      return r.width > 50 && r.height > 50 && st.display !== 'none' && st.visibility !== 'hidden';
    });
  const area = document.querySelector('[data-testid="attachment_area"]');
  const chips = [];
  if (area) {
    const els = area.querySelectorAll('[data-testid="attachment_file_item"], [data-testid="attachment-image-card"]');
    for (const el of els) {
      const kind = el.getAttribute('data-testid') || '';
      const text = String(el.innerText || '').replace(/\s+/g, ' ').trim();
      let failed = false;
      let ready = false;
      if (kind === 'attachment-image-card') {
        const mask = !!el.querySelector('[class*="loadingMask"]');
        const cls = String(el.className || '');
        const busy = mask || /\d+%|上传中|处理中/.test(text) || cls.indexOf('notClickable') !== -1;
        failed = /失败|重新上传|不支持/.test(text);
        ready = !busy && !failed;
      } else {
        failed = /上传失败|解析失败|失败|重新上传|不支持/.test(text);
        const busy = el.getAttribute('data-available') !== 'true' || /上传中|解析中|处理中|\d+%/.test(text);
        ready = !busy && !failed;
      }
      chips.push({ kind, text: text.slice(0, 160), ready, failed });
    }
  }
  const toasts = Array.from(document.querySelectorAll('.semi-toast'))
    .map(e => String(e.innerText || '').replace(/\s+/g, ' ').trim())
    .filter(Boolean)
    .slice(0, 5);
  return { capOpen, chips, toasts };
})()"#;

const NEW_CHAT_JS: &str = r#"(() => {
  const visible = el => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    if (r.width < 5 || r.height < 5) return false;
    const st = getComputedStyle(el);
    return st.display !== 'none' && st.visibility !== 'hidden';
  };
  const els = Array.from(document.querySelectorAll('button, [role="button"], a')).filter(visible);
  const leafExact = Array.from(document.querySelectorAll('span, div, p')).find(el => {
    if (el.children.length !== 0 || !visible(el)) return false;
    const t = (el.textContent || '').trim();
    return t === '新对话' || t === '新建对话' || t === 'New chat' || t === 'New conversation';
  });
  if (leafExact) {
    const target = leafExact.closest('button, [role="button"], a') || leafExact;
    target.click();
    return "clicked";
  }
  const byAttr = els.find(el => {
    const s = ((el.getAttribute('data-testid') || '') + ' ' + (el.getAttribute('aria-label') || '')).toLowerCase();
    return /new[-_ ]?(chat|conversation)/.test(s) || /新对话|新建对话/.test(s);
  });
  const byText = els.find(el => {
    const t = (el.innerText || el.textContent || '').trim();
    return t.length > 0 && t.length <= 50 && (/^(新对话|新建对话)/.test(t) || /^(New chat|New conversation)$/i.test(t));
  });
  const btn = byAttr || byText;
  if (btn) { btn.click(); return "clicked"; }
  return "none";
})()"#;

const EDITOR_POINT_JS: &str = r#"(() => {
  const visible = el => {
    const r = el.getBoundingClientRect();
    const st = getComputedStyle(el);
    return r.width >= 10 && r.height >= 10 && st.display !== 'none' && st.visibility !== 'hidden' && st.opacity !== '0' && !el.disabled && !el.readOnly;
  };
  const candidates = Array.from(document.querySelectorAll('textarea, [contenteditable="true"]')).filter(visible);
  const cap = document.getElementById('captcha_container');
  const capOpen = !!(cap && getComputedStyle(cap).display !== 'none');
  if (!candidates.length) {
    return { ok: false, reason: 'no_candidates', readyState: document.readyState, url: location.href, capOpen };
  }
  candidates.sort((a, b) => {
    const ra = a.getBoundingClientRect(), rb = b.getBoundingClientRect();
    const diff = (rb.width * rb.height) - (ra.width * ra.height);
    return Math.abs(diff) > 100 ? diff : (rb.y - ra.y);
  });
  const el = candidates[0];
  const r = el.getBoundingClientRect();
  const x = r.x + Math.min(80, r.width / 2);
  const y = r.y + r.height / 2;
  const hit = document.elementFromPoint(x, y);
  const hitOk = !!hit && (hit === el || el.contains(hit) || !!hit.isContentEditable);
  return { ok: true, x, y, tag: el.tagName, hitOk, candCount: candidates.length, url: location.href, capOpen };
})()"#;

const SELECT_ACTIVE_EDITOR_JS: &str = r#"(() => {
  const visible = el => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    const st = getComputedStyle(el);
    return r.width >= 10 && r.height >= 10 && st.display !== 'none' && st.visibility !== 'hidden' && !el.disabled && !el.readOnly;
  };
  const isEdit = el => !!el && (el.tagName === 'TEXTAREA' || el.isContentEditable) && visible(el);
  let el = document.activeElement;
  let switched = false;
  if (!isEdit(el)) {
    const candidates = Array.from(document.querySelectorAll('textarea, [contenteditable="true"]')).filter(visible);
    if (!candidates.length) return { ok: false, reason: 'active_not_editable', activeTag: document.activeElement ? document.activeElement.tagName : null };
    candidates.sort((a, b) => {
      const ra = a.getBoundingClientRect(), rb = b.getBoundingClientRect();
      return (rb.width * rb.height) - (ra.width * ra.height);
    });
    el = candidates[0];
    el.focus();
    switched = true;
  }
  if (el.tagName === 'TEXTAREA') {
    el.setSelectionRange(0, (el.value || '').length);
    return { ok: true, tag: 'TEXTAREA', len: (el.value || '').length, ce: false, switched };
  }
  const range = document.createRange();
  range.selectNodeContents(el);
  const sel = getSelection();
  sel.removeAllRanges();
  sel.addRange(range);
  return { ok: true, tag: el.tagName, len: (el.textContent || '').length, ce: true, switched };
})()"#;

const DRAFT_JS: &str = r#"(() => {
  const visible = el => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    const st = getComputedStyle(el);
    return r.width >= 10 && r.height >= 10 && st.display !== 'none' && st.visibility !== 'hidden';
  };
  const isEdit = el => !!el && (el.tagName === 'TEXTAREA' || el.isContentEditable) && visible(el);
  let el = document.activeElement;
  if (!isEdit(el)) {
    const candidates = Array.from(document.querySelectorAll('textarea, [contenteditable="true"]')).filter(isEdit);
    el = candidates[0] || null;
  }
  if (!el) return { ok: false, text: '', ce: false };
  return { ok: true, text: el.tagName === 'TEXTAREA' ? (el.value || '') : (el.innerText || el.textContent || ''), ce: el.isContentEditable };
})()"#;

const SEND_BUTTON_JS: &str = r#"(() => {
  const visible = el => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    if (r.width < 5 || r.height < 5) return false;
    const s = getComputedStyle(el);
    return s.display !== 'none' && s.visibility !== 'hidden';
  };
  const exactSel = '[data-testid="chat_input_send_button"], #flow-end-msg-send, button[data-chat-action="send"], button[aria-label="发送"]';
  const btn = Array.from(document.querySelectorAll(exactSel)).find(visible)
    || Array.from(document.querySelectorAll('button, [role="button"]')).find(el => {
      if (!visible(el)) return false;
      const s = ((el.getAttribute('data-testid') || '') + ' ' + (el.getAttribute('aria-label') || '')).toLowerCase();
      return /send|发送/.test(s);
    });
  const cap = document.getElementById('captcha_container');
  const capOpen = !!(cap && getComputedStyle(cap).display !== 'none');
  if (!btn) return { found: false, capOpen };
  const b = btn.getBoundingClientRect();
  const x = b.x + b.width / 2;
  const y = b.y + b.height / 2;
  const hit = document.elementFromPoint(x, y);
  const disabled = !!btn.disabled || btn.getAttribute('aria-disabled') === 'true';
  return { found: true, x, y, hitOk: !!hit && (hit === btn || btn.contains(hit)), disabled, capOpen };
})()"#;

const SEND_CLICK_JS: &str = r#"(() => {
  const visible = el => {
    const r = el.getBoundingClientRect();
    return r.width >= 5 && r.height >= 5 && getComputedStyle(el).display !== 'none';
  };
  const exactSel = '[data-testid="chat_input_send_button"], #flow-end-msg-send, button[data-chat-action="send"], button[aria-label="发送"]';
  const btn = Array.from(document.querySelectorAll(exactSel)).find(visible);
  if (!btn) return false;
  btn.click();
  return true;
})()"#;

fn normalize_for_compare(s: &str, ce: bool) -> String {
    if ce {
        s.chars().filter(|c| *c != '\r' && *c != '\n').collect()
    } else {
        s.strip_suffix('\n').unwrap_or(s).to_string()
    }
}

fn draft_matches(draft: &str, ce: bool, expected: &str) -> bool {
    normalize_for_compare(draft, ce) == normalize_for_compare(expected, ce)
}

fn stream_error_gateway(se: &StreamErrorInfo) -> GatewayError {
    if se.rate_limited {
        let extra = if se.verify_required { ", verification required" } else { "" };
        GatewayError::rate_limit(format!("Doubao rate limited (STREAM_ERROR {}: {}{})", se.code, se.message, extra))
    } else {
        GatewayError::upstream(format!("Doubao STREAM_ERROR {}: {}", se.code, se.message))
    }
}

fn is_attachment_reject_toast(t: &str) -> bool {
    let type_err = t.contains("不支持") && (t.contains("文件类型") || t.contains("的文件类型") || t.contains("该文件"));
    let size_err = (t.contains("超过了") && t.contains("限制")) || t.contains("大小超出") || t.contains("大小不能");
    let count_err = (t.contains("只能理解") && t.contains("个文件"))
        || (t.contains("最多支持") && (t.contains("图片") || t.contains("音频") || t.contains("文件") || t.contains("附件")));
    let mix_err = t.contains("不能同时上传") || t.contains("无法同时总结");
    let empty_err = t.contains("文件为空");
    type_err || size_err || count_err || mix_err || empty_err
}

enum JobStatus {
    Done,
    Failed(GatewayError),
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cleanup {
    None,
    AbortFetch,
    CloseTab,
}

struct Worker {
    cfg: Arc<Config>,
    browser: Arc<BrowserHttp>,
    owned_targets: Arc<Mutex<HashSet<String>>>,
    rate_limit_until: Arc<Mutex<Option<Instant>>>,
    next_submit_at: Arc<Mutex<Instant>>,
    rate_limit_strikes: Arc<AtomicU64>,
    target_id: Option<String>,
    cdp: Option<CdpSession>,
    used_tab_for_chat: bool,
}

impl Worker {
    fn new(
        cfg: Arc<Config>,
        browser: Arc<BrowserHttp>,
        owned_targets: Arc<Mutex<HashSet<String>>>,
        rate_limit_until: Arc<Mutex<Option<Instant>>>,
        next_submit_at: Arc<Mutex<Instant>>,
        rate_limit_strikes: Arc<AtomicU64>,
    ) -> Self {
        Self {
            cfg,
            browser,
            owned_targets,
            rate_limit_until,
            next_submit_at,
            rate_limit_strikes,
            target_id: None,
            cdp: None,
            used_tab_for_chat: false,
        }
    }

    async fn reset_session(&mut self, close_tab: bool) {
        if let Some(cdp) = self.cdp.take() {
            drop(cdp);
        }
        if let Some(id) = self.target_id.take() {
            self.owned_targets.lock().unwrap().remove(&id);
            if close_tab {
                self.browser.close_target(&id).await;
            }
        }
        self.used_tab_for_chat = false;
    }

    async fn ensure_ready(&mut self) -> Result<(), GatewayError> {
        if self.cdp.as_ref().map(|c| c.is_alive()).unwrap_or(false) && self.target_id.is_some() {
            let t_quick = Instant::now();
            let quick = self
                .eval_json(&quick_ready_js(&self.cfg.target_host_suffix), Duration::from_secs(2))
                .await
                .unwrap_or(Value::Bool(false));
            if quick.as_bool() == Some(true) {
                return Ok(());
            }
            let quick_ms = t_quick.elapsed().as_millis();
            let t_list = Instant::now();
            match self.browser.list_pages().await {
                Ok(pages) => {
                    tracing::debug!("ensure_ready slow path quick={}ms list_pages={}ms", quick_ms, t_list.elapsed().as_millis());
                    let tid = self.target_id.clone().unwrap_or_default();
                    if pages.iter().any(|t| t.id == tid) {
                        let t_prep = Instant::now();
                        match self.prepare_current_page(false).await {
                            Ok(()) => return Ok(()),
                            Err(e) => {
                                tracing::debug!("prepare_current_page failed after {}ms: {}", t_prep.elapsed().as_millis(), e.message);
                                let still_alive = self.cdp.as_ref().map(|c| c.is_alive()).unwrap_or(false);
                                if still_alive {
                                    return Err(e);
                                }
                            }
                        }
                    }
                }
                Err(e) => return Err(e),
            }
            self.reset_session(true).await;
        } else {
            self.reset_session(false).await;
        }

        let info = self.browser.create_page("about:blank").await?;
        let ws_url = match info.ws_url.clone() {
            Some(u) => u,
            None => {
                let pages = self.browser.list_pages().await?;
                pages
                    .into_iter()
                    .find(|t| t.id == info.id)
                    .and_then(|t| t.ws_url)
                    .ok_or_else(|| GatewayError::upstream("CDP target has no webSocketDebuggerUrl"))?
            }
        };
        let cdp = CdpSession::connect(&ws_url).await?;
        self.target_id = Some(info.id.clone());
        self.owned_targets.lock().unwrap().insert(info.id);
        self.cdp = Some(cdp);

        self.prepare_current_page(true).await
    }

    async fn prepare_current_page(&self, force_navigate: bool) -> Result<(), GatewayError> {
        let cdp = self.cdp.as_ref().ok_or_else(|| GatewayError::upstream("CDP session missing"))?;
        cdp.call_timeout("Page.enable", json!({}), Duration::from_secs(5)).await?;
        cdp.call_timeout("Runtime.enable", json!({}), Duration::from_secs(5)).await?;
        cdp.call_timeout("Runtime.addBinding", json!({"name": BINDING_NAME}), Duration::from_secs(5)).await?;
        if force_navigate {
            cdp.call_timeout(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({"source": hook_js(&self.cfg.target_host_suffix)}),
                Duration::from_secs(5),
            )
            .await?;
        }

        let href = cdp.eval_timeout("location.href", false, Duration::from_secs(5)).await.unwrap_or(Value::String(String::new()));
        let href_str = href.as_str().unwrap_or("");
        if force_navigate || !self.cfg.is_doubao_page_url(href_str) {
            cdp.call_timeout("Page.navigate", json!({"url": self.cfg.start_url}), Duration::from_secs(30)).await?;
        } else {
            let _ = cdp.eval_timeout(&hook_js(&self.cfg.target_host_suffix), false, Duration::from_secs(5)).await;
        }
        self.wait_for_textbox(Duration::from_secs(20)).await
    }

    async fn wait_for_textbox(&self, timeout: Duration) -> Result<(), GatewayError> {
        let cdp = self.cdp.as_ref().ok_or_else(|| GatewayError::upstream("CDP session missing"))?;
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let ready = cdp.eval_timeout(TEXTBOX_READY_JS, false, Duration::from_secs(3)).await.unwrap_or(Value::Bool(false));
            if ready.as_bool() == Some(true) {
                let hook_ok = cdp
                    .eval_timeout(&hook_js(&self.cfg.target_host_suffix), false, Duration::from_secs(3))
                    .await
                    .unwrap_or(Value::Bool(false));
                if hook_ok.as_bool() == Some(true) {
                    let has_push = cdp
                        .eval_timeout("typeof window.__gwPush === 'function'", false, Duration::from_secs(3))
                        .await
                        .unwrap_or(Value::Bool(false));
                    if has_push.as_bool() == Some(true) {
                        return Ok(());
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        Err(GatewayError::upstream("Doubao textbox not found; page may not be ready or logged in"))
    }

    async fn eval_json(&self, expr: &str, timeout: Duration) -> Result<Value, GatewayError> {
        let cdp = self.cdp.as_ref().ok_or_else(|| GatewayError::upstream("CDP session missing"))?;
        cdp.eval_timeout(expr, false, timeout).await
    }

    async fn mouse_click(&self, x: f64, y: f64) -> Result<(), GatewayError> {
        let cdp = self.cdp.as_ref().ok_or_else(|| GatewayError::upstream("CDP session missing"))?;
        cdp.call_timeout(
            "Input.dispatchMouseEvent",
            json!({"type": "mousePressed", "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1}),
            Duration::from_secs(5),
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(35)).await;
        cdp.call_timeout(
            "Input.dispatchMouseEvent",
            json!({"type": "mouseReleased", "x": x, "y": y, "button": "left", "buttons": 0, "clickCount": 1}),
            Duration::from_secs(5),
        )
        .await?;
        Ok(())
    }

    async fn press_key(&self, key: &str, code: &str, vk: i64, text: Option<&str>) -> Result<(), GatewayError> {
        let cdp = self.cdp.as_ref().ok_or_else(|| GatewayError::upstream("CDP session missing"))?;
        let mut down = json!({
            "type": "keyDown",
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk,
        });
        if let Some(t) = text {
            down["text"] = Value::String(t.to_string());
            down["unmodifiedText"] = Value::String(t.to_string());
        }
        cdp.call_timeout("Input.dispatchKeyEvent", down, Duration::from_secs(5)).await?;
        cdp.call_timeout(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
            }),
            Duration::from_secs(5),
        )
        .await?;
        Ok(())
    }

    async fn press_enter(&self) -> Result<(), GatewayError> {
        self.press_key("Enter", "Enter", 13, Some("\r")).await
    }

    async fn press_backspace(&self) -> Result<(), GatewayError> {
        self.press_key("Backspace", "Backspace", 8, None).await
    }

    async fn read_draft(&self) -> (String, bool) {
        let v = self.eval_json(DRAFT_JS, Duration::from_secs(3)).await.unwrap_or(Value::Null);
        let text = v.get("text").and_then(Value::as_str).unwrap_or("").to_string();
        let ce = v.get("ce").and_then(Value::as_bool).unwrap_or(false);
        (text, ce)
    }

    async fn clear_draft_via_selection(&self) -> Result<(), GatewayError> {
        let _ = self.eval_json(SELECT_ACTIVE_EDITOR_JS, Duration::from_secs(3)).await?;
        self.eval_insert_text("").await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let (rest, _) = self.read_draft().await;
        if !rest.is_empty() {
            let _ = self.eval_json(SELECT_ACTIVE_EDITOR_JS, Duration::from_secs(3)).await?;
            self.press_backspace().await?;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    async fn eval_insert_text(&self, text: &str) -> Result<(), GatewayError> {
        let cdp = self.cdp.as_ref().ok_or_else(|| GatewayError::upstream("CDP session missing"))?;
        cdp.call_timeout("Input.insertText", json!({"text": text}), Duration::from_secs(5)).await?;
        Ok(())
    }

    async fn click_send_once(&self) -> Result<bool, GatewayError> {
        let info = self.eval_json(SEND_BUTTON_JS, Duration::from_secs(3)).await.unwrap_or(Value::Null);
        if info.get("capOpen").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(false);
        }
        let found = info.get("found").and_then(Value::as_bool).unwrap_or(false);
        if found {
            let hit_ok = info.get("hitOk").and_then(Value::as_bool).unwrap_or(false);
            let disabled = info.get("disabled").and_then(Value::as_bool).unwrap_or(false);
            if hit_ok && !disabled {
                if let (Some(x), Some(y)) = (info.get("x").and_then(Value::as_f64), info.get("y").and_then(Value::as_f64)) {
                    self.mouse_click(x, y).await?;
                    return Ok(true);
                }
            }
            let clicked = self.eval_json(SEND_CLICK_JS, Duration::from_secs(3)).await.unwrap_or(Value::Bool(false));
            if clicked.as_bool() == Some(true) {
                return Ok(true);
            }
        }
        self.press_enter().await?;
        Ok(true)
    }

    async fn prepare_and_insert_prompt(&self, prompt: &str) -> Result<(), GatewayError> {
        let budget = (Instant::now() + Duration::from_secs(10)).min(Instant::now() + self.cfg.request_timeout);
        let mut last_reason = "no_candidates".to_string();

        while Instant::now() < budget {
            if self.is_captcha_open().await {
                return Err(GatewayError::rate_limit("Doubao verification required (captcha modal open)"));
            }
            let point = self.eval_json(EDITOR_POINT_JS, Duration::from_secs(3)).await.unwrap_or(Value::Null);
            let ok = point.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let hit_ok = point.get("hitOk").and_then(Value::as_bool).unwrap_or(false);
            if !ok {
                last_reason = point
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                tokio::time::sleep(Duration::from_millis(150)).await;
                continue;
            }
            if point.get("capOpen").and_then(Value::as_bool).unwrap_or(false) {
                return Err(GatewayError::rate_limit("Doubao verification required (captcha modal open)"));
            }
            if !hit_ok {
                last_reason = "editor_point_covered".to_string();
                tokio::time::sleep(Duration::from_millis(120)).await;
                continue;
            }
            let x = point.get("x").and_then(Value::as_f64).unwrap_or(0.0);
            let y = point.get("y").and_then(Value::as_f64).unwrap_or(0.0);
            self.mouse_click(x, y).await?;
            tokio::time::sleep(Duration::from_millis(30)).await;

            let mut sel = self.eval_json(SELECT_ACTIVE_EDITOR_JS, Duration::from_secs(3)).await.unwrap_or(Value::Null);
            if sel.get("ok").and_then(Value::as_bool) != Some(true) {
                // Allow focus swap (e.g. textarea -> contenteditable) to settle for up to 600ms.
                let focus_deadline = (Instant::now() + Duration::from_millis(600)).min(budget);
                while Instant::now() < focus_deadline && sel.get("ok").and_then(Value::as_bool) != Some(true) {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    sel = self.eval_json(SELECT_ACTIVE_EDITOR_JS, Duration::from_secs(3)).await.unwrap_or(Value::Null);
                }
                if sel.get("ok").and_then(Value::as_bool) != Some(true) {
                    last_reason = sel
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("select_failed")
                        .to_string();
                    continue;
                }
            }
            let cur_len = sel.get("len").and_then(Value::as_u64).unwrap_or(0);
            if cur_len > 0 {
                self.eval_insert_text("").await?;
                tokio::time::sleep(Duration::from_millis(15)).await;
                let sel2 = self.eval_json(SELECT_ACTIVE_EDITOR_JS, Duration::from_secs(3)).await.unwrap_or(Value::Null);
                if sel2.get("ok").and_then(Value::as_bool) != Some(true) {
                    last_reason = "reselect_after_clear_failed".to_string();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                let (rest, _) = self.read_draft().await;
                if !rest.is_empty() {
                    let _ = self.eval_json(SELECT_ACTIVE_EDITOR_JS, Duration::from_secs(3)).await;
                    self.press_backspace().await?;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            self.eval_insert_text(prompt).await?;
            tokio::time::sleep(Duration::from_millis(25)).await;
            let (draft, ce) = self.read_draft().await;
            if draft_matches(&draft, ce, prompt) {
                return Ok(());
            }
            last_reason = format!("draft_mismatch(got_len={}, want_len={})", draft.len(), prompt.len());
            let _ = self.clear_draft_via_selection().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        Err(GatewayError::upstream(format!(
            "Doubao textbox not found or input not ready: {}",
            last_reason
        )))
    }

    async fn is_captcha_open(&self) -> bool {
        self.eval_json(CAPTCHA_OPEN_JS, Duration::from_secs(2)).await.unwrap_or(Value::Bool(false)).as_bool() == Some(true)
    }

    async fn clear_composer_attachments(&self, budget: Duration) -> Result<(), GatewayError> {
        let deadline = Instant::now() + budget;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(GatewayError::upstream("failed to clear leftover Doubao composer attachments"));
            }
            let eval_timeout = Duration::from_secs(3).min(rem).max(Duration::from_millis(200));
            let n = self.eval_json(COMPOSER_CHIPS_COUNT_JS, eval_timeout).await.unwrap_or(Value::from(1));
            if n.as_u64() == Some(0) {
                return Ok(());
            }
            let _ = self.eval_json(CLEAR_COMPOSER_CHIPS_JS, eval_timeout).await;
            tokio::time::sleep(Duration::from_millis(250).min(rem)).await;
        }
    }

    async fn upload_attachments(
        &self,
        files: &[String],
        deadline: Instant,
        out_tx: &mpsc::Sender<Result<String, GatewayError>>,
    ) -> Result<(), GatewayError> {
        if files.is_empty() {
            return Ok(());
        }
        if self.is_captcha_open().await {
            return Err(GatewayError::rate_limit("Doubao verification required before attachment upload"));
        }
        let Some(cdp) = self.cdp.as_ref() else {
            return Err(GatewayError::upstream("CDP session missing for attachment upload"));
        };
        let _ = cdp.call_timeout("DOM.enable", json!({}), Duration::from_secs(5)).await;

        let find_deadline = (Instant::now() + Duration::from_secs(10)).min(deadline);
        let mut input_node_id: Option<u64> = None;
        while Instant::now() < find_deadline {
            if out_tx.is_closed() {
                return Err(GatewayError::upstream("Doubao attachment upload cancelled by client"));
            }
            let doc = cdp.call_timeout("DOM.getDocument", json!({"depth": 1}), Duration::from_secs(4)).await.ok();
            if let Some(doc) = doc {
                if let Some(root_id) = doc.get("root").and_then(|r| r.get("nodeId")).and_then(Value::as_u64) {
                    let q = cdp
                        .call_timeout(
                            "DOM.querySelector",
                            json!({"nodeId": root_id, "selector": "input[type=\"file\"]"}),
                            Duration::from_secs(4),
                        )
                        .await
                        .ok();
                    if let Some(nid) = q.and_then(|v| v.get("nodeId").and_then(Value::as_u64)).filter(|id| *id > 0) {
                        input_node_id = Some(nid);
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let Some(node_id) = input_node_id else {
            let _ = cdp.call_timeout("DOM.disable", json!({}), Duration::from_secs(2)).await;
            return Err(GatewayError::upstream("Doubao file input not found on page"));
        };

        let set_res = cdp
            .call_timeout(
                "DOM.setFileInputFiles",
                json!({"nodeId": node_id, "files": files}),
                Duration::from_secs(20).min(deadline.saturating_duration_since(Instant::now()).max(Duration::from_secs(2))),
            )
            .await;
        if let Err(e) = &set_res {
            tracing::warn!("DOM.setFileInputFiles returned error (continuing to poll composer state): {}", e.message);
        }
        let _ = cdp.call_timeout("DOM.disable", json!({}), Duration::from_secs(2)).await;

        let expected = files.len() as u64;
        let mut ready_since: Option<Instant> = None;
        while Instant::now() < deadline {
            if out_tx.is_closed() {
                return Err(GatewayError::upstream("Doubao attachment upload cancelled by client"));
            }
            let st = match self.eval_json(ATTACHMENT_STATE_JS, Duration::from_secs(4)).await {
                Ok(v) => v,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    continue;
                }
            };
            if st.get("capOpen").and_then(Value::as_bool).unwrap_or(false) {
                return Err(GatewayError::rate_limit("Doubao verification required during attachment upload"));
            }
            let chips = st.get("chips").and_then(Value::as_array).cloned().unwrap_or_default();
            for ch in &chips {
                if ch.get("failed").and_then(Value::as_bool).unwrap_or(false) {
                    let text = ch.get("text").and_then(Value::as_str).unwrap_or("upload failed");
                    return Err(GatewayError::upstream(format!("Doubao attachment failed on page: {}", text)));
                }
            }
            let count_matches = chips.len() as u64 == expected;
            if !count_matches {
                if let Some(toasts) = st.get("toasts").and_then(Value::as_array) {
                    for tv in toasts {
                        if let Some(t) = tv.as_str() {
                            if is_attachment_reject_toast(t) {
                                return Err(GatewayError::upstream(format!("Doubao rejected attachment: {}", t)));
                            }
                        }
                    }
                }
            }
            let all_ready = count_matches && chips.iter().all(|c| c.get("ready").and_then(Value::as_bool) == Some(true));
            if all_ready {
                let since = ready_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_millis(1200) {
                    return Ok(());
                }
            } else {
                ready_since = None;
            }
            tokio::time::sleep(Duration::from_millis(350)).await;
        }
        Err(GatewayError::upstream(format!(
            "Doubao attachment upload/parse timed out after {} ms (expected {} files)",
            self.cfg.attachment_timeout.as_millis(),
            files.len()
        )))
    }

    async fn abort_job_fetch(&self, job_token: &str) {
        let tok = serde_json::to_string(job_token).unwrap_or_else(|_| "\"\"".to_string());
        let js = r#"(() => {
  try {
    const m = window.__gwAborters || {};
    const t = __GW_TOKEN__;
    const c = m[t];
    if (c) { try { c.abort(); } catch (_) {} delete m[t]; }
    if (window.__gwJobToken === t) window.__gwJobToken = null;
    return true;
  } catch (_) { return false; }
})()"#
        .replace("__GW_TOKEN__", &tok);
        if let Some(cdp) = self.cdp.as_ref() {
            let _ = cdp.eval_timeout(&js, false, Duration::from_secs(2)).await;
        }
    }

    fn record_rate_limit(&self) {
        let strike = self.rate_limit_strikes.fetch_add(1, Ordering::Relaxed) + 1;
        let shift: u32 = u32::try_from(strike.saturating_sub(1)).unwrap_or(3).min(3);
        let backoff = self
            .cfg
            .rate_limit_backoff
            .saturating_mul(1u32 << shift)
            .min(Duration::from_secs(180));
        let until = Instant::now() + backoff;
        let mut guard = self.rate_limit_until.lock().unwrap();
        if guard.map(|cur| cur < until).unwrap_or(true) {
            *guard = Some(until);
        }
    }

    async fn run_job(&mut self, job: &mut Job, job_token: &str, t_start: Instant) -> (JobStatus, Cleanup) {
        let mut debug_file = self.cfg.debug_sse_dir.as_ref().and_then(|dir| {
            if let Err(e) = std::fs::create_dir_all(dir) {
                tracing::warn!("cannot create DOUBAO_DEBUG_SSE_DIR {}: {}", dir, e);
                return None;
            }
            match std::fs::File::create(std::path::Path::new(dir).join(format!("{}.sse", job_token))) {
                Ok(f) => Some(f),
                Err(e) => {
                    tracing::warn!("cannot create debug SSE file for {}: {}", job_token, e);
                    None
                }
            }
        });

        if let Err(e) = self.ensure_ready().await {
            return (JobStatus::Failed(e), Cleanup::CloseTab);
        }
        let deadline = t_start + self.cfg.request_timeout;

        if self.is_captcha_open().await {
            self.record_rate_limit();
            return (
                JobStatus::Failed(GatewayError::rate_limit("Doubao verification required (captcha modal open)")),
                Cleanup::None,
            );
        }

        if self.cfg.fresh_conversation && self.used_tab_for_chat {
            let clicked = self.eval_json(NEW_CHAT_JS, Duration::from_secs(5)).await.unwrap_or(Value::String("none".into()));
            if clicked.as_str() != Some("clicked") {
                if let Some(cdp) = self.cdp.as_ref() {
                    let _ = cdp.call_timeout("Page.navigate", json!({"url": self.cfg.start_url}), Duration::from_secs(30)).await;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.used_tab_for_chat = false;

        let clear_budget = Duration::from_secs(12).min(deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(500)));
        if let Err(e) = self.clear_composer_attachments(clear_budget).await {
            return (JobStatus::Failed(e), Cleanup::CloseTab);
        }

        let has_attachments = job.uploads.as_ref().map(|u| !u.is_empty()).unwrap_or(false);
        if has_attachments {
            let files: Vec<String> = job
                .uploads
                .as_ref()
                .map(|u| u.files.clone())
                .unwrap_or_default();
            let att_deadline = (Instant::now() + self.cfg.attachment_timeout).min(deadline);
            // Keep temp files on disk until the job finishes: input.files entries reference paths on disk
            // and sendPrompt / Doubao may still read metadata or bytes when submitting the message.
            match self.upload_attachments(&files, att_deadline, &job.out_tx).await {
                Ok(()) => {}
                Err(e) => {
                    if job.out_tx.is_closed() {
                        return (JobStatus::Cancelled, Cleanup::CloseTab);
                    }
                    let is_rl = e.kind == "rate_limit_error";
                    if is_rl {
                        self.record_rate_limit();
                    }
                    return (JobStatus::Failed(e), if is_rl { Cleanup::None } else { Cleanup::CloseTab });
                }
            }
        }

        if let Err(e) = self.prepare_and_insert_prompt(&job.prompt).await {
            let is_rl = e.kind == "rate_limit_error";
            if is_rl {
                self.record_rate_limit();
            }
            return (JobStatus::Failed(e), if is_rl { Cleanup::None } else { Cleanup::CloseTab });
        }

        if let Some(cdp) = self.cdp.as_ref() {
            let hook_ok = cdp.eval_timeout(&hook_js(&self.cfg.target_host_suffix), false, Duration::from_secs(3)).await.unwrap_or(Value::Bool(false));
            if hook_ok.as_bool() != Some(true) {
                return (JobStatus::Failed(GatewayError::upstream("Doubao fetch hook is not installed")), Cleanup::CloseTab);
            }
            let has_push = cdp.eval_timeout("typeof window.__gwPush === 'function'", false, Duration::from_secs(3)).await.unwrap_or(Value::Bool(false));
            if has_push.as_bool() != Some(true) {
                let _ = cdp.call_timeout("Runtime.addBinding", json!({"name": BINDING_NAME}), Duration::from_secs(3)).await;
            }
            cdp.drain_events();
        } else {
            return (JobStatus::Failed(GatewayError::upstream("CDP session missing")), Cleanup::CloseTab);
        }

        tokio::time::sleep(self.cfg.min_submit_interval.min(Duration::from_millis(220))).await;
        loop {
            let wait = {
                let guard = self.rate_limit_until.lock().unwrap();
                guard.map(|until| until.saturating_duration_since(Instant::now())).filter(|d| !d.is_zero())
            };
            match wait {
                Some(d) => tokio::time::sleep(d.min(Duration::from_millis(250))).await,
                None => break,
            }
        }
        let slot_wait = {
            let mut guard = self.next_submit_at.lock().unwrap();
            let now = Instant::now();
            let slot = (*guard).max(now);
            *guard = slot + self.cfg.min_submit_interval;
            slot.saturating_duration_since(now)
        };
        if !slot_wait.is_zero() {
            tokio::time::sleep(slot_wait).await;
        }

        let tok_json = serde_json::to_string(job_token).unwrap_or_else(|_| "\"\"".to_string());
        if self.eval_json(&format!("window.__gwJobToken = {}; true", tok_json), Duration::from_secs(3)).await.is_err() {
            return (JobStatus::Failed(GatewayError::upstream("failed to set Doubao job token")), Cleanup::CloseTab);
        }

        let mut btn_ready = false;
        let btn_wait_deadline = (Instant::now() + Duration::from_millis(1500)).min(deadline);
        while Instant::now() < btn_wait_deadline {
            let info = self.eval_json(SEND_BUTTON_JS, Duration::from_secs(3)).await.unwrap_or(Value::Null);
            if info.get("capOpen").and_then(Value::as_bool).unwrap_or(false) {
                self.record_rate_limit();
                return (
                    JobStatus::Failed(GatewayError::rate_limit("Doubao verification required (captcha modal open)")),
                    Cleanup::None,
                );
            }
            if info.get("found").and_then(Value::as_bool) == Some(true)
                && info.get("disabled").and_then(Value::as_bool) != Some(true)
            {
                btn_ready = true;
                break;
            }
            if !info.get("found").and_then(Value::as_bool).unwrap_or(false) {
                btn_ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        if !btn_ready {
            tracing::debug!("send button state check timed out; attempting click anyway");
        }

        let clicked_ok = self.click_send_once().await.unwrap_or(false);
        self.used_tab_for_chat = true;
        if !clicked_ok {
            self.record_rate_limit();
            return (
                JobStatus::Failed(GatewayError::rate_limit("Doubao verification required (captcha modal open before send)")),
                Cleanup::None,
            );
        }

        let mut framer = SseFramer::new();
        let mut parser = DoubaoStreamParser::new();
        let mut submit_deadline = (Instant::now() + self.cfg.submit_timeout).min(deadline);
        let mut submitted = false;
        let mut primary_sid: Option<String> = None;
        let mut fallback_tried = false;

        loop {
            if Instant::now() >= deadline {
                return (
                    JobStatus::Failed(GatewayError::upstream("Doubao response timeout")),
                    Cleanup::AbortFetch,
                );
            }
            let next_deadline = if !submitted { submit_deadline } else { deadline };
            let recv_fut = cdp_recv(&self.cdp);
            let timed = tokio::select! {
                _ = job.out_tx.closed() => return (JobStatus::Cancelled, Cleanup::AbortFetch),
                r = tokio::time::timeout_at(next_deadline, recv_fut) => r,
            };
            let ev = match timed {
                Ok(Some(v)) => v,
                Ok(None) => {
                    return (JobStatus::Failed(GatewayError::upstream("CDP connection closed during Doubao request")), Cleanup::CloseTab);
                }
                Err(_) => {
                    if !submitted {
                        if !fallback_tried {
                            fallback_tried = true;
                            let (draft, _) = self.read_draft().await;
                            if !draft.is_empty() {
                                let _ = self.click_send_once().await;
                            }
                            submit_deadline = (Instant::now() + self.cfg.submit_timeout).min(deadline);
                            continue;
                        }
                        return (
                            JobStatus::Failed(GatewayError::upstream("Doubao completion request was not triggered")),
                            Cleanup::CloseTab,
                        );
                    }
                    return (
                        JobStatus::Failed(GatewayError::upstream("Doubao response timeout")),
                        Cleanup::AbortFetch,
                    );
                }
            };

            let method = ev.get("method").and_then(Value::as_str).unwrap_or("");
            if method == "Inspector.targetCrashed" || method == "Runtime.executionContextsCleared" {
                return (JobStatus::Failed(GatewayError::upstream("Doubao tab navigated or crashed during request")), Cleanup::CloseTab);
            }
            if method != "Runtime.bindingCalled" {
                continue;
            }
            let Some(params) = ev.get("params") else { continue };
            if params.get("name").and_then(Value::as_str) != Some(BINDING_NAME) {
                continue;
            }
            let Some(payload_str) = params.get("payload").and_then(Value::as_str) else { continue };
            let Ok(payload): Result<Value, _> = serde_json::from_str(payload_str) else { continue };
            if payload.get("job").and_then(Value::as_str) != Some(job_token) {
                continue;
            }
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
            if kind == "start" {
                if primary_sid.is_none() {
                    primary_sid = payload.get("sid").and_then(Value::as_str).map(str::to_string);
                    submitted = true;
                }
                continue;
            }
            let sid_match = match (&primary_sid, payload.get("sid").and_then(Value::as_str)) {
                (Some(expected), Some(actual)) => expected == actual,
                _ => false,
            };
            if !sid_match {
                continue;
            }

            match kind {
                "meta" => {
                    let status = payload.get("status").and_then(Value::as_u64).unwrap_or(0);
                    if !(200..300).contains(&status) {
                        return (JobStatus::Failed(GatewayError::upstream(format!("Doubao upstream HTTP {}", status))), Cleanup::AbortFetch);
                    }
                }
                "data" => {
                    let b64 = payload.get("b64").and_then(Value::as_str).unwrap_or("");
                    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else { continue };
                    if let Some(f) = debug_file.as_mut() {
                        let _ = f.write_all(&bytes);
                    }
                    let pieces: Vec<String> = framer
                        .feed(&bytes)
                        .iter()
                        .flat_map(|frame| parser.push_frame(frame))
                        .collect();
                    for piece in pieces {
                        let send_fut = job.out_tx.send(Ok(piece));
                        match tokio::time::timeout_at(deadline, send_fut).await {
                            Ok(Ok(())) => {}
                            Ok(Err(_)) => return (JobStatus::Cancelled, Cleanup::AbortFetch),
                            Err(_) => {
                                return (
                                    JobStatus::Failed(GatewayError::upstream("Doubao response timeout")),
                                    Cleanup::AbortFetch,
                                );
                            }
                        }
                    }
                    if let Some(se) = parser.stream_error().cloned() {
                        if se.rate_limited {
                            self.record_rate_limit();
                        }
                        return (JobStatus::Failed(stream_error_gateway(&se)), Cleanup::None);
                    }
                    if parser.is_finished() {
                        if parser.emitted_bytes() == 0 {
                            return (JobStatus::Failed(GatewayError::upstream("Doubao returned no visible text")), Cleanup::AbortFetch);
                        }
                        return (JobStatus::Done, Cleanup::None);
                    }
                }
                "err" => {
                    let msg = payload.get("msg").and_then(Value::as_str).unwrap_or("unknown error");
                    return (
                        JobStatus::Failed(GatewayError::upstream(format!("Doubao network request failed: {}", msg))),
                        Cleanup::AbortFetch,
                    );
                }
                "eof" => {
                    let tail_frames = framer.finish();
                    let mut pieces = Vec::new();
                    for frame in &tail_frames {
                        pieces.extend(parser.push_frame(frame));
                    }
                    for piece in pieces {
                        if job.out_tx.send(Ok(piece)).await.is_err() {
                            return (JobStatus::Cancelled, Cleanup::AbortFetch);
                        }
                    }
                    if let Some(se) = parser.stream_error().cloned() {
                        if se.rate_limited {
                            self.record_rate_limit();
                        }
                        return (JobStatus::Failed(stream_error_gateway(&se)), Cleanup::None);
                    }
                    if parser.is_finished() {
                        if parser.emitted_bytes() == 0 {
                            return (JobStatus::Failed(GatewayError::upstream("Doubao returned no visible text")), Cleanup::AbortFetch);
                        }
                        return (JobStatus::Done, Cleanup::None);
                    }
                    return (
                        JobStatus::Failed(GatewayError::upstream("Doubao stream ended without end_type=3")),
                        Cleanup::AbortFetch,
                    );
                }
                _ => {}
            }
        }
    }

    async fn cleanup_after_job(&mut self, cleanup: Cleanup, job_token: &str) {
        match cleanup {
            Cleanup::None => {}
            Cleanup::AbortFetch => {
                self.abort_job_fetch(job_token).await;
            }
            Cleanup::CloseTab => {
                self.reset_session(true).await;
            }
        }
    }
}

async fn cdp_recv(cdp: &Option<CdpSession>) -> Option<Value> {
    match cdp.as_ref() {
        Some(c) => c.recv_event().await,
        None => None,
    }
}

impl Pool {
    pub fn start(cfg: Arc<Config>, browser: Arc<BrowserHttp>) -> Arc<Self> {
        let capacity = cfg.queue_capacity.max(1);
        let (tx, rx) = mpsc::channel::<Job>(capacity);
        let shared_rx = Arc::new(AsyncMutex::new(rx));
        let stats = Arc::new(PoolStats::default());
        let owned_targets: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let rate_limit_until: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let next_submit_at: Arc<Mutex<Instant>> = Arc::new(Mutex::new(Instant::now()));
        let rate_limit_strikes: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));

        for worker_idx in 0..cfg.max_concurrency.max(1) {
            let rx = shared_rx.clone();
            let cfg_c = cfg.clone();
            let browser_c = browser.clone();
            let stats_c = stats.clone();
            let owned_c = owned_targets.clone();
            let rl_c = rate_limit_until.clone();
            let submit_c = next_submit_at.clone();
            let strikes_c = rate_limit_strikes.clone();
            tokio::spawn(async move {
                let mut worker = Worker::new(
                    cfg_c.clone(),
                    browser_c,
                    owned_c,
                    rl_c.clone(),
                    submit_c,
                    strikes_c.clone(),
                );
                loop {
                    let job_opt = {
                        let mut guard = rx.lock().await;
                        guard.recv().await
                    };
                    let Some(mut job) = job_opt else { break };

                    if job.enqueued_at.elapsed() > cfg_c.queue_timeout {
                        stats_c.queued.fetch_sub(1, Ordering::Relaxed);
                        stats_c.failed.fetch_add(1, Ordering::Relaxed);
                        let _ = job.out_tx.send(Err(GatewayError::queue_full("Doubao queue wait timeout"))).await;
                        drop(job);
                        continue;
                    }

                    stats_c.queued.fetch_sub(1, Ordering::Relaxed);
                    loop {
                        let wait = {
                            let guard = rl_c.lock().unwrap();
                            guard.map(|until| until.saturating_duration_since(Instant::now())).filter(|d| !d.is_zero())
                        };
                        match wait {
                            Some(d) => tokio::time::sleep(d.min(Duration::from_millis(500))).await,
                            None => break,
                        }
                    }

                    stats_c.active.fetch_add(1, Ordering::Relaxed);
                    let job_token = ids::new_uuid();
                    let t0 = Instant::now();
                    let (status, cleanup) = worker.run_job(&mut job, &job_token, t0).await;
                    if let Some(mut u) = job.uploads.take() {
                        u.cleanup().await;
                    }
                    let ms = t0.elapsed().as_millis();

                    let failed = !matches!(status, JobStatus::Done);
                    match &status {
                        JobStatus::Done => {
                            tracing::info!("worker {} job {} done in {} ms", worker_idx, job_token, ms);
                        }
                        JobStatus::Failed(err) => {
                            tracing::warn!("worker {} job {} failed in {} ms: {}", worker_idx, job_token, ms, err.message);
                        }
                        JobStatus::Cancelled => {
                            tracing::info!("worker {} job {} cancelled in {} ms", worker_idx, job_token, ms);
                        }
                    }

                    match status {
                        JobStatus::Done => {
                            strikes_c.store(0, Ordering::Relaxed);
                        }
                        JobStatus::Failed(err) => {
                            let _ = job.out_tx.send(Err(err)).await;
                        }
                        JobStatus::Cancelled => {}
                    }
                    drop(job);
                    if failed {
                        stats_c.failed.fetch_add(1, Ordering::Relaxed);
                    } else {
                        stats_c.completed.fetch_add(1, Ordering::Relaxed);
                    }
                    worker.cleanup_after_job(cleanup, &job_token).await;
                    stats_c.active.fetch_sub(1, Ordering::Relaxed);
                }
            });
        }

        Arc::new(Self { cfg, tx, stats, owned_targets, browser: browser.clone() })
    }

    pub fn submit(&self, prompt: String) -> Result<mpsc::Receiver<Result<String, GatewayError>>, GatewayError> {
        self.submit_with_attachments(prompt, None)
    }

    pub fn submit_with_attachments(
        &self,
        prompt: String,
        uploads: Option<PreparedUploads>,
    ) -> Result<mpsc::Receiver<Result<String, GatewayError>>, GatewayError> {
        if self.cfg.busy_mode == "reject"
            && (self.stats.active.load(Ordering::Relaxed) >= self.cfg.max_concurrency
                || self.stats.queued.load(Ordering::Relaxed) > 0)
        {
            return Err(GatewayError::queue_full("Browser busy; retry after completion"));
        }
        let (out_tx, out_rx) = mpsc::channel(64);
        self.stats.queued.fetch_add(1, Ordering::Relaxed);
        let job = Job { prompt, uploads, out_tx, enqueued_at: Instant::now() };
        match self.tx.try_send(job) {
            Ok(()) => Ok(out_rx),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.stats.queued.fetch_sub(1, Ordering::Relaxed);
                Err(GatewayError::queue_full("Doubao queue is full; retry later"))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.stats.queued.fetch_sub(1, Ordering::Relaxed);
                Err(GatewayError::upstream("Doubao worker pool is not running"))
            }
        }
    }

    pub async fn shutdown(&self) {
        let ids: Vec<String> = self.owned_targets.lock().unwrap().iter().cloned().collect();
        for id in ids {
            self.browser.close_target(&id).await;
        }
        self.owned_targets.lock().unwrap().clear();
    }
}
