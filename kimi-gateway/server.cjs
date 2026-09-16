const http = require('node:http');
const crypto = require('node:crypto');
const {parseStream, promptFrom} = require('./protocol.cjs');
const {responsesPrompt, createResponse, finishResponse, eventStream} = require('./responses.cjs');
const {CAPTURE_SCRIPT} = require('./inject.cjs');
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

function json(res, status, value) {
  if (res.destroyed) return;
  res.writeHead(status, {'content-type': 'application/json; charset=utf-8'});
  res.end(JSON.stringify(value));
}

function authorized(req) {
  const given = crypto.createHash('sha256').update(req.headers.authorization || '').digest();
  return given.length === KEY_DIGEST.length && crypto.timingSafeEqual(KEY_DIGEST, given);
}

async function waitForCapture(page, deadline) {
  for (;;) {
    const state = await page.evaluate(() => window.__kimiCapture);
    if (state?.error) throw new Error(`Capture failed: ${state.error}`);
    if (state?.done && state.size > 0) return Buffer.from(state.parts.join(''), 'base64');
    if (Date.now() > deadline) throw new Error('Timed out waiting for upstream stream');
    await new Promise(resolve => setTimeout(resolve, 400));
  }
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

async function ask(prompt) {
  const page = await context.newPage();
  try {
    page.setDefaultTimeout(30000);
    await page.goto(CHAT_URL, {waitUntil: 'domcontentloaded'});
    await page.evaluate(() => { window.__kimiCapture = null; });
    const composer = await findComposer(page);
    await composer.click();
    if (await composer.evaluate(node => node.tagName === 'TEXTAREA').catch(() => false)) {
      await composer.fill(prompt);
    } else {
      await composer.pressSequentially(prompt, {delay: 1});
    }
    await page.keyboard.press('Enter');
    const raw = await waitForCapture(page, Date.now() + REQUEST_TIMEOUT);
    return parseStream(raw);
  } finally {
    await page.close().catch(() => {});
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
  if (busy) return json(res, 429, {error: {message: 'Browser busy; retry after completion'}});
  busy = true;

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
    if (input.stream) {
      res.writeHead(200, {'content-type': 'text/event-stream', 'cache-control': 'no-cache'});
      res.write(': waiting for browser response\n\n');
      if (isResponses) responseEvents = eventStream(res, initialResponse);
      heartbeat = setInterval(() => { if (!res.destroyed) res.write(': waiting\n\n'); }, 15000);
    }

    const answer = await ask(prompt);
    if (res.destroyed) return;
    const common = {
      id: `chatcmpl-${crypto.randomUUID()}`,
      created: Math.floor(Date.now() / 1000),
      model: MODEL_ID,
    };
    if (isResponses) {
      const completed = finishResponse(initialResponse, answer.text);
      if (input.stream) responseEvents.complete(completed);
      else json(res, 200, completed);
      return;
    }
    if (input.stream) {
      const emit = (delta, finish) => res.write('data: ' + JSON.stringify({...common,
        object: 'chat.completion.chunk', choices: [{index: 0, delta, finish_reason: finish}]}) + '\n\n');
      emit({role: 'assistant', content: answer.text}, null);
      emit({}, 'stop');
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
  }
});
server.requestTimeout = 300000;

(async () => {
  const endpoint = process.env.CDP_URL;
  if (endpoint) {
    externalBrowser = await chromium.connectOverCDP(endpoint, {timeout: 60000});
    context = externalBrowser.contexts()[0];
  } else {
    context = await chromium.launchPersistentContext(process.env.PROFILE_DIR || '/data/profile', {
      headless: false,
      locale: 'zh-CN',
      chromiumSandbox: process.env.CHROMIUM_SANDBOX !== '0',
      args: ['--disable-dev-shm-usage'],
      viewport: {width: 1280, height: 900},
    });
  }
  await context.addInitScript(CAPTURE_SCRIPT);
  const page = context.pages()[0] || await context.newPage();
  await page.goto(CHAT_URL, {waitUntil: 'domcontentloaded'}).catch(() => {});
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
