const http = require("node:http");
const crypto = require("node:crypto");
const { chromium } = require("playwright-core");

const HOST = process.env.DOUBAO_GATEWAY_HOST || "0.0.0.0";
const PORT = Number(process.env.DOUBAO_GATEWAY_PORT || 8787);
const CDP_URL = process.env.DOUBAO_CDP_URL || "http://127.0.0.1:9222";
const MODEL_ID = process.env.DOUBAO_MODEL_ID || "doubao-web";
const REQUEST_TIMEOUT_MS = Number(process.env.DOUBAO_REQUEST_TIMEOUT_MS || 180_000);
const MAX_BODY_BYTES = Number(process.env.DOUBAO_MAX_BODY_BYTES || 2_000_000);

let browser = null;
let page = null;
let connectPromise = null;
let queue = Promise.resolve();

function json(res, status, body) {
  if (res.headersSent) return;
  const text = JSON.stringify(body);
  res.writeHead(status, {
    "content-type": "application/json; charset=utf-8",
    "content-length": Buffer.byteLength(text),
  });
  res.end(text);
}

function errorBody(message, type = "invalid_request_error") {
  return { error: { message, type } };
}

function readBody(req) {
  return new Promise((resolve, reject) => {
    let text = "";
    let rejected = false;
    req.on("data", chunk => {
      if (rejected) return;
      text += chunk;
      if (Buffer.byteLength(text) > MAX_BODY_BYTES) {
        rejected = true;
        reject(new Error("request body too large"));
        req.destroy();
      }
    });
    req.on("end", () => {
      if (rejected) return;
      try {
        resolve(JSON.parse(text || "{}"));
      } catch {
        reject(new Error("invalid JSON"));
      }
    });
    req.on("error", reject);
  });
}

function cp1252ToBytes(text) {
  const table = {
    "€": 0x80, "‚": 0x82, "ƒ": 0x83, "„": 0x84, "…": 0x85, "†": 0x86,
    "‡": 0x87, "ˆ": 0x88, "‰": 0x89, "Š": 0x8a, "‹": 0x8b, "Œ": 0x8c,
    "Ž": 0x8e, "‘": 0x91, "’": 0x92, "“": 0x93, "”": 0x94, "•": 0x95,
    "–": 0x96, "—": 0x97, "˜": 0x98, "™": 0x99, "š": 0x9a, "›": 0x9b,
    "œ": 0x9c, "ž": 0x9e, "Ÿ": 0x9f,
  };
  return Buffer.from([...text].map(char => {
    const code = table[char] ?? char.codePointAt(0);
    return code <= 255 ? code : 0x3f;
  }));
}

function repairText(value) {
  const repaired = cp1252ToBytes(value).toString("utf8");
  return repaired.includes("\ufffd") ? value : repaired;
}

function parseSse(body) {
  const answer = [];
  let assistantId;
  let answerBlockId;
  let hasReplyEnd = false;

  for (const frame of body.replace(/\r\n/g, "\n").split("\n\n")) {
    let event = "message";
    const data = [];
    for (const line of frame.split("\n")) {
      if (line.startsWith("event:")) event = line.slice(6).trim();
      if (line.startsWith("data:")) data.push(line.slice(5).trimStart());
    }
    if (!data.length) continue;

    let payload;
    try {
      payload = JSON.parse(data.join("\n"));
    } catch {
      continue;
    }

    if (event === "STREAM_MSG_NOTIFY") {
      if (payload.meta?.user_type !== 2) continue;
      assistantId = payload.meta.message_id;
      for (const block of payload.content?.content_block || []) {
        if (block.parent_id) continue;
        const value = block.content?.text_block?.text;
        if (value) {
          answerBlockId = block.block_id || answerBlockId;
          answer.push(repairText(value));
        }
      }
    } else if (event === "STREAM_CHUNK" && payload.message_id === assistantId) {
      for (const op of payload.patch_op || []) {
        for (const block of op.patch_value?.content_block || []) {
          const value = block.content?.text_block?.text;
          if (value && !block.parent_id) {
            answerBlockId = block.block_id || answerBlockId;
            answer.push(repairText(value));
          }
        }
      }
    } else if (event === "CHUNK_DELTA" && payload.text && answerBlockId) {
      answer.push(repairText(payload.text));
    } else if (event === "SSE_REPLY_END" && payload.end_type === 3) {
      hasReplyEnd = true;
    }
  }

  if (!hasReplyEnd) throw new Error("Doubao stream ended without end_type=3");
  const text = answer.join("");
  if (!text) throw new Error("Doubao returned no visible text");
  return text;
}

function isDoubaoPage(candidate) {
  try {
    const hostname = new URL(candidate.url()).hostname;
    return hostname === "doubao.com" || hostname.endsWith(".doubao.com");
  } catch {
    return false;
  }
}

async function findDoubaoPage() {
  if (!browser) return null;
  for (const context of browser.contexts()) {
    for (const candidate of context.pages()) {
      if (isDoubaoPage(candidate) && !candidate.isClosed()) return candidate;
    }
  }
  return null;
}

async function connectBrowser() {
  if (browser && browser.isConnected()) {
    page = await findDoubaoPage();
    return page;
  }

  if (!connectPromise) {
    connectPromise = chromium.connectOverCDP(CDP_URL, { timeout: 15_000 })
      .then(async connected => {
        browser = connected;
        page = await findDoubaoPage();
        browser.on("disconnected", () => {
          browser = null;
          page = null;
        });
        return page;
      })
      .finally(() => {
        connectPromise = null;
      });
  }

  return connectPromise;
}

async function getPage() {
  const current = await connectBrowser().catch(() => null);
  if (current) return current;
  return findDoubaoPage();
}

function lastUserText(messages) {
  const message = [...(messages || [])].reverse().find(item => item?.role === "user");
  if (!message) throw new Error("messages must include a user message");
  if (typeof message.content === "string") return message.content;
  if (Array.isArray(message.content)) {
    return message.content
      .filter(item => item?.type === "text")
      .map(item => item.text || "")
      .join("\n");
  }
  throw new Error("unsupported user content");
}

function requestText(request) {
  if (request.previous_response_id) throw new Error("previous_response_id is not supported; send full input history");
  const textOf = content => {
    if (typeof content === "string") return content;
    if (!Array.isArray(content)) throw new Error("unsupported message content");
    return content.map(part => {
      if (!["text", "input_text", "output_text"].includes(part?.type))
        throw new Error("only text content is supported");
      return part.text || "";
    }).join("\n");
  };
  const messages = Array.isArray(request.messages) ? request.messages
    : typeof request.input === "string" ? [{ role: "user", content: request.input }]
    : request.input;
  if (!Array.isArray(messages) || !messages.some(m => m?.role === "user"))
    throw new Error("messages or input must include a user message");
  const parts = [];
  if (request.instructions) parts.push({ role: "system", content: textOf(request.instructions) });
  for (const message of messages) {
    if (!["system", "developer", "user", "assistant"].includes(message?.role))
      throw new Error("unsupported message role or input item");
    parts.push({ role: message.role, content: textOf(message.content) });
  }
  return "以下是本次请求的完整指令和对话。遵循 system/developer 中的指令，结合历史，仅回答最后的用户消息；不要复述封装内容。\n"
    + JSON.stringify(parts);
}

function responsesResult(model, text) {
  return {
    id: `resp_${crypto.randomUUID()}`, object: "response",
    created_at: Math.floor(Date.now() / 1000), status: "completed",
    model, error: null, incomplete_details: null,
    output: [{
      id: `msg_${crypto.randomUUID()}`, type: "message", role: "assistant",
      status: "completed", content: [{ type: "output_text", text, annotations: [] }],
    }],
    usage: { input_tokens: 0, output_tokens: 0, total_tokens: 0 },
  };
}

function streamResponses(res, response) {
  res.writeHead(200, { "content-type": "text/event-stream; charset=utf-8", "cache-control": "no-cache" });
  let sequence = 0;
  const emit = (type, data) => res.write(`event: ${type}\ndata: ${JSON.stringify({ type, sequence_number: sequence++, ...data })}\n\n`);
  const item = response.output[0], part = item.content[0];
  const pending = { ...response, status: "in_progress", output: [], usage: null };
  emit("response.created", { response: pending });
  emit("response.in_progress", { response: pending });
  emit("response.output_item.added", { output_index: 0, item: { ...item, status: "in_progress", content: [] } });
  const indices = { item_id: item.id, output_index: 0, content_index: 0 };
  emit("response.content_part.added", { ...indices, part: { ...part, text: "" } });
  emit("response.output_text.delta", { ...indices, delta: part.text });
  emit("response.output_text.done", { ...indices, text: part.text });
  emit("response.content_part.done", { ...indices, part });
  emit("response.output_item.done", { output_index: 0, item });
  emit("response.completed", { response });
  res.end();
}

async function waitForResponse(pageForRequest) {
  const cdp = await pageForRequest.context().newCDPSession(pageForRequest);
  await cdp.send("Network.enable");

  let requestId = null;
  let settled = false;
  let timer;

  const responsePromise = new Promise((resolve, reject) => {
    const cleanup = () => {
      clearTimeout(timer);
      cdp.off("Network.responseReceived", onResponse);
      cdp.off("Network.loadingFinished", onFinished);
      cdp.off("Network.loadingFailed", onFailed);
      cdp.detach().catch(() => {});
    };
    const fail = error => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(error);
    };
    const succeed = value => {
      if (settled) return;
      settled = true;
      cleanup();
      resolve(value);
    };
    const onResponse = event => {
      try {
        const url = new URL(event.response.url);
        if (url.hostname.endsWith("doubao.com") && url.pathname.endsWith("/chat/completion")) {
          requestId = event.requestId;
        }
      } catch {
        // Ignore malformed response URLs.
      }
    };
    const onFinished = async event => {
      if (!requestId || event.requestId !== requestId) return;
      try {
        const body = await cdp.send("Network.getResponseBody", { requestId });
        const text = body.base64Encoded
          ? Buffer.from(body.body, "base64").toString("utf8")
          : body.body;
        succeed(parseSse(text));
      } catch (error) {
        fail(error);
      }
    };
    const onFailed = event => {
      if (requestId && event.requestId === requestId) {
        fail(new Error(`Doubao network request failed: ${event.errorText || "unknown error"}`));
      }
    };

    timer = setTimeout(() => fail(new Error("Doubao response timeout")), REQUEST_TIMEOUT_MS);
    cdp.on("Network.responseReceived", onResponse);
    cdp.on("Network.loadingFinished", onFinished);
    cdp.on("Network.loadingFailed", onFailed);
  });

  return { cdp, responsePromise };
}

async function ask(text) {
  const activePage = await getPage();
  if (!activePage) throw new Error("no Doubao tab connected; complete the one-time login first");
  page = activePage;
  await page.bringToFront();

  const field = page.getByRole("textbox").first();
  await field.waitFor({ state: "visible", timeout: 15_000 });
  const existing = await field.inputValue().catch(() => "");
  if (existing.trim()) throw new Error("Doubao input has an existing draft");

  const { cdp, responsePromise } = await waitForResponse(page);
  try {
    await field.fill(text);
    await field.press("Enter");
    return await responsePromise;
  } finally {
    await cdp.detach().catch(() => {});
  }
}

function completionResponse(model, text) {
  return {
    id: `chatcmpl-doubao-${crypto.randomUUID()}`,
    object: "chat.completion",
    created: Math.floor(Date.now() / 1000),
    model,
    choices: [{
      index: 0,
      message: { role: "assistant", content: text },
      finish_reason: "stop",
    }],
    usage: { prompt_tokens: 0, completion_tokens: 0, total_tokens: 0 },
  };
}

function streamResponse(res, response) {
  res.writeHead(200, {
    "content-type": "text/event-stream; charset=utf-8",
    "cache-control": "no-cache",
    connection: "keep-alive",
  });
  const choice = response.choices[0];
  res.write(`data: ${JSON.stringify({
    ...response,
    choices: [{
      index: 0,
      delta: { role: "assistant", content: choice.message.content },
      finish_reason: null,
    }],
  })}\n\n`);
  res.write(`data: ${JSON.stringify({
    ...response,
    choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
  })}\n\n`);
  res.end("data: [DONE]\n\n");
}

async function health() {
  const activePage = await getPage();
  return {
    ok: true,
    connected: Boolean(activePage),
    logged_in_tab: Boolean(activePage),
    model: MODEL_ID,
  };
}

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url, `http://${req.headers.host || "localhost"}`);

  if (req.method === "GET" && url.pathname === "/health") {
    return json(res, 200, await health());
  }

  if (req.method === "GET" && url.pathname === "/v1/models") {
    return json(res, 200, {
      object: "list",
      data: [{ id: MODEL_ID, object: "model", owned_by: "doubao" }],
    });
  }

  const isResponses = url.pathname === "/v1/responses";
  if (req.method !== "POST" || (!isResponses && url.pathname !== "/v1/chat/completions")) {
    return json(res, 404, errorBody("not found"));
  }

  try {
    const request = await readBody(req);
    const model = request.model || MODEL_ID;
    if (model !== MODEL_ID) {
      return json(res, 400, errorBody(`model must be ${MODEL_ID}`));
    }
    const text = requestText(request);

    const run = async () => {
      const answer = await ask(text);
      const response = isResponses ? responsesResult(model, answer) : completionResponse(model, answer);
      if (request.stream) (isResponses ? streamResponses : streamResponse)(res, response);
      else json(res, 200, response);
    };

    const current = queue.then(run, run);
    queue = current.catch(() => {});
    await current;
  } catch (error) {
    const status = error.message.includes("Doubao") || error.message.includes("no Doubao")
      ? 502
      : 400;
    json(res, status, errorBody(error.message, status === 502 ? "upstream_error" : "invalid_request_error"));
  }
});

server.listen(PORT, HOST, () => {
  console.log(`Doubao gateway listening on http://${HOST}:${PORT}`);
  console.log(`CDP endpoint: ${CDP_URL}`);
});
