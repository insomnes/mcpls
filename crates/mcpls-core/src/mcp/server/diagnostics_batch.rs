//! Bounded composition of the existing per-file diagnostics read.

use futures::{StreamExt, stream};
use serde_json::{Map, Value, json};

use super::batch::{file_paths, workspace_invalidated};
use super::{DiagnosticsParams, DiagnosticsResponse, McpError, McplsServer, ToolRouter};
use crate::dispatcher::DispatchError;
use crate::mcp::parameters::Parameters;

const RESULT_BYTES: usize = 131_072;
const DIAGNOSTIC_BYTES: usize = 8_192;

fn invalid(message: &str) -> McpError {
    McpError::invalid_params(message.to_owned(), None)
}

/// Validate the complete envelope before workspace selection can start a backend.
pub(super) fn paths(arguments: &Map<String, Value>) -> Result<Option<Vec<String>>, McpError> {
    let single = arguments.contains_key("file_path");
    let batch = arguments.contains_key("file_paths");
    if single == batch {
        return Err(invalid("provide exactly one of file_path or file_paths"));
    }
    if single {
        serde_json::from_value::<DiagnosticsParams>(Value::Object(arguments.clone()))
            .map_err(|_| invalid("invalid diagnostics parameters"))?;
        return Ok(None);
    }
    if arguments
        .keys()
        .any(|key| !matches!(key.as_str(), "file_paths" | "context" | "include_related"))
    {
        return Err(invalid("unknown diagnostics parameter"));
    }
    // Validate optional fields with the same decoder used for a single path.
    let mut probe = arguments.clone();
    probe.remove("file_paths");
    probe.insert("file_path".into(), json!("/diagnostics-envelope"));
    serde_json::from_value::<DiagnosticsParams>(Value::Object(probe))
        .map_err(|_| invalid("invalid diagnostics parameters"))?;
    file_paths(&arguments["file_paths"]).map(Some)
}

impl McplsServer {
    pub(super) async fn diagnostics_batch(
        &self,
        paths: Vec<String>,
        arguments: &Map<String, Value>,
        cancelled: &tokio_util::sync::CancellationToken,
    ) -> Result<rmcp::model::CallToolResponse, McpError> {
        let (lease, read_paths) = self.acquire_batch_workspace(&paths).await?;
        let runtime_server = if let Some(lease) = &lease {
            Some(self.runtime_session(lease).await?)
        } else {
            None
        };
        let server = runtime_server.as_deref().unwrap_or(self);
        let resident = lease.as_ref().map(|lease| &lease.resident);
        let invalidated = resident.map_or_default(|resident| resident.cancel());
        let context = arguments.get("context").cloned();
        let include_related = arguments
            .get("include_related")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let input_count = paths.len();
        let reads = stream::iter(paths.into_iter().zip(read_paths).enumerate().map(
            |(index, (path, path_buf))| {
                let context = context.clone();
                async move {
                    if cancelled.is_cancelled() || invalidated_for(resident) {
                        return Err(workspace_invalidated());
                    }
                    let result = async {
                        if let (Some(dispatcher), Some(resident)) = (&self.dispatcher, resident) {
                            dispatcher
                                .validate(resident)
                                .await
                                .map_err(DispatchError::wire)?;
                            resident
                                .demand(
                                    dispatcher,
                                    Some(&path_buf),
                                    false,
                                    Some(crate::config::ToolKind::Diagnostics),
                                )
                                .await
                                .map_err(DispatchError::wire)?;
                        }
                        let mut params = Map::from_iter([
                            ("file_path".into(), json!(path_buf)),
                            ("include_related".into(), json!(include_related)),
                        ]);
                        if let Some(context) = context {
                            params.insert("context".into(), context);
                        }
                        let params = serde_json::from_value(Value::Object(params))
                            .map_err(|_| invalid("invalid diagnostics parameters"))?;
                        let report = server.get_diagnostics(Parameters(params)).await?;
                        Ok(report.0)
                    }
                    .await;
                    Ok((index, path, result))
                }
            },
        ))
        .buffered(4);
        tokio::pin!(reads);
        let mut outcomes = Vec::with_capacity(input_count);
        loop {
            let next = tokio::select! {
                biased;
                () = invalidated.cancelled() => return Err(workspace_invalidated()),
                () = cancelled.cancelled() => return Err(invalid("diagnostics batch cancelled")),
                next = reads.next() => next,
            };
            let Some(outcome) = next else { break };
            outcomes.push(outcome?);
        }
        if let (Some(dispatcher), Some(resident)) = (&self.dispatcher, resident) {
            dispatcher
                .validate(resident)
                .await
                .map_err(DispatchError::wire)?;
        }
        let bounded = serde_json::to_value(bound_results(outcomes)?)
            .map_err(|error| serialization_error(&error))?;
        Ok(rmcp::model::CallToolResult::structured(bounded).into())
    }
}

fn invalidated_for(resident: Option<&std::sync::Arc<crate::dispatcher::Resident>>) -> bool {
    resident.is_some_and(|resident| resident.cancel().is_cancelled())
}

type Outcome = (usize, String, Result<DiagnosticsResponse, McpError>);

#[derive(serde::Serialize)]
struct BatchResponse {
    results: Vec<BatchItem>,
    truncated: bool,
}

#[derive(serde::Serialize)]
struct BatchItem {
    input_index: usize,
    file_path: String,
    truncated: bool,
    #[serde(flatten)]
    outcome: BatchOutcome,
}

#[derive(serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum BatchOutcome {
    Ok {
        report: DiagnosticsResponse,
        omitted_diagnostics: usize,
    },
    Error {
        error: BatchError,
    },
}

#[derive(serde::Serialize)]
struct BatchError {
    code: i32,
    message: String,
    retryable: bool,
}

fn serialization_error(error: &serde_json::Error) -> McpError {
    McpError::internal_error(error.to_string(), None)
}

fn bound_results(outcomes: Vec<Outcome>) -> Result<BatchResponse, McpError> {
    let mut retained = Vec::new();
    let mut results = Vec::new();
    for (input_index, file_path, outcome) in outcomes {
        let (outcome, truncated, diagnostics) = match outcome {
            Ok(mut report) => {
                let diagnostics = std::mem::take(&mut report.result.diagnostics);
                (
                    BatchOutcome::Ok {
                        omitted_diagnostics: diagnostics.len(),
                        report,
                    },
                    false,
                    diagnostics,
                )
            }
            Err(error) => {
                let retryable = error
                    .data
                    .as_ref()
                    .and_then(|data| data.get("retryable"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut wire = BatchError {
                    code: error.code.0,
                    message: error.message.into_owned(),
                    retryable,
                };
                // Bound clipping work before measuring escaped JSON.
                let mut truncated = if let Some((offset, _)) = wire.message.char_indices().nth(1024)
                {
                    wire.message.truncate(offset);
                    true
                } else {
                    false
                };
                while serde_json::to_vec(&wire)
                    .map_err(|error| serialization_error(&error))?
                    .len()
                    > 1024
                {
                    wire.message.pop();
                    truncated = true;
                }
                (BatchOutcome::Error { error: wire }, truncated, Vec::new())
            }
        };
        results.push(BatchItem {
            input_index,
            file_path,
            truncated,
            outcome,
        });
        retained.push(diagnostics);
    }
    let mut batch = BatchResponse {
        results,
        truncated: false,
    };
    // false occupies more bytes than true, and initial omission counts can only
    // shrink. Reserve all association/report/error metadata before diagnostics.
    let mut bytes = serde_json::to_vec(&batch)
        .map_err(|error| serialization_error(&error))?
        .len();
    let mut total = 0_usize;
    for (item, diagnostics) in batch.results.iter_mut().zip(retained) {
        if let BatchOutcome::Ok {
            report,
            omitted_diagnostics,
        } = &mut item.outcome
        {
            for mut diagnostic in diagnostics {
                let count = report.result.diagnostics.len();
                if count == 100 || total == 256 {
                    continue;
                }
                let related = diagnostic.related.take();
                let size = serde_json::to_vec(&diagnostic)
                    .map_err(|error| serialization_error(&error))?
                    .len();
                let added = size.saturating_add(usize::from(count > 0));
                if size > DIAGNOSTIC_BYTES || bytes.saturating_add(added) > RESULT_BYTES {
                    continue;
                }
                diagnostic.related = related;
                report.result.diagnostics.push(diagnostic);
                *omitted_diagnostics = omitted_diagnostics.saturating_sub(1);
                total = total.saturating_add(1);
                bytes = bytes.saturating_add(added);
            }
            item.truncated = *omitted_diagnostics > 0;
        }
    }
    batch.truncated = batch.results.iter().any(|item| item.truncated);
    bound_related(&mut batch, bytes)?;
    Ok(batch)
}

// Spend the remaining budget only after selecting all compact primaries.
fn bound_related(batch: &mut BatchResponse, mut bytes: usize) -> Result<(), McpError> {
    for item in &mut batch.results {
        if let BatchOutcome::Ok { report, .. } = &mut item.outcome {
            for diagnostic in &mut report.result.diagnostics {
                let Some(related) = diagnostic.related.take() else {
                    continue;
                };
                let size = serde_json::to_vec(&diagnostic)
                    .map_err(|error| serialization_error(&error))?
                    .len();
                let budget = DIAGNOSTIC_BYTES
                    .saturating_sub(size)
                    .min(RESULT_BYTES.saturating_sub(bytes));
                if let Some((fitted, added)) = related.fit(budget) {
                    diagnostic.related = Some(fitted);
                    bytes = bytes.saturating_add(added);
                }
            }
        }
    }
    Ok(())
}

pub(super) fn shape_schema(router: &mut ToolRouter<McplsServer>) {
    let Some(route) = router.map.get_mut("get_diagnostics") else {
        return;
    };
    let mut input = (*route.attr.input_schema).clone();
    input.remove("required");
    input.insert(
        "oneOf".into(),
        json!([{"required":["file_path"]},{"required":["file_paths"]}]),
    );
    let Some(properties) = input.get_mut("properties").and_then(Value::as_object_mut) else {
        return;
    };
    properties.insert("file_paths".into(), json!({"type":"array","minItems":1,"maxItems":32,"items":{"type":"string","minLength":1,"maxLength":4096,"pattern":"^/"}}));
    route.attr.input_schema = std::sync::Arc::new(input);
    if let Some(output) = &mut route.attr.output_schema {
        let mut single = (**output).clone();
        let mut definitions = single
            .remove("$defs")
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        let batch = json!({"type":"object","required":["results","truncated"],"properties":{"truncated":{"type":"boolean"},"results":{"type":"array","items":{"type":"object","required":["input_index","file_path","status","truncated"],"properties":{"input_index":{"type":"integer","minimum":0},"file_path":{"type":"string"},"status":{"enum":["ok","error"]},"truncated":{"type":"boolean"},"omitted_diagnostics":{"type":"integer","minimum":0},"report":{"$ref":"#/$defs/DiagnosticsReport"},"error":{"type":"object","required":["code","message","retryable"],"properties":{"code":{"type":"integer"},"message":{"type":"string"},"retryable":{"type":"boolean"}}}},"oneOf":[{"required":["report","omitted_diagnostics"],"not":{"required":["error"]},"properties":{"status":{"const":"ok"}}},{"required":["error"],"not":{"required":["report"]},"properties":{"status":{"const":"error"}}}]}}}});
        definitions.insert("DiagnosticsReport".into(), Value::Object(single));
        if let Value::Object(shaped) = json!({"type":"object","$defs":definitions,"anyOf":[{"$ref":"#/$defs/DiagnosticsReport"},batch]})
        {
            *output = std::sync::Arc::new(shaped);
        }
    }
}
