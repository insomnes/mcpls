//! Fresh workspace pulls, independent of the document diagnostic cache.

use lsp_types::{
    Code, DiagnosticOptions, DiagnosticProvider, Message, Uri, WorkspaceDiagnosticParams,
    WorkspaceDiagnosticReport, WorkspaceDiagnosticRequest, WorkspaceDocumentDiagnosticReport,
};
use schemars::JsonSchema;
use serde::Serialize;

use super::Translator;
use super::dto::{MAX_POSITION_VALUE, Position};
use super::encoding_ctx::line_read_budget;
use crate::bridge::encoding::{PositionEncoding, ServerColumn};
use crate::bridge::{
    ClientPath, DocumentTracker, Utf16Column, WorkspacePath, WorkspaceRoots, uri_to_path,
};
use crate::config::ServerId;
use crate::error::{Error, Result};
use crate::redaction::Redactions;
use crate::util::lock_std;

const MAX_DIAGNOSTICS: usize = 256;
const MAX_BYTES: usize = 131_072;

#[derive(Clone, Copy, JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
enum Status {
    Complete,
    Partial,
    Unsupported,
    Failed,
}

#[derive(Clone, Copy, JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
enum FailureReason {
    Timeout,
    ProviderError,
    ProviderUnavailable,
    Unknown,
}

impl From<Error> for FailureReason {
    fn from(error: Error) -> Self {
        match error {
            Error::Timeout(_) => Self::Timeout,
            Error::LspServerError(_) => Self::ProviderError,
            Error::ServerTerminated | Error::ServerRestarted { .. } => Self::ProviderUnavailable,
            _ => Self::Unknown,
        }
    }
}

#[derive(JsonSchema, Serialize)]
#[schemars(inline)]
struct Failure {
    reason: FailureReason,
    retryable: bool,
    next_action: &'static str,
}

impl Failure {
    const fn new(reason: FailureReason) -> Self {
        let next_action = match reason {
            FailureReason::Timeout => "Retry the workspace diagnostic pull.",
            FailureReason::ProviderError | FailureReason::Unknown => {
                "Inspect the provider logs before retrying the workspace diagnostic pull."
            }
            FailureReason::ProviderUnavailable => {
                "Check workspace status and provider logs before retrying the workspace diagnostic pull."
            }
        };
        Self {
            reason,
            retryable: matches!(reason, FailureReason::Timeout),
            next_action,
        }
    }
}

#[derive(JsonSchema, Serialize)]
struct WorkspacePosition {
    line: u32,
    character: u32,
}

impl From<lsp_types::Position> for WorkspacePosition {
    fn from(position: lsp_types::Position) -> Self {
        Self {
            line: position.line,
            character: position.character,
        }
    }
}

#[derive(JsonSchema, Serialize)]
#[schemars(inline)]
struct WorkspaceRange {
    start: WorkspacePosition,
    end: WorkspacePosition,
}

#[derive(JsonSchema, Serialize)]
#[schemars(inline)]
struct NavigationPosition {
    #[schemars(range(min = 1, max = MAX_POSITION_VALUE))]
    line: u32,
    #[schemars(range(min = 1, max = MAX_POSITION_VALUE))]
    character: u32,
}

#[derive(JsonSchema, Serialize)]
#[serde(untagged)]
#[schemars(inline)]
enum DiagnosticCode {
    Number(i32),
    Text(String),
}

#[derive(JsonSchema, Serialize)]
struct WorkspaceDiagnostic {
    file_path: String,
    message: String,
    range: WorkspaceRange,
    /// Start in 1-based UTF-16 coordinates.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "NavigationPosition")]
    navigation_position: Option<NavigationPosition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    severity: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<DiagnosticCode>,
}

impl WorkspaceDiagnostic {
    fn from_lsp(path: &str, item: lsp_types::Diagnostic, redactions: &Redactions) -> Option<Self> {
        let lsp_types::Range { start, end } = item.range;
        if (end.line, end.character) < (start.line, start.character) {
            return None;
        }
        let mut message = match item.message {
            Message::String(message) => message,
            Message::MarkupContent(message) => message.value,
        };
        redactions.redact_in_place(&mut message);
        Some(Self {
            file_path: path.to_owned(),
            message,
            range: WorkspaceRange {
                start: start.into(),
                end: end.into(),
            },
            navigation_position: None,
            severity: item.severity.map(u32::from),
            code: item.code.map(|code| match code {
                Code::Int(number) => DiagnosticCode::Number(number),
                Code::String(mut text) => {
                    redactions.redact_in_place(&mut text);
                    DiagnosticCode::Text(text)
                }
            }),
        })
    }
}

struct DiagnosticSource<'a> {
    tracker: &'a DocumentTracker,
    roots: &'a WorkspaceRoots,
    encoding: Option<PositionEncoding>,
    bytes_remaining: u64,
}

impl DiagnosticSource<'_> {
    async fn navigation_position(
        &mut self,
        path: &WorkspacePath,
        start: &WorkspacePosition,
        last_line: &mut Option<(u32, Option<String>)>,
    ) -> Option<NavigationPosition> {
        let line = start.line.checked_add(1)?;
        if line > MAX_POSITION_VALUE {
            return None;
        }
        let column = match (self.encoding, start.character) {
            (_, 0) => 0,
            (Some(PositionEncoding::Utf16), column) => column,
            (Some(encoding), column) => {
                if last_line
                    .as_ref()
                    .is_none_or(|(line, _)| *line != start.line)
                {
                    let text = self.read_line(path, start.line).await;
                    *last_line = Some((start.line, text));
                }
                let text = last_line.as_ref()?.1.as_deref()?;
                let byte = ServerColumn::new(column, encoding)
                    .byte_offset_in(text)
                    .ok()?;
                Utf16Column::at_byte(text, byte).ok()?.get()
            }
            (None, _) => return None,
        };
        let position = Position::from_client(line, column.checked_add(1)?).ok()?;
        Some(NavigationPosition {
            line: position.line().get(),
            character: position.character().get(),
        })
    }

    async fn read_line(&mut self, path: &WorkspacePath, line: u32) -> Option<String> {
        if self.bytes_remaining == 0 {
            return None;
        }
        // A workspace pull may describe an unopened file or a newer disk
        // version than the tracker has sent to a provider.
        let Ok(read) = self
            .tracker
            .read_line_contained(self.roots, path, line, self.bytes_remaining)
            .await
        else {
            // A mid-read error can leave the actual byte count unknown.
            self.bytes_remaining = 0;
            return None;
        };
        self.bytes_remaining = self.bytes_remaining.saturating_sub(read.bytes_read);
        read.text
    }
}

#[derive(JsonSchema, Serialize)]
pub struct WorkspaceDiagnosticsReport {
    #[schemars(with = "String")]
    server: ServerId,
    status: Status,
    truncated: bool,
    diagnostics: Vec<WorkspaceDiagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Failure")]
    failure: Option<Failure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    position_encoding: Option<String>,
}

impl WorkspaceDiagnosticsReport {
    fn failed(mut self, reason: FailureReason) -> Result<Option<Self>> {
        self.failure = Some(Failure::new(reason));
        Ok((serde_json::to_vec(&self)?.len() <= MAX_BYTES).then_some(self))
    }
}

impl Translator {
    pub(crate) fn has_workspace_diagnostic_server(&self, server: &ServerId) -> bool {
        self.configured_router.server_ids().contains(server)
    }

    pub(crate) async fn workspace_diagnostics(
        &self,
        server: ServerId,
        directory: Option<&WorkspacePath>,
    ) -> Result<Option<WorkspaceDiagnosticsReport>> {
        let mut report = WorkspaceDiagnosticsReport {
            server,
            status: Status::Failed,
            truncated: false,
            diagnostics: Vec::new(),
            failure: None,
            position_encoding: None,
        };
        if self.workspace_roots.is_empty() || serde_json::to_vec(&report)?.len() > MAX_BYTES {
            return Ok(None);
        }
        let (client, identifier, encoding) = {
            let mut servers = lock_std(&self.servers);
            if servers.is_expected(&report.server) {
                return Err(Error::ServerInitializing {
                    server_id: report.server,
                });
            }
            let Some(server) = servers.server_mut(&report.server) else {
                return report.failed(FailureReason::ProviderUnavailable);
            };
            match server.is_dead() {
                Ok(true) => return report.failed(FailureReason::ProviderUnavailable),
                Err(_) => return report.failed(FailureReason::Unknown),
                Ok(false) => (),
            }
            let Some(options) =
                workspace_options(server.capabilities().diagnostic_provider.as_ref())
            else {
                report.status = Status::Unsupported;
                return Ok((serde_json::to_vec(&report)?.len() <= MAX_BYTES).then_some(report));
            };
            let connection = (
                server.client().clone(),
                options.identifier.clone(),
                server.position_encoding().as_str().to_owned(),
            );
            drop(servers);
            connection
        };
        let redactions = self.server_text_redactions();
        let response = match client
            .request_typed_classified::<WorkspaceDiagnosticRequest>(
                WorkspaceDiagnosticParams {
                    identifier,
                    ..WorkspaceDiagnosticParams::default()
                },
                client.request_timeout(),
            )
            .await
        {
            Ok(response) => response,
            Err(error) => return report.failed(error.surface().into()),
        };

        report.status = Status::Complete;
        report.position_encoding = Some(encoding);
        self.collect_workspace_diagnostics(report, response, &redactions, directory)
            .await
    }

    async fn collect_workspace_diagnostics(
        &self,
        mut report: WorkspaceDiagnosticsReport,
        response: WorkspaceDiagnosticReport,
        redactions: &Redactions,
        directory: Option<&WorkspacePath>,
    ) -> Result<Option<WorkspaceDiagnosticsReport>> {
        // The complete envelope is the largest successful envelope.
        // Every retained item adds its JSON bytes and at most one comma.
        let mut bytes = serde_json::to_vec(&report)?.len();
        if bytes > MAX_BYTES {
            return Ok(None);
        }
        let mut source = DiagnosticSource {
            tracker: &self.document_tracker,
            roots: &self.workspace_roots,
            encoding: report
                .position_encoding
                .as_deref()
                .and_then(PositionEncoding::from_lsp),
            bytes_remaining: line_read_budget(self.document_tracker.limits()),
        };
        for document in response.items {
            let (uri, items) = match document {
                WorkspaceDocumentDiagnosticReport::WorkspaceFullDocumentDiagnosticReport(item) => {
                    (item.uri, Some(item.full_document_diagnostic_report.items))
                }
                WorkspaceDocumentDiagnosticReport::WorkspaceUnchangedDocumentDiagnosticReport(
                    item,
                ) => (item.uri, None),
            };
            if items.as_ref().is_some_and(Vec::is_empty) {
                continue;
            }
            let Some(path) = self.workspace_diagnostic_path(&uri).await else {
                continue;
            };
            if directory.is_some_and(|directory| !path.as_path().starts_with(directory.as_path())) {
                continue;
            }
            let (Some(items), Some(file_path)) = (items, path.as_path().to_str()) else {
                // An unchanged report has no previous result in a fresh pull.
                report.status = Status::Partial;
                continue;
            };
            let mut last_line = None;
            for item in items {
                if report.diagnostics.len() == MAX_DIAGNOSTICS {
                    report.truncated = true;
                    break;
                }
                let Some(mut diagnostic) =
                    WorkspaceDiagnostic::from_lsp(file_path, item, redactions)
                else {
                    report.status = Status::Partial;
                    continue;
                };
                if diagnostic.message.len() > MAX_BYTES.saturating_sub(bytes) {
                    report.truncated = true;
                    continue;
                }
                diagnostic.navigation_position = source
                    .navigation_position(&path, &diagnostic.range.start, &mut last_line)
                    .await;
                let next_bytes = bytes
                    .saturating_add(serde_json::to_vec(&diagnostic)?.len())
                    .saturating_add(usize::from(!report.diagnostics.is_empty()));
                if next_bytes <= MAX_BYTES {
                    bytes = next_bytes;
                    report.diagnostics.push(diagnostic);
                } else {
                    report.truncated = true;
                }
            }
            if report.diagnostics.len() == MAX_DIAGNOSTICS && report.truncated {
                break;
            }
        }
        if report.truncated {
            report.status = Status::Partial;
        }
        Ok(Some(report))
    }

    async fn workspace_diagnostic_path(&self, uri: &Uri) -> Option<WorkspacePath> {
        let path = ClientPath::try_from(uri_to_path(uri)?).ok()?;
        let canonical = self.validate_path(&path).await.ok()?;
        tokio::fs::symlink_metadata(canonical.as_path())
            .await
            .ok()?
            .is_file()
            .then_some(canonical)
    }
}

pub(super) const fn workspace_options(
    provider: Option<&DiagnosticProvider>,
) -> Option<&DiagnosticOptions> {
    let options = match provider {
        Some(DiagnosticProvider::DiagnosticOptions(options)) => options,
        Some(DiagnosticProvider::DiagnosticRegistrationOptions(registration)) => {
            &registration.diagnostic_options
        }
        None => return None,
    };
    if options.workspace_diagnostics {
        Some(options)
    } else {
        None
    }
}
