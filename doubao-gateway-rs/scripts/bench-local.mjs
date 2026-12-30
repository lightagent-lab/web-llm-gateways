// Local reproducible benchmark: original doubao-gateway/gateway.cjs vs Rust release binary.
// Runs entirely on 127.0.0.1 with a mock Doubao SSE endpoint and a local Chrome instance.
// Usage:
//   NODE_PATH=/path/to/node_modules_with_playwright_core node scripts/bench-local.mjs
// Optional env: CHROME_BIN, RUST_BIN, ORIGINAL_CJS

import http from "node:http";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawn, execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const sleep = ms => new Promise(r => setTimeout(r, ms));

function findChrome() {
  const candidates = [
    process.env.CHROME_BIN,
    "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
    "C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe",
    "/usr/bin/chromium",
    "/usr/bin/google-chrome",
  ].filter(Boolean);
  return candidates.find(p => fs.existsSync(p));
}

async function freePort() {
  return new Promise(resolve => {
    const srv = http.createServer();
    srv.listen(0, "127.0.0.1", () => {
      const p = srv.address().port;
      srv.close(() => resolve(p));
    });
  });
}

function sse(id, event, payload) {
  return `id: ${id}\nevent: ${event}\ndata: ${JSON.stringify(payload)}\n\n`;
}

function expectedAnswer(tag) {
  return `回答[${tag}]：中文流畅输出🚀，这是第二段，接着第三段，第四段继续流式输出，第五段保持节奏，第六段不掉字，第七段稳稳推进，第八段收尾接近，第九段完成正文，第十段句号。\n收尾建议。`;
}

const mockStats = { curInflight: 0, maxInflight: 0, requests: 0 };

function startMock() {
  return new Promise(resolve => {
    const server = http.createServer((req, res) => {
      const u = new URL(req.url, "http://localhost");
      if (req.method === "GET" && (u.pathname === "/" || u.pathname.startsWith("/chat/"))) {
        res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
        res.end(`<!doctype html><html><head><meta charset="utf-8"><title>mock</title></head><body>
<button id="newchat" data-testid="new-chat">新对话</button>
<textarea id="t" style="width:600px;height:120px"></textarea>
<script>
  const t = document.getElementById('t');
  window.__conv = 0;
  let currentCtl = null;
  async function go() {
    const v = t.value; t.value = '';
    if (!v) return;
    history.pushState({}, '', '/chat/' + (++window.__conv));
    if (currentCtl) currentCtl.abort();
    currentCtl = new AbortController();
    try {
      const r = await fetch('/chat/completion?a=' + Math.random(), {method:'POST', signal: currentCtl.signal, body: JSON.stringify({body: v})});
      await r.text();
    } catch (e) {}
  }
  t.addEventListener('keydown', e => { if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); go(); } });
  document.getElementById('newchat').addEventListener('click', () => {
    t.value=''; history.pushState({}, '', '/');
    if (currentCtl) { currentCtl.abort(); currentCtl = null; }
  });
</script></body></html>`);
        return;
      }
      if (req.method === "POST" && u.pathname === "/chat/completion") {
        let body = "";
        req.on("data", c => (body += c));
        req.on("end", async () => {
          const prompt = (JSON.parse(body || "{}").body) || "";
          const m = prompt.match(/TAG_[A-Z0-9_]+/);
          const tag = m ? m[0] : "TAG_X";
          const mid = "m_" + tag + "_" + Math.random().toString(36).slice(2, 8);
          mockStats.requests++;
          mockStats.curInflight++;
          mockStats.maxInflight = Math.max(mockStats.maxInflight, mockStats.curInflight);
          let closedOnce = false;
          const finishInflight = () => {
            if (!closedOnce) {
              closedOnce = true;
              mockStats.curInflight--;
            }
          };
          res.on("close", finishInflight);
          res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
          let id = 1;
          res.write(sse(id++, "SSE_ACK", { query_list: [] }));
          res.write(sse(id++, "STREAM_MSG_NOTIFY", {
            meta: { user_type: 2, message_id: mid },
            content: { content_block: [{ block_type: 10040, block_id: "th", content: { thinking_block: { finish_title: "思考中" } } }] },
          }));
          res.write(sse(id++, "CHUNK_DELTA", { text: "内部思考内容" }));

          const pieces = [
            `回答[${tag}]：中文流畅输出🚀`,
            "，这是第二段",
            "，接着第三段",
            "，第四段继续流式输出",
            "，第五段保持节奏",
            "，第六段不掉字",
            "，第七段稳稳推进",
            "，第八段收尾接近",
            "，第九段完成正文",
            "，第十段句号。",
          ];
          await sleep(60);
          if (res.destroyed) return;
          res.write(sse(id++, "STREAM_CHUNK", {
            message_id: mid,
            patch_op: [{ patch_value: { content_block: [{ block_type: 10000, block_id: "b1", content: { text_block: { text: pieces[0] } } }] } }],
          }));
          for (let i = 1; i < pieces.length; i++) {
            await sleep(150);
            if (res.destroyed) return;
            res.write(sse(id++, "CHUNK_DELTA", { text: pieces[i] }));
          }
          res.write(sse(id++, "SSE_REPLY_END", { end_type: 1 }));
          await sleep(150);
          if (res.destroyed) return;
          res.write(sse(id++, "CHUNK_DELTA", { text: "\n收尾建议。" }));
          await sleep(150);
          if (res.destroyed) return;
          res.write(sse(id++, "SSE_REPLY_END", { end_type: 3 }));
          await sleep(400);
          if (res.destroyed) return;
          res.write(sse(id++, "SSE_HEARTBEAT", {}));
          res.end();
        });
        return;
      }
      res.writeHead(404);
      res.end();
    });
    server.listen(0, "127.0.0.1", () => resolve(server));
  });
}

const keepAliveAgent = new http.Agent({ keepAlive: true, maxSockets: 32 });

function rawRequest(port, method, reqPath, bodyObj, timeoutMs = 60000, keepAlive = false) {
  const payload = bodyObj ? JSON.stringify(bodyObj) : "";
  return new Promise((resolve, reject) => {
    const t0 = Date.now();
    const req = http.request(
      {
        host: "127.0.0.1",
        port,
        method,
        path: reqPath,
        agent: keepAlive ? keepAliveAgent : false,
        timeout: timeoutMs,
        headers: bodyObj
          ? { "content-type": "application/json", "content-length": Buffer.byteLength(payload), connection: keepAlive ? "keep-alive" : "close" }
          : { connection: keepAlive ? "keep-alive" : "close" },
      },
      res => {
        const chunks = [];
        const timeline = [];
        let bytes = 0;
        res.on("data", c => {
          chunks.push(c);
          bytes += c.length;
          timeline.push({ t: Date.now() - t0, cum: bytes });
        });
        res.on("end", () => {
          const buf = Buffer.concat(chunks);
          resolve({ status: res.statusCode, buf, text: buf.toString("utf8"), timeline, totalMs: Date.now() - t0 });
        });
      },
    );
    req.on("timeout", () => req.destroy(new Error("request timeout")));
    req.on("error", reject);
    req.end(payload);
  });
}

function analyzeStream(r, mode) {
  let offset = 0;
  let firstPos = null;
  let lastEnd = 0;
  let contentEvents = 0;
  let answer = "";
  const re = /((?:event: [^\n]+\n)?data: .+\n)\n/g;
  let m;
  while ((m = re.exec(r.text)) !== null) {
    const start = offset;
    offset += Buffer.byteLength(m[0], "utf8");
    const frame = m[1];
    const dataLine = frame.slice(frame.indexOf("data: ") + 6).trimEnd();
    if (dataLine === "[DONE]") continue;
    let v;
    try { v = JSON.parse(dataLine); } catch { continue; }
    let piece = "";
    if (mode === "chat") {
      piece = v.choices?.[0]?.delta?.content || "";
    } else {
      piece = v.type === "response.output_text.delta" ? v.delta || "" : "";
    }
    if (piece) {
      contentEvents++;
      answer += piece;
      const frameEnd = start + Buffer.byteLength(frame, "utf8");
      if (firstPos === null) firstPos = frameEnd;
      lastEnd = frameEnd;
    }
  }
  const ttft = firstPos !== null ? timeAt(r.timeline, firstPos) : r.totalMs;
  const lastDeltaAt = lastEnd > 0 ? timeAt(r.timeline, lastEnd) : ttft;
  return { ttftMs: ttft, totalMs: r.totalMs, contentEvents, spanMs: Math.max(0, lastDeltaAt - ttft), answer };
}

function timeAt(timeline, pos) {
  for (const entry of timeline) if (entry.cum >= pos) return entry.t;
  return timeline.length ? timeline[timeline.length - 1].t : 0;
}

function getRssMb(pid) {
  try {
    if (process.platform === "win32") {
      const out = execFileSync("powershell", ["-NoProfile", "-Command", `(Get-Process -Id ${pid}).WorkingSet64`], { encoding: "utf8" });
      return +(Number(out.trim()) / 1024 / 1024).toFixed(1);
    }
    const status = fs.readFileSync(`/proc/${pid}/status`, "utf8");
    const kb = Number((status.match(/VmRSS:\s+(\d+)/) || [])[1] || 0);
    return +(kb / 1024).toFixed(1);
  } catch {
    return null;
  }
}

async function waitHttp(port, pathName, tries = 100) {
  for (let i = 0; i < tries; i++) {
    try {
      const r = await rawRequest(port, "GET", pathName, null, 20000);
      if (r.status === 200) return true;
    } catch {}
    await sleep(100);
  }
  throw new Error(`service on ${port} did not become ready`);
}

async function measureSuite(label, port, warmCount = 1) {
  console.log(`\n--- Running suite: ${label} ---`);
  const modelsN = 300;
  const tm = Date.now();
  for (let i = 0; i < modelsN; i++) await rawRequest(port, "GET", "/v1/models", null, 20000, true);
  const modelsAvgMs = +((Date.now() - tm) / modelsN).toFixed(2);

  const chatBody = tag => ({
    model: "doubao-web",
    stream: true,
    messages: [{ role: "user", content: `${tag} 请回答` }],
  });
  const chatNsBody = tag => ({
    model: "doubao-web",
    stream: false,
    messages: [{ role: "user", content: `${tag} 请回答` }],
  });

  const warms = await Promise.all(
    Array.from({ length: warmCount }, (_, i) => rawRequest(port, "POST", "/v1/chat/completions", chatNsBody(`TAG_WARM${i}`), 30000)),
  );
  for (const warm of warms) {
    if (warm.status !== 200) throw new Error(`${label} warmup failed: ${warm.status} ${warm.text}`);
  }

  const chatStreams = [];
  for (let i = 0; i < 3; i++) {
    const r = await rawRequest(port, "POST", "/v1/chat/completions", chatBody(`TAG_CS${i}`));
    chatStreams.push(analyzeStream(r, "chat"));
  }

  const nsRuns = [];
  for (let i = 0; i < 3; i++) {
    const r = await rawRequest(port, "POST", "/v1/chat/completions", chatNsBody(`TAG_NS${i}`));
    const j = JSON.parse(r.text);
    nsRuns.push({ totalMs: r.totalMs, ok: j.choices?.[0]?.message?.content === expectedAnswer(`TAG_NS${i}`) });
  }

  const respStreams = [];
  for (let i = 0; i < 2; i++) {
    const r = await rawRequest(port, "POST", "/v1/responses", { model: "doubao-web", input: `TAG_RS${i} 请回答`, stream: true });
    respStreams.push({ ...analyzeStream(r, "responses"), status: r.status });
  }

  mockStats.maxInflight = 0;
  const c0 = Date.now();
  const conc = await Promise.all(
    [0, 1, 2, 3].map(i =>
      rawRequest(port, "POST", "/v1/chat/completions", chatNsBody(`TAG_PAR${i}`)).then(r => ({ status: r.status, j: JSON.parse(r.text) })),
    ),
  );
  const concWallMs = Date.now() - c0;
  const concMaxInflight = mockStats.maxInflight;
  const concOk = conc.every((r, i) => r.status === 200 && r.j.choices?.[0]?.message?.content === expectedAnswer(`TAG_PAR${i}`));

  const med = arr => [...arr].sort((a, b) => a - b)[Math.floor(arr.length / 2)];
  const avg = arr => +(arr.reduce((a, b) => a + b, 0) / arr.length).toFixed(1);
  const summary = {
    label,
    modelsAvgMs,
    chatStream: {
      ttftMedianMs: med(chatStreams.map(x => x.ttftMs)),
      totalMedianMs: med(chatStreams.map(x => x.totalMs)),
      spanMedianMs: med(chatStreams.map(x => x.spanMs)),
      contentDeltas: avg(chatStreams.map(x => x.contentEvents)),
      exactTextMatch: chatStreams[2].answer === expectedAnswer("TAG_CS2"),
    },
    nonStream: {
      avgMs: avg(nsRuns.map(x => x.totalMs)),
      exactTextMatch: nsRuns.every(x => x.ok),
    },
    responsesStream: {
      status: respStreams[0].status,
      ttftMedianMs: med(respStreams.map(x => x.ttftMs)),
      totalMedianMs: med(respStreams.map(x => x.totalMs)),
      contentDeltas: avg(respStreams.map(x => x.contentEvents)),
    },
    concurrency4: {
      wallMs: concWallMs,
      browserMaxInflight: concMaxInflight,
      allExactMatch: concOk,
    },
  };
  console.log(JSON.stringify(summary, null, 2));
  return summary;
}

function runProcess(cmd, args, env) {
  const child = spawn(cmd, args, { env, stdio: ["ignore", "pipe", "pipe"] });
  child.stdout.on("data", d => process.stdout.write(`[child ${path.basename(cmd)}] ${d}`));
  child.stderr.on("data", d => process.stdout.write(`[child-err ${path.basename(cmd)}] ${d}`));
  return child;
}

async function stopChild(child) {
  if (!child || child.exitCode !== null) return;
  if (process.platform === "win32") {
    try { execFileSync("taskkill", ["/PID", String(child.pid), "/T", "/F"], { stdio: "ignore" }); } catch {}
  } else {
    try { process.kill(-child.pid, "SIGKILL"); } catch {}
    try { child.kill("SIGKILL"); } catch {}
  }
  await Promise.race([new Promise(r => child.once("exit", r)), sleep(2000)]);
}

async function main() {
  const chromeBin = findChrome();
  if (!chromeBin) throw new Error("Chrome not found; set CHROME_BIN");
  const originalCjs = process.env.ORIGINAL_CJS || path.resolve(__dirname, "../../doubao-gateway/gateway.cjs");
  const rustBin = process.env.RUST_BIN || path.resolve(__dirname, process.platform === "win32" ? "../target/release/doubao-gateway-rs.exe" : "../target/release/doubao-gateway-rs");
  const nodeModulesForPw = process.env.NODE_PATH || "";
  const hasOriginal = fs.existsSync(originalCjs) && Boolean(nodeModulesForPw);
  if (!fs.existsSync(rustBin)) throw new Error(`Rust binary missing: ${rustBin}; run cargo build --release first`);

  const mock = await startMock();
  const mockPort = mock.address().port;
  const startUrl = `http://doubao.com:${mockPort}/`;

  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), "doubao-bench-profile-"));
  const chrome = spawn(chromeBin, [
    "--headless=new",
    "--remote-debugging-port=0",
    `--user-data-dir=${profileDir}`,
    "--no-first-run",
    "--no-default-browser-check",
    "--disable-gpu",
    "--disable-dev-shm-usage",
    "--disable-background-timer-throttling",
    "--disable-backgrounding-occluded-windows",
    "--disable-renderer-backgrounding",
    "--disable-features=CalculateNativeWinOcclusion",
    "--no-sandbox",
    "--no-proxy-server",
    "--disable-features=HttpsUpgrades",
    "--host-resolver-rules=MAP doubao.com 127.0.0.1",
    "about:blank",
  ], { stdio: "ignore" });

  let originalChild = null;
  let rustChild = null;
  try {
    let cdpPort = null;
    for (let i = 0; i < 100; i++) {
      const f = path.join(profileDir, "DevToolsActivePort");
      if (fs.existsSync(f)) {
        const line = fs.readFileSync(f, "utf8").split(/\r?\n/)[0];
        if (line && Number(line)) { cdpPort = Number(line); break; }
      }
      await sleep(100);
    }
    if (!cdpPort) throw new Error("DevToolsActivePort not found");
    const cdpUrl = `http://127.0.0.1:${cdpPort}`;

    await fetch(`${cdpUrl}/json/new?${encodeURIComponent(startUrl)}`, { method: "PUT" }).then(r => r.json());
    await sleep(1200);

    const results = {};

    if (hasOriginal) {
      const pNode = await freePort();
      originalChild = runProcess(process.execPath, [originalCjs], {
        ...process.env,
        NODE_PATH: nodeModulesForPw,
        DOUBAO_GATEWAY_HOST: "127.0.0.1",
        DOUBAO_GATEWAY_PORT: String(pNode),
        DOUBAO_CDP_URL: cdpUrl,
        DOUBAO_MODEL_ID: "doubao-web",
        DOUBAO_REQUEST_TIMEOUT_MS: "60000",
      });
      await waitHttp(pNode, "/health");
      results.original = await measureSuite("Original Node gateway.cjs (unmodified)", pNode);
      results.original.rssIdleMb = getRssMb(originalChild.pid);
      await stopChild(originalChild);
      originalChild = null;
      await sleep(800);
    }

    const pRust = await freePort();
    const tRustBoot = Date.now();
    rustChild = runProcess(rustBin, [], {
      ...process.env,
      RUST_LOG: "info",
      DOUBAO_GATEWAY_HOST: "127.0.0.1",
      DOUBAO_GATEWAY_PORT: String(pRust),
      DOUBAO_CDP_URL: cdpUrl,
      DOUBAO_START_URL: startUrl,
      DOUBAO_MODEL_ID: "doubao-web",
      DOUBAO_MAX_CONCURRENCY: "2",
      DOUBAO_MIN_SUBMIT_INTERVAL_MS: "0",
    });
    await waitHttp(pRust, "/health");
    results.rustBootMs = Date.now() - tRustBoot;
    results.rust = await measureSuite("Rust doubao-gateway-rs (release binary, max_concurrency=2)", pRust, 2);
    results.rust.rssIdleMb = getRssMb(rustChild.pid);

    const outPath = path.resolve(__dirname, "../benchmark-results.json");
    fs.writeFileSync(outPath, JSON.stringify(results, null, 2));
    console.log(`\nSaved benchmark summary to ${outPath}`);
    console.log("\n=== COMPARISON ===");
    console.table({
      "Node original": results.original ? {
        "RSS MB": results.original.rssIdleMb,
        "/v1/models ms": results.original.modelsAvgMs,
        "Chat TTFT ms": results.original.chatStream.ttftMedianMs,
        "Chat content deltas": results.original.chatStream.contentDeltas,
        "Chat total ms": results.original.chatStream.totalMedianMs,
        "Non-stream ms": results.original.nonStream.avgMs,
        "Responses TTFT ms": results.original.responsesStream.ttftMedianMs,
        "Responses deltas": results.original.responsesStream.contentDeltas,
        "4-conc wall ms": results.original.concurrency4.wallMs,
        "Browser inflight": results.original.concurrency4.browserMaxInflight,
        "Exact text OK": results.original.nonStream.exactTextMatch && results.original.chatStream.exactTextMatch,
      } : {},
      "Rust (conc=2)": {
        "RSS MB": results.rust.rssIdleMb,
        "/v1/models ms": results.rust.modelsAvgMs,
        "Chat TTFT ms": results.rust.chatStream.ttftMedianMs,
        "Chat content deltas": results.rust.chatStream.contentDeltas,
        "Chat total ms": results.rust.chatStream.totalMedianMs,
        "Non-stream ms": results.rust.nonStream.avgMs,
        "Responses TTFT ms": results.rust.responsesStream.ttftMedianMs,
        "Responses deltas": results.rust.responsesStream.contentDeltas,
        "4-conc wall ms": results.rust.concurrency4.wallMs,
        "Browser inflight": results.rust.concurrency4.browserMaxInflight,
        "Exact text OK": results.rust.nonStream.exactTextMatch && results.rust.chatStream.exactTextMatch,
      },
    });
  } finally {
    await stopChild(rustChild);
    await stopChild(originalChild);
    if (process.platform === "win32") {
      try { execFileSync("taskkill", ["/PID", String(chrome.pid), "/T", "/F"], { stdio: "ignore" }); } catch {}
    } else {
      try { chrome.kill("SIGKILL"); } catch {}
    }
    await new Promise(r => mock.close(r));
    keepAliveAgent.destroy();
    try { mock.closeAllConnections(); } catch {}
    try { fs.rmSync(profileDir, { recursive: true, force: true }); } catch {}
  }
}

main().catch(e => {
  console.error(e);
  process.exit(1);
});
