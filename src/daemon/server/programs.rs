//! Uses of a symbol in all programs of a project.
//!
//! `zls` only looks at the files of a single program, which it chooses by the file it is asked about.
//! What belongs to others is left out without a word, such as files that only the tests import. So it
//! is asked again from files that mention the symbol and are not in its answer.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::documents::SyncedDocument;
use super::handlers::requested_file;
use super::session::run_blocking;
use super::DaemonState;
use crate::daemon::languages::Language;
use crate::error::{DaemonError, Result};
use crate::ipc::IpcRequest;
use crate::lsp::client::LspClient;
use crate::lsp::encoding::Position;
use crate::lsp::masking::mask_non_code;
use crate::lsp::readiness::LoadedAnswer;
use crate::lsp::uri::{path_to_uri, uri_to_path};
use crate::tools::dependents::project_dir;
use crate::tools::rename::find_word;
use crate::tools::sources::read_source_files;

/// Time for asking again. Each question takes about a millisecond.
const TIME_LIMIT: Duration = Duration::from_secs(10);

/// What is asked about a symbol.
#[derive(Debug, Clone, Copy)]
pub(super) enum Question<'a> {
    References,
    /// Its new name.
    Rename(&'a str),
}

impl Question<'_> {
    /// Name of the answer's field with the places.
    fn field(self) -> &'static str {
        match self {
            Self::References => "references",
            Self::Rename(_) => "edit",
        }
    }

    async fn ask(self, client: &LspClient, uri: &str, at: Position) -> Result<Value> {
        match self {
            Self::References => client.references(uri, at, true).await,
            Self::Rename(new_name) => client.rename(uri, at, new_name).await,
        }
    }
}

/// Where a name begins.
type Place = (PathBuf, u64, u64);

/// A file that mentions the symbol.
struct Mention {
    path: PathBuf,
    places: Vec<Position>,
}

impl DaemonState {
    /// Adds to `answer` what it lacks about other programs than the one of `document`. Returns
    /// false if there was no time for all of them.
    pub(super) async fn ask_other_programs(
        &self,
        req: &IpcRequest,
        document: &SyncedDocument,
        symbol: &str,
        question: Question<'_>,
        answer: &mut LoadedAnswer,
    ) -> Result<bool> {
        let client = &document.session.client;
        if client.language() != Language::Zig || answer.indexing {
            return Ok(true);
        }
        let known = answer.value[question.field()].clone();
        let mut places: HashSet<Place> = places_in(&known).into_iter().collect();
        if places.is_empty() {
            return Ok(true);
        }
        let mut covered: HashSet<PathBuf> = places.iter().map(|(path, ..)| path.clone()).collect();
        let (_, root) = requested_file(req)?;
        let (file, name) = (document.path.clone(), symbol.to_string());
        let find = move || {
            Ok(mentions(
                &file,
                &root,
                name.rsplit('.').next().unwrap_or(&name),
            ))
        };
        let (mentions, mut is_complete) = run_blocking(find).await?;

        let deadline = Instant::now() + TIME_LIMIT;
        for mention in mentions {
            let uri = path_to_uri(&mention.path)?;
            if uri_to_path(&uri).is_ok_and(|path| covered.contains(&path)) {
                continue;
            }
            if Instant::now() > deadline {
                is_complete = false;
                break;
            }
            // Goes on if the request is cancelled, like `sync_requested_file`.
            let since = Some(Instant::now());
            let sync = Self::sync_file(document.session.share(), mention.path, since);
            let synced = tokio::spawn(sync);
            synced.await.map_err(DaemonError::BackgroundTask)??;
            for at in mention.places {
                let defined = client.definition(&uri, at).await?;
                if !places_in(&defined)
                    .iter()
                    .any(|place| places.contains(place))
                {
                    continue;
                }
                let more = question.ask(client, &uri, at).await?;
                let found = places_in(&more);
                // It does not know yet which program the file belongs to.
                is_complete &= !found.is_empty();
                covered.extend(found.iter().map(|(path, ..)| path.clone()));
                add_new(&mut answer.value[question.field()], &more, &places);
                places.extend(found);
                break;
            }
        }
        Ok(is_complete)
    }
}

/// Returns the files of the project around `file` that may use its `name`, and whether these are all.
fn mentions(file: &Path, root: &Path, name: &str) -> (Vec<Mention>, bool) {
    let look = |path: &Path, text: String| {
        if path == file || !Language::from_path(path).is_ok_and(|of| of == Language::Zig) {
            return None;
        }
        let places = uses_of_member(&text, name);
        (!places.is_empty()).then(|| Mention {
            path: path.to_path_buf(),
            places,
        })
    };
    let (found, mentions) = read_source_files(&project_dir(file, root), root, look);
    (mentions.into_iter().flatten().collect(), !found.truncated)
}

/// Returns where the code `text` has `name` as part of something else. Other files can only use it
/// like that.
fn uses_of_member(text: &str, name: &str) -> Vec<Position> {
    if find_word(text, name).next().is_none() {
        return Vec::new();
    }
    let code = mask_non_code(text, Language::Zig);
    let mut places = Vec::new();
    for (line, content) in (0..).zip(code.split('\n')) {
        for at in find_word(content, name) {
            if !content[..at].trim_end().ends_with('.') {
                continue;
            }
            let units = content[..at].encode_utf16().count();
            places.push(Position {
                line,
                character: u32::try_from(units).unwrap_or(u32::MAX),
            });
        }
    }
    places
}

/// Returns where the names begin that `value` is about: locations, or changes of files.
fn places_in(value: &Value) -> Vec<Place> {
    let start = |uri: &str, range: &Value| {
        let start = &range["start"];
        let (line, character) = (start["line"].as_u64()?, start["character"].as_u64()?);
        Some((uri_to_path(uri).ok()?, line, character))
    };
    let location = |value: &Value| {
        let uri = value["uri"].as_str().or(value["targetUri"].as_str())?;
        let range = value.get("range").or(value.get("targetSelectionRange"))?;
        start(uri, range)
    };
    if let Some(locations) = value.as_array() {
        return locations.iter().filter_map(location).collect();
    }
    let Some(changes) = value["changes"].as_object() else {
        return location(value).into_iter().collect();
    };
    let edits = changes.iter().flat_map(|(uri, edits)| {
        let edits = edits.as_array().into_iter().flatten();
        edits.filter_map(move |edit| start(uri, &edit["range"]))
    });
    edits.collect()
}

/// Adds what `more` has to `value`, except for what begins at one of the `known` places.
fn add_new(value: &mut Value, more: &Value, known: &HashSet<Place>) {
    let is_new = |part: &Value| {
        let places = places_in(part);
        places.iter().any(|place| !known.contains(place))
    };
    if let (Some(locations), Some(more)) = (value.as_array_mut(), more.as_array()) {
        locations.extend(more.iter().filter(|location| is_new(location)).cloned());
        return;
    }
    let Some(more) = more["changes"].as_object() else {
        return;
    };
    let Some(changes) = value["changes"].as_object_mut() else {
        return;
    };
    for (uri, edits) in more {
        let edits = edits.as_array().into_iter().flatten();
        let new =
            edits.filter(|edit| is_new(&serde_json::json!({ "uri": uri, "range": edit["range"] })));
        let new: Vec<Value> = new.cloned().collect();
        if new.is_empty() {
            continue;
        }
        let all = changes
            .entry(uri)
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(all) = all.as_array_mut() {
            all.extend(new);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn range(line: u64, character: u64) -> Value {
        json!({
            "start": { "line": line, "character": character },
            "end": { "line": line, "character": character + 3 },
        })
    }

    #[test]
    fn members_are_found_in_code_only() {
        let text = "const tax = 1; // money.tax\nconst é = money.tax(money\n    .tax(2));\n\
                    const s = \"a.tax\";\n_ = taxes.total;\n";
        let places = uses_of_member(text, "tax");
        let places: Vec<(u32, u32)> = places.iter().map(|at| (at.line, at.character)).collect();
        assert_eq!(places, [(1, 16), (2, 5)]);
    }

    #[test]
    fn answers_for_several_programs_become_one() {
        let uri = |name: &str| match cfg!(windows) {
            true => format!("file:///C:/p/{name}"),
            false => format!("file:///p/{name}"),
        };
        let (a, b) = (uri("a.zig"), uri("b.zig"));
        let mut all = json!([{ "uri": a, "range": range(1, 4) }]);
        let known: HashSet<Place> = places_in(&all).into_iter().collect();
        let more = json!([
            { "uri": a, "range": range(1, 4) },
            { "uri": b, "range": range(7, 0) },
        ]);
        add_new(&mut all, &more, &known);
        assert_eq!(all, more);

        let edit = |line| json!({ "range": range(line, 4), "newText": "new" });
        let mut all = json!({ "changes": { a.clone(): [edit(1)] } });
        let more = json!({ "changes": { a.clone(): [edit(1), edit(2)], b.clone(): [edit(3)] } });
        add_new(&mut all, &more, &known);
        assert_eq!(all, more);
        assert_eq!(places_in(&all).len(), 3);
        assert_eq!(places_in(&Value::Null), []);
    }
}
