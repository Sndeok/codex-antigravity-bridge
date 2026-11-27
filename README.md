# Codex Antigravity Bridge

面向 [codex-proxy-rs](https://github.com/zyycn/codex-proxy-rs) v3.56+ 的社区桥接插件，让 Codex 等使用 OpenAI Responses 协议的客户端调用 Antigravity（反重力）模型。

插件通过 HTTP 中间件连接客户端的 Responses 请求与网关内部的原生 GenAI / Antigravity 模型。

## 功能

根据随包提供的插件清单，v0.2.3 提供以下能力：

- 桥接 Responses HTTP 请求与 `/v1/responses` WebSocket 连接。
- 自动发现当前 Client Key 可用的模型，并可向 Codex 模型目录注入 GenAI / Antigravity 模型。
- 支持思考档位变体路由。
- 通过 `includeModels` 和 `excludeModels` 控制参与桥接的模型。
- 可选择移除、转移或保留 Codex 系统指令。

## 版本与平台

| 项目 | 内容 |
| --- | --- |
| 插件 ID | `community.codex-antigravity-bridge` |
| 当前发布版本 | `0.2.3` |
| 宿主版本范围（清单声明） | `codex-proxy-rs >=3.56.0, <4.0.0` |
| 安装包平台 | Linux x86_64，目标 `x86_64-unknown-linux-gnu` |
| 运行方式 | `trustedProcess` |

本仓库提供插件源码、预编译安装包、插件清单和使用说明。Rust 源码位于 `backend/src`，测试位于 `backend/tests`，打包脚本位于 `scripts/package.sh`。

## 安装

1. 从 [v0.2.3 Release](https://github.com/Sndeok/codex-antigravity-bridge/releases/tag/v0.2.3) 下载 `community.codex-antigravity-bridge-0.2.3-x86_64-unknown-linux-gnu.tar.gz`。
2. 在 codex-proxy-rs 管理端打开“插件管理”，选择安装并上传该包。
3. 通过预检后，确认插件信息，完成安装并启用。
4. 使用已授权 Antigravity 模型的 Client Key 接入网关，在客户端选择对应模型。

使用 URL 来源安装时，可填写这个固定版本的[安装包地址](https://raw.githubusercontent.com/Sndeok/codex-antigravity-bridge/v0.2.3/packages/community.codex-antigravity-bridge-0.2.3-x86_64-unknown-linux-gnu.tar.gz)。原始安装包保存在仓库的 [packages](packages) 目录。

安装与配置入口以宿主的[插件使用文档](https://github.com/zyycn/codex-proxy-rs/blob/main/docs/plugins.md)为准。

## 源码

可直接浏览 [Rust 源码](backend/src)，或下载 [v0.2.3 原始源码包](https://raw.githubusercontent.com/Sndeok/codex-antigravity-bridge/main/packages/codex-antigravity-bridge-0.2.3-src.tar.gz)。源码包与安装包的校验值均列在 [SHA256SUMS](SHA256SUMS) 中。

## 构建与打包

需要 Rust `1.99.1`（Linux 静态构建需安装 `x86_64-unknown-linux-musl` 目标）：

```bash
rustup target add x86_64-unknown-linux-musl

# 1. 运行测试与静态检查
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

## 配置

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
| `catalogCacheSeconds` | 按 Client Key 缓存模型目录的秒数，范围为 0–300；0 表示不缓存。 |
| `enableWebSocket` | 接管 `GET /v1/responses` WebSocket 连接以支持 Antigravity 模型。 |
| `includeModels` | 仅桥接指定的 GenAI 模型；空数组表示桥接当前 Key 授权的全部非原生 Responses 的 GenAI 模型。 |
| `excludeModels` | 跳过指定模型的桥接。 |
| `injectCodexCatalog` | 向 Codex 的 `/v1/models?client_version=...` 目录注入当前 Key 可用的 GenAI / Antigravity 模型。 |
| `systemInstructionMode` | `strip`：移除系统指令；`move_to_user`：移入首条用户消息；`preserve`：保留到 `systemInstruction`。 |

完整字段定义见 [plugin.json](plugin.json)。

## 校验安装包

仓库提供 [SHA256SUMS](SHA256SUMS)，Release 页面同时提供校验文件下载链接。将它与安装包放在同一目录后执行：

```bash
sha256sum -c SHA256SUMS
```

v0.2.3 Linux x86_64 安装包的 SHA-256：

```text
552f303959e4a4ccbda3aab4dcd88e9002f95168bd526f0b44b2c601533ee956
```

## 许可证

随包提供的 `plugin.json` 声明插件许可证为 `Apache-2.0`。
