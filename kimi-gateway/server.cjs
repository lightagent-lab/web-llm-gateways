const http = require('node:http');
const crypto = require('node:crypto');
const {parseStream, promptFrom} = require('./protocol.cjs');
const {responsesPrompt, createResponse, finishResponse, eventStream} = require('./responses.cjs');
const {isChatResponse} = require('./capture.cjs');
const {chromium} = require(process.env.PLAYWRIGHT_MODULE || 'playwright-core');

const KEY = process.env.GATEWAY_KEY;
if (!KEY || KEY.length < 24) throw new Error('Set GATEWAY_KEY to at least 24 characters');

const MODEL_ID = process.env.KIMI_MODEL_ID || 'kimi-web';
const CHAT_URL = process.env.KIMI_CHAT_URL || 'https://www.kimi.com/chat';
const REQUEST_TIMEOUT = Number(process.env.KIMI_REQUEST_TIMEOUT_MS || 240000);
const KEY_DIGEST = crypto.createHash('sha256').update(`Bearer ${KEY}`).digest();

let context;
let externalBrowser;
let busy = false;
let mainPage = null;   // 复用的常驻登录页，避免每次请求重新加载整个应用
let queueTail = Promise.resolve();   // 单并发 + 排队，替代 429 直接拒绝

function json(res, status, value) {
  if (res.destroyed) return;
  res.writeHead(status, {'content-type': 'application/json; charset=utf-8'});
  res.end(JSON.stringify(value));
}

function authorized(req) {
  const given = crypto.createHash('sha256').update(req.headers.authorization || '').digest();
  return given.length === KEY_DIGEST.length && crypto.timingSafeEqual(KEY_DIGEST, given);
}

/** 需要跳过的辅助请求，避免把建会话/流订阅当成一轮问答。 */
const SKIP_METHODS = ['KimiPlusService', 'ConfigService', 'ListFeeds', 'UserService',
  'SubscribeMessageStream', 'ListMessages'];

function isAuxiliary(url) {
  const value = String(url);
  return SKIP_METHODS.some(method => value.includes(method));
}

/**
 * 尝试开一个全新会话，避免复用上次的对话上下文。
 * 找不到入口时保持当前页面继续，不阻断请求。
 */
async function startNewChat(page) {
  const controls = [
    page.locator('a[href="/chat"]').first(),
    page.getByRole('button', {name: /新建|新对话|发起新对话|New chat/i}).first(),
    page.locator('[data-testid*="new-chat" i]').first(),
    page.locator('[class*="new-chat" i]').first(),
  ];
  for (const control of controls) {
    try {
      await control.waitFor({state: 'visible', timeout: 4000});
      await control.click();
      await page.waitForTimeout(1500);
      return true;
    } catch { /* 尝试下一个 */ }
  }
  return false;
}

/** 找到输入框：优先可编辑区域，其次 role=textbox。 */
async function findComposer(page) {
  const candidates = [
    page.locator('div[contenteditable="true"]').last(),
    page.getByRole('textbox').last(),
    page.locator('textarea').last(),
  ];
  for (const candidate of candidates) {
    try {
      await candidate.waitFor({state: 'visible', timeout: 15000});
      return candidate;
    } catch { /* 尝试下一个 */ }
  }
  throw new Error('Composer not found; check login state');
}

/**
 * 发起 Kimi 对话。onDelta 在每次拿到新的助手文本增量时被调用，
 * 网关据此边收边吐 SSE，避免把整个回答缓冲完才返回。
 * 返回最终完整文本。
 */
async function ask(prompt, onDelta) {
  const page = mainPage;
  if (!page || page.isClosed()) throw new Error('Browser page is not ready');
  try {
    page.setDefaultTimeout(30000);
    await startNewChat(page);

    // 先挂上响应监听，再触发发送，避免漏掉早期帧。
    // 用 Playwright 原生捕获而不是注入脚本：注入会与前端自身的读取器
    // 争抢同一条流，导致上游连接被提前关闭。
    const captured = new Map();   // request -> {id, raw}
    const onResponse = response => {
      const url = response.url();
      if (!isChatResponse(url) || isAuxiliary(url)) return;
      const request = response.request();
      captured.set(request, {id: request.url(), raw: Buffer.alloc(0), sent: 0});
      // 当前 Playwright 版本没有 bodyStream()，只能缓冲到完整响应。
      // 网关在上游生成期间持续发 SSE 心跳保活，等完整文本到手后一次性补发。
      response.body().then(body => {
        const entry = captured.get(request);
        if (!entry) return;
        entry.raw = Buffer.from(body);
        if (typeof onDelta === 'function') {
          let parsed;
          try {
            parsed = parseStream(entry.raw);
          } catch {
            return;
          }
          if (parsed.text) onDelta(parsed.text);
        }
      }).catch(() => {});
    };
    page.on('response', onResponse);

    const composer = await findComposer(page);
    await composer.click();
    if (await composer.evaluate(node => node.tagName === 'TEXTAREA').catch(() => false)) {
      await composer.fill(prompt);
    } else {
    // 内容较多时逐字输入可能超过默认 30s 超时，这里用局部超时放宽到 90s。
    await composer.pressSequentially(prompt, {delay: 1, timeout: 90000});
    }
    await page.keyboard.press('Enter');

    const deadline = Date.now() + REQUEST_TIMEOUT;
    for (;;) {
      for (const entry of captured.values()) {
        let parsed;
        try {
          parsed = parseStream(entry.raw, {tolerateTruncatedTail: true});
        } catch {
          continue;   // 流还在写入，等下一轮
        }
        if (parsed.text) {
          if (process.env.KIMI_DUMP_CAPTURE === '1') {
            try { require('node:fs').writeFileSync('/tmp/kimi-last-capture.bin', entry.raw); } catch {}
          }
          return parsed;
        }
      }
      if (Date.now() > deadline) {
        // 超时前再严格解析一次，把真实原因暴露出来。
        for (const entry of captured.values()) {
          try {
            const final = parseStream(entry.raw);
            if (final.text) return final;
          } catch (error) {
            throw new Error(error.message);
          }
        }
        throw new Error(captured.size ? 'No text answer returned' : 'Chat request not observed');
      }
      await page.waitForTimeout(300);
    }
  } finally {
    // 常驻页面不复用后不关闭；busy 锁由外层 finally 释放。
  }
}

const server = http.createServer(async (req, res) => {
  if (req.method === 'GET' && req.url === '/health')
    return json(res, 200, {browser_connected: !!context, login_verified: false, busy});
  if (!authorized(req)) return json(res, 401, {error: {message: 'Invalid API key'}});
  if (req.method === 'GET' && req.url === '/v1/models')
    return json(res, 200, {object: 'list', data: [{id: MODEL_ID, object: 'model', owned_by: 'web-adapter'}]});

  const isResponses = req.url === '/v1/responses';
  if (req.method !== 'POST' || (!isResponses && req.url !== '/v1/chat/completions'))
    return json(res, 404, {error: {message: 'Route not implemented'}});
  // 请求排队：浏览器单并发，第二个请求等前面完成而不是直接 429。
  // 等待轮到我们（前一个请求已释放队列），然后独占执行。
  await queueTail;
  let release;
  queueTail = new Promise(resolve => { release = resolve; });

  let heartbeat, responseEvents;
  try {
    let bytes = 0;
    const chunks = [];
    for await (const chunk of req) {
      bytes += chunk.length;
      if (bytes > 256000) return json(res, 413, {error: {message: 'Request too large'}});
      chunks.push(chunk);
    }
    let input, prompt;
    try {
      input = JSON.parse(Buffer.concat(chunks).toString('utf8'));
      prompt = isResponses ? responsesPrompt(input, MODEL_ID) : promptFrom(input, MODEL_ID);
    } catch (error) {
      return json(res, 400, {error: {message: error.message}});
    }

    const initialResponse = isResponses ? createResponse(MODEL_ID) : null;
    let streamStarted = false;
    const common = {
      id: `chatcmpl-${crypto.randomUUID()}`,
      created: Math.floor(Date.now() / 1000),
      model: MODEL_ID,
    };
    if (input.stream) {
      res.writeHead(200, {'content-type': 'text/event-stream', 'cache-control': 'no-cache'});
      res.write(': waiting for browser response\n\n');
      if (isResponses) responseEvents = eventStream(res, initialResponse);
      heartbeat = setInterval(() => { if (!res.destroyed) res.write(': waiting\n\n'); }, 15000);
    }

    let streamedText = '';
    const answer = await ask(prompt, delta => {
      streamedText += delta;
      if (!input.stream || res.destroyed) return;
      if (!isResponses) {
        // 边收边吐 Chat Completions SSE 增量，sub2api 测试按行读取，首字即达。
        if (!streamStarted && delta.trim()) {
          streamStarted = true;
          res.write('data: ' + JSON.stringify({...common, object: 'chat.completion.chunk',
            choices: [{index: 0, delta: {role: 'assistant', content: delta}, finish_reason: null}]}) + '\n\n');
        } else if (delta) {
          res.write('data: ' + JSON.stringify({...common, object: 'chat.completion.chunk',
            choices: [{index: 0, delta: {content: delta}, finish_reason: null}]}) + '\n\n');
        }
      }
    });
    if (res.destroyed) return;
    if (isResponses) {
      const completed = finishResponse(initialResponse, answer.text);
      if (input.stream) responseEvents.complete(completed);
      else json(res, 200, completed);
      return;
    }
    if (input.stream) {
      // 若整段一次到达（无增量回调），补发完整 chunk。
      if (!streamStarted && answer.text) {
        res.write('data: ' + JSON.stringify({...common, object: 'chat.completion.chunk',
          choices: [{index: 0, delta: {role: 'assistant', content: answer.text}, finish_reason: null}]}) + '\n\n');
      }
      res.write('data: ' + JSON.stringify({...common, object: 'chat.completion.chunk',
        choices: [{index: 0, delta: {}, finish_reason: 'stop'}]}) + '\n\n');
      res.end('data: [DONE]\n\n');
    } else {
      json(res, 200, {...common, object: 'chat.completion',
        choices: [{index: 0, message: {role: 'assistant', content: answer.text}, finish_reason: 'stop'}]});
    }
  } catch (error) {
    console.error('Browser request failed:', error.message);
    const payload = {error: {message: 'Browser request failed; check login or upstream state',
      type: 'upstream_error'}};
    if (!res.headersSent) json(res, 502, payload);
    else if (!res.destroyed) {
      if (responseEvents) responseEvents.fail();
      else res.end(`data: ${JSON.stringify(payload)}\n\n`);
    }
  } finally {
    clearInterval(heartbeat);
    busy = false;
    release();
  }
});
server.requestTimeout = 300000;

(async () => {
  const endpoint = process.env.CDP_URL;
  if (endpoint) {
    externalBrowser = await chromium.connectOverCDP(endpoint, {timeout: 60000});
    context = externalBrowser.contexts()[0];
  } else {
    const launchArgs = ['--disable-dev-shm-usage'];
    // 仅在显式开启时暴露 CDP 端口，便于排查页面选择器。
    if (process.env.KIMI_CDP_PORT) {
      launchArgs.push('--remote-debugging-address=127.0.0.1',
                      `--remote-debugging-port=${process.env.KIMI_CDP_PORT}`);
    }
    context = await chromium.launchPersistentContext(process.env.PROFILE_DIR || '/data/profile', {
      headless: false,
      locale: 'zh-CN',
      chromiumSandbox: process.env.CHROMIUM_SANDBOX !== '0',
      args: launchArgs,
      viewport: {width: 1280, height: 900},
    });
  }
  mainPage = context.pages()[0] || await context.newPage();
  await mainPage.goto(CHAT_URL, {waitUntil: 'domcontentloaded'}).catch(() => {});
  server.listen(Number(process.env.PORT || 8789), process.env.HOST || '127.0.0.1',
    () => console.log('GATEWAY_READY'));
})().catch(error => {
  console.error(error.message);
  process.exit(1);
});

async function shutdown() {
  server.close();
  if (externalBrowser) await externalBrowser.close();
  else if (context) await context.close();
  process.exit(0);
}
process.on('SIGINT', shutdown);
process.on('SIGTERM', shutdown);
