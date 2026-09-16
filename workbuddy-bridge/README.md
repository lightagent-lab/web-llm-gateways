# WorkBuddy CLI → Responses API 桥接

只用 Python 标准库实现的桥接服务，把 WorkBuddy CLI 包装成 OpenAI Responses API。

## 前置条件

本仓库**不包含**第三方 CLI 产物，需要自行准备并放到构建目录：

```text
codebuddy-headless.js    第三方 CLI 入口（约 19MB）
product.json             第三方产品配置
```

这两个文件请自行获取，不要提交到公开仓库。

## 部署

```sh
cp config.example.json config.cloud.json
# 修改 config.cloud.json 中的 api_key 为随机字符串
docker compose up -d --build
```

## 配置

| 字段 | 说明 |
| --- | --- |
| `host` / `port` | 监听地址与端口，默认 `0.0.0.0:18088` |
| `api_key` | 桥接服务访问密钥，必填 |
| `node` | 容器内 node 路径 |
| `cli_path` | 第三方 CLI 入口路径 |
| `workbuddy_config_dir` | CLI 登录态目录 |
| `models` | 对外暴露的模型列表 |
| `model_map` | 对外模型名到上游模型名的映射 |
| `concurrency` | 并发数，默认 1 |
| `request_timeout` | 单次请求超时秒数 |

## 接口

```text
GET  /health          无需鉴权
GET  /v1/models
POST /v1/responses
```

测试：

```sh
curl http://127.0.0.1:18088/health
curl http://127.0.0.1:18088/v1/responses \
  -H "Authorization: Bearer $BRIDGE_KEY" -H "Content-Type: application/json" \
  -d '{"model":"dsv4.1flash","input":"只回复 OK"}'
```

## 实现要点

- 纯标准库，无第三方依赖。
- 通过子进程调用 CLI，并清理可能干扰的 API 覆盖类环境变量。
- 禁用全部工具调用，只保留纯文本问答。
- 请求体限制 1 MiB，超出直接拒绝。
- 服务本身不记录路径、提示词和令牌。
- 流式模式下先返回响应生命周期事件，避免上游代理在首个 token 前断开连接。

## 限制

- 只支持文本，工具调用与多模态一律拒绝。
- 单并发，忙时返回 429。
- 依赖 CLI 的 `stream-json` 输出格式，CLI 升级后可能需要同步适配。
