# Kimi 网页版网关

浏览器驱动的文本网关，把 Kimi 网页版会话包装成 OpenAI 兼容接口，支持 Chat Completions 与 Responses。

## 实现方式

Kimi 网页端使用 Connect RPC（protobuf over HTTP），对话方法为：

```text
POST /apiv2/kimi.gateway.chat.v1.ChatService/Chat
```

响应是 Connect 流式帧：每帧 5 字节信封头（1 字节 flags + 4 字节大端长度）后跟 JSON 载荷，
载荷结构为 `kimi.gateway.chat.v1.ChatResponse`。文本位于 `block.text.content`，
思考过程位于 `block.think.content`，网关默认只保留最终答复。

鉴权头（`x-msh-*`、session、shield data 等）由前端应用自行生成，网关**不解析也不复制**这些头，
而是用 Playwright 的响应监听直接拿 Chat 调用的原始响应字节，再交给 Node 侧解析。

> 采集方式刻意不使用页面注入：注入脚本会与前端自身的流读取器争抢同一条
> ReadableStream，导致上游连接被提前关闭、助手文本帧永远不出现。
> 改用框架原生捕获后，前端逻辑不受影响。

## 部署

```sh
cp .env.example .env
openssl rand -hex 32   # 生成密钥写进 .env 的 GATEWAY_KEY
docker network create llm-gateway   # 独立部署时创建；接入 Sub2API 则填其网络名
docker compose up -d --build
docker compose logs --tail=60
```

## 一次性登录

登录面板只发布在宿主机回环地址上。在任意管理机执行：

```sh
ssh -N -L 6082:127.0.0.1:6082 USER@HOST
```

打开 `http://127.0.0.1:6082/vnc.html`，连接后登录 Kimi，然后关闭隧道。

该隧道仅用于浏览器维护，不要用来跑模型流量；也**不要**把 6082 暴露到公网，面板本身没有密码。
登录态保存在卷里，会话过期后重新登录即可。

## 接口

```text
GET  /health
GET  /v1/models
POST /v1/chat/completions
POST /v1/responses
```

测试：

```sh
curl http://127.0.0.1:8789/v1/models -H "Authorization: Bearer $GATEWAY_KEY"
curl http://127.0.0.1:8789/v1/chat/completions \
  -H "Authorization: Bearer $GATEWAY_KEY" -H "Content-Type: application/json" \
  -d '{"model":"kimi-web","messages":[{"role":"user","content":"只回复 OK"}]}'
```

能列出模型不代表已登录，只有真正跑通一次补全才算验证成功。

## 接入 Sub2API

在管理后台新增一个文本上游：

```text
上游地址：http://kimi-gateway:8789/v1
API Key：GATEWAY_KEY 的值
模型：kimi-web
```

## 环境变量

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `GATEWAY_KEY` | 必填 | 网关访问密钥，至少 24 字符 |
| `KIMI_MODEL_ID` | `kimi-web` | 对外模型名 |
| `KIMI_CHAT_URL` | `https://www.kimi.com/chat` | 对话页地址 |
| `KIMI_REQUEST_TIMEOUT_MS` | `240000` | 单次请求超时 |
| `PORT` | `8789` | 监听端口 |
| `CDP_URL` | 空 | 填写则复用外部浏览器，否则自建持久化上下文 |

## 限制

- 单并发，忙碌时返回 429。
- 只支持文本，工具调用与多模态一律拒绝。
- 每次请求新建页面；网页端会话历史由 Kimi 保留，传入的多轮消息会拼成文本记录，而非原生角色。
- 流式模式在拿到完整上游结果后输出 SSE，不是逐 token 实时。
- 首轮请求包含前端初始化调用，耗时较长；实际回答通常需要 30-90 秒。
- 依赖网页前端结构，Kimi 改版后需要同步更新选择器与解析逻辑。
- 凭据只存在浏览器配置目录内。
