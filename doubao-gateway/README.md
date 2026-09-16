# 豆包网页版适配网关

把豆包网页版会话包装成 OpenAI Chat Completions 接口。网关、Chromium、Xvfb 和 noVNC 运行在同一个容器内，Chromium 用户目录持久化到宿主机。

## 部署

```sh
docker compose up -d --build
docker compose logs -f
```

## 目录与端口

```text
/opt/doubao-profile   持久化的 Chromium 用户目录
127.0.0.1:9222        Chromium CDP
127.0.0.1:8787        网关
127.0.0.1:6080        人工登录用 noVNC
```

三个端口都只绑定回环地址，不会直接对外暴露。

## 人工登录

首次使用需要登录一次豆包。在本机建立隧道：

```sh
ssh -N -L 6080:127.0.0.1:6080 USER@HOST
```

打开 `http://127.0.0.1:6080/vnc.html?autoconnect=1`，在 Chromium 里完成登录，然后关闭隧道。登录态会保留在 `/opt/doubao-profile`，容器重启后依然有效。

## 接口

```text
GET  /health
GET  /v1/models
POST /v1/chat/completions
```

测试：

```sh
curl http://127.0.0.1:8787/health
curl http://127.0.0.1:8787/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"doubao-web","messages":[{"role":"user","content":"只回复 OK"}]}'
```

## 接入 Sub2API

与 Sub2API 处于同一 Docker 网络时，在上游地址中填写：

```text
http://doubao-gateway:8787/v1
模型名：doubao-web
```

## 环境变量

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `DOUBAO_PROFILE_DIR` | `/opt/doubao-profile` | Chromium 用户目录 |
| `DOUBAO_CDP_URL` | `http://127.0.0.1:9222` | CDP 地址 |
| `DOUBAO_GATEWAY_PORT` | `8787` | 网关端口 |
| `DOUBAO_MODEL_ID` | `doubao-web` | 对外模型名 |
| `DOUBAO_START_URL` | `https://www.doubao.com/` | 启动页 |

## 说明

- 串行处理请求，当前仅支持文本消息。
- 请求通过已登录网页会话发送，不导出 Cookie，也不修改任何上游代码。
- 网页前端改版可能导致适配失效，需要同步更新 `gateway.cjs` 中的 SSE 解析逻辑。
