# Codex Antigravity Bridge

[English](README.md) | **简体中文**

面向 [codex-proxy-rs](https://github.com/zyycn/codex-proxy-rs) `v3.56+`（实测兼容 `v3.57.1`）的社区桥接插件，在网关移除原生协议间内置转换后，通过 **全静态链接** HTTP 中间件让 Codex 等 OpenAI Responses 客户端继续调用 Antigravity（原生 GenAI）模型。

## 核心功能

- **全静态链接（musl + 纯 Rust `ruzstd`）**：Linux 产物零 glibc 依赖，可直接运行于 Debian、Ubuntu、Alpine 等任意 Docker 容器或宿主机。
- **HTTP SSE + WebSocket 双模式**：
  - `POST /v1/responses`：支持 `gzip` / `deflate` / `zstd` 请求体解压、真流式 SSE（带 EOF `response.completed` 刷新）与非流式 JSON。
  - `GET /v1/responses`（WebSocket 升级，可通过 `enableWebSocket` 控制）：支持 Codex prewarm（`generate: false`）、`previous_response_id` 多轮续接，以及原生 OpenAI / xAI 模型转发。
- **自动发现模型 + 思考档位变体路由**：
  - 自动拉取 `/v1beta/models?pageSize=1000` 并向 Codex 的 `GET /v1/models?client_version=...` 注入当前 Key 授权的 GenAI / Antigravity 模型（不改动原生 OpenAI / xAI 模型）。
  - 自动识别 `{model}-{effort}` 思考档位变体（如 `gemini-4-neon-low` / `gemini-4-neon-high`），向内部 GenAI 入口传基础分组名并写入 `generationConfig.thinkingConfig.thinkingLevel`，让宿主原生完成分组路由并在用量明细中准确显示推理强度。
- **会话亲和、Prompt Cache 与来源 IP 观测**：
  - 提取 Codex 会话标识并注入 Antigravity 格式的 FNV-1a 64 位有符号十进制 `sessionId` 字段，同时完成宿主账号粘性亲和与 Google 服务端 Prompt Cache 命中（不向上游透传额外会话头）。
  - 通过 `x-real-ip` + 逐跳声明 `connection: x-real-ip` 让宿主正常记录来源 IP（用量明细与并发弹窗可见），出站前由宿主剥离，不泄露给上游。
- **兼容 `v3.57+` 系统指令策略（`systemInstructionMode`）**：
  - 默认 `strip`，移除客户端 `systemInstruction`，还原 `v3.55.3` / `v3.56.1` 行为，避免 `v3.57.0+` 将 Codex 系统指令拼接至 `systemInstruction` 触发 Google 上游 429；同时支持切换为 `move_to_user` 或 `preserve`。
- **完整复用宿主能力**：插件自身不发外网请求，所有 Antigravity 调用仍由 `codex-proxy-rs` 原生执行，账号代理出口、OAuth 刷新、多账号轮询、额度与计费均不受影响。

## 版本与平台

| 项目 | 内容 |
| --- | --- |
| 插件 ID | `community.codex-antigravity-bridge` |
| 当前发布版本 | `0.2.3` |
| 宿主版本范围（清单声明） | `codex-proxy-rs >=3.56.0, <4.0.0` |
| 发布方式 | [GitHub Releases](https://github.com/Sndeok/codex-antigravity-bridge/releases) 附件（Linux `x86_64` / `aarch64`、macOS `aarch64`） |
| 运行方式 | `trustedProcess` |

## 安装与启用

1. 从 [Releases 页面](https://github.com/Sndeok/codex-antigravity-bridge/releases/latest) 下载对应平台的插件安装包（例如 Linux x86_64：`community.codex-antigravity-bridge-0.2.3-x86_64-unknown-linux-gnu.tar.gz`）。
   - 如需通过 URL 来源安装，可直接填写对应 Release 附件链接，例如：
     `https://github.com/Sndeok/codex-antigravity-bridge/releases/download/v0.2.3/community.codex-antigravity-bridge-0.2.3-x86_64-unknown-linux-gnu.tar.gz`
2. 在 `codex-proxy-rs` 管理端打开 **插件管理**，上传该安装包（或填入 URL），预检通过后确认安装并启用实例（默认配置即可直接运行）。
3. **关键步骤（必须配置）**：进入该插件实例的 **扩展绑定（Bindings）**，为 `community.codex-antigravity-bridge.middleware` 添加 **`http`** 阶段绑定（失败策略建议选 `delegate` 或 `reject`），然后 **发布生效**。
4. 使用已授权 Antigravity 模型的 Client Key 接入网关，在 Codex 客户端中选择对应模型即可使用。

> 宿主插件机制详见 [codex-proxy-rs 插件使用文档](https://github.com/zyycn/codex-proxy-rs/blob/main/docs/plugins.md)。

## 配置项

默认配置如下：

```json
{
  "catalogCacheSeconds": 15,
  "enableWebSocket": true,
  "excludeModels": [],
  "includeModels": [],
  "injectCodexCatalog": true,
  "systemInstructionMode": "strip"
}
```

| 参数 | 说明 |
| --- | --- |
| `catalogCacheSeconds` | 按 Client Key 缓存模型目录的秒数，范围 `0`–`300`；`0` 表示不缓存。 |
| `enableWebSocket` | 接管 `GET /v1/responses` WebSocket 连接以支持 Antigravity 模型。 |
| `includeModels` | 仅桥接指定的 GenAI 模型；空数组表示桥接当前 Key 授权的全部非原生 Responses 的 GenAI 模型。 |
| `excludeModels` | 跳过指定模型的桥接。 |
| `injectCodexCatalog` | 向 Codex 的 `GET /v1/models?client_version=...` 目录注入当前 Key 可用的 GenAI / Antigravity 模型。 |
| `systemInstructionMode` | `strip`（默认）：移除客户端 `systemInstruction` 以兼容 `v3.57+`；`move_to_user`：并入首条用户消息前缀；`preserve`：原样保留。 |

完整 Schema 定义见 [plugin.json](plugin.json)。

## 校验安装包

每个 Release 附件均附带同名 `.sha256` 校验文件，将 `.tar.gz` 与 `.sha256` 放在同一目录后执行：

```bash
sha256sum -c community.codex-antigravity-bridge-0.2.3-x86_64-unknown-linux-gnu.tar.gz.sha256
```

## 从源码构建与打包

需要 Rust `1.99.1`（Linux 静态构建需安装对应的 musl 目标）：

```bash
rustup target add x86_64-unknown-linux-musl

# 1. 运行格式、静态检查与单元测试
cargo fmt --manifest-path backend/Cargo.toml --check
cargo clippy --manifest-path backend/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path backend/Cargo.toml

# 2. 安装与 v3.56+ 匹配的打包 CLI（codex-proxy-plugin-cli）
cargo install --locked \
  --git https://github.com/zyycn/codex-proxy-rs.git \
  --rev 75d0d0e0f8792007d00459648dfd17655aa8a8c5 \
  codex-proxy-plugin-cli --root .tools

# 3. 静态编译并生成 dist/*.tar.gz 与 dist/*.sha256
PLUGIN_CLI="$PWD/.tools/bin/cpr-plugin" bash scripts/package.sh x86_64-unknown-linux-gnu
```

## 许可证

本项目基于 [Apache-2.0](LICENSE) 许可证开源。
