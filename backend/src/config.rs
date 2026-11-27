use std::collections::BTreeSet;

use serde::Deserialize;

/// Codex 系统指令（`instructions` / `developer` 消息）在转成 GenAI 请求时的处理策略
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemInstructionMode {
    /// 移除 `systemInstruction`，还原 v3.55.3/v3.56.1 行为，由宿主仅注入原生 Antigravity 平台系统提示词（默认，规避 v3.57+ 触发 Google 上游 429）
    #[default]
    Strip,
    /// 移除 `systemInstruction` 并将原文本并入首条 `user` 消息前缀（保留规则同时避免在 `systemInstruction` 中拼接 Codex 提示词）
    MoveToUser,
    /// 原样保留 `systemInstruction`（由 v3.57+ 宿主前置拼接平台系统提示词）
    Preserve,
}

/// 插件运行配置（对应 `plugin.json` 中的 `configurationSchema`）
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BridgeConfig {
    /// 是否接管 `GET /v1/responses` WebSocket 升级以在 WS 模式下支持 Antigravity 模型
    #[serde(default = "default_true")]
    pub enable_web_socket: bool,
    /// 是否向 Codex 的 `GET /v1/models?client_version=...` 目录注入当前 Key 可用的 GenAI 模型
    #[serde(default = "default_true")]
    pub inject_codex_catalog: bool,
    /// 按 Client Key 缓存模型目录的秒数（0 表示不缓存）
    #[serde(default = "default_cache_seconds")]
    pub catalog_cache_seconds: u64,
    /// Codex 系统指令处理策略（默认 `strip` 以兼容 v3.57+）
    #[serde(default)]
    pub system_instruction_mode: SystemInstructionMode,
    /// 可选：仅桥接列表中的 GenAI 模型（空集合表示桥接全部非原生 Responses 的 GenAI 模型）
    #[serde(default)]
    pub include_models: BTreeSet<String>,
    /// 可选：跳过桥接的模型列表
    #[serde(default)]
    pub exclude_models: BTreeSet<String>,
}

const fn default_true() -> bool {
    true
}

const fn default_cache_seconds() -> u64 {
    15
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            enable_web_socket: true,
            inject_codex_catalog: true,
            catalog_cache_seconds: default_cache_seconds(),
            system_instruction_mode: SystemInstructionMode::default(),
            include_models: BTreeSet::new(),
            exclude_models: BTreeSet::new(),
        }
    }
}

impl BridgeConfig {
    /// 从宿主握手配置对象解析运行配置
    pub fn from_value(value: &serde_json::Value) -> Result<Self, serde_json::Error> {
        if value.is_null() {
            return Ok(Self::default());
        }
        serde_json::from_value(value.clone())
    }

    /// 判断某个 GenAI 模型是否允许被当前插件桥接
    #[must_use]
    pub fn allows_model(&self, model: &str) -> bool {
        if self.exclude_models.contains(model) {
            return false;
        }
        if self.include_models.is_empty() {
            return true;
        }
        self.include_models.contains(model)
    }
}
