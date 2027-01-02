//! What is special about `svelte-language-server`.
//!
//! It compiles a component with the version of Svelte that the project has installed, and with the
//! project's own configuration, which is a program. Without that, it only finds the errors of
//! TypeScript in it.

use serde_json::json;

use crate::daemon::registry::ResolvedServer;
use crate::daemon::trust::WorkspaceTrust;
use crate::error::{CallwakeError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::launch::Launch;

pub fn configure(server: &ResolvedServer, launch: &mut Launch) {
    let is_trusted = server.trust.as_ref().is_none_or(WorkspaceTrust::is_trusted);
    launch.options = json!({ "isTrusted": is_trusted, "configuration": {} });
    if !is_trusted {
        launch.gap = Some(
            "errors that only the compiler of Svelte finds are missing, because the project is not \
             in trusted_workspaces"
                .to_string(),
        );
    }
}

impl LspClient {
    /// Makes the server show others the new version of the open component at `uri`. It would only do
    /// so after a second, or once it is asked about the component itself.
    pub(crate) async fn show_svelte_change(&self, uri: &str) -> Result<()> {
        let params = json!({ "textDocument": { "uri": uri } });
        match self.request("textDocument/foldingRange", params).await {
            Err(CallwakeError::ServerExited(reason)) => Err(CallwakeError::ServerExited(reason)),
            // Also fails for a component that cannot be read.
            _ => Ok(()),
        }
    }
}
