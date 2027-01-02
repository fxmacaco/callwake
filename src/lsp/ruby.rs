//! What is special about the servers for Ruby.
//!
//! `ruby-lsp` knows the syntax and the rules of RuboCop, but no types. Projects that have them use
//! Sorbet, which is a server itself.

use std::fs;
use std::path::Path;
use std::time::Instant;

use serde_json::json;

use crate::daemon::trust::WorkspaceTrust;
use crate::error::Result;
use crate::lsp::client::LspClient;
use crate::lsp::data::prepare_data_dir;
use crate::lsp::launch::Launch;
use crate::lsp::uri::display_path;

/// File that every project with Sorbet has.
pub const SORBET_CONFIG: &str = "sorbet/config";

/// Files that name the libraries of a project.
const GEMFILES: [&str; 2] = ["Gemfile", "gems.rb"];

/// Returns true if the types of the project are checked by Sorbet.
pub fn uses_sorbet(trust: &WorkspaceTrust) -> bool {
    trust
        .dirs()
        .iter()
        .any(|dir| dir.join(SORBET_CONFIG).is_file())
}

/// Notification that comes back with the same number once everything before it was handled.
pub const FENCE_METHOD: &str = "sorbet/fence";

/// Without being told which libraries to use, the server makes a list of its own in the project, and
/// installs them.
pub fn configure(root: &Path, launch: &mut Launch) -> Result<()> {
    let mut own = GEMFILES.iter().map(|name| root.join(name));
    let gemfile = match own.find(|gemfile| gemfile.is_file()) {
        Some(gemfile) => gemfile,
        None => {
            let gemfile = prepare_data_dir("ruby-lsp", root)?.join("Gemfile");
            if !gemfile.is_file() {
                fs::write(&gemfile, "")?;
            }
            gemfile
        }
    };
    launch.set_env("BUNDLE_GEMFILE", display_path(&gemfile));
    launch.options = json!({ "experimentalFeaturesEnabled": false });
    Ok(())
}

impl LspClient {
    /// Waits until Sorbet has checked everything that it was told before. Returns false if that
    /// takes until `deadline`.
    pub(crate) async fn pass_sorbet_fence(&self, deadline: Instant) -> Result<bool> {
        let number = {
            let mut number = self.fence().lock().await;
            *number += 1;
            self.notify(FENCE_METHOD, json!(*number)).await?;
            *number
        };
        self.await_mark(number, deadline).await
    }
}
