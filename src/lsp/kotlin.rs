//! What is special about `kotlin-lsp` of JetBrains.
//!
//! It offers changes in a format of its own, which only it can apply, or asks for them to be
//! applied while it runs a command.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::daemon::root::is_path_within_root;
use crate::error::{CallwakeError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::data::prepare_data_dir;
use crate::lsp::uri::{display_path, uri_to_path};

/// Command that applies the change in its arguments.
const APPLY_COMMAND: &str = "applyModCommand";

/// Command that sorts the imports of a file and removes those that nothing uses.
pub const ORGANIZE_COMMAND: &str = "kotlin.organize.imports";

/// Command that returns once the project is loaded and all changes of files are taken into account.
const WAIT_COMMAND: &str = "wait-for-highwatermark";

/// Command that writes down what the project consists of, in [`EXPORTED_FILE`] of a directory.
const EXPORT_COMMAND: &str = "exportWorkspace";
const EXPORTED_FILE: &str = "workspace.json";

/// How long an answer counts that a file is in no folder with source code. A build that was changed
/// just now may say something else.
const EXPORT_LIFETIME: Duration = Duration::from_secs(3);

/// Under load, [`WAIT_COMMAND`] may overtake changes that the server was told about just before.
const RECENT_CHANGE: Duration = Duration::from_secs(2);

/// Time between two looks at a project that is still loading.
const RECHECK_INTERVAL: Duration = Duration::from_millis(100);

/// How long a server that could not import the build is kept if that may work the next time.
const RECONNECT_DELAY: Duration = Duration::from_secs(60);

/// The folders with source code of a project.
#[derive(Debug)]
pub(super) struct SourceFolders {
    folders: Vec<String>,
    /// How often the project had been loaded by then.
    loads: u64,
    read_at: Instant,
}

/// Returns the folders with source code that the server has written down.
fn source_folders(exported: &Value) -> Vec<String> {
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let modules = list(&exported["modules"]);
    let roots = modules
        .iter()
        .flat_map(|module| list(&module["contentRoots"]));
    let sources = roots.flat_map(|root| list(&root["sourceRoots"]));
    let sources = sources.filter(|source| {
        let kind = source["type"].as_str();
        !kind.is_some_and(|kind| kind.contains("resource"))
    });
    sources
        .filter_map(|source| Some(source["path"].as_str()?.to_string()))
        .collect()
}

/// Returns true if the file at `path` is in `folder`. The server writes `<HOME>/shop/src`, and only it
/// knows what it takes for the home directory.
fn is_in_folder(path: &Path, folder: &str) -> bool {
    let placeholder = folder
        .strip_prefix('<')
        .and_then(|rest| rest.split_once('>'));
    match placeholder {
        Some((_, rest)) => {
            let rest = rest.trim_start_matches('/');
            path.ancestors().skip(1).any(|dir| dir.ends_with(rest))
        }
        None => is_path_within_root(path, Path::new(folder)),
    }
}

/// Returns true if the import of the build failed because Gradle could not be reached, which is not
/// the fault of the project: its process was stopped, or it was not downloaded yet.
pub(super) fn has_lost_connection(message: &str) -> bool {
    message.starts_with("Unable to import") && message.contains(".GradleConnectionException")
}

/// Only one server at a time can use such a directory, and the one that it takes by itself may
/// belong to an editor with the same project.
pub fn initialization_options(root: &Path) -> Result<Value> {
    let data = prepare_data_dir("kotlin-lsp", root)?;
    Ok(json!({ "indexDir": display_path(&data.join("index")) }))
}

/// Returns the argument for the directory of its settings. Without it, the server makes a new one
/// among the temporary files at every start, and never deletes it.
pub fn extra_args(root: &Path, args: &[String]) -> Result<Option<String>> {
    const OPTION: &str = "--system-path";
    if args.iter().any(|arg| arg.starts_with(OPTION)) {
        return Ok(None);
    }
    let data = prepare_data_dir("kotlin-lsp", root)?;
    let path = display_path(&data.join("system"));
    Ok(Some(format!("{OPTION}={path}")))
}

/// Returns the change that `command` would make in the file `uri` with the content `text`, as a
/// `WorkspaceEdit`. `None` if it would do anything else.
pub fn offered_edit(command: &Value, uri: &str, text: &str) -> Option<Value> {
    let change = &command["arguments"][0];
    let is_text = change["kind"].as_str()?.ends_with(".UpdateFileText");
    if command["command"] != APPLY_COMMAND || !is_text {
        return None;
    }
    // It has two slashes too few on Windows.
    let file = change["fileUrl"].as_str()?.strip_prefix("file://")?;
    let file = format!("file:///{}", file.trim_start_matches('/'));
    if uri_to_path(&file).ok()? != uri_to_path(uri).ok()? {
        return None;
    }
    let edits = change["edits"].as_array()?.iter().map(|edit| {
        let range = json!({
            "start": position_at(text, edit["from"].as_u64()?)?,
            "end": position_at(text, edit["to"].as_u64()?)?
        });
        Some(json!({ "range": range, "newText": edit["text"].as_str()? }))
    });
    let edits: Vec<Value> = edits.collect::<Option<_>>()?;
    Some(json!({ "changes": { uri: edits } }))
}

/// Turns an offset in UTF-16 units into a position. Any end of a line counts as one.
fn position_at(text: &str, offset: u64) -> Option<Value> {
    let (mut line, mut character, mut left) = (0, 0, offset);
    let mut chars = text.chars().peekable();
    while left > 0 {
        let c = chars.next()?;
        if c == '\r' && chars.peek() == Some(&'\n') {
            continue;
        }
        let units = c.len_utf16() as u64;
        left = left.checked_sub(units)?;
        character += units;
        if matches!(c, '\n' | '\r') {
            (line, character) = (line + 1, 0);
        }
    }
    Some(json!({ "line": line, "character": character }))
}

impl LspClient {
    /// Ends a server that could not import the build because it did not reach Gradle, so that a new
    /// one tries again. It would not do so on its own. If that goes on, it is not done all the time.
    pub(super) fn check_connection(&self) -> Result<()> {
        let is_lost = self.progress().has_lost_connection();
        if is_lost && self.initialized_at().elapsed() > RECONNECT_DELAY {
            return Err(self.give_up("the connection to Gradle was lost during the import"));
        }
        Ok(())
    }

    /// Returns true if the file at `uri` is in no folder with source code. The server finds no error
    /// in its types then, without saying so.
    pub(super) async fn is_outside_kotlin_sources(&self, uri: &str) -> Result<bool> {
        let file = uri_to_path(uri)?;
        // Scripts can be anywhere.
        if file.extension().is_none_or(|extension| extension != "kt") {
            return Ok(false);
        }
        let loads = self.progress().settle_count();
        let holds = |known: &SourceFolders| {
            let mut folders = known.folders.iter();
            folders.any(|folder| is_in_folder(&file, folder))
        };
        let mut known = self.source_folders().lock().await;
        if let Some(known) = known.as_ref().filter(|known| known.loads == loads) {
            let is_inside = holds(known);
            if is_inside || known.read_at.elapsed() < EXPORT_LIFETIME {
                return Ok(!is_inside);
            }
        }
        let dir = prepare_data_dir("kotlin-lsp", self.root())?.join("workspace");
        fs::create_dir_all(&dir)?;
        let exported = dir.join(EXPORTED_FILE);
        let _ = fs::remove_file(&exported);
        let params = json!({ "command": EXPORT_COMMAND, "arguments": [display_path(&dir)] });
        match self.request("workspace/executeCommand", params).await {
            Ok(_) => {}
            // Not every version has it.
            Err(CallwakeError::LspRpc { .. }) => return Ok(false),
            Err(err) => return Err(err),
        }
        let text = fs::read_to_string(&exported).unwrap_or_default();
        let folders = source_folders(&serde_json::from_str(&text).unwrap_or_default());
        if folders.is_empty() {
            return Ok(false);
        }
        let read = known.insert(SourceFolders {
            folders,
            loads,
            read_at: Instant::now(),
        });
        Ok(!holds(read))
    }

    /// Waits until the server knows the project and all changes. Returns false if that takes until
    /// `deadline`.
    ///
    /// For seconds after it has reported to be done with loading, it finds no errors in anything.
    pub(crate) async fn settle_kotlin(&self, deadline: Instant) -> Result<bool> {
        let is_recent = |at: Instant| at.elapsed() < RECENT_CHANGE;
        let mut rounds = if self.told_at().is_some_and(is_recent) {
            2
        } else {
            1
        };
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            let params = json!({ "command": WAIT_COMMAND, "arguments": [] });
            let method = "workspace/executeCommand";
            match self.request_within(method, params, left).await {
                Ok(state) if state["importPending"] == true => {}
                Ok(_) => rounds -= 1,
                // Not every version has it.
                Err(CallwakeError::LspRpc { .. }) if self.progress().has_running_work() => {}
                Err(CallwakeError::LspRpc { .. }) => return Ok(true),
                Err(CallwakeError::Timeout(_)) => return Ok(false),
                Err(err) => return Err(err),
            }
            if rounds == 0 {
                return Ok(true);
            }
            tokio::time::sleep(RECHECK_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_with_source_code_are_read() {
        let exported = json!({ "modules": [
            { "name": "shop", "contentRoots": [{ "path": "/shop" }] },
            { "name": "shop.main", "contentRoots": [{ "path": "/shop/src/main", "sourceRoots": [
                { "path": "/shop/src/main/kotlin", "type": "java-source" },
                { "path": "/shop/src/main/resources", "type": "java-resource" }
            ] }] },
            { "name": "shop.test", "contentRoots": [{ "path": "/shop/src/test", "sourceRoots": [
                { "path": "/shop/src/test/kotlin", "type": "java-test" }
            ] }] }
        ] });
        let folders = source_folders(&exported);
        let expected = ["/shop/src/main/kotlin", "/shop/src/test/kotlin"];
        assert_eq!(folders, expected);
        assert!(source_folders(&Value::Null).is_empty());

        let file = Path::new("/home/me/shop/src/main/kotlin/a/Cart.kt");
        for folder in [
            "/home/me/shop/src/main/kotlin",
            "<HOME>/shop/src/main/kotlin",
            "<HOME>/me/shop/src/main/kotlin",
        ] {
            assert!(is_in_folder(file, folder), "{folder}");
        }
        for folder in ["/shop/src/main/kotlin", "<HOME>/shop/src/test/kotlin"] {
            assert!(!is_in_folder(file, folder), "{folder}");
        }
    }

    #[test]
    fn lost_connections_are_no_fault_of_the_project() {
        let message = |cause: &str| {
            format!(
                "Unable to import a Gradle project: java.util.concurrent.ExecutionException: \
                 org.gradle.tooling.{cause}: Could not run phased build action using connection to \
                 Gradle distribution 'https://services.gradle.org/distributions/gradle-9.8.2-bin.zip'"
            )
        };
        assert!(has_lost_connection(&message("GradleConnectionException")));
        let broken = "Unable to import a Gradle project: java.util.concurrent.ExecutionException: \
                      org.gradle.tooling.BuildActionFailureException: The supplied phased action \
                      failed with an exception.";
        assert!(!has_lost_connection(broken));
    }

    #[test]
    fn offered_changes_are_translated() {
        let root = if cfg!(windows) { "C:/" } else { "/" };
        let uri = format!("file:///{}shop/Cart.kt", root.trim_start_matches('/'));
        let command = |kind: &str, file: &str| {
            let edits = json!([{ "from": 14, "to": 16, "text": "import shop.tax.total\n" }]);
            let change = json!({ "kind": kind, "fileUrl": file, "edits": edits });
            json!({ "command": "applyModCommand", "arguments": [change, {}] })
        };
        let file = format!("file://{root}shop/Cart.kt");
        let text = "package shop\r\n\r\n\u{1F600}\r\nclass Cart\r\n";
        let edit = offered_edit(&command("a.UpdateFileText", &file), &uri, text).unwrap();
        let expected = json!({
            "start": { "line": 2, "character": 0 }, "end": { "line": 2, "character": 2 }
        });
        assert_eq!(edit["changes"][&uri][0]["range"], expected);

        let other = format!("file://{root}shop/Price.kt");
        for (kind, file) in [("a.CreateFile", &file), ("a.UpdateFileText", &other)] {
            assert_eq!(offered_edit(&command(kind, file), &uri, text), None);
        }
        assert_eq!(
            position_at("a\nb", 2),
            Some(json!({ "line": 1, "character": 0 }))
        );
        assert_eq!(position_at("a\nb", 4), None);
    }
}
