/**
 * 注入到页面的采集脚本。
 *
 * 网关不自行拼装鉴权头，而是让前端应用照常发起请求，
 * 我们在页面内把 Chat RPC 的原始响应字节旁路留存下来，
 * 再交给 Node 侧解析。凭据始终留在浏览器上下文里。
 */
const CAPTURE_SCRIPT = `(() => {
  if (window.__kimiCaptureInstalled) return;
  window.__kimiCaptureInstalled = true;
  window.__kimiCapture = null;

  const TARGET = 'ChatService/Chat';
  const LIMIT = 16 * 1024 * 1024;

  const toBase64 = (bytes) => {
    let out = '';
    const CHUNK = 0x8000;
    for (let i = 0; i < bytes.length; i += CHUNK) {
      out += String.fromCharCode.apply(null, bytes.subarray(i, i + CHUNK));
    }
    return btoa(out);
  };

  const start = (url) => {
    window.__kimiCapture = {url: url, parts: [], size: 0, done: false, error: null};
    return window.__kimiCapture;
  };

  const push = (buffer) => {
    const state = window.__kimiCapture;
    if (!state || state.done) return;
    if (state.size + buffer.length > LIMIT) {
      state.error = 'capture limit exceeded';
      state.done = true;
      return;
    }
    state.size += buffer.length;
    state.parts.push(toBase64(buffer));
  };

  const originalFetch = window.fetch;
  window.fetch = async function (...args) {
    const url = typeof args[0] === 'string' ? args[0] : (args[0] && args[0].url) || '';
    const response = await originalFetch.apply(this, args);
    if (!url.includes(TARGET)) return response;
    const state = start(url);
    try {
      const clone = response.clone();
      const reader = clone.body.getReader();
      for (;;) {
        const {done, value} = await reader.read();
        if (done) break;
        push(value);
      }
      if (!state.error) state.done = true;
    } catch (error) {
      state.error = String(error && error.message || error);
      state.done = true;
    }
    return response;
  };

  const originalOpen = XMLHttpRequest.prototype.open;
  const originalSend = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.open = function (method, url, ...rest) {
    this.__kimiUrl = url;
    return originalOpen.call(this, method, url, ...rest);
  };
  XMLHttpRequest.prototype.send = function (...args) {
    const url = String(this.__kimiUrl || '');
    if (url.includes(TARGET)) {
      const state = start(url);
      let offset = 0;
      const pump = () => {
        if (state.done) return;
        try {
          const text = this.responseText || '';
          if (text.length > offset) {
            const slice = text.slice(offset);
            offset = text.length;
            push(new TextEncoder().encode(slice));
          }
        } catch { /* responseType 非文本时忽略 */ }
      };
      this.addEventListener('progress', pump);
      this.addEventListener('loadend', () => {
        pump();
        if (!state.error) state.done = true;
      });
    }
    return originalSend.apply(this, args);
  };
})();`;

module.exports = {CAPTURE_SCRIPT};
