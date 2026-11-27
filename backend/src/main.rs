use codex_antigravity_bridge::{PLUGIN_ID, config::BridgeConfig, manifest, plugin};
use gateway_plugin_sdk::client::{PluginSession, SessionConfig, SessionError};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let session = PluginSession::accept(
        tokio::io::stdin(),
        tokio::io::stdout(),
        SessionConfig::default(),
    )
    .await?;
    let manifest = manifest()?;
    if session.handshake().plugin_id != PLUGIN_ID
        || session.handshake().contributes != manifest.contributes
    {
        return Err(SessionError::Handshake.into());
    }
    let config = BridgeConfig::from_value(&session.handshake().configuration)
        .map_err(|_| SessionError::Handshake)?;
    session.run(plugin(config)?).await?;
    Ok(())
}
