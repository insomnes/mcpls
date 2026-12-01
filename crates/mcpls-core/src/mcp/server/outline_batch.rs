//! Compose bounded first pages without changing the single-file continuation.

use std::vec::IntoIter;

use futures::{StreamExt, stream};
use rmcp::model::{CallToolResponse, CallToolResult};
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::batch::{file_paths, workspace_invalidated};
use super::{
    DocumentOutlineParams, DocumentOutlineResult, KindFilterField, McpError, McplsServer,
    ToolRouter, client_input_error, parse_kind_filter,
};
use crate::bridge::{OutlineSymbol, WorkspaceQuery};
use crate::config::ToolKind;
use crate::dispatcher::DispatchError;

const RESULT_BYTES: usize = 128 * 1024;
const MAX_ERROR_MESSAGE_BYTES: usize = 512;
const SHORT_HINT: &str = "Search for the symbol's own name without its container.";

pub(super) fn parse(
    arguments: &Map<String, Value>,
) -> Result<Option<(Vec<String>, DocumentOutlineParams)>, McpError> {
    let single = arguments.contains_key("file_path");
    let batch = arguments.get("file_paths");
    if single == batch.is_some() {
        return Err(McpError::invalid_params(
            "provide exactly one of file_path or file_paths",
            None,
        ));
    }
    let Some(batch) = batch else { return Ok(None) };
    let paths = file_paths(batch)?;
    if arguments.contains_key("source_revision") || arguments.contains_key("runtime_generation") {
        return Err(McpError::invalid_params(
            "file_paths accepts first pages only; omit source_revision and runtime_generation",
            None,
        ));
    }
    // Decode the shared options with the single-file defaults and types.
    let mut probe = arguments.clone();
    probe.remove("file_paths");
    probe.insert("file_path".into(), json!("/outline-envelope"));
    let params: DocumentOutlineParams = serde_json::from_value(Value::Object(probe))
        .map_err(|error| McpError::invalid_params(error.to_string(), None))?;
    if params.offset != 0 {
        return Err(McpError::invalid_params(
            "file_paths accepts only offset 0",
            None,
        ));
    }
    parse_kind_filter(params.kind_filter.clone(), KindFilterField::KindFilter)?;
    if let Some(query) = &params.query {
        WorkspaceQuery::new(query).map_err(client_input_error)?;
    }
    if !(1..=200).contains(&params.limit) {
        return Err(client_input_error(crate::error::Error::InvalidToolLimit {
            max: 200,
        }));
    }
    Ok(Some((paths, params)))
}

impl McplsServer {
    pub(super) async fn outline_batch(
        &self,
        paths: Vec<String>,
        params: DocumentOutlineParams,
    ) -> Result<CallToolResponse, McpError> {
        let (lease, read_paths) = self.acquire_batch_workspace(&paths).await?;
        let resident = lease.as_ref().map(|lease| &lease.resident);
        let invalidated = resident.map_or_default(|resident| resident.cancel());
        let generation = resident.map(|resident| resident.generation.as_str());
        // The MCP handler races this entire future against request cancellation.
        // Dropping the stream also drops every in-flight LSP request.
        tokio::select! {
            biased;
            () = invalidated.cancelled() => Err(workspace_invalidated()),
            result = async {
                let runtime = if let Some(lease) = &lease {
                    Some(self.runtime_session(lease).await?)
                } else {
                    None
                };
                let server = runtime.as_deref().unwrap_or(self);
                let results = stream::iter(paths.into_iter().zip(read_paths).enumerate())
                    .map(|(input_index, (file_path, path))| {
                        let params = DocumentOutlineParams { file_path: path, ..params.clone() };
                        async move {
                            let result = async {
                                if let (Some(dispatcher), Some(resident)) =
                                    (&self.dispatcher, resident)
                                {
                                    dispatcher
                                        .validate(resident)
                                        .await
                                        .map_err(DispatchError::wire)?;
                                    resident
                                        .demand(
                                            dispatcher,
                                            Some(&params.file_path),
                                            false,
                                            Some(ToolKind::DocumentSymbols),
                                        )
                                        .await
                                        .map_err(DispatchError::wire)?;
                                }
                                server.read_document_outline(params).await
                            }
                            .await;
                            let outcome = match result {
                                Ok(page) => BatchOutcome::Ok {
                                    outline: BatchOutline::new(page, generation),
                                },
                                Err(error) => error.into(),
                            };
                            BatchItem { input_index, file_path, outcome }
                        }
                    })
                    .buffered(4)
                    .collect()
                    .await;
                let mut batch = BatchResponse { results, truncated: false };
                batch.fit()?;
                if let (Some(dispatcher), Some(resident)) = (&self.dispatcher, resident) {
                    dispatcher.validate(resident).await.map_err(DispatchError::wire)?;
                }
                let value = serde_json::to_value(batch).map_err(|error| serialization_error(&error))?;
                Ok(CallToolResult::structured(value).into())
            } => result,
        }
    }
}

#[derive(Serialize)]
struct BatchResponse<'a> {
    results: Vec<BatchItem<'a>>,
    truncated: bool,
}

#[derive(Serialize)]
struct BatchItem<'a> {
    input_index: usize,
    file_path: String,
    #[serde(flatten)]
    outcome: BatchOutcome<'a>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum BatchOutcome<'a> {
    Ok {
        outline: BatchOutline<'a>,
    },
    Error {
        code: i32,
        message: String,
        retryable: bool,
    },
}

impl From<McpError> for BatchOutcome<'_> {
    fn from(error: McpError) -> Self {
        Self::Error {
            code: error.code.0,
            message: crate::util::truncate_string(
                error.message.into_owned(),
                MAX_ERROR_MESSAGE_BYTES,
            ),
            retryable: error
                .data
                .as_ref()
                .and_then(|data| data.get("retryable"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }
}

#[derive(Serialize)]
struct BatchOutline<'a> {
    #[serde(flatten)]
    page: DocumentOutlineResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_generation: Option<&'a str>,
    #[serde(skip)]
    entries: IntoIter<OutlineSymbol>,
    #[serde(skip)]
    omitted: bool,
    #[serde(skip)]
    full_hint: Option<String>,
}

impl<'a> BatchOutline<'a> {
    fn new(mut page: DocumentOutlineResult, runtime_generation: Option<&'a str>) -> Self {
        let entries = std::mem::take(&mut page.symbols).into_iter();
        // Keep the observed revision and reserve the longer JSON state:
        // false is longer than true, and null is longer than any batch offset.
        let omitted = std::mem::replace(&mut page.truncated, false);
        page.next_offset = None;
        let full_hint = page.next_action.take();
        if full_hint.is_some() {
            page.next_action = Some(SHORT_HINT.to_owned());
        }
        Self {
            page,
            runtime_generation,
            entries,
            omitted,
            full_hint,
        }
    }
}

impl BatchResponse<'_> {
    fn fit(&mut self) -> Result<(), McpError> {
        // Paths, item errors, continuation fields and short hints all fit
        // before any symbol is added, by the encoded path and message bounds.
        let mut bytes = encoded_len(self)?;
        loop {
            let mut retained = false;
            for item in &mut self.results {
                let BatchOutcome::Ok { outline } = &mut item.outcome else {
                    continue;
                };
                if let Some(entry) = outline.entries.next() {
                    let symbols = &mut outline.page.symbols;
                    let added =
                        encoded_len(&entry)?.saturating_add(usize::from(!symbols.is_empty()));
                    let expanded = bytes.saturating_add(added);
                    if expanded <= RESULT_BYTES {
                        symbols.push(entry);
                        bytes = expanded;
                        retained = true;
                    } else {
                        // Each returned page must remain a prefix of its outline.
                        outline.omitted = true;
                        outline.entries = Vec::new().into_iter();
                    }
                }
            }
            if !retained {
                break;
            }
        }
        for item in &mut self.results {
            if let BatchOutcome::Ok { outline } = &mut item.outcome {
                let page = &mut outline.page;
                self.truncated |= outline.omitted;
                page.truncated = outline.omitted;
                page.next_offset = outline.omitted.then_some(page.symbols.len());
                if !outline.omitted {
                    page.source_revision = None;
                }
            }
        }
        // Restore the detailed recovery hint if it fits after symbol allocation.
        let mut bytes = encoded_len(self)?;
        let short_hint_bytes = encoded_len(&SHORT_HINT)?;
        for item in &mut self.results {
            if let BatchOutcome::Ok { outline } = &mut item.outcome
                && let Some(hint) = outline.full_hint.take()
            {
                let expanded = bytes
                    .saturating_sub(short_hint_bytes)
                    .saturating_add(encoded_len(&hint)?);
                if expanded <= RESULT_BYTES {
                    bytes = expanded;
                    outline.page.next_action = Some(hint);
                }
            }
        }
        Ok(())
    }
}

fn encoded_len(value: &impl Serialize) -> Result<usize, McpError> {
    serde_json::to_vec(value)
        .map(|json| json.len())
        .map_err(|error| serialization_error(&error))
}

fn serialization_error(error: &serde_json::Error) -> McpError {
    McpError::internal_error(error.to_string(), None)
}

pub(super) fn shape_schema(router: &mut ToolRouter<McplsServer>) {
    let Some(route) = router.map.get_mut("get_document_outline") else {
        return;
    };
    let input = std::sync::Arc::make_mut(&mut route.attr.input_schema);
    input.remove("required");
    // Keep every input field on the object for clients that render only the
    // branches of a top-level union.
    input.insert("if".into(), json!({"required":["file_paths"]}));
    input.insert(
        "then".into(),
        json!({
            "additionalProperties":false,
            "properties":{"file_paths":{},"include_targets":{},"kind_filter":{},"limit":{},
                          "offset":{"const":0},"query":{}}
        }),
    );
    input.insert("else".into(), json!({"required":["file_path"]}));
    if let Some(properties) = input.get_mut("properties").and_then(Value::as_object_mut) {
        properties.insert("file_paths".into(), json!({"type":"array","minItems":1,"maxItems":32,"items":{"type":"string","minLength":1,"maxLength":4096}}));
    }
    if let Some(output) = &mut route.attr.output_schema {
        let mut single = (**output).clone();
        let mut definitions = single
            .remove("$defs")
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        definitions.insert("DocumentOutline".into(), Value::Object(single));
        let single = json!({"$ref":"#/$defs/DocumentOutline"});
        let batch = json!({
            "type":"object","required":["results","truncated"],"properties":{
                "truncated":{"type":"boolean"},
                "results":{"type":"array","items":{"oneOf":[
                    {"type":"object","required":["input_index","file_path","status","outline"],
                     "properties":{"input_index":{"type":"integer","minimum":0},"file_path":{"type":"string"},
                        "status":{"const":"ok"},"outline":single}},
                    {"type":"object","required":["input_index","file_path","status","code","message","retryable"],
                     "properties":{"input_index":{"type":"integer","minimum":0},"file_path":{"type":"string"},
                        "status":{"const":"error"},"code":{"type":"integer"},"message":{"type":"string"},
                        "retryable":{"type":"boolean"}}}
                ]}}
            }
        });
        if let Value::Object(shaped) =
            json!({"type":"object","$defs":definitions,"anyOf":[single,batch]})
        {
            *output = std::sync::Arc::new(shaped);
        }
    }
}
