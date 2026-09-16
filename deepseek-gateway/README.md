# DeepSeek 网页版网关

浏览器驱动的文本网关，把 DeepSeek 网页版会话包装成 OpenAI 兼容接口。容器自带 Chromium，登录配置保存在 Docker 卷中，登录完成后不再需要本地电脑。

## 部署

```sh
cp .env.example .env
# 生成一个强随机密钥写进 .env
openssl rand -hex 32
docker compose up -d --build
docker compose logs --tail=60
```

`.env` 中两个变量：

| 变量 | 说明 |
| --- | --- |
| `GATEWAY_KEY` | 网关自身的访问密钥，至少 24 个字符 |
| `GATEWAY_NETWORK` | 需要与 Sub2API 互通时填写 Sub2API 的 Docker 网络名；独立部署保持默认 |

## 一次性登录

登录面板只发布在宿主机回环地址上。在任意管理机执行：

```sh
ssh -N -L 6080:127.0.0.1:6080 USER@HOST
```

打开 `http://127.0.0.1:6080/vnc.html`，连接后登录 DeepSeek，然后关闭隧道。

该隧道仅用于浏览器维护，不要用来跑模型流量；也**不要**把 6080 暴露到公网，面板本身没有密码。登录态保存在卷里，会话过期后重新登录即可。

## 接口

```text
GET  /health
GET  /v1/models
POST /v1/chat/completions
POST /v1/responses
```

测试：

```sh
curl http://127.0.0.1:8788/v1/models -H "Authorization: Bearer $GATEWAY_KEY"
curl http://127.0.0.1:8788/v1/chat/completions \
  -H "Authorization: Bearer $GATEWAY_KEY" -H "Content-Type: application/json" \
  -d '{"model":"deepseek-web","messages":[{"role":"user","content":"Reply only SERVER_OK"}]}'
```

能列出模型不代表已登录，只有真正跑通一次补全才算验证成功。

## 接入 Sub2API

在管理后台新增一个文本 Chat Completions 上游：

```text
上游地址：http://deepseek-gateway:8788/v1
API Key：GATEWAY_KEY 的值
模型：deepseek-web
```

两个容器需加入同一个 Docker 网络。无需改动 Sub2API 源码或部署文件。

## 限制

- 同一时刻只处理一个请求，并发请求返回 429。
- 每次请求新建页面，网页端会话历史由 DeepSeek 保留；传入的多轮消息会拼成文本记录，而非原生角色。
- `stream:true` 会先缓冲上游结果再输出 SSE，不是逐 token 实时。
- 仅返回最终结果片段，不返回思考过程片段。
- 不支持 Responses 工具调用、附件，也没有可靠的模型选择控制。
- 不伪造 token 用量；不支持的输入直接报错。
- 上游网页或协议变动时，需要同步更新适配层。
- 凭据只存在浏览器配置目录内。
