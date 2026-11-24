//! Session-local selection references and MCP results for inlay hints.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use rmcp::ErrorData as McpError;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use crate::bridge::{InlayHintEntry, MAX_RETAINED_INLAY_HINTS, SelectionOrigin};

const MAX_HINT_REF_BYTES: usize = 256;

#[derive(Default)]
pub(super) struct InlayHintRefs {
    // At most 4 MiB of raw provider item JSON per MCP session.
    entries: VecDeque<(String, Arc<SelectedHint>)>,
}

pub(super) struct SelectedHint {
    pub(super) origin: Arc<SelectionOrigin>,
    pub(super) item: Box<[u8]>,
}

impl InlayHintRefs {
    pub(super) fn retain(&mut self, reference: String, selection: SelectedHint) {
        if self.entries.len() == MAX_RETAINED_INLAY_HINTS {
            self.entries.pop_front();
        }
        self.entries.push_back((reference, Arc::new(selection)));
    }

    pub(super) fn get(&self, reference: &str) -> Option<Arc<SelectedHint>> {
        self.entries
            .iter()
            .find_map(|(key, selection)| (key == reference).then(|| Arc::clone(selection)))
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ResolveInlayHintResult {
    status: ResolveStatus,
    #[schemars(required, extend("type" = ["object", "null"]))]
    hint: Option<InlayHintEntry>,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
enum ResolveStatus {
    Resolved,
    Unsupported,
}

impl ResolveInlayHintResult {
    pub(super) const fn new(hint: Option<InlayHintEntry>) -> Self {
        let status = if hint.is_some() {
            ResolveStatus::Resolved
        } else {
            ResolveStatus::Unsupported
        };
        Self { status, hint }
    }
}

pub(super) fn validate_resolve_arguments(arguments: &JsonObject) -> Result<(), McpError> {
    if arguments.len() != 2
        || !arguments
            .get("file_path")
            .and_then(Value::as_str)
            .is_some_and(|file_path| Path::new(file_path).is_absolute())
        || !arguments
            .get("hint_ref")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty() && value.len() <= MAX_HINT_REF_BYTES)
    {
        return Err(McpError::invalid_params(
            "resolve_inlay_hint requires an absolute file_path and a valid hint_ref",
            None,
        ));
    }
    Ok(())
}

pub(super) fn stale_reference() -> McpError {
    McpError::invalid_params(
        "hint_ref is stale or unavailable for this file; call get_inlay_hints again with include_targets",
        Some(serde_json::json!({"code": "stale_hint_ref"})),
    )
}
