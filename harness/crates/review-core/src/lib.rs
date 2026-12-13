//! The review loop. It does no I/O: every effect goes through a plugin trait object.
//!
//! This first loop sends the request once and passes the final answer on. The retry decision and
//! the repair turn arrive with the model chain.

use plugin_api::{PluginError, Provider, ProviderCtx, Request};

/// Sends `request` to `provider` and returns the final answer's text.
pub async fn run(
    provider: &dyn Provider,
    ctx: &ProviderCtx,
    request: &Request,
) -> Result<String, PluginError> {
    let response = provider.send(ctx, request).await?;
    Ok(response.text)
}
