const http = require('node:http');
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const {parse, promptFrom} = require('./protocol.cjs');
const {responsesPrompt, createResponse, finishResponse, eventStream} = require('./responses.cjs');
const {chromium} = require(process.env.PLAYWRIGHT_MODULE || 'playwright-core');
const KEY = process.env.GATEWAY_KEY;
if (!KEY || KEY.length < 24) throw new Error('Set GATEWAY_KEY to at least 24 characters');
let context, externalBrowser, busy = false;
const expected = crypto.createHash('sha256').update(`Bearer ${KEY}`).digest();

function json(res, status, value) {
  if (res.destroyed) return;
  res.writeHead(status, {'content-type': 'application/json; charset=utf-8'});
  res.end(JSON.stringify(value));
}

async function ask(prompt) {
  const page = await context.newPage();
  try {
    page.setDefaultTimeout(20000);
    await page.goto('https://chat.deepseek.com/', {waitUntil: 'domcontentloaded'});
    const box = page.getByRole('textbox', {name: '给 DeepSeek 发送消息', exact: true});
    await box.waitFor();
    const responseTask = page.waitForResponse(r =>
      new URL(r.url()).hostname === 'chat.deepseek.com' &&
      new URL(r.url()).pathname === '/api/v0/chat/completion' &&
      r.request().method() === 'POST', {timeout: 180000});
    responseTask.catch(() => {});
    await box.fill(prompt);
    await box.press('Enter');
    const response = await responseTask;
    if (response.status() !== 200) throw new Error(`Upstream HTTP ${response.status()}`);
    const body = await Promise.race([
      response.text(),
      new Promise((_, reject) => {
        page._captureTimeout = setTimeout(() => reject(new Error('Upstream stream timeout')), 180000);
      })
    ]);
    return parse(body);
  } finally {
    clearTimeout(page._captureTimeout);
    await page.close();
  }
}

const server = http.createServer(async (req, res) => {
  const given = crypto.createHash('sha256').update(req.headers.authorization || '').digest();
  if (!crypto.timingSafeEqual(expected, given)) return json(res, 401, {error: {message: 'Invalid API key'}});
  if (req.method === 'GET' && req.url === '/health')
    return json(res, 200, {browser_connected: !!context, login_verified: false, busy});
  if (req.method === 'GET' && req.url === '/v1/models')
    return json(res, 200, {object: 'list', data: [{id: 'deepseek-web', object: 'model', owned_by: 'web-adapter'}]});
  const isResponses = req.url === '/v1/responses';
  if (req.method !== 'POST' || (!isResponses && req.url !== '/v1/chat/completions'))
    return json(res, 404, {error: {message: 'Route not implemented'}});
  if (busy) return json(res, 429, {error: {message: 'Browser busy; retry after completion'}});
  busy = true;
  let heartbeat, responseEvents;
  try {
    let bytes = 0, chunks = [];
    for await (const chunk of req) {
      bytes += chunk.length;
      if (bytes > 256000) return json(res, 413, {error: {message: 'Request too large'}});
      chunks.push(chunk);
    }
    let input, prompt;
    try {
      input = JSON.parse(Buffer.concat(chunks).toString('utf8'));
      prompt = isResponses ? responsesPrompt(input) : promptFrom(input);
    } catch (e) { return json(res, 400, {error: {message: e.message}}); }
    const initialResponse = isResponses ? createResponse() : null;
    if (input.stream) {
      res.writeHead(200, {'content-type': 'text/event-stream', 'cache-control': 'no-cache'});
      res.write(': waiting for browser response\n\n');
      if (isResponses) responseEvents = eventStream(res, initialResponse);
      heartbeat = setInterval(() => { if (!res.destroyed) res.write(': waiting\n\n'); }, 15000);
    }
    const answer = await ask(prompt);
    const common = {id: `chatcmpl-${crypto.randomUUID()}`, created: Math.floor(Date.now()/1000), model:'deepseek-web'};
    if (res.destroyed) return;
    if (isResponses) {
      const completed = finishResponse(initialResponse, answer);
      if (input.stream) responseEvents.complete(completed);
      else json(res, 200, completed);
      return;
    }
    if (input.stream) {
      const emit = (delta, finish) => res.write('data: ' + JSON.stringify({...common,
        object: 'chat.completion.chunk', choices:[{index:0, delta, finish_reason:finish}]}) + '\n\n');
      emit({role:'assistant', content:answer}, null);
      emit({}, 'stop');
      res.end('data: [DONE]\n\n');
    } else json(res, 200, {...common, object:'chat.completion',
      choices:[{index:0, message:{role:'assistant', content:answer}, finish_reason:'stop'}]});
  } catch (e) {
    console.error('Browser request failed');
    const error = {error: {message:'Browser request failed; check login or upstream state', type:'upstream_error'}};
    if (!res.headersSent) json(res, 502, error);
    else if (!res.destroyed) {
      if (responseEvents) responseEvents.fail();
      else res.end(`data: ${JSON.stringify(error)}\n\n`);
    }
  } finally { clearInterval(heartbeat); busy = false; }
});
server.requestTimeout = 300000;

(async () => {
  let endpoint = process.env.CDP_URL;
  if (process.env.EDGE_LOCAL === '1') {
    const [port, suffix] = fs.readFileSync(path.join(process.env.LOCALAPPDATA,
      'Microsoft/Edge/User Data/DevToolsActivePort'), 'utf8').trim().split(/\r?\n/);
    endpoint = `ws://127.0.0.1:${port}${suffix}`;
  }
  if (endpoint) {
    externalBrowser = await chromium.connectOverCDP(endpoint, {timeout:60000});
    context = externalBrowser.contexts()[0];
  } else {
    context = await chromium.launchPersistentContext(process.env.PROFILE_DIR || '/data/profile', {
      headless:false, locale:'zh-CN', chromiumSandbox: process.env.CHROMIUM_SANDBOX !== '0',
      args:['--disable-dev-shm-usage'], viewport:{width:1280,height:900}
    });
    const page = context.pages()[0] || await context.newPage();
    await page.goto('https://chat.deepseek.com/', {waitUntil:'domcontentloaded'});
  }
  server.listen(Number(process.env.PORT || 8788), process.env.HOST || '127.0.0.1',
    () => console.log('GATEWAY_READY'));
})().catch(e => { console.error(e.message); process.exit(1); });

async function shutdown() {
  server.close();
  if (externalBrowser) await externalBrowser.close();
  else if (context) await context.close();
  process.exit(0);
}
process.on('SIGINT', shutdown);
process.on('SIGTERM', shutdown);
