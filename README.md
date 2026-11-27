# Codex Antigravity Bridge

**English** | [简体中文](README.zh-CN.md)

A community HTTP middleware plugin for [codex-proxy-rs](https://github.com/zyycn/codex-proxy-rs) `v3.56+` (verified on `v3.57.1`) that restores **OpenAI Responses (HTTP SSE & WebSocket) → native GenAI (Antigravity)** bridging after `v3.56.0` removed built-in cross-protocol translation.

## Features

- **Fully Static Linux Binaries (`musl` + pure-Rust `ruzstd`)**: Zero glibc dependency on Linux `x86_64` and `aarch64`, running out of the box across Debian, Ubuntu, Alpine, and Docker images.
- **HTTP SSE & WebSocket Support**:
  - `POST /v1/responses`: Supports `gzip` / `deflate` / `zstd` request decompression, true streaming SSE (with EOF `response.completed` flushing), and non-streaming JSON responses.
  - `GET /v1/responses` (WebSocket upgrade, controlled by `enableWebSocket`): Supports Codex prewarm (`generate: false`), in-memory `previous_response_id` multi-turn continuation, and forwarding for native OpenAI / xAI models.
- **Auto Model Discovery & Reasoning-Effort Variant Routing**:
  - Automatically queries `/v1beta/models?pageSize=1000` per Client Key and injects accessible GenAI / Antigravity models into Codex's `GET /v1/models?client_version=...` catalog without altering native OpenAI / xAI entries.
  - Automatically discovers `{model}-{effort}` grouped reasoning variants (e.g., `gemini-4-neon-low` / `gemini-4-neon-high`), dispatches the base group name with `generationConfig.thinkingConfig.thinkingLevel`, and lets the host natively route `model -> model-{effort}` and record reasoning effort in usage logs.
- **Session Affinity, Prompt Cache & Client IP Observability**:
  - Extracts Codex session identifiers (`x-codex-turn-metadata`, `session-id` / `session_id`, `prompt_cache_key`, `conversation-id`) and injects an Antigravity-compatible FNV-1a signed 64-bit decimal `sessionId` into the GenAI request body for sticky account affinity and server-side Prompt Cache hits (without leaking extra session headers upstream).
  - Forwards the real client IP via `x-real-ip` with hop-by-hop `connection: x-real-ip` so the host records source IPs in usage details and live concurrency views while stripping it before upstream egress.
- **`v3.57+` System Instruction Handling (`systemInstructionMode`)**:
  - Defaults to `strip`, removing client `systemInstruction` to match `v3.55.3` / `v3.56.1` behavior so the host sends only the native Antigravity platform prompt (preventing Google upstream `429 RESOURCE_EXHAUSTED` triggered when `v3.57.0+` prepends to Codex's `instructions`). Also supports `move_to_user` and `preserve`.
- **Full Host Native Semantics**: The plugin makes no external network calls. All upstream Antigravity calls execute natively inside `codex-proxy-rs`, preserving each account's outbound proxy, OAuth refresh, account rotation/affinity, quota credits, and billing.

## Version & Platforms

| Item | Details |
| --- | --- |
| Plugin ID | `community.codex-antigravity-bridge` |
| Current Version | `0.2.3` |
| Host Compatibility | `codex-proxy-rs >=3.56.0, <4.0.0` |
| Distribution | [GitHub Releases](https://github.com/Sndeok/codex-antigravity-bridge/releases) assets (Linux `x86_64` / `aarch64`, macOS `aarch64`) |
| Runtime | `trustedProcess` |

## Installation & Setup

1. Download the plugin archive for your platform from the [latest GitHub Release](https://github.com/Sndeok/codex-antigravity-bridge/releases/latest) (e.g., for Linux x86_64: `community.codex-antigravity-bridge-0.2.3-x86_64-unknown-linux-gnu.tar.gz`).
   - For URL-based installation, paste the Release asset URL directly, e.g.:
     `https://github.com/Sndeok/codex-antigravity-bridge/releases/download/v0.2.3/community.codex-antigravity-bridge-0.2.3-x86_64-unknown-linux-gnu.tar.gz`
2. Open **Plugins** in the `codex-proxy-rs` admin UI, upload the archive (or install from URL), verify preflight checks, and enable the plugin instance (default config works out of the box).
3. **Required Step (Bindings)**: In the plugin instance's **Bindings**, attach `community.codex-antigravity-bridge.middleware` to the **`http`** stage (recommended failure policy: `delegate` or `reject`), then **Publish**.
4. Connect Codex with a Client Key authorized for Antigravity models and select your model.

> See the host [codex-proxy-rs plugin guide](https://github.com/zyycn/codex-proxy-rs/blob/main/docs/plugins.md) for general plugin management details.

## Configuration

Default configuration:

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

| Option | Description |
| --- | --- |
| `catalogCacheSeconds` | Per-Client-Key model catalog cache TTL in seconds (`0`–`300`; `0` disables caching). |
| `enableWebSocket` | Intercept `GET /v1/responses` WebSocket upgrades to bridge Antigravity models over WS. |
| `includeModels` | Optional allowlist of GenAI model IDs to bridge; empty bridges all accessible non-native-Responses GenAI models. |
| `excludeModels` | Optional blocklist of model IDs to skip bridging. |
| `injectCodexCatalog` | Inject accessible GenAI / Antigravity models into Codex's `GET /v1/models?client_version=...` response. |
| `systemInstructionMode` | `strip` (default): remove client `systemInstruction` for `v3.57+` compatibility; `move_to_user`: prepend to first user message; `preserve`: forward `systemInstruction` as-is. |

See [plugin.json](plugin.json) for the full JSON Schema.

## Checksum Verification

Each Release asset ships with a matching `.sha256` file. Place both files in the same directory and run:

```bash
sha256sum -c community.codex-antigravity-bridge-0.2.3-x86_64-unknown-linux-gnu.tar.gz.sha256
```

## Build from Source

Requires Rust `1.99.1` (and the corresponding `musl` target for static Linux builds):

```bash
rustup target add x86_64-unknown-linux-musl

# 1. Format, lint, and unit tests
cargo fmt --manifest-path backend/Cargo.toml --check
cargo clippy --manifest-path backend/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path backend/Cargo.toml

# 2. Install the matching codex-proxy-plugin-cli
cargo install --locked \
  --git https://github.com/zyycn/codex-proxy-rs.git \
  --rev 75d0d0e0f8792007d00459648dfd17655aa8a8c5 \
  codex-proxy-plugin-cli --root .tools

# 3. Build static binary and package dist/*.tar.gz + dist/*.sha256
PLUGIN_CLI="$PWD/.tools/bin/cpr-plugin" bash scripts/package.sh x86_64-unknown-linux-gnu
```

## License

Licensed under the [Apache-2.0](LICENSE) License.
