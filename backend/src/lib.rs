pub mod bridge;
pub mod catalog;
pub mod config;
pub mod continuation;
pub mod translate;
pub mod websocket;

use std::sync::Arc;

use gateway_plugin_sdk::{
    Manifest, ManifestError,
    client::{AuthorError, ComposedPlugin, PluginBuilder},
};

use crate::{
    bridge::{BridgeHttpCall, BridgeState, handle_http},
    config::BridgeConfig,
};

pub const PLUGIN_ID: &str = "community.codex-antigravity-bridge";

/// 读取并规范化内嵌的 `plugin.json`
pub fn manifest() -> Result<Manifest, ManifestError> {
    Manifest::from_author_slice(include_bytes!("../../plugin.json"))
}

/// 组装 HTTP 中间件桥接插件
pub fn plugin(config: BridgeConfig) -> Result<ComposedPlugin, AuthorError> {
    let state = Arc::new(BridgeState::new(config));
    PluginBuilder::from_json(include_bytes!("../../plugin.json"))?
        .middleware(move |call: BridgeHttpCall| {
            let state = Arc::clone(&state);
            async move { handle_http(state, call).await }
        })?
        .build()
}
