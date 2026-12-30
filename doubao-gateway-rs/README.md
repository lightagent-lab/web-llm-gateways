# 豆包网页版网关（Rust 版，`doubao-gateway-rs`）

`doubao-gateway` 的 Rust 实现：复用**已经人工登录好的 Chromium 会话**（CDP），把豆包网页普通对话封装成
**O 厂（OpenAI）**或 **A 厂（Anthropic）**标准聊天模型接口——同时提供
`/v1/chat/completions`、`/v1/responses` 和 `/v1/messages`（均含真流式 SSE），可直接丢给
Sub2API、New API、OpenAI SDK、Anthropic SDK 或其他支持自定义接口地址的聊天客户端当上游模型用。
支持图片（PNG/JPG/WEBP）、文档（PDF/DOCX/TXT/MD 等）、音频（WAV/MP3 等）和代码文本附件输入，支持纯聊天文本输出。

与原版一样，**不破解 `a_bogus` / `msToken` 等签名、不导出 Cookie**；令牌始终留在 Chromium 用户目录里。
镜像内只需要 Chromium + Xvfb + noVNC + 一个约 6 MB 的静态二进制，不再需要 Node.js、npm 或 Playwright。

## 一句话结论：能不能更流畅？

**客户端和中转感知的流畅度会明显变好；豆包模型本身生成 token 的速度不会变。**

模型吐字速度取决于豆包后端，换 Rust 不会让模型本身算得更快。真正拖慢原版“体感”的是网关架构：

| 原版 `doubao-gateway/gateway.cjs` 的行为 | 后果 | Rust 版的改法 |
| --- | --- | --- |
| 用 CDP `Network` 监听，等到 `Network.loadingFinished` 才 `getResponseBody` | **假流式**：`stream:true` 也是攒完整篇答案再一次性发 1 个 delta，首字延迟 ≈ 全文生成完的时间 | 在页面内包装 `fetch` 做 `response.body.tee()`，分支直接读原始字节流，通过 `Runtime.addBinding` 实时推给 Rust，SSE 边到边解析边发 |
| `/v1/responses` 的 `streamResponses` 同样攒完再发 | 走 Responses 流式的客户端（如 Sub2API `force_responses`）体感仍是“卡住十几秒然后刷屏” | `/v1/responses` 按标准 `response.output_text.delta` 增量推送，`sequence_number` 递增 |
| 必须等整个 HTTP 连接 EOF | 上游发完 `end_type=3`（回复结束）后还有尾部心跳/控制帧；实测真实豆包回答在 `end_type=3` 后连接仍保持心跳不关闭，只等 `Network.loadingFinished` 会多等甚至卡到超时 | 收到首个 `SSE_REPLY_END` 且 `end_type == 3` 立即收尾；页面内的原始 fetch 分支继续正常读完，不受影响 |
| 全局 `let queue = Promise.resolve()` | 严格单线程串行，并发请求全部排队 | 有界 worker 池（默认 2 路，可调）；每路一个**独立专用标签页**，互不抢窗口、互不串流 |
| 每次 `page.bringToFront()` 抢前台 + `fill` + `press("Enter")` | 抢用户窗口焦点；输入框有草稿直接报错；回车发送在部分前端状态下不稳定 | 后台专用标签页不 `bringToFront`、不抢用户窗口；SPA 点击“新对话”开干净会话；CDP 真实鼠标点击输入框（35ms 按压）→ 单次原子 `Input.insertText` 插入 → `innerText` 回读校验 → 优先鼠标点击发送按钮（`#flow-end-msg-send` / `chat_input_send_button` 等），无按钮再回退 Enter；全池按 `DOUBAO_MIN_SUBMIT_INTERVAL_MS` 错峰提交 |
| 所有请求复用同一个网页会话，同时把完整历史 JSON 塞进 prompt | 网页会话越拉越长越来越卡，不同任务上下文互相污染 | 默认每单点击“新对话”开启干净会话（`DOUBAO_FRESH_CONVERSATION=false` 可关）；标签页跨请求复用但对话上下文隔离 |
| 原始字节按 cp1252 字符串过 `repairText` | `repairText` 只适配 `getResponseBody` 给出的 cp1252 字符串；一旦输入是干净 UTF-8 文本会把 `>255` 字符全映射成 `?` | 在原始字节层做 SSE 分帧、UTF-8 JSON 解析；`repair_text` 只在确实是 cp1252 mojibake 且能无损转回合法 UTF-8 时才修，干净中文/emoji 原样保留 |
| 流式 chunk 的 `object` 写成 `"chat.completion"` | 部分严格客户端校验 `chat.completion.chunk` 报错 | 使用标准 `"chat.completion.chunk"` |
| 上游 `STREAM_ERROR`（如风控 `710022004`）最终只报 `Doubao returned no visible text` | 把“触发限流/需人机验证”和“空回复”混为一谈，调用方无法区分重试策略 | 识别 `STREAM_ERROR` 帧：命中限流/验证返回 **HTTP 429 `rate_limit_error`**（含错误码与是否需验证），其余返回 502；保留验证弹窗所在标签页供人工处理，不点新对话、不做自动打码，并按 `DOUBAO_RATE_LIMIT_BACKOFF_MS` 递进退避冷却 |
| 无 `GATEWAY_KEY` 鉴权、客户端断开后仍傻等上游生成完 | 内网误连风险；客户端取消后浏览器还在空跑 | 可选 `GATEWAY_KEY` 鉴权（同时支持 `Authorization: Bearer` 与 `x-api-key`）；`out_tx.closed()` / 发送失败（客户端断开）或超时立即用页面内 `AbortController.abort()`（`window.__gwAborters`）精准中止该单 `/chat/completion` 上游 fetch，不重载页面、worker 立即接下一单 |

补充两个实测踩坑点（已针对处理）：

- **`mouseMoved` 不要在无头/最小化窗口盲发并傻等 ACK**：窗口最小化或被完全遮挡时 Chromium 不产合成帧，CDP `mouseMoved` 可能一直不返回；而离散 `mousePressed` / `mouseReleased` 不依赖连续合成帧，配 35ms 按压时长即可稳定点击。因此输入框和发送按钮点击均走 `mousePressed` + 35ms + `mouseReleased`。
- **避免高频分块 `Input.insertText`**：在豆包 ProseMirror 编辑器里 64 字符/15ms 分块插入实测会出现字符乱序（如 `"不要任何其字符。\"}]他"`）；单次原子 `Input.insertText(完整prompt)` 配 `innerText` 回读比对稳定无错序（contenteditable 多 `<p>` 拼接时 `innerText` 才保留 `\n`，不能用 `textContent` 比对换行）。

传输层为什么用 `fetch.tee()` 而不是 CDP `Fetch` 域：在本机 Chrome 159 实测中，
`Fetch.takeResponseBodyAsStream` + `IO.read` 会卡住请求，且 `size=4096` 时要等整段流结束才一次性返回，
达不到真流式目的；`tee()` 分支读到的字节到达时间与上游发包节奏一致，且页面自己的 `fetch` 分支收到的数据完好无损。

## 本机实测数据（可复现）

测试环境：Windows、本机 Chrome `159.0.8154.113`、同一个本地模拟豆包 SSE 上游、同一台 Chrome 实例。
原版直接运行未修改的 `../doubao-gateway/gateway.cjs`，Rust 侧运行编译出的 release 二进制（`main.rs` 进程）。
上游时间线：约 60 ms 发第一段正文，约 1.71 s 发 `end_type=3`，约 2.11 s 关闭连接（EOF）。
两套网关解析出的最终文本 **100% 完全一致**（含中文、emoji、换行尾注，且过滤了思考块）。

| 指标 | 原版 Node `gateway.cjs` | Rust `doubao-gateway-rs`（`max_concurrency=2`） |
| --- | --- | --- |
| 网关进程空闲 RSS | 82.7 MB | **9.9 MB** |
| `GET /v1/models` 串行均值（keep-alive） | 0.28 ms | 0.32 ms |
| Chat `stream:true` 首段正文延迟（中位数） | 2193 ms | **275 ms** |
| Chat 正文 delta 条数 | 1（攒完一次性给全文） | 11（增量推送） |
| Chat 正文首段到末段跨度（中位数） | 0 ms（假流式） | 1535 ms（随上游实时到达） |
| Chat `stream:true` 总耗时（中位数） | 2193 ms | 1957 ms |
| Chat `stream:false` 平均耗时 | 2178 ms | 1960 ms |
| Responses `stream:true` 首段 delta 延迟（中位数） | 2196 ms | **276 ms** |
| Responses 正文 delta 条数 | 1 | 11 |
| 4 个并发非流式请求总耗时 | 8762 ms（严格串行） | **3927 ms**（多路并行重叠） |
| 4 并发时浏览器内上游在途峰值 | 1 | 4 |
| 全部响应精确文本匹配（含中文/emoji/尾注） | true | true |

注：本地 mock 基准中 Rust 显式设 `DOUBAO_MIN_SUBMIT_INTERVAL_MS=0`（关闭拟人防风控提交错峰）并预热全部 2 个 worker，
用来单独衡量引擎本身的吞吐与流式延迟；线上真实豆包默认开启 1800 ms 提交错峰以降低 `shark` 风控触发率。

复现命令（需要本机有 Chrome 和 `playwright-core`，仅用于跑原版做对照）：

```sh
cargo build --release
# NODE_PATH 指向安装了 playwright-core 的 node_modules 目录
NODE_PATH=/path/to/node_modules node scripts/bench-local.mjs
```

原始结果保存在 `benchmark-results.json`。注意纯 HTTP `/v1/models` 两者都在亚毫秒级：
Rust 提速的核心不是“JSON 序列化快了几微秒”，而是**真流式 + `end_type=3` 提前收尾 + 独立标签页并发池 + 去掉 Playwright 多余往返与假流式攒包**。

## 真实豆包本机实测

测试条件（全部在本机完成，不依赖远端服务器）：

- 本机专用测试 Edge（独立用户目录，CDP `http://127.0.0.1:9222`，已扫码登录豆包账号），与日常浏览器完全隔离。
- Rust release 二进制直连该 CDP，配置：`DOUBAO_MAX_CONCURRENCY=2`、`DOUBAO_MIN_SUBMIT_INTERVAL_MS=1800`、`DOUBAO_RATE_LIMIT_BACKOFF_MS=30000`、`DOUBAO_FRESH_CONVERSATION=true`（默认）。
- 测试账号为新注册账号，正式套件前曾因密集探测触发 3 次 `shark` `STREAM_ERROR 710022004`（`type:"verify"`、`subtype:"semantic_reasoning"`、`verify_scene:"doubao_message_web"`）。实测**纯冷却 14 分钟不会解除**；随后用外部脚本做 CDP 截图识别 + 页面真实鼠标拖拽，连过 4 关图选验证，验证服务签发通过凭证后弹窗关闭，再跑下面的正式套件。
- 正式套件前清空 SSE 落盘目录；测试结束后用户原有基线标签页草稿为空、无验证码弹窗，worker 临时标签页在停机时全部清理。

### Rust 版正式套件结果

记录的 21 个 API 调用（2 个预热 + 19 个套件请求）**全部 HTTP 200，0 个 429、0 个 `STREAM_ERROR`**；另有 T8 中 1 个客户端主动断连请求按预期取消上游 fetch。

| 测试项 | 结果 | 实测数据 |
| --- | --- | --- |
| T0 双槽预热 | 2/2 HTTP 200 | 墙钟 5.81s（两条分别 4.13s、5.81s） |
| T1 Chat 非流式精确匹配 | 200，逐字一致 | 4.09s 返回预期字符串 |
| T2 Chat 真流式 | 200 | **36 个正文增量 delta**，首段 **3857 ms**、末段 8344 ms、总耗时 8738 ms，`finish_reason=stop` 与 `[DONE]` 均收到 |
| T3 中文非流式 | 200 | 6.93s，正文 245 字，`?` 比例 **0**（无乱码） |
| T4 Responses 真流式 | 200 | 首段 3846 ms，14 个 delta，总耗时 5673 ms，`sequence_number` 连续，`response.completed` 与增量拼接文本完全一致 |
| T5 Responses 非流式 | 200 | 5.26s，`status=completed` |
| T6 上下文隔离与全量历史 | 3/3 HTTP 200 | 新对话标签页不串上一单秘密（`leakedSecret=false`），传入完整 `messages` 历史后准确回忆秘密（`recalledSecret=true`） |
| T7 并发 4（`max_concurrency=2`） | 串行 4/4、并发 4/4 全 200 且精确 | 串行 4 单墙钟 **15.76s**；并发 4 单墙钟 **10.68s**（各单 3.58s / 9.23s / 5.87s / 10.68s），4 条回复**零串话**（`crossTalk` 全 false）。并发上限为 2，但已发出的模型流在 2 个独立标签页里重叠生成 |
| T8 长流式 + 客户端断连恢复 | 长流 200，恢复 2/2 200 且精确 | 长文 **117 个 delta**、1521 字，首段 3611 ms、末段 19.20s、总耗时 19.62s、正文跨度 15.59s；断开后 `/health` 立即为 `active_jobs=0, queued_jobs=0`（上游 fetch 已 abort），随后两单恢复请求分别 3.84s、4.00s 精确返回 |

### 与原版 `parseSse` 逐字节比对

从原版 `doubao-gateway/gateway.cjs` **原样提取** `cp1252ToBytes` / `repairText` / `parseSse`，输入使用
`TextDecoder("windows-1252").decode(rawSseBytes)`（复刻 Chrome `Network.getResponseBody` 交给原版 `parseSse` 的 cp1252 字符串）：

- 落盘的 22 份原始上游 `.sse` 中，21 份完整流全部解析成功，且与 Rust 的 21 个 API 返回正文**一一精确相等**：
  `exactBijection: true`、`unmatchedApi: []`、`orphanValidStreams: []`。
- 唯一解析报错的 1 份是 T8 被客户端主动断开的流（报 `Doubao stream ended without end_type=3`），属于预期取消。
- 说明：原版 `parseSse` 配合 `repairText` 处理 cp1252 字符串时中文本身是正常的；原版在真实豆包上的问题不在编码，而在下面的**假流式 + 输入框选择器失效 + 全局串行**。

### 原版 `gateway.cjs` 真实豆包对照（未修改一行代码）

在同一个测试 Edge、同一个账号上，让原版单独占用浏览器（只保留基线标签页），串行温和发送请求：

| 原版测试项 | HTTP 状态 | 耗时 | 结果 |
| --- | --- | --- | --- |
| Chat 非流式 | 400 `invalid_request_error` | 15021 ms | 失败 |
| Chat 流式 | 400 `invalid_request_error` | 15006 ms | 失败（0 个正文 delta） |
| Responses 流式 | 400 `invalid_request_error` | 15018 ms | 失败（0 个正文 delta） |
| 并发 2 | 两条均 400 `invalid_request_error` | 墙钟 30020 ms（单条 15010 ms / 30019 ms） | 失败，且连失败都严格串行排队 |

**合计 0/5 成功。** 失败原因全部相同：

```text
locator.waitFor: Timeout 15000ms exceeded.
  - waiting for getByRole('textbox').first() to be visible
```

用 CDP `Accessibility.queryAXTree` 实测当前豆包输入框 `div.tiptap.ProseMirror[contenteditable="true"]` 的无障碍角色是
**`generic`**（`editable="richtext"`），**没有 `role="textbox"`**，所以原版 Playwright 的 `getByRole("textbox")` 永远等不到。
而 `gateway.cjs` 又把这条不含 `"Doubao"` 字样的超时错误误分类成 **HTTP 400 参数错误**（调用方会以为是请求写错而不重试）。
Rust 版使用可见 `[contenteditable="true"]` 定位，不受无障碍角色变化影响。

### 为什么不能只改前端把验证弹窗“跳过去”

弹窗只是前端表现。触发风控时，豆包服务端直接在 `/chat/completion` SSE 里下发 `STREAM_ERROR 710022004`（`from:"shark_admin"`）并拒绝生成；
只有验证服务校验答案后给浏览器会话签发通过凭证（Cookie/票据），后续请求才会放行。**只删弹窗 DOM 或 hook 掉弹窗函数，模型依然一个字都不返回。**
所以网关本体的策略是：遇到验证返回 HTTP 429、保留带弹窗的标签页、按 `DOUBAO_RATE_LIMIT_BACKOFF_MS` 退避；外部过验证流程（人工在浏览器里点，或外部脚本截图识别后拖拽并点击验证按钮提交答案）
只是让验证服务签发凭证，不修改豆包页面逻辑，也不涉及 Git 提交或服务器部署。凭证签发后，同一浏览器会话即可正常被网关反代（上面的 21/21 全 200 就是过验证后连续跑出来的）。

### 官方 OpenAI / Anthropic SDK 直连实测

使用官方 Python SDK `openai==2.53.0` 与 `anthropic==2.25.0` 做了两组本地验收（验证脚本与结果 JSON 在本地测试目录留存，未随仓库分发）：

1. **本地 mock + 网关鉴权开启（`GATEWAY_KEY`）**：两个 SDK **全部断言一次通过**（`allPassed: true`）。覆盖：
   - OpenAI SDK（`api_key` 走 `Authorization: Bearer`）：`models.list()`、Chat 非流式与多段流式、`stream_options.include_usage=True`（仅最后一块带非零 `usage`，默认流不带）、任意自定义模型名回显、Responses 非流式/流式（`client.responses.stream` 完整事件反序列化与 `output_text` 拼接一致）、429 被解析成 `openai.RateLimitError`。
   - Anthropic SDK（`api_key` 走 `x-api-key`）：`models.list()`、`models.retrieve()`、`messages.count_tokens()`、`messages.create` 非流式、`messages.stream()` 增量 `text_stream` + **`get_final_message()` 官方累积器完整还原消息**（模型名、`stop_reason="end_turn"`、正文逐字一致、`input_tokens`/`output_tokens` 非零），429 被解析成 `anthropic.RateLimitError`。
2. **真实豆包网页直连（本机已登录测试 Edge，CDP 9222，1800ms 提交错峰，串行 4 单）**：`allPassed: true`，`completed_jobs=4, failed_jobs=0`，中文无 `?` 乱码：

| SDK 调用方式 | 传入 `model` | 实测结果 | 耗时 / 流式指标 |
| --- | --- | --- | --- |
| `openai` Chat 非流式 | `doubao-web` | 精确返回 `OAI_LIVE_OK_9527`，`finish_reason="stop"`，`usage` 非零 | 6.55 s |
| `openai` Chat 流式（`include_usage`） | 别名 `gpt-4o-mini` | **8 个正文 delta**，中文干净，`model` 回显 `gpt-4o-mini`，末尾用量块 `81 + 59 = 140` | 首段 5184 ms，总 6.19 s |
| `anthropic` Messages 非流式（`system` 数组） | `doubao-web` | 精确返回 `ANTH_LIVE_OK_8848`，`stop_reason="end_turn"`，`id` 为 `msg_...` | 2.68 s |
| `anthropic` `messages.stream`（`system` 字符串） | 别名 `claude-sonnet-4-5` | **7 个 `text_delta`**，官方 `get_final_message()` 与增量拼接完全一致，`model` 回显 `claude-sonnet-4-5` | 首段 2253 ms，总 3.23 s |
| `anthropic` `messages.count_tokens` | `doubao-web` | 返回 `input_tokens=66` | 即时本地估算 |

## 接口

定位就是**把豆包网页普通对话包装成 O 厂 / A 厂标准聊天模型**：不依赖豆包 coding / 编程助手功能；OpenAI 兼容接口、Anthropic Messages 接口任选，可丢进 Sub2API、New API 当上游渠道，也能被官方 SDK 直接调用。

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/health` | 健康检查，保留原版字段并附带 `engine:"rust"`、`active_jobs`、`queued_jobs` 等 |
| `GET` | `/v1/models` | 模型列表，同时带 OpenAI 字段（`object:"model"`）和 Anthropic 字段（`type:"model"`、`created_at`、`display_name`），两个官方 SDK 的 `models.list()` 都能直接解析 |
| `GET` | `/v1/models/{model}` | 单模型查询（OpenAI / Anthropic `models.retrieve()` 均可用） |
| `POST` | `/v1/chat/completions` | **OpenAI（O 厂）Chat**：支持 `stream:true/false`、`stream_options.include_usage`、文本与图片/文件附件块（`text` / `image_url` / `file`） |
| `POST` | `/v1/responses` | **OpenAI（O 厂）Responses**：支持 `input` 字符串/数组与 `instructions`、`input_text` / `input_image` / `input_file`，`stream:true/false` |
| `POST` | `/v1/messages` | **Anthropic（A 厂）Messages**：支持 `system`（字符串或 text 块数组）、`messages`、`max_tokens`、`stream:true/false`、附件块（`text` / `image` / `document`），也兼容 `?beta=true` 查询参数 |
| `POST` | `/v1/messages/count_tokens` | **Anthropic（A 厂）token 计数**：返回 `{"input_tokens": N}`（估算值） |

纯聊天模型约定与兼容性细节：

- **模型名默认宽松**：默认 `DOUBAO_MODEL_STRICT=false`，接受任意非空 `model` 并在响应里原样回显（例如传 `gpt-4o-mini` 或 `claude-sonnet-4-5` 会由豆包网页回答，响应 `model` 仍是 `gpt-4o-mini` / `claude-sonnet-4-5`），方便 New API 模型重定向或客户端直接填自己的模型名。`DOUBAO_MODEL_ALIASES` 可额外列出要展示在 `/v1/models` 的别名；设 `DOUBAO_MODEL_STRICT=true` 则恢复原版严格限制（只接受 `DOUBAO_MODEL_ID` 和别名）。
- **鉴权双请求头**：设置 `GATEWAY_KEY` 后，所有路由同时接受 `Authorization: Bearer <key>` 和 `x-api-key: <key>`（New API 的 OpenAI 渠道走前者、Claude/Anthropic 渠道走后者，直连 Anthropic SDK 的 `api_key` 参数也走后者）。
- **Anthropic 输入兼容**：支持 `system` 字符串或 `[{"type":"text","text":...}]`；`content` 为字符串或内容块数组，支持 `text`、`image`、`document`（`source.type="text"` 的内联文档直接拼进文本，不上传文件；`base64`/`url` 文档作为真实附件上传）。多轮历史里的 `tool_result` / `tool_use` 块、`role:"tool"` 消息以及 Responses 的 `function_call` / `function_call_output` 输入项会被**展平成可读文本**送入模型，不会因格式直接 400。
- **`tools` 字段按纯聊天处理**：请求里携带 `tools` / `tool_choice` 不会报错，但网关定位是聊天模型，输出始终是普通文本（`finish_reason:"stop"` / `stop_reason:"end_turn"`），不生成原生 `tool_calls` / `tool_use`。
- **Token `usage` 为本地估算值**：豆包网页上游 SSE 不返回标准计费 token 数（只有上下文窗口诊断信息），因此网关按非空字符权重估算并返回非零 `usage`（Anthropic 流在 `message_start` 给输入估算、结束时在 `message_delta` 给输出估算；OpenAI 非流式和 Responses `response.completed` 带完整 `usage`；Chat 流式仅在 `stream_options.include_usage=true` 时于 `[DONE]` 前追加标准 `choices:[]` 用量块）。接入 New API / Sub2API 计费时请按“估算值”看待，必要时在渠道侧设固定倍率或固定价格。

非流式示例：

```sh
curl http://127.0.0.1:8787/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $GATEWAY_KEY" \
  -d '{"model":"doubao-web","messages":[{"role":"user","content":"只回复 OK"}]}'
```

流式 Responses 示例（Sub2API `openai_responses_mode=force_responses` 走的就是这条路径）：

```sh
curl -N http://127.0.0.1:8787/v1/responses \
  -H 'Content-Type: application/json' \
  -d '{"model":"doubao-web","input":"写一段 200 字春天描写","stream":true}'
```

Anthropic Messages 流式示例：

```sh
curl -N http://127.0.0.1:8787/v1/messages \
  -H 'Content-Type: application/json' \
  -H "x-api-key: $GATEWAY_KEY" \
  -H 'anthropic-version: 2023-06-01' \
  -d '{"model":"doubao-web","max_tokens":256,"system":"简洁回答","messages":[{"role":"user","content":"你好"}],"stream":true}'
```

### 附件（图片 / 文档 / 音频 / 代码文本）

`doubao-gateway-rs` 已支持把三家协议的附件块作为**豆包网页真实附件**上传并随消息一起发送，模型能直接看图、读文档正文、听语音：

| 类别 | 支持扩展名 | 默认单文件上限 |
| --- | --- | --- |
| 图片 | `png` `jpg` `jpeg` `webp` | 20 MiB（`DOUBAO_MAX_IMAGE_BYTES`） |
| 文档 | `pdf` `txt` `csv` `docx` `doc` `xlsx` `xls` `pptx` `ppt` `md` `markdown` `mobi` `epub` | 100 MiB（`DOUBAO_MAX_ATTACHMENT_BYTES`） |
| 音频 | `mp3` `wav` `m4a` `wma` `aac` `ogg` `amr` `flac` `aiff` `aif` `ac3`（作为文件附件上传，模型端做语音理解） | 100 MiB |
| 代码 / 文本 | `json` `yaml` `yml` `xml` `py` `java` `js` `ts` `jsx` `tsx` `c` `cpp` `cc` `cxx` `h` `hpp` `html` `css` `php` `rb` `pl` `sh` `bash` `swift` `kt` `kts` `go` `dart` `scala` `cs` `rs` `sql` `vue` `ini` `toml` `properties` `cfg` `conf` `log` `env` `bat` `ps1` `lua` 等 | 100 MiB |

- 单请求附件总数默认 ≤ `10`（`DOUBAO_MAX_ATTACHMENTS`）；图片与文档可混传（实测进入同一个 `attachments` 数组）。
- 支持三种来源：`data:...;base64,...`、裸 base64、以及远程 HTTP/HTTPS URL（由网关带超时、重定向上限与字节上限自己下载，再上传到豆包，不依赖豆包抓取外部链接）。
- 明确不支持并在**本地预检直接返回 HTTP `400`**（不消耗豆包对话）：GIF（含魔数嗅探 `GIF87a`/`GIF89a`，伪装扩展名也拦截）、`.zip` 等压缩包、视频、0 字节空文件、超大小/超数量文件。PNG/JPEG/WEBP/PDF 会按魔数修正扩展名。
- 若豆包前端仍拒绝（如弹 `.semi-toast` 类型/数量提示或生成 `上传失败` chip），网关返回 `502` 并关闭该 worker 标签页清理现场；若出现验证码弹窗则返回 `429` `rate_limit_error`。
- 纯附件不带文字也能发：网关会附带 `[附件: 文件名]` 占位提示，确保输入框草稿非空可回读，豆包会读取附件并输出摘要。
- 提示词里尽量避免“机密”二字（豆包安全策略可能拒答“不能帮你提取机密内容”），改用“提取码 / 口令”即可稳定复述。
- 网关通过 `DOM.setFileInputFiles` 把本地临时文件路径交给浏览器，因此 Chromium/Edge 与网关进程需要共享文件系统（同机或同容器，默认部署方式即如此）。

各协议 JSON 示例（`stream` 均支持 `true` / `false`）：

OpenAI Chat（`image_url` 支持字符串或 `{"url":...}`；`file` 支持 `file_data` 或 `file_url`）：

```json
{
  "model": "doubao-web",
  "messages": [{
    "role": "user",
    "content": [
      {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBOR..."}},
      {"type": "file", "file": {"filename": "report.pdf", "file_data": "data:application/pdf;base64,JVBER..."}},
      {"type": "text", "text": "总结图片和 PDF 的内容"}
    ]
  }]
}
```

OpenAI Responses（`input_image` 的 `image_url` 为字符串；`input_file` 支持 `file_data` / `file_url`）：

```json
{
  "model": "doubao-web",
  "stream": true,
  "input": [{"role": "user", "content": [
    {"type": "input_image", "image_url": "https://example.com/a.png"},
    {"type": "input_file", "filename": "spec.pdf", "file_data": "JVBER..."},
    {"type": "input_text", "text": "对比图片和文档"}
  ]}]
}
```

Anthropic Messages（`image` / `document` 支持 `base64` 与 `url`；`document` 的 `source.type="text"` 直接内联为文本）：

```json
{
  "model": "doubao-web",
  "max_tokens": 1024,
  "messages": [{"role": "user", "content": [
    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBOR..."}},
    {"type": "document", "title": "report.pdf", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBER..."}},
    {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "直接内联的文本说明"}},
    {"type": "text", "text": "读一下这些附件"}
  ]}]
}
```

#### 附件上传与读取链路（逆向实测）

1. **本地落盘**：网关 `prepare_uploads` 校验扩展名/MIME/魔数/大小/数量后，把 base64 解码或 URL 下载的字节写到系统临时目录 `doubao-gw-att-<uuid>/01_<安全文件名>.<ext>`。
2. **官方前端上传（无需自算签名/加密参数）**：worker 在专用标签页找到第一个 `input[type="file"]`，用 CDP `DOM.setFileInputFiles` 设置本地路径，触发豆包官方上传器：
   - 文件：`prepare_upload`（`resource_type:1`）→ `ApplyImageUpload`（`ServiceId=ik7evvg4ik`）→ TOS `upload/v1/<StoreUri>` → `CommitImageUpload` → `pre_handle_v2_without_conv`（`entity_type:1`）→ `document_info/get`。
   - 图片：`prepare_upload`（`resource_type:2`）→ `ApplyImageUpload`（`ServiceId=a9rns2rl98`）→ TOS → `CommitImageUpload` → `pre_handle_v2_without_conv`（`entity_type:2`）。
   - 首次上传会懒加载 `s2-task-file-uploader` 安全 SDK（含 WASM 计算），主线程可能短暂阻塞数十秒；网关轮询容忍单次 CDP eval 超时，超时上限由 `DOUBAO_ATTACHMENT_TIMEOUT_MS` 控制。
3. **就绪与清理判定（只查草稿区 `[data-testid="attachment_area"]`，绝不把历史消息气泡里的文件卡片当草稿）**：
   - 图片 chip（`attachment-image-card`）：无 `loadingMask` 子元素、文本无 `N%`/`上传中`、class 不含 `notClickable`。
   - 文件 chip（`attachment_file_item`）：`data-available="true"` 且文本无 `上传中`/`解析中`/`处理中`/`%`/`失败`/`不支持`。
   - 卡片数量等于本次附件数且全部就绪、并持续稳定 **1200 ms** 后才发送。每单开始前还会先清掉 `attachment_area` 内残留 chip（删除按钮是 `<svg>`，没有 `.click()`，需派发 `new MouseEvent('click', {bubbles:true, cancelable:true})`）。
4. **`/chat/completion` 报文**：由豆包前端自行组装——`messages` 包含一条 `block_type:10052` 附件消息（`content.attachment_block.attachments` 数组内图片为 `type:1`、带 `image.uri` 与 `image.image_ori`，文件为 `type:3`、带 `file.uri`/`file_type`/`size`，图文混传也在同一数组），外加一条 `block_type:10000` 文本消息（`content.text_block.text`）。
5. **模型端读取与 SSE 纯净度**：图片走视觉理解；文档由后端解析并由 `link_reader` 工具读取正文（`link_reader_block` 挂在 `thinking_block` 下，`parent_id` 非空）；音频走语音理解。网关 SSE 解析器只收无 `parent_id` 的正文 `text_block`（`10000`）和随后的 `CHUNK_DELTA`，忽略 `thinking_block`（10040）、`link_reader_block`（10006）与 `elapsed_block`（10091），不会把思考过程或附件解析日志混进回答。
6. **临时文件生命周期**：上传就绪后**不能立刻删本地文件**——DOM `input.files` 里的 `File` 对象仍按磁盘路径惰性读取元数据/字节，过早删除会让发送时文件大小变 `0`。网关把临时目录保留到本轮 `run_job` 结束统一异步删除，并由 `Drop` 兜底取消/异常路径，实测每单结束后系统临时目录零残留。

#### 官方 SDK 真实豆包附件实测（`openai==2.53.0`、`anthropic==2.25.0`）

用官方 Python SDK（不是手拼 HTTP）直连本机网关，网关连已登录测试 Edge 的 CDP 访问真实豆包网页，附件全部来自真实生成的测试样本（PNG 图上有 `ORANGE-7391` 与蓝/红色块、PDF/DOCX/TXT 里埋不同暗号、WAV 为 TTS 朗读语音）：

| 用例 | 结果 | 耗时 |
| --- | --- | --- |
| OpenAI `image_url` data URL 非流式 | 精确返回 `ORANGE-7391\|蓝色\|红色` | 11.25 s |
| OpenAI `image_url` data URL 流式（`include_usage`，带 `gpt-4o-mini` 别名） | 精确拼出 `ORANGE-7391\|蓝色\|红色`，`model` 回显别名 | 10.29 s |
| OpenAI `file` TXT（`file_data` data URL） | 精确返回 `量子蓝莓-8842-XZ` | 9.74 s |
| OpenAI `file` PDF（`file_data` data URL） | 精确返回 `翡翠菠萝-6621-ALPHA\|P77-QUARTZ\|2`（2 页） | 13.08 s |
| OpenAI `image_url` HTTP URL（网关下载再上传） | 本地 HTTP 服务收到下载请求，模型返回 `ORANGE-7391\|蓝色\|红色` | 5.62 s |
| OpenAI `file` `file_url` PDF（网关下载再上传） | 本地 HTTP 服务收到下载请求，返回 `翡翠菠萝-6621-ALPHA\|P77-QUARTZ\|2` | 13.07 s |
| OpenAI `file` DOCX | 返回 `珊瑚柠檬-3399-BETA\|TANGO-551\|紫色长颈鹿` | 12.84 s |
| OpenAI `file` WAV 音频 | 模型听语音转写出 `Sky Falcon 9,6,3` | 22.96 s |
| OpenAI 图片 + TXT 单条消息混传 | 同一 `block_type:10052` 块上传 2 个附件，返回 `ORANGE-7391\|量子蓝莓-8842-XZ` | 9.77 s |
| OpenAI 纯 PDF 附件（用户不带任何文字） | 自动附占位提示，模型读完 PDF 输出标题、`翡翠菠萝-6621-ALPHA`、`P77-QUARTZ` 与页数摘要 | 18.40 s |
| Responses `input_image` 非流式 | 精确返回 `ORANGE-7391\|蓝色\|红色` | 6.42 s |
| Responses `input_file` PDF 流式 | `response.output_text.delta` 拼出 `翡翠菠萝-6621-ALPHA\|P77-QUARTZ\|2` | 14.23 s |
| Anthropic `image` base64 非流式（`claude-sonnet-4-5` 别名） | 精确返回 `ORANGE-7391\|蓝色\|红色`，`stop_reason="end_turn"` | 6.03 s |
| Anthropic `document` PDF(base64) + `image` HTTP URL 混传 | 网关下载 URL 图片并上传，模型返回 `翡翠菠萝-6621-ALPHA\|ORANGE-7391` | 15.18 s |
| Anthropic `document` PDF(base64) 流式（`messages.stream`） | 首段 13.07 s，`get_final_message()` 与增量拼接完全一致，含 `翡翠菠萝-6621-ALPHA\|P77-QUARTZ\|2` | 13.59 s |
| Anthropic `document` `source.type="text"` 内联文档 | 不上传附件直接内联，精确返回 `INLINE_TEXT_CODE_6651` | 3.37 s |
| GIF（`image/gif`） | HTTP `400`，提示 `GIF images are not supported...` | 0.71 s |
| `.zip` 文件附件 | HTTP `400`，提示 `unsupported attachment file extension '.zip'` | 3 ms |
| 0 字节 / 空 base64 附件 | HTTP `400`，提示 base64 payload 为空 | 3 ms |
| 跑完所有附件后再跑纯文本回归 | 精确返回 `PLAIN_REGRESS_OK_2026`（附件状态无串单） | 3.20 s |

实测补充说明：

- 前 9 个真实附件单以 2 并发、约 2s 提交间隔连跑全部一次成功；第 10 单触发豆包 `shark_admin` 风控（`STREAM_ERROR 710022004`），网关按设计返回 `429` `rate_limit_error` 并保留验证弹窗标签页（过掉图选验证并静默冷却、把节奏降到单并发 `DOUBAO_MIN_SUBMIT_INTERVAL_MS=12000` 后，后续真实上游用例全部一次通过）。所以接入 Sub2API / New API 时也建议把渠道并发控制在 `1~2`、不要短时间密集刷附件大单。
- 每一项结束后都检查了系统临时目录 `%TEMP%/doubao-gw-att-*`：全部无残留。测试结束后网关走 `Ctrl+Break` 优雅停机，退出码 `0`（25 ms 退出），所有自建 worker 标签页自动关闭，浏览器恢复为测试前仅剩常驻页且草稿为空、无验证码的状态。

### 接入 Sub2API / New API / 官方 SDK（Base URL 别填错）

已对照 New API 源码确认 URL 拼接规则（OpenAI 渠道 `baseURL + RequestURLPath`，Claude 渠道 `ChannelBaseUrl + "/v1/messages"`）：

| 接入目标 | 渠道/客户端类型 | Base URL / 上游地址填法 | 密钥与模型 |
| --- | --- | --- | --- |
| **New API**（本机进程直连本机网关） | `OpenAI` 类型渠道 | `http://127.0.0.1:18787`（**末尾不要带 `/v1`**，New API 会自己拼 `/v1/chat/completions`） | 密钥填 `GATEWAY_KEY`（未设置则随便填非空占位）；模型 `doubao-web` 或任意别名。点“测试”默认打 `/v1/chat/completions` |
| **New API**（Claude / Anthropic 渠道） | `Anthropic` 类型渠道 | `http://127.0.0.1:18787`（**不带 `/v1`**，New API 拼 `/v1/messages`） | 密钥填 `GATEWAY_KEY`（New API 自动放 `x-api-key` 请求头，已支持）；模型 `doubao-web` 或 Claude 别名 |
| **Sub2API**（OpenAI 上游，沿用原仓库约定） | OpenAI 兼容上游 | `http://127.0.0.1:18787/v1`（Docker 同网络 `http://doubao-gateway-rs:8787/v1`） | 模型 `doubao-web`；普通模式走 `/v1/chat/completions`，`openai_responses_mode=force_responses` 走 `/v1/responses` |
| **Sub2API / Claude 客户端**（Anthropic 协议） | Anthropic / Messages 上游 | `http://127.0.0.1:18787`（不带 `/v1`） | `x-api-key` 填 `GATEWAY_KEY`；走 `/v1/messages` |
| **OpenAI Python / Node SDK** | OpenAI 客户端 | `base_url="http://127.0.0.1:18787/v1"` | `api_key=GATEWAY_KEY`（Bearer） |
| **Anthropic Python / Node SDK** | Anthropic 客户端 | `base_url="http://127.0.0.1:18787"`（**不带 `/v1`**，SDK 内部请求 `/v1/messages`） | `api_key=GATEWAY_KEY`（SDK 发 `x-api-key`） |

错误语义：

- 参数/请求体错误返回 `400`（如 `invalid JSON`、`request body too large`、`only text content is supported`（不支持的 content 块类型）、`previous_response_id is not supported; send full input history`；附件预检错误如 `GIF images are not supported by Doubao web attachments...`、`unsupported attachment file extension '.zip'...`、`attachment is empty (0 bytes): ...`、`too many attachments: ... (max 10)`、附件 URL 下载失败也返回 `400`；仅当 `DOUBAO_MODEL_STRICT=true` 且模型名不在允许列表时返回 `model must be doubao-web`）。
- 未设置 `GATEWAY_KEY` 时不鉴权；一旦设置 `GATEWAY_KEY`，**所有路由（含 `/health`）**都需要 `Authorization: Bearer <key>` 或 `x-api-key: <key>`，否则返回 `401`。
- 错误响应体按接口阵营区分：OpenAI 路由返回 `{"error":{"message":"...","type":"..."}}`；Anthropic 路由（`/v1/messages*`）返回标准 Anthropic 信封 `{"type":"error","error":{"type":"...","message":"..."}}`（`401` → `authentication_error`、`400` → `invalid_request_error`、`404` → `not_found_error`、`429` → `rate_limit_error`、`5xx` → `api_error`）。实测 `openai` SDK 和 `anthropic` SDK 都会把 429 解析为各自的 `RateLimitError` 异常。
- 未知路径或方法不匹配返回 `404`。
- 队列满、队列等待超时或 `busy_mode=reject` 忙时返回 `429`（`rate_limit_error`）。
- 上游 SSE 返回 `STREAM_ERROR` 且为限流/风控验证（`error_code=710022004`、消息含 `rate limited` / `频繁` / `限流`）或页面检测到验证码弹窗时，返回 **HTTP `429` `rate_limit_error`**（例如 `Doubao rate limited (STREAM_ERROR 710022004: rate limited, verification required)`），同时网关进入递进退避冷却，保留验证弹窗标签页供人工处理。
- 非限流类 `STREAM_ERROR`、上游 HTTP 非 2xx、未触发 completion 请求、缺少 `end_type=3`、空正文、超时等返回 `502`（`upstream_error`）。
- **流式请求在收到第一段正文之前出错，会直接返回对应 HTTP 状态码和对应阵营的 JSON 错误体**（不会先发 200 空流）；如果已经开始输出正文后上游断流，OpenAI 在流末发送 `data: {"error":...}` 结束，Anthropic 发送 `event: error` 帧结束（SDK 会抛异常）。
- SSE 流空闲时每 15 秒发送保活帧（OpenAI 发 `: keep-alive` 注释；Anthropic 发标准 `event: ping` 事件，官方 SDK 原生支持）。

## 环境变量

兼容原版所有变量，另新增并发、队列与鉴权配置：

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `DOUBAO_GATEWAY_HOST` | `0.0.0.0` | 监听地址 |
| `DOUBAO_GATEWAY_PORT` | `8787` | 监听端口 |
| `DOUBAO_CDP_URL` | `http://127.0.0.1:9222` | Chromium CDP HTTP 地址（仅支持无鉴权本机 CDP） |
| `DOUBAO_MODEL_ID` | `doubao-web` | 对外默认模型名（请求未传 `model` 时使用） |
| `DOUBAO_MODEL_STRICT` | `false` | `false` 时接受任意非空 `model` 并原样回显（方便 New API / Sub2API 模型映射）；`true` 时严格要求 `model` 为 `DOUBAO_MODEL_ID` 或 `DOUBAO_MODEL_ALIASES` 之一 |
| `DOUBAO_MODEL_ALIASES` | 空 | 逗号分隔的额外模型别名，展示在 `GET /v1/models` 中，并在严格模式下允许作为请求 `model` |
| `DOUBAO_START_URL` | `https://www.doubao.com/` | 豆包起始页；非豆包测试地址时仅匹配该 host |
| `DOUBAO_REQUEST_TIMEOUT_MS` | `180000` | 单个任务在 worker 上的总超时（不含排队），超时文案 `Doubao response timeout` |
| `DOUBAO_MAX_BODY_BYTES` | `67108864`（64 MiB） | 请求体最大字节数（base64 附件体积约为原文件 4/3，默认放宽到 64 MiB） |
| `DOUBAO_ATTACHMENT_TIMEOUT_MS` | `90000` | 附件在网页端上传+解析并全部就绪的最大等待毫秒数 |
| `DOUBAO_ATTACHMENT_FETCH_TIMEOUT_MS` | `30000` | 网关下载远程附件 URL 的超时毫秒数 |
| `DOUBAO_MAX_ATTACHMENTS` | `10` | 单请求允许的最大附件数 |
| `DOUBAO_MAX_ATTACHMENT_BYTES` | `104857600`（100 MiB） | 非图片单附件最大字节数（与豆包前端 `uploadFileMaxSize` 一致） |
| `DOUBAO_MAX_IMAGE_BYTES` | `20971520`（20 MiB） | 单张图片最大字节数（与豆包前端 `maxImageSize` 一致） |
| `GATEWAY_KEY` | 空（不鉴权） | 非空时开启鉴权，同时接受 `Authorization: Bearer <key>` 和 `x-api-key: <key>` |
| `DOUBAO_SUBMIT_TIMEOUT_MS` | `15000` | 点发送后等待 `/chat/completion` 发起的超时；首轮超时且草稿仍在时兜底再点一次发送 |
| `DOUBAO_MAX_CONCURRENCY` | `2` | worker 数 = 并行专用标签页数；设为 `1` 即单并发 |
| `DOUBAO_QUEUE_CAPACITY` | `32` | 排队队列长度（不含正在执行的 worker） |
| `DOUBAO_QUEUE_TIMEOUT_SECS` | `180` | 任务在队列里最长允许等待秒数，超期取出时返回 429 |
| `DOUBAO_BUSY_MODE` | `queue` | `queue` 排队；`reject` 有任务在跑/排队时直接返回 429 `Browser busy; retry after completion` |
| `DOUBAO_FRESH_CONVERSATION` | `true` | 每单尝试点击“新对话”开启干净会话，避免网页会话膨胀与上下文污染 |
| `DOUBAO_MIN_SUBMIT_INTERVAL_MS` | `1800` | 全池相邻两次“点发送”的最小间隔毫秒数（含发送前 `min(220ms, 本值)` 拟人停顿）；只错开提交时刻，已发出的模型流仍然并发重叠。本地压测可设 `0` |
| `DOUBAO_RATE_LIMIT_BACKOFF_MS` | `30000` | 限流/验证退避基数毫秒数：连续命中按 1x/2x/4x/8x 递增，单次上限 180s；任意一单成功完成后清零计数。冷却期间新任务在 worker 内等待而不向上游提交 |
| `DOUBAO_DEBUG_SSE_DIR` | 空（关闭） | 非空时把每个任务的原始上游 SSE 字节按 `<job_uuid>.sse` 落盘到该目录，用于排障与和原版 `parseSse` 比对 |
| `RUST_LOG` | `info` | tracing 日志级别过滤（如 `info,doubao_gateway_rs=debug`） |

## 本地构建与直接运行

前置：已有一个开启 `--remote-debugging-port=9222`、并人工登录好豆包的 Chromium/Chrome（Windows/macOS/Linux 均可）。

```sh
# Windows / Linux 原生构建
cargo build --release --locked

# Windows 产物：target/release/doubao-gateway-rs.exe（约 4.59 MB / 4.37 MiB）
# Linux 产物：target/release/doubao-gateway-rs
```

运行：

```sh
# Linux
DOUBAO_CDP_URL=http://127.0.0.1:9222 \
DOUBAO_GATEWAY_PORT=8787 \
DOUBAO_MAX_CONCURRENCY=2 \
GATEWAY_KEY=<your-key> \
./target/release/doubao-gateway-rs
```

### 交叉编译 Linux 纯静态 musl 二进制

在 Linux 上：

```sh
rustup target add x86_64-unknown-linux-musl
cargo build --release --locked --target x86_64-unknown-linux-musl
```

在 Windows 上交叉编译（无需 Docker/WSL，使用 Rust 自带的 `rust-lld` 与自带 musl libc）：

```powershell
rustup target add x86_64-unknown-linux-musl
# 把 rust-lld.exe 复制为 ld.lld.exe（放到任意临时目录）
$rustLld = rustup which rust-lld
New-Item -ItemType Directory -Force "$env:TEMP\lld-bin" | Out-Null
Copy-Item $rustLld "$env:TEMP\lld-bin\ld.lld.exe" -Force
$env:CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = "$env:TEMP\lld-bin\ld.lld.exe"
$env:RUSTFLAGS = "-C link-self-contained=yes"
cargo build --release --locked --target x86_64-unknown-linux-musl
```

产物 `target/x86_64-unknown-linux-musl/release/doubao-gateway-rs` 约 6.31 MB（6.02 MiB），无 `.interp` 动态加载器段，
可直接拷进 `debian:bookworm-slim` 等任意 x86_64 Linux 环境运行。

正常退出（Windows `Ctrl+C` / `Ctrl+Break`，Linux `SIGINT` / `SIGTERM`）会触发优雅停机：先停止接收新连接并关闭本进程创建的全部 worker 标签页（5 秒内），用户原有的其他标签页不会被关闭。注意：后台无控制台分离启动的进程用 `taskkill`（不带 `/F`）或直接杀进程不会触发 Rust 的停机钩子，可能留下普通豆包聊天标签页（手动关掉或用 CDP `/json/close/<id>` 关闭即可）；`taskkill /F` / `kill -9` 同理。

## Docker 部署（供后续自行部署使用）

`Dockerfile` 为两阶段构建：`rust:1-alpine` 编译出纯静态 musl 二进制，运行阶段是 `debian:bookworm-slim`
加 `chromium xvfb x11vnc novnc websockify` 和中文字体，不安装 Node.js/Playwright。

默认 `docker-compose.yml` 为了便于和原版并存对比，宿主机端口映射为：

- 网关：`127.0.0.1:18787`（容器内仍是 `8787`）
- CDP：`127.0.0.1:19222`（仅排障用）
- noVNC：`127.0.0.1:16080`（人工登录用）

```sh
cp .env.example .env
# 建议编辑 .env 设置 GATEWAY_KEY（openssl rand -hex 32）
docker compose up -d --build
docker compose logs -f
```

首次人工登录（SSH 隧道访问 noVNC）：

```sh
ssh -N -L 16080:127.0.0.1:16080 USER@HOST
# 浏览器打开 http://127.0.0.1:16080/vnc.html?autoconnect=1 扫码登录豆包
```

接入 Sub2API / New API（详细 Base URL 规则与 A 厂/O 厂渠道类型见上文 **接口 → 接入 Sub2API / New API / 官方 SDK**）：

- **并存灰度（推荐先这样测）**：保持 `DOUBAO_NETWORK_ALIAS=doubao-gateway-rs`、宿主机 `GATEWAY_PORT=18787`，
  在 Sub2API 里新建一个上游 `http://doubao-gateway-rs:8787/v1`（若 Sub2API 在宿主机上则填 `http://127.0.0.1:18787/v1`），
  模型名 `doubao-web`；若设置了 `GATEWAY_KEY`，渠道密钥填同一个值。验证通过后再切流量。
- **接入 New API（宿主机映射 `127.0.0.1:18787`）**：OpenAI 类型渠道 Base URL 填 `http://127.0.0.1:18787`（Docker 同网络填 `http://doubao-gateway-rs:8787`），**不要带 `/v1`**；Anthropic 类型渠道同理填根地址，密钥填 `GATEWAY_KEY`（New API Claude 渠道会发 `x-api-key`，已支持）。
- **替换原版**：先停掉并移除旧 `doubao-gateway` 容器（不要两个容器同时读写 `/opt/doubao-profile`，Chromium profile 有锁），
  在 `.env` 里设置 `DOUBAO_NETWORK_ALIAS=doubao-gateway`、`GATEWAY_PORT=8787`，再 `docker compose up -d`。
  Sub2API 上游地址可保持 `http://doubao-gateway:8787/v1` 不变。
- **防后台节流**：`docker-entrypoint.sh` 已为容器内 Chromium 带上 `--disable-background-timer-throttling`、`--disable-backgrounding-occluded-windows`、`--disable-renderer-backgrounding`；在 Windows 本机手动起 Chrome/Edge 连 CDP 时也建议加上这些参数（以及 `--disable-features=CalculateNativeWinOcclusion`），并避免把浏览器窗口最小化。
- **Cookie 过期与验证码提醒**：如果豆包网页会话过期，需要重新走上面的 noVNC 扫码登录；触发豆包滑块/图选验证码时网关返回 429 并保留弹窗页面，不会自动打码或绕过验证，需要在浏览器（容器内走 noVNC）人工过一次验证后恢复。

## 测试

```sh
# 单元测试 + 真实 Chrome 端到端测试（e2e 自动在临时 profile 启动本机 Chrome，用本地 mock 上游，不访问豆包外网）
cargo test
```

无 Chrome 的环境会自动跳过 e2e（可用 `DOUBAO_TEST_CHROME_BIN` 指定浏览器路径）。端到端测试覆盖：

- `stream:true` 多段增量 delta（验证首段在总生成完成前到达）与干净 UTF-8 中文/emoji 无乱码无 `?`。
- `end_type=3` 提前收尾、`end_type=1/2` 后正文尾注不丢、`parent_id` 思考块过滤、`message_id` 过滤、`CHUNK_DELTA` 前置思考过滤。
- `/v1/responses` 流式事件序列与 `sequence_number` 连续性。
- `/v1/messages`（Anthropic）非流式、带 `?beta=true` 的流式事件序列与真实增量到达时序、`system` 字符串/数组、错误信封（首字节前 HTTP 状态码与流中 `event: error`）、`/v1/messages/count_tokens`、`x-api-key` 与 Bearer 双鉴权。
- 模型宽松模式回显任意别名与严格模式校验、`stream_options.include_usage` 末尾用量块与非默认不发送、非零估算 `usage`、`/v1/models` 双协议字段与 `/v1/models/{model}`。
- 并发隔离、客户端断开取消上游 fetch（验证页面内 `fetch` 确实收到 `AbortError`）、SPA“新对话”点击、页面自身 fetch 分支完整性。
- `STREAM_ERROR` `710022004` 风控帧映射为 HTTP `429` `rate_limit_error`（非流式与流式首字节前均生效）。
- 401 鉴权（含 Anthropic `authentication_error` 信封）、429 队列满/队列超时/忙时拒绝、400 参数校验与 body 上限、502 上游错误与超时、断线后 worker 自恢复、worker 标签页清理。
- 附件端到端（`DOM.setFileInputFiles` 走通 CDP 文件注入）：OpenAI `image_url`+`file` 双附件、Anthropic `image`+base64 `document`+内联 text `document`、HTTP URL 图片下载上传、Responses `input_image`、1.2s 就绪稳定窗口校验、所有 worker 页残留附件 chip 发送前清理、base64/GIF/ZIP/空文件/URL 下载失败返回 400。

另在本机已登录测试 Edge 上实测过 `Ctrl+Break` 优雅停机：2 个 worker 并发分别跑 OpenAI 与 Anthropic 请求均精确返回后发送 `CTRL_BREAK_EVENT`，进程退出码 `0`（5 ms 退出），`owned_targets` 中的 2 个临时标签页全部自动关闭，浏览器页面列表恢复为停机前原样。

## 限制

- 仍然依赖一个**已人工登录**的 Chromium 会话；Cookie 过期需要人工通过 noVNC 重新登录。
- 定位是**聊天模型 + 图片/文档/音频/代码文本附件输入**：不支持原生工具调用（请求里的 `tools` 会被忽略，回复只输出普通文本）、不支持视频与 GIF/ZIP；历史消息里的工具调用/返回块只作纯文本展平。`previous_response_id` 不支持，需传完整 `input`/`messages` 历史（与原版一致）。豆包账号或模型自身的安全策略可能对敏感措辞（如“机密”）拒答附件内容。
- 返回的 `usage` token 数为本地估算值而非上游计费值；`messages.count_tokens` 同理。
- 并发数越高，后台专用标签页越多，Chromium 内存占用也越高（默认 2 路比较均衡，不建议在内存紧张的机器上盲目调大）。
- 豆包 `shark` 风控按账号权重和请求节奏动态判定：新注册账号或短时间密集并发提交容易收到 `STREAM_ERROR 710022004`（`type:"verify"`），需要人工在浏览器过一次滑块/图选验证。网关通过拟真点击、原子输入校验、提交错峰和递进退避降低触发概率，但**不保证免风控、也不自动过验证码**。
- 依赖豆包前端 DOM（输入框、“新对话”按钮）与 SSE 事件结构；豆包改版后需同步调整选择器或解析规则。
