//! MCP server implementation using rmcp.
//!
//! This module provides the MCP server that exposes LSP capabilities
//! as MCP tools using the rmcp SDK.

mod batch;
mod call_graph;
mod completion;
mod diagnostics_batch;
mod diagnostics_delta;
mod dispatch;
mod inlay_hints;
mod locations;
mod outline_batch;
mod symbol_context;

use std::borrow::Cow;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use completion::{CompletionRefs, ListedCompletion, ResolveCompletionResult, SelectedCompletion};
use inlay_hints::{InlayHintRefs, ResolveInlayHintResult, SelectedHint};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Json;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CustomRequest, CustomResult, ErrorCode,
    Implementation, InitializeRequestParams, InitializeResult, ListResourcesResult,
    ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    ResourceContents, ResourceUpdatedNotificationParam, ServerCapabilities,
    ServerConfig as RmcpServerConfig, SubscribeRequestParams, SubscriptionFilter, ToolAnnotations,
    UnsubscribeRequestParams,
};
use rmcp::service::SubscriptionContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Serialize;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::cancel::{ToolFailure, detached_result, peer_closed, run_cancellable};
use super::custom_request::{self, SessionKind};
use super::handlers::BridgeContext;
use super::parameters::Parameters;
use super::schema_shape::shape_tool_schemas;
use super::session::{
    HandshakeClaim, ListenPermit, ListenRegistration, ListenUris, SubscriptionRegistry, Target,
};
use super::tool_support::{McpTool, ToolSupportReport, prefixed_tool_name};
use super::tools::{
    CachedDiagnosticsParams, CallHierarchyCallsParams, CodeActionsParams, CompletionsParams,
    DeclarationParams, DefinitionParams, DiagnosticsParams, DocumentOutlineParams,
    DocumentSymbolsParams, FoldingRangesParams, FormatDocumentParams, FormatRangeParams,
    InlayHintsParams, NavigationParams, PositionParams, PreviewFileMoveParams, RangeParams,
    ReferencesParams, RenameParams, ResolveCompletionParams, ResolveInlayHintParams,
    RestartServerParams, ServerLogsParams, ServerMessagesParams, SymbolTargetInput,
    SymbolTargetParams, ToolSupportParams, TypeHierarchyWalkParams, WorkspaceDiagnosticsParams,
    WorkspaceSymbolParams,
};
use crate::bridge::resources::{
    DiagnosticsResourceUri, MAX_SUBSCRIPTIONS, ResolvedResource, make_uri, parse_uri,
};
use crate::bridge::{
    AddressableTool, Addressed, BoundedRange, CallHierarchyPrepareResult, CheckedHierarchyItem,
    ClientPath, CodeActionsResult, CompletionResolution, CompletionsResult, ContextualDiagnostic,
    DiagnosticInfo, DiagnosticsAvailability, DiagnosticsOrigin, DiagnosticsResult, DiagnosticsView,
    DocumentDiagnosticsResult, DocumentHighlightsResult, DocumentOpenState, DocumentOutlineResult,
    DocumentSymbolsResult, DocumentVersion, EnrichmentSummary, FileMoveResult, FoldingRangesResult,
    FormatDocumentResult, HierarchyItem, HoverResult, IncomingCallsResult, Indexed,
    InlayHintResolution, InlayHintsResult, KindFilter, KindFilterField, KindFilterInput,
    NotificationCache, OutgoingCallsResult, Position, PositionDegradation, PositionEncoding,
    PositionRange, ReferencesResult, RelatedDiagnostics, RenameResult, RestartServerResult,
    RouteSignals, SelectionRangesResult, ServerLogsResult, ServerMessagesResult,
    SignatureHelpResult, SymbolName, SymbolTarget, Translator, TypeHierarchyResult, WorkspaceRoots,
    WorkspaceSymbolGuidance, WorkspaceSymbolGuidanceReason, WorkspaceSymbolResult,
    WorkspaceSymbolServerStatus,
};
use crate::config::{McpConfig, ProjectConfigStatus, ToolPrefix, ToolProfile};
use crate::dispatcher::CallTargetWorkspace;
use crate::redaction::{Redactions, ServerText};
use crate::usage::{self, Collector, Outcome};
use crate::util::{MAX_ECHOED_NAME_BYTES, escape_bounded, lock_std};

/// Built-in `serverInfo.title`, used when `[mcp].title` is not configured.
const DEFAULT_SERVER_TITLE: &str = "MCPLS - MCP to LSP Bridge";

/// Built-in `serverInfo.description`, used when `[mcp].description` is not
/// configured. Sourced from the crate's own `Cargo.toml` `description` field.
const DEFAULT_SERVER_DESCRIPTION: &str = env!("CARGO_PKG_DESCRIPTION");

/// Built-in `RmcpServerConfig.instructions` capability blurb, used when
/// `[mcp].instructions` is not configured. A configured value replaces this
/// text entirely rather than appending to it -- see [`McpConfig::instructions`].
const DEFAULT_INSTRUCTIONS: &str = concat!(
    "Universal MCP to LSP bridge. Exposes Language Server Protocol ",
    "capabilities as MCP tools for semantic code intelligence. ",
    "Supports hover, definition, references, diagnostics, rename, ",
    "completions, symbols, and formatting."
);

/// Byte length of the longest tool name currently registered, used only to
/// keep [`crate::config::MAX_MCP_TOOL_PREFIX_BYTES`] safe (see the
/// compile-time assertion below). Derived from [`McpTool::ALL`], so a longer
/// tool name is picked up automatically; the assertion is what catches the
/// case where that growth would no longer leave enough room for the
/// configured prefix.
const MAX_TOOL_NAME_BYTES: usize = McpTool::MAX_NAME_BYTES;

/// The stricter of the two ceilings a joined `{prefix}_{tool_name}` must fit
/// under: not rmcp's own 128-byte `SHOULD`-level limit (see the second
/// assertion below), but the tighter pattern some LLM client APIs have
/// historically enforced for tool names (`^[a-zA-Z0-9_-]{1,64}$`). This is
/// the actual binding constraint [`crate::config::MAX_MCP_TOOL_PREFIX_BYTES`]'s
/// doc comment promises to stay under -- asserting against it, not just
/// rmcp's 128, is what makes that promise machine-checked.
const CLIENT_TOOL_NAME_BYTE_LIMIT: usize = 64;

/// Ties [`crate::config::MAX_MCP_TOOL_PREFIX_BYTES`] to the longest
/// currently-registered tool name and the stricter client-side tool name
/// length ceiling ([`CLIENT_TOOL_NAME_BYTE_LIMIT`]). If a future tool name
/// grows past what the current prefix budget allows, this fails to
/// *compile* against `MAX_TOOL_NAME_BYTES`, not silently or at runtime
/// against the user-facing, config-breaking `MAX_MCP_TOOL_PREFIX_BYTES`.
const _: () = assert!(
    crate::config::MAX_MCP_TOOL_PREFIX_BYTES + 1 + MAX_TOOL_NAME_BYTES
        <= CLIENT_TOOL_NAME_BYTE_LIMIT,
    "MAX_TOOL_NAME_BYTES has grown too large for the configured MAX_MCP_TOOL_PREFIX_BYTES \
     budget under the stricter client-side tool name length limit"
);

/// Secondary check against rmcp's own tool name length ceiling (128 bytes,
/// `SHOULD`-level per the MCP spec; see `tool_name_validation.rs` in the
/// pinned rmcp version). Kept alongside the stricter assertion above so a
/// future change to [`CLIENT_TOOL_NAME_BYTE_LIMIT`] can't accidentally drop
/// below what rmcp itself requires.
const _: () = assert!(
    crate::config::MAX_MCP_TOOL_PREFIX_BYTES + 1 + MAX_TOOL_NAME_BYTES <= 128,
    "MAX_TOOL_NAME_BYTES has grown too large for the configured MAX_MCP_TOOL_PREFIX_BYTES \
     budget under rmcp's 128-byte tool name limit"
);

/// Tool-description sentences shared by every tool carrying `positions_degraded`.
macro_rules! positions_note_request {
    () => {
        "`positions_degraded` (non-UTF-16 servers): `\"request\"` means an unconverted query may identify a different symbol; do not trust it. `\"response\"` means returned `character` offsets may be inexact."
    };
}

/// Tool-description sentence for the tools that accept a symbol name.
macro_rules! name_addressing_note {
    () => {
        "Use `line`+`character`, or `symbol_name` for a file symbol, optionally narrowed by `symbol_kind`/`container`. Name results carry `resolved_symbol` and the queried position. Ambiguous, absent or unverifiable names fail with candidates or a reason."
    };
}

/// Shared description of location source options.
macro_rules! location_source_note {
    () => {
        "context:enclosing_symbol adds metadata. context:symbol_source adds bodies. broader_context and include_source request excerpts. Resolve relative URIs against workspace_root. truncated flags omissions. positions_degraded flags an uncertain query or inexact columns. out_of_workspace is advisory."
    };
}

/// Tool-description sentence for the tools that report `indexing_in_progress`.
macro_rules! indexing_note {
    () => {
        "`indexing_in_progress: true`: the routed server was still indexing, so an empty or partial result may be incomplete."
    };
}

/// Tool-description sentence for the tools whose results flag `out_of_workspace`.
macro_rules! out_of_workspace_note {
    () => {
        "`out_of_workspace: true`: not provably in configured workspace roots (lexical, advisory)."
    };
}

/// Tool-description sentence for the tools whose empty results carry `index_coverage`.
macro_rules! index_coverage_note {
    () => {
        "On an empty result, `index_coverage` gives `synced_documents` (documents currently synced) and `server_restarted` (once true, stays true); the server may not index other files, so not proof of absence."
    };
}

macro_rules! positions_note_response {
    () => {
        "`positions_degraded: \"response\"` (non-UTF-16 servers only) means some returned `character` offsets may be inexact."
    };
}

/// Response shape for the `get_cached_diagnostics` tool: the shared diagnostics result plus
/// the file's [`RouteSignals`].
#[derive(serde::Serialize, JsonSchema)]
struct CachedDiagnosticsResponse {
    #[serde(flatten)]
    result: DiagnosticsResult,
    /// Whether the cache has an answer; an empty list with `pending` or `evicted` is not a clean file.
    availability: DiagnosticsAvailability,
    #[serde(flatten)]
    signals: RouteSignals,
}

/// Legacy traversal or a direct target's classified, indexed result.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
#[schemars(extend("type" = "object"))]
enum CallHierarchyCallsResult<T> {
    Legacy(T),
    Direct(Indexed<Addressed<DirectCallsResult<T>>>),
}

/// Direct queries traverse only complete singleton preparation.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
enum DirectCallsResult<T> {
    /// Traversal succeeded; calls may be empty.
    Ok {
        status: CallsStatus,
        #[serde(flatten)]
        result: T,
    },
    /// Preparation stopped before traversal; candidates remain reusable.
    Stopped {
        status: PreparationStatus,
        #[serde(flatten)]
        result: CallHierarchyPrepareResult,
    },
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum CallsStatus {
    Ok,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum PreparationStatus {
    /// Complete preparation found no callable item.
    NoItem,
    /// Multiple or truncated items require explicit selection.
    SelectionRequired,
    /// Inexact preparation positions prevented traversal.
    PreparationIncomplete,
}

impl<T: ServerText> ServerText for CallHierarchyCallsResult<T> {
    fn redact_server_text(&mut self, redactions: &Redactions) {
        match self {
            Self::Legacy(result) => result.redact_server_text(redactions),
            Self::Direct(result) => result.redact_server_text(redactions),
        }
    }
}

impl<T: ServerText> ServerText for DirectCallsResult<T> {
    fn redact_server_text(&mut self, redactions: &Redactions) {
        match self {
            Self::Ok { result, .. } => result.redact_server_text(redactions),
            Self::Stopped { result, .. } => result.redact_server_text(redactions),
        }
    }
}

/// Item traversal retains its legacy shape; direct targets add status metadata.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
#[schemars(extend("type" = "object"))]
enum TypeHierarchyWalkResult {
    Legacy(TypeHierarchyResult),
    Direct(Indexed<Addressed<DirectTypesResult>>),
}

#[derive(Debug, Serialize, JsonSchema)]
struct DirectTypesResult {
    status: TypeWalkStatus,
    items: Vec<HierarchyItem>,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    positions_degraded: Option<crate::bridge::PositionDegradation>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum TypeWalkStatus {
    Ok,
    NoItem,
    SelectionRequired,
    PreparationIncomplete,
}

impl ServerText for TypeHierarchyWalkResult {
    fn redact_server_text(&mut self, redactions: &Redactions) {
        match self {
            Self::Legacy(result) => result.redact_server_text(redactions),
            Self::Direct(result) => result.redact_server_text(redactions),
        }
    }
}

impl ServerText for DirectTypesResult {
    fn redact_server_text(&mut self, redactions: &Redactions) {
        self.items.redact_server_text(redactions);
    }
}

type HierarchyContexts = Arc<
    Mutex<
        std::collections::HashMap<
            String,
            (String, serde_json::Value, crate::config::ServerId, String),
        >,
    >,
>;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct WorkspaceStatusParams {
    workspace_path: Option<PathBuf>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct OpenSnapshotParams {
    /// Absolute path of an approved Git project.
    workspace_path: PathBuf,
    /// Full object ID of a commit available in the local repository.
    git_commit: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct CloseSnapshotParams {
    /// The `workspace_path` returned by `open_snapshot`.
    workspace_path: PathBuf,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
struct OpenSnapshotResult {
    workspace_path: PathBuf,
    git_commit: String,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
struct CloseSnapshotResult {
    closed: bool,
}

const SNAPSHOT_TOOLS: [&str; 2] = ["open_snapshot", "close_snapshot"];

/// MCP server that exposes LSP capabilities as tools.
///
/// Deliberately not `Clone` (#478): each HTTP session must get its own
/// subscription state via [`Self::for_new_session`], not a shared instance a
/// stray `.clone()` could hand to two sessions at once. `for_new_session`
/// builds a new value field by field instead (each field an `Arc` bump except
/// `session`), so this costs nothing at the one production call site
/// (`transport::run_http`'s per-session factory closure).
///
/// MCP server with isolated session subscriptions and optional worktree dispatch.
pub struct McplsServer {
    diagnostics_generation: String,
    dispatcher: Option<Arc<crate::dispatcher::Dispatcher>>,
    snapshot_owner: Option<crate::dispatcher::SnapshotOwner>,
    snapshot_hold_token: Option<Arc<CancellationToken>>,
    workspace_sessions: Arc<Mutex<std::collections::HashMap<String, Arc<Self>>>>,
    hierarchy_contexts: HierarchyContexts,
    completion_refs: Arc<StdMutex<CompletionRefs>>,
    inlay_hint_refs: Arc<StdMutex<InlayHintRefs>>,
    context: Arc<BridgeContext>,

    /// `Arc`-wrapped so building a new session in `for_new_session` is a
    /// cheap `Arc` bump rather than a deep clone of every registered
    /// `ToolRoute`. `#[tool_handler(router = self.tool_router)]`'s generated
    /// `self.tool_router.call(..)` auto-derefs through the `Arc`, so this is
    /// transparent to the macro-generated code.
    tool_router: Arc<ToolRouter<Self>>,

    /// Cancelled before a shutdown cancels any request token, so a call
    /// stopped by the serve loop can report shutdown instead of a client
    /// cancellation. Shared by every session of one server.
    stop: CancellationToken,
    usage: Option<Collector>,
}

/// Maps an [`crate::error::Error`] onto the wire-level MCP error, via
/// [`crate::error::Error::mcp_error_kind`]'s classification: caller-fault
/// variants become `INVALID_PARAMS`, retryable variants (e.g.
/// `WorkspaceIndexing`, `ServerInitializing`) get their own bespoke code plus
/// a structured `data` payload, and everything else falls back to
/// `INTERNAL_ERROR`.
#[expect(
    clippy::needless_pass_by_value,
    reason = "by-value `e` lets this be passed straight to `Result::map_err`"
)]
fn map_bridge_error(e: crate::error::Error) -> McpError {
    let message = crate::error::ErrorChain(&e).to_string();
    match e.mcp_error_kind() {
        crate::error::McpErrorKind::InvalidParams => {
            let data = matches!(e, crate::error::Error::StaleOutlineContinuation)
                .then(|| serde_json::json!({"code": "stale_continuation", "retryable": false}));
            McpError::invalid_params(message, data)
        }
        crate::error::McpErrorKind::InvalidPosition(raw) => {
            error_with_data(ErrorCode::INVALID_PARAMS, message, &raw)
        }
        crate::error::McpErrorKind::SymbolResolution(data) => {
            error_with_data(ErrorCode::INVALID_PARAMS, message, &data)
        }
        crate::error::McpErrorKind::Internal => {
            if let crate::error::Error::WorkspaceSymbolTypescriptNoProject { server_id } = &e {
                let guidance = WorkspaceSymbolGuidance::for_reason(
                    WorkspaceSymbolGuidanceReason::TypescriptNoProject,
                );
                let server = crate::util::truncate_str(
                    server_id.as_str(),
                    crate::bridge::MAX_SERVER_ID_BYTES,
                );
                McpError::internal_error(
                    message,
                    Some(serde_json::json!({
                        "server": server,
                        "reason": guidance.reason,
                        "next_action": guidance.next_action,
                    })),
                )
            } else {
                McpError::internal_error(message, None)
            }
        }
        crate::error::McpErrorKind::Retryable(data) => {
            error_with_data(ErrorCode(data.code()), message, &data)
        }
    }
}

/// [`map_bridge_error`], with every configured secret hidden in the message and
/// in `data` (a rewritten server error carries the server's raw message).
///
/// The one funnel for errors that can embed server text: a tool error, a
/// resource error carrying a spawn failure's stderr, a listen failure. An
/// error built from client input only keeps the plain [`map_bridge_error`].
fn render_error(error: crate::error::Error, redactions: &Redactions) -> McpError {
    let mut mapped = map_bridge_error(error);
    if redactions.is_empty() {
        return mapped;
    }
    if let Cow::Owned(message) = redactions.apply(&mapped.message) {
        mapped.message = Cow::Owned(message);
    }
    if let Some(data) = &mut mapped.data {
        redactions.redact_json(data);
    }
    mapped
}

/// Maps a typed client-input error to its JSON-RPC error, so every parse helper
/// below reports a bad value the same way.
fn client_input_error(error: impl Into<crate::error::Error>) -> McpError {
    map_bridge_error(error.into())
}

/// Parses a client-supplied `file_path` at the tool boundary. Done in the
/// tool method rather than while deserializing the parameters, because the MCP
/// layer reports a deserialization failure as a tool-result error instead of
/// a JSON-RPC `-32602`.
fn parse_client_path(path: PathBuf) -> Result<ClientPath, McpError> {
    ClientPath::try_from(path).map_err(client_input_error)
}

/// Parses the file path and target of an addressed tool; a bad path or
/// position is `-32602`.
fn parse_target(
    file_path: PathBuf,
    target: SymbolTargetInput,
) -> Result<(ClientPath, SymbolTarget), McpError> {
    let target = target.into_target().map_err(client_input_error)?;
    Ok((parse_client_path(file_path)?, target))
}

/// Parses a client-supplied 1-based position, so a bad value is `-32602`.
fn parse_position(line: u32, character: u32) -> Result<Position, McpError> {
    Position::from_client(line, character).map_err(client_input_error)
}

/// Resolves a kind input to its typed kind, so an unknown kind is `-32602`.
fn parse_kind<K: KindFilter>(
    input: KindFilterInput<K>,
    field: KindFilterField,
) -> Result<K, McpError> {
    input.into_known(field).map_err(client_input_error)
}

/// Resolves an optional `kind_filter` input; absent stays absent.
fn parse_kind_filter<K: KindFilter>(
    input: Option<KindFilterInput<K>>,
    field: KindFilterField,
) -> Result<Option<K>, McpError> {
    input.map(|input| parse_kind(input, field)).transpose()
}

/// Parses a client-supplied hierarchy item, so a bad range is `-32602`.
fn parse_hierarchy_item(item: HierarchyItem) -> Result<CheckedHierarchyItem, McpError> {
    CheckedHierarchyItem::from_client(item).map_err(client_input_error)
}

/// Parses a client-supplied ordered range.
fn parse_range(range: &RangeParams) -> Result<PositionRange, McpError> {
    PositionRange::from_client(
        (range.start_line, range.start_character),
        (range.end_line, range.end_character),
    )
    .map_err(client_input_error)
}

/// Parses a client-supplied ordered range of at most `MAX_RANGE_LINES` lines.
fn parse_bounded_range(range: &RangeParams) -> Result<BoundedRange, McpError> {
    BoundedRange::try_from(parse_range(range)?).map_err(client_input_error)
}

/// Builds an error with `data` as its payload; a failed serialization is
/// logged and the error is sent without `data` rather than lost.
fn error_with_data(code: ErrorCode, message: String, data: &impl Serialize) -> McpError {
    match serde_json::to_value(data) {
        Ok(value) => McpError::new(code, message, Some(value)),
        Err(e) => {
            tracing::error!(error = %e, "failed to serialize error data");
            McpError::new(code, message, None)
        }
    }
}

/// Map a bridge-layer result to a structured MCP tool response (`structuredContent` plus the
/// legacy `content` text block, per the MCP spec's backwards-compat shape).
///
/// The handler's own return type -- not this helper's -- is what the `#[tool]` macro reads to
/// derive `outputSchema`; it must spell `Result<Json<T>, McpError>` literally (no alias) for the
/// macro to detect it. See `Json<T>`'s `IntoCallToolResult` impl, which this helper relies on.
///
/// Server-supplied display prose in the value is redacted with `redactions` first; see
/// [`ServerText`] for what counts as prose.
fn to_structured_tool_result<T: Serialize + JsonSchema + ServerText>(
    result: crate::error::Result<T>,
    redactions: &Redactions,
) -> Result<Json<T>, McpError> {
    match result {
        Ok(mut value) => {
            value.redact_server_text(redactions);
            Ok(Json(value))
        }
        Err(e) => Err(render_error(e, redactions)),
    }
}

/// Fixed page size for `list_resources` pagination.
///
/// `DocumentTracker`'s configured `max_documents` (0 = unlimited) isn't
/// reachable from here -- it's private to the tracker, and `0` means the
/// document count itself is unbounded anyway -- so this is an independent
/// page-size ceiling, large enough to rarely trigger for typical workspaces
/// but small enough to stay well under stdio transport buffer limits.
const RESOURCE_PAGE_SIZE: usize = 100;

/// Slice `paths` into the page starting at the position `cursor` resumes
/// from, returning the page and the cursor for the next page (`None` once
/// the last page is reached).
///
/// `paths` must already be sorted: the caller's source
/// (`open_document_paths()`) is backed by a `HashMap` with no ordering
/// guarantee, and a stable order is required for a cursor to resume at a
/// reproducible position across calls. The cursor is an index into that
/// order, not a document identity: if a document closes at an index below
/// the cursor between two calls, every later entry shifts down one and the
/// next page silently skips the entry that moved into the cursor's old
/// slot. Low-impact for this use case (a stdio single-session server), but
/// callers pairing pagination with concurrent document open/close should be
/// aware a page can miss an entry rather than duplicate one.
///
/// # Errors
///
/// Returns an error only if `cursor` fails to parse as a `usize`. Any
/// parseable value is accepted as a page-start index, including one that
/// isn't page-aligned (not a value this function itself ever returns via
/// `next_cursor`) or is out of range (e.g. documents were closed between
/// calls) -- an out-of-range cursor is not an error, it yields an empty
/// final page.
fn paginate_resource_paths<'a>(
    paths: &'a [PathBuf],
    cursor: Option<&str>,
    page_size: usize,
) -> Result<(&'a [PathBuf], Option<String>), McpError> {
    debug_assert!(
        page_size > 0,
        "page_size must be non-zero, or next_cursor never advances"
    );

    let start = match cursor {
        Some(c) => c.parse::<usize>().map_err(|_| {
            McpError::invalid_params(
                format!(
                    "invalid pagination cursor: {}",
                    escape_bounded(c, MAX_ECHOED_NAME_BYTES)
                ),
                None,
            )
        })?,
        None => 0,
    };

    let rest = paths.get(start..).unwrap_or_default();
    let page = rest.get(..rest.len().min(page_size)).unwrap_or_default();
    // `start` is client-controlled (parsed straight from the cursor), so the
    // addition must not panic (debug) or silently wrap (release) for a
    // cursor near `usize::MAX`.
    let next_start = start.saturating_add(page_size);
    let next_cursor = (next_start < paths.len()).then(|| next_start.to_string());

    Ok((page, next_cursor))
}

/// Moves the indexing signal a handler sampled outside the `resolved_symbol`
/// that name addressing wraps around it.
fn hoist_indexing<T>(addressed: Addressed<Indexed<T>>) -> Indexed<Addressed<T>> {
    let Addressed {
        result,
        resolved_symbol,
    } = addressed;
    Indexed::new(
        Addressed {
            result: result.result,
            resolved_symbol,
        },
        result.indexing,
    )
}

/// `get_diagnostics`'s response shape.
///
/// Wraps `DiagnosticsResult` with the route's [`RouteSignals`]:
/// `handle_diagnostics` deliberately stays ungated on workspace-indexing readiness (#445 -- it
/// reads from the notification-cache poll path, not a live whole-workspace LSP request, so
/// blocking it the way `IndexingGate::Required` blocks hover/definition/etc. would be the
/// wrong fix shape for this one call site; see `routing::IndexingGate`'s doc). Instead this
/// flags the result rather than silently returning what can read as "no errors" while the
/// routed server is still loading.
#[derive(serde::Serialize, JsonSchema)]
struct DiagnosticsResponse {
    #[serde(flatten)]
    result: DiagnosticsReportBody,
    /// Whether the cache has an answer; an empty list with `pending` or `evicted` is not a clean file.
    availability: DiagnosticsAvailability,
    /// How the answer was produced: `pull`, `push_cache` or `cache_after_failed_pull`.
    ///
    /// `pull` means a `textDocument/diagnostic` request answered (merged with the push cache);
    /// `push_cache` that the server has no pull provider and the push cache alone answered;
    /// `cache_after_failed_pull` that the pull failed and the cache answered.
    origin: DiagnosticsOrigin,
    #[serde(flatten)]
    signals: RouteSignals,
}

#[derive(serde::Serialize, JsonSchema)]
struct DiagnosticsReportBody {
    diagnostics: Vec<DiagnosticsItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "PositionDegradation")]
    positions_degraded: Option<PositionDegradation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "EnrichmentSummary")]
    enrichment: Option<EnrichmentSummary>,
}

#[derive(serde::Serialize, JsonSchema)]
#[schemars(rename = "ContextualDiagnostic")]
struct DiagnosticsItem {
    #[serde(flatten)]
    diagnostic: ContextualDiagnostic,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "RelatedDiagnostics")]
    related: Option<RelatedDiagnostics>,
}

impl DiagnosticsReportBody {
    fn new(result: DocumentDiagnosticsResult, related: Vec<Option<RelatedDiagnostics>>) -> Self {
        let mut related = related.into_iter();
        Self {
            diagnostics: result
                .diagnostics
                .into_iter()
                .map(|diagnostic| DiagnosticsItem {
                    diagnostic,
                    related: related.next().flatten(),
                })
                .collect(),
            positions_degraded: result.positions_degraded,
            enrichment: result.enrichment,
        }
    }
}

/// `read_resource`'s diagnostics payload, distinguishing a file mcpls has no
/// information about (`tracked: false`, always paired with empty
/// `diagnostics`) from one it does -- whether because the file is currently
/// open via `DocumentTracker`, or an LSP server has published diagnostics
/// for it regardless of open state (`tracked: true`; `diagnostics: []` if
/// clean or not yet analyzed).
///
/// `version` is the document version the diagnostics were computed against
/// (the client's staleness signal, mirroring `DiagnosticInfo::version`) --
/// `None` both when untracked and when tracked but nothing has been
/// published yet. `uri` is deliberately omitted: the caller already knows it
/// (it's the resource they requested).
///
/// The shared [`RouteSignals`] mirror `get_cached_diagnostics`
/// (#359): a push-degraded route means `subscribe`'s replay and the pump's
/// `notify_resource_updated` calls for it have gone dark until the whole
/// mcpls process restarts, same as this cache-only read.
#[derive(serde::Serialize)]
struct ResourceDiagnosticsResponse {
    tracked: bool,
    version: Option<DocumentVersion>,
    diagnostics: Vec<lsp_types::Diagnostic>,
    availability: DiagnosticsAvailability,
    #[serde(flatten)]
    signals: RouteSignals,
}

impl ResourceDiagnosticsResponse {
    /// Builds `read_resource`'s response for a file. `tracked` is true when the
    /// file is open (`document`) *or* the diagnostics cache already holds an
    /// entry for it (`entry.is_some()`) -- not `document` alone: an LSP server
    /// publishes `textDocument/publishDiagnostics` for whatever it analyzes,
    /// including files mcpls never explicitly opened (e.g. one rust-analyzer
    /// pulls in transitively), so `document` alone could report
    /// `tracked: false` while `diagnostics` is still non-empty, contradicting
    /// the documented "untracked implies empty diagnostics" contract.
    fn new(
        document: DocumentOpenState,
        entry: Option<&DiagnosticInfo>,
        availability: DiagnosticsAvailability,
        signals: RouteSignals,
    ) -> Self {
        Self {
            tracked: document == DocumentOpenState::Open || entry.is_some(),
            version: entry.and_then(|e| e.version),
            diagnostics: entry.map_or_default(|e| e.diagnostics.clone()),
            availability,
            signals,
        }
    }
}

/// One read of the diagnostics cache for a file, taken under a single lock so
/// the tool and the resource report the same state of the same file.
struct DiagnosticsSnapshot {
    sources: crate::bridge::DiagnosticSources,
    availability: DiagnosticsAvailability,
    signals: RouteSignals,
    /// The server that published the cached diagnostics, if any.
    owner: Option<crate::config::ServerId>,
}

// Diagnostics were redacted when they entered the cache or the pull path.
impl ServerText for CachedDiagnosticsResponse {
    fn redact_server_text(&mut self, redactions: &Redactions) {
        let Self {
            result,
            availability: _,
            signals: _,
        } = self;
        result.redact_server_text(redactions);
    }
}

impl ServerText for DiagnosticsResponse {
    fn redact_server_text(&mut self, _redactions: &Redactions) {}
}

#[tool_router(router = declared_tool_router)]
impl McplsServer {
    /// Create a new MCP server with the given translator, notification cache,
    /// workspace roots, and subscription registry.
    ///
    /// This instance starts with an empty subscription set and joins
    /// `subscription_registry` on its first subscribe -- see
    /// [`Self::for_new_session`] for how per-HTTP-session isolation builds on
    /// top of that.
    ///
    /// `project_config_status` reports whether a CWD-discovered
    /// `./mcpls.toml` was skipped as untrusted when the active config was
    /// loaded (see [`ServerConfig::project_config_status`](crate::config::ServerConfig::project_config_status));
    /// `get_info` surfaces it in [`RmcpServerConfig::instructions`]. `mcp` carries
    /// the configured `[mcp]` presentation overrides (see
    /// [`crate::config::McpConfig`]), also read by `get_info`.
    #[must_use]
    pub fn new(
        translator: Arc<Translator>,
        notification_cache: Arc<Mutex<NotificationCache>>,
        workspace_roots: WorkspaceRoots,
        subscription_registry: SubscriptionRegistry,
        project_config_status: ProjectConfigStatus,
        mcp: McpConfig,
    ) -> Self {
        let tool_router = Arc::new(Self::build_profile_tool_router(
            mcp.tool_prefix.as_ref(),
            mcp.tool_profile,
        ));
        let context = Arc::new(BridgeContext::new(
            translator,
            notification_cache,
            workspace_roots,
            subscription_registry,
            project_config_status,
            mcp,
        ));
        Self {
            diagnostics_generation: crate::dispatcher::opaque(),
            dispatcher: None,
            snapshot_owner: None,
            snapshot_hold_token: None,
            workspace_sessions: Arc::default(),
            hierarchy_contexts: Arc::new(Mutex::new(std::collections::HashMap::new())),
            completion_refs: Arc::default(),
            inlay_hint_refs: Arc::default(),
            context,
            tool_router,
            stop: CancellationToken::new(),
            usage: None,
        }
    }

    pub(crate) fn with_dispatcher(
        mut self,
        dispatcher: Arc<crate::dispatcher::Dispatcher>,
    ) -> Self {
        self.dispatcher = Some(dispatcher);
        let mut router = Self::build_profile_tool_router(
            self.context.mcp.tool_prefix.as_ref(),
            self.context.mcp.tool_profile,
        );
        if let Some(mut route) = Self::declared_tool_router()
            .map
            .remove("get_workspace_status")
        {
            route.attr.name = Cow::Owned(prefixed_tool_name(
                self.context.mcp.tool_prefix.as_ref(),
                "get_workspace_status",
            ));
            let output = route.attr.output_schema.get_or_insert_with(Arc::default);
            Arc::make_mut(output).insert("type".into(), "object".into());
            let title = route.attr.title.clone();
            route.attr.annotations = Some(ToolAnnotations::from_raw(
                title,
                Some(true),
                Some(false),
                Some(true),
                None,
            ));
            router.add_route(route);
        }
        for route in router.map.values_mut() {
            let name = self.unprefixed(&route.attr.name);
            // Dispatcher selection is documented once here; retain all schema
            // fields while avoiding repeated routing prose in each tool.
            if name == "get_tool_support" {
                route.attr.description = Some(Cow::Borrowed(
                    "Check available tools for a selected language or workspace. Use an absolute file_path to select its language, or workspace_path for all workspace languages. Both must select the same workspace. With no selector, report configured support without startup. Workspace coverage retains its aggregate. Workspace diagnostics routes list provider languages.",
                ));
            }
            if name == "get_workspace_status" {
                route.attr.description = Some(Cow::Borrowed(
                    "Workspace identity, generation, lifecycle, limits, and server status. Starts no backend.",
                ));
            }
            if let Some(output) = &mut route.attr.output_schema {
                let mut output_schema = (**output).clone();
                if name == "get_tool_support"
                    && let Some(route_shape) = output_schema
                        .get_mut("$defs")
                        .and_then(|defs| defs.get_mut("RouteShape"))
                {
                    // Each variant already describes its route. The repeated
                    // server field means the same thing in every variant.
                    if let Some(shape) = route_shape.as_object_mut() {
                        shape.remove("description");
                    }
                    if let Some(variants) = route_shape
                        .get_mut("oneOf")
                        .and_then(serde_json::Value::as_array_mut)
                    {
                        for variant in variants {
                            if let Some(server) = variant
                                .get_mut("properties")
                                .and_then(|p| p.get_mut("server"))
                                .and_then(serde_json::Value::as_object_mut)
                            {
                                server.remove("description");
                            }
                        }
                    }
                }
                if name == "get_document_outline"
                    && let Some(properties) = output_schema
                        .get_mut("$defs")
                        .and_then(|defs| defs.pointer_mut("/DocumentOutline/properties"))
                        .and_then(serde_json::Value::as_object_mut)
                {
                    properties.insert(
                        "runtime_generation".into(),
                        serde_json::json!({"type":"string"}),
                    );
                }
                if name == "get_tool_support"
                    && let Some(properties) = output_schema
                        .get_mut("properties")
                        .and_then(serde_json::Value::as_object_mut)
                {
                    properties.insert(
                        "basis".into(),
                        serde_json::json!({"enum":["configured","runtime"]}),
                    );
                    properties.insert(
                        "workspace_path".into(),
                        serde_json::json!({"type":"string"}),
                    );
                    properties.insert(
                        "runtime_generation".into(),
                        serde_json::json!({"type":"string"}),
                    );
                }
                *output = Arc::new(output_schema);
            }
        }
        self.tool_router = Arc::new(router);
        self
    }

    #[tool(
        description = "Read workspace identities, lifecycle, health, diagnostics, limits, and server status. Starts no backend; retry after repairing the reported prerequisite.",
        title = "Workspace Status"
    )]
    async fn get_workspace_status(
        &self,
        Parameters(params): Parameters<WorkspaceStatusParams>,
    ) -> Result<Json<serde_json::Value>, McpError> {
        let dispatcher = self
            .dispatcher
            .as_ref()
            .ok_or_else(|| McpError::invalid_params("dispatcher mode is disabled", None))?;
        dispatcher
            .status(params.workspace_path, self.snapshot_owner.as_ref())
            .await
            .map(Json)
            .map_err(crate::dispatcher::DispatchError::wire)
    }

    #[cfg(feature = "transport-http")]
    pub(crate) async fn with_http_snapshots(mut self) -> Self {
        if let Some(dispatcher) = &self.dispatcher {
            dispatcher.prepare_snapshot_storage().await;
            self.snapshot_owner = Some(crate::dispatcher::SnapshotOwner::new(dispatcher));
            let mut routes = Self::declared_tool_router();
            for name in SNAPSHOT_TOOLS {
                if let Some(mut route) = routes.map.remove(name) {
                    route.attr.name = Cow::Owned(prefixed_tool_name(
                        self.context.mcp.tool_prefix.as_ref(),
                        name,
                    ));
                    let output = route.attr.output_schema.get_or_insert_with(Arc::default);
                    Arc::make_mut(output).insert("type".into(), "object".into());
                    Arc::make_mut(&mut self.tool_router).add_route(route);
                }
            }
        }
        self
    }

    fn established_snapshot_owner(
        &self,
        context: &rmcp::service::RequestContext<RoleServer>,
    ) -> Result<&crate::dispatcher::SnapshotOwner, McpError> {
        self.snapshot_owner
            .as_ref()
            .filter(|_| self.context.session.established_http(context))
            .ok_or_else(|| {
                McpError::invalid_request(
                    "snapshot tools require an established HTTP session",
                    Some(serde_json::json!({"code":"snapshot_session_required","retryable":false})),
                )
            })
    }

    #[tool(
        description = "Open a full local Git commit in an approved project. Use the returned absolute workspace_path and source file paths in ordinary semantic tools. Requires an established HTTP session. Starts no language server.",
        title = "Open Git Snapshot",
        annotations(
            title = "Open Git Snapshot",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn open_snapshot(
        &self,
        Parameters(params): Parameters<OpenSnapshotParams>,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<Json<OpenSnapshotResult>, McpError> {
        let owner = self.established_snapshot_owner(&context)?;
        let (workspace_path, git_commit) = self
            .require_dispatcher()?
            .open_snapshot(owner, params.workspace_path, params.git_commit)
            .await
            .map_err(crate::dispatcher::DispatchError::wire)?;
        Ok(Json(OpenSnapshotResult {
            workspace_path,
            git_commit,
        }))
    }

    #[tool(
        description = "Release this session's Git snapshot using the workspace_path from open_snapshot. The last release stops its analyzer and removes the worktree. Requires an established HTTP session.",
        title = "Close Git Snapshot",
        annotations(
            title = "Close Git Snapshot",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn close_snapshot(
        &self,
        Parameters(params): Parameters<CloseSnapshotParams>,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<Json<CloseSnapshotResult>, McpError> {
        let owner = self.established_snapshot_owner(&context)?;
        self.require_dispatcher()?
            .close_snapshot(owner, &params.workspace_path)
            .await
            .map_err(crate::dispatcher::DispatchError::wire)?;
        self.clear_released_snapshot_subscriptions().await;
        Ok(Json(CloseSnapshotResult { closed: true }))
    }

    fn unprefixed<'a>(&self, name: &'a str) -> &'a str {
        self.context
            .mcp
            .tool_prefix
            .as_ref()
            .and_then(|prefix| {
                name.strip_prefix(prefix.as_str())
                    .and_then(|tail| tail.strip_prefix('_'))
            })
            .unwrap_or(name)
    }

    fn usage_tool(&self, name: &str) -> &'static str {
        if !self.tool_router.has_route(name) {
            return "unknown_tool";
        }
        let name = self.unprefixed(name);
        if name == "get_workspace_status" {
            return "get_workspace_status";
        }
        if let Some(registered) = SNAPSHOT_TOOLS
            .into_iter()
            .find(|registered| *registered == name)
        {
            return registered;
        }
        McpTool::ALL
            .into_iter()
            .map(McpTool::name)
            .find(|registered| *registered == name)
            .unwrap_or("unknown_tool")
    }

    pub(crate) fn with_usage(mut self, usage: Option<Collector>) -> Self {
        self.usage = usage;
        self
    }

    /// This server reporting `stop` as its shutdown signal: a tool call that
    /// is stopped after `stop` was cancelled answers "mcpls is shutting down"
    /// instead of reporting a client cancellation.
    ///
    /// The transport cancels `stop` before it tears the serve loops down.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::{Arc, Mutex as StdMutex};
    ///
    /// use mcpls_core::bridge::{NotificationCache, Translator, WorkspaceRoots};
    /// use mcpls_core::config::{McpConfig, ProjectConfigStatus};
    /// use mcpls_core::mcp::{McplsServer, SubscriptionRegistry};
    /// use tokio::sync::Mutex;
    /// use tokio_util::sync::CancellationToken;
    ///
    /// let stop = CancellationToken::new();
    /// let _server = McplsServer::new(
    ///     Arc::new(Translator::new()),
    ///     Arc::new(Mutex::new(NotificationCache::new())),
    ///     WorkspaceRoots::default(),
    ///     SubscriptionRegistry::new(),
    ///     ProjectConfigStatus::NotIgnored,
    ///     McpConfig::default(),
    /// )
    /// .with_stop(stop.clone());
    /// // Announce shutdown before tearing the serve loops down.
    /// stop.cancel();
    /// ```
    #[must_use]
    pub fn with_stop(mut self, stop: CancellationToken) -> Self {
        self.stop = stop;
        self
    }

    /// Build a new server instance for a new HTTP session, giving it its own
    /// isolated subscription state that joins the same [`SubscriptionRegistry`]
    /// on its first subscribe.
    ///
    /// Every other piece of shared state (translator, notification cache,
    /// workspace roots, config) is shared with the original via a cheap `Arc`
    /// clone -- only the subscription state is fresh. A new `BridgeContext`
    /// field must be listed here; see that type's docs for the state rule.
    /// Called from the HTTP transport's service factory (see
    /// `transport::run_http`); stdio never calls this, since it only ever
    /// serves the one session `McplsServer::new` already built.
    ///
    /// "Per session" narrows to "per request" on rmcp's stateless HTTP path;
    /// such an instance is rejected by `subscribe`/`unsubscribe` and so never
    /// registers.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::{Arc, Mutex as StdMutex};
    ///
    /// use mcpls_core::bridge::{NotificationCache, Translator, WorkspaceRoots};
    /// use mcpls_core::config::{McpConfig, ProjectConfigStatus};
    /// use mcpls_core::mcp::{McplsServer, SubscriptionRegistry};
    /// use tokio::sync::Mutex;
    ///
    /// let server = McplsServer::new(
    ///     Arc::new(Translator::new()),
    ///     Arc::new(Mutex::new(NotificationCache::new())),
    ///     WorkspaceRoots::default(),
    ///     SubscriptionRegistry::new(),
    ///     ProjectConfigStatus::NotIgnored,
    ///     McpConfig::default(),
    /// );
    /// // One `McplsServer` clone per HTTP session; each gets isolated resource
    /// // subscriptions while still sharing the same LSP-facing state.
    /// let _session = server.for_new_session();
    /// ```
    #[must_use]
    pub fn for_new_session(&self) -> Self {
        let context = Arc::new(BridgeContext {
            translator: Arc::clone(&self.context.translator),
            notification_cache: Arc::clone(&self.context.notification_cache),
            workspace_roots: self.context.workspace_roots.clone(),
            session: self.context.session.sibling(),
            project_config_status: self.context.project_config_status,
            mcp: self.context.mcp.clone(),
        });
        Self {
            diagnostics_generation: self.diagnostics_generation.clone(),
            dispatcher: self.dispatcher.clone(),
            snapshot_owner: self.snapshot_owner.as_ref().and_then(|_| {
                self.dispatcher
                    .as_ref()
                    .map(crate::dispatcher::SnapshotOwner::new)
            }),
            snapshot_hold_token: None,
            workspace_sessions: Arc::default(),
            hierarchy_contexts: self.hierarchy_contexts.clone(),
            completion_refs: Arc::default(),
            inlay_hint_refs: Arc::default(),
            context,
            tool_router: Arc::clone(&self.tool_router),
            stop: self.stop.clone(),
            usage: self.usage.clone(),
        }
    }

    /// The token a transport cancels to announce shutdown; see [`Self::with_stop`].
    pub(crate) fn stop_token(&self) -> CancellationToken {
        self.stop.clone()
    }

    /// This instance's [`SubscriptionRegistry`], so a test exercising the
    /// real HTTP factory/session-close path (`transport.rs`'s integration
    /// tests) can assert on registry state without reaching into private
    /// `BridgeContext` fields cross-module.
    #[cfg(test)]
    pub(crate) fn subscription_registry(&self) -> SubscriptionRegistry {
        self.context.session.registry()
    }

    /// The declared tools with the read-only annotation default applied and
    /// their schemas exactly as the generator produced them.
    ///
    /// [`Self::build_tool_router`] shapes these schemas; this stays separate so
    /// the schema-shaping tests can compare the two.
    pub(super) fn unshaped_tool_router() -> ToolRouter<Self> {
        let mut router = Self::declared_tool_router();
        router.map.remove("get_workspace_status");
        for name in SNAPSHOT_TOOLS {
            router.map.remove(name);
        }
        for route in router.map.values_mut() {
            let title = route.attr.title.clone();
            route.attr.annotations.get_or_insert_with(|| {
                ToolAnnotations::from_raw(title, Some(true), Some(false), Some(true), None)
            });
        }
        dispatch::shape_workspace_schemas(&mut router);
        diagnostics_batch::shape_schema(&mut router);
        outline_batch::shape_schema(&mut router);
        diagnostics_delta::shape_schema(&mut router);
        symbol_context::shape_schema(&mut router);
        call_graph::shape_schema(&mut router);
        // Navigation wires are shared; only the supported consumers advertise references.
        for route in router.map.values_mut() {
            let tool = &mut route.attr;
            if !matches!(
                tool.name.as_ref(),
                "get_hover" | "get_definition" | "get_references" | "get_symbol_context"
            ) && let Some(properties) = Arc::make_mut(&mut tool.input_schema)
                .get_mut("properties")
                .and_then(serde_json::Value::as_object_mut)
            {
                properties.remove("symbol_ref");
            }
            if !matches!(
                tool.name.as_ref(),
                "get_hover"
                    | "get_definition"
                    | "get_references"
                    | "get_symbol_context"
                    | "get_incoming_calls"
                    | "get_outgoing_calls"
                    | "get_call_graph"
            ) {
                let schema = Arc::make_mut(&mut tool.input_schema);
                if let Some(properties) = schema
                    .get_mut("properties")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    properties.remove("symbol_target");
                }
                if let Some(definitions) = schema
                    .get_mut("$defs")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    definitions.remove("SymbolTargetEnvelope");
                }
                if tool.name.as_ref() == "prepare_call_hierarchy"
                    && let Some(required) = schema
                        .entry("required")
                        .or_insert_with(|| serde_json::json!([]))
                        .as_array_mut()
                {
                    required.push(serde_json::json!("file_path"));
                }
            }
        }
        // Other navigation tools retain their existing response schema.
        for name in [
            "go_to_declaration",
            "go_to_implementation",
            "go_to_type_definition",
        ] {
            if let Some(route) = router.map.get_mut(name)
                && let Some(output) = &mut route.attr.output_schema
                && let Some(definitions) = Arc::make_mut(output)
                    .get_mut("$defs")
                    .and_then(serde_json::Value::as_object_mut)
            {
                if let Some(properties) = definitions
                    .get_mut("NavigationObservation")
                    .and_then(|schema| schema.get_mut("properties"))
                    .and_then(serde_json::Value::as_object_mut)
                {
                    properties.remove("symbol_target");
                    properties.remove("symbol_target_unavailable");
                }
                definitions.remove("SymbolTargetEnvelope");
                definitions.remove("SymbolTargetUnavailable");
            }
        }
        router
    }

    /// Router for every MCP tool, with the read-only classification applied
    /// and, when `prefix` is configured, every tool name rewritten to
    /// `{prefix}_{name}`.
    ///
    /// Most mcpls tools are read-only LSP queries: `rename_symbol`,
    /// `format_document` and `get_code_actions` return a *proposed*
    /// `WorkspaceEdit` and never write to disk. Applying that once here
    /// replaces an identical `annotations(...)` block on every `#[tool]`
    /// attributes. A tool declaring its own annotations keeps them;
    /// `test_tool_annotation_classifications_match_intent` forces a future
    /// mutating tool to write down an explicit classification rather than
    /// inherit this default silently. Feedback appends and server restarts declare
    /// their own mutating classifications.
    ///
    /// With `prefix: None`, the golden snapshot pins the default unprefixed
    /// surface, including optional workspace selectors and continuation fields.
    ///
    /// The rename re-keys `router.map` via [`ToolRouter::add_route`] rather
    /// than inserting directly, so it goes through rmcp's own
    /// `validate_and_warn_tool_name` for defence-in-depth. It does **not**
    /// re-key `ToolRouter`'s private `disabled` set -- inert today (mcpls
    /// never calls `disable_route`/`with_disabled`, pinned by
    /// `test_no_route_is_ever_disabled` below), but a latent bug the moment
    /// that changes: any future `disable_route` call must name the
    /// already-prefixed tool name and must run strictly after this rename.
    pub(super) fn build_tool_router(prefix: Option<&ToolPrefix>) -> ToolRouter<Self> {
        let mut router = Self::unshaped_tool_router();
        shape_tool_schemas(router.map.values_mut().map(|route| &mut route.attr));
        if let Some(prefix) = prefix {
            debug_assert!(router.map.keys().all(|name| router.has_route(name)));
            let unprefixed = std::mem::take(&mut router.map);
            let entry_count = unprefixed.len();
            for (_, mut route) in unprefixed {
                route.attr.name = Cow::Owned(prefixed_tool_name(Some(prefix), &route.attr.name));
                router.add_route(route);
            }
            debug_assert_eq!(router.map.len(), entry_count);
        }
        router
    }

    /// Select the fixed catalog with matching prefixed discovery and dispatch.
    fn build_profile_tool_router(
        prefix: Option<&ToolPrefix>,
        profile: ToolProfile,
    ) -> ToolRouter<Self> {
        let mut router = Self::build_tool_router(prefix);
        for tool in McpTool::ALL {
            if !tool.enabled(profile) {
                router
                    .map
                    .remove(prefixed_tool_name(prefix, tool.name()).as_str());
            }
        }
        router
    }

    /// Collect bounded context for one primary-file symbol.
    #[tool(
        description = "Read a symbol’s source and type in one request. Use position (1-based UTF-16) or symbol_name. Default sections are source and hover. call_path_filter applies only to outgoing_calls. resolve:direct uses the query. resolve:definition follows one reliable in-workspace definition and adds query/resolution. Check each section’s status. Freshness is unknown and collection is non-atomic.",
        title = "Symbol Context"
    )]
    async fn get_symbol_context(
        &self,
        Parameters(params): Parameters<super::tools::SymbolContextParams>,
    ) -> Result<rmcp::model::CallToolResult, McpError> {
        self.symbol_context(params).await
    }

    /// Get hover information at a position in a file.
    #[tool(
        description = concat!("Type and documentation info for a symbol. Returns signatures, docs, and inferred types. ", name_addressing_note!(), " ", positions_note_request!()),
        title = "Hover"
    )]
    async fn get_hover(
        &self,
        Parameters(target): Parameters<SymbolTargetParams>,
    ) -> Result<Json<Addressed<HoverResult>>, McpError> {
        let translator = &self.context.translator;
        self.addressed(target, AddressableTool::Hover, |file_path, position| {
            translator.handle_hover(file_path, position)
        })
        .await
    }

    /// Get the definition location of a symbol.
    #[tool(
        description = concat!("Go from a use to the symbol’s definition. Use absolute file_path with 1-based UTF-16 coordinates, symbol_name, or a portable target. include_targets:true returns reusable targets. ", location_source_note!()),
        title = "Go to Definition"
    )]
    async fn get_definition(
        &self,
        Parameters(DefinitionParams {
            navigation:
                NavigationParams {
                    target,
                    context,
                    include_source,
                    broader_context,
                },
            include_targets,
        }): Parameters<DefinitionParams>,
    ) -> Result<Json<Addressed<crate::bridge::NavigationResult>>, McpError> {
        let translator = &self.context.translator;
        self.addressed(
            target,
            AddressableTool::Definition,
            |file_path, position| async move {
                let mut result = translator
                    .handle_definition_with_source_context(
                        file_path,
                        position,
                        context,
                        include_source,
                        broader_context,
                    )
                    .await?;
                if include_targets {
                    let entries = result
                        .locations
                        .iter()
                        .map(|entry| (entry.location.uri.clone(), entry.location.range.start))
                        .collect::<Vec<_>>();
                    let targets = translator
                        .portable_targets(
                            entries,
                            result.positions_degraded.map(|_| "positions_degraded"),
                        )
                        .await;
                    for (entry, target) in result.locations.iter_mut().zip(targets) {
                        match target {
                            Ok(target) => entry.symbol_target = Some(target),
                            Err(reason) => entry.symbol_target_unavailable = Some(reason),
                        }
                    }
                }
                Ok(self.format_navigation_locations(result))
            },
        )
        .await
    }

    /// Find all references to a symbol.
    #[tool(
        description = "Find references in server order, including duplicates. mode:files groups exact URIs with bounded examples. Use a group’s file_path as path_filter. include_targets returns portable targets. context:symbol_source adds bodies in locations mode. include_source and broader_context add excerpts. Resolve relative URIs against workspace_root. indexing_in_progress flags a partial index. truncated flags omissions. positions_degraded flags an uncertain query or inexact columns. out_of_workspace is advisory.",
        title = "Find References"
    )]
    async fn get_references(
        &self,
        Parameters(ReferencesParams {
            target,
            include_declaration,
            include_targets,
            context,
            options,
        }): Parameters<ReferencesParams>,
    ) -> Result<Json<Addressed<ReferencesResult>>, McpError> {
        let translator = &self.context.translator;
        self.addressed(
            target,
            AddressableTool::References,
            |file_path, position| async move {
                let mut result = translator
                    .handle_references_with_options(
                        file_path,
                        position,
                        include_declaration,
                        context,
                        options,
                    )
                    .await?;
                if include_targets && !result.result.locations.is_empty() {
                    let entries = result
                        .result
                        .locations
                        .iter()
                        .map(|entry| (entry.uri.clone(), entry.range.start))
                        .collect::<Vec<_>>();
                    let targets = translator
                        .portable_targets(
                            entries,
                            result
                                .result
                                .positions_degraded
                                .map(|_| "positions_degraded"),
                        )
                        .await;
                    for (entry, target) in result.result.locations.iter_mut().zip(targets) {
                        match target {
                            Ok(target) => entry.symbol_target = Some(target),
                            Err(reason) => entry.symbol_target_unavailable = Some(reason),
                        }
                    }
                }
                result.workspace_root = self
                    .relativize_locations(&mut result.result.locations, |entry| {
                        &mut entry.location.inner
                    });
                Ok(result)
            },
        )
        .await
    }

    /// Get diagnostics for a file.
    #[tool(
        description = concat!("Check diagnostics for known files. Use file_path or file_paths (1..32, same workspace). Batch returns ordered reports or errors and caps diagnostics per file and overall. include_related adds provider messages and usable 1-based UTF-16 locations. context:enclosing_symbol adds symbol metadata. Origin: pull, push_cache or cache_after_failed_pull. An empty report means clean only when published, untruncated and outside indexing. push_notifications_degraded indicates lost push diagnostics after restart. ", positions_note_response!()),
        title = "Diagnostics"
    )]
    async fn get_diagnostics(
        &self,
        Parameters(DiagnosticsParams {
            file_path,
            context,
            include_related,
        }): Parameters<DiagnosticsParams>,
    ) -> Result<Json<DiagnosticsResponse>, McpError> {
        let view = if include_related {
            DiagnosticsView::WithRelated
        } else {
            DiagnosticsView::Standalone
        };
        self.diagnostics_for_context(file_path, context, view).await
    }

    async fn diagnostics_for_context(
        &self,
        file_path: PathBuf,
        context: crate::bridge::ResultContext,
        view: DiagnosticsView,
    ) -> Result<Json<DiagnosticsResponse>, McpError> {
        let file_path = parse_client_path(file_path)?;
        // Resolved from the validated/canonicalized path (mirrors
        // `read_resource`), not the raw client-supplied path: a symlink
        // whose extension differs from its target must route to the same
        // language `handle_diagnostics`'s own validation resolves, or this
        // could observe the wrong server's (or no server's) indexing state.
        // Best-effort (`.ok()`): an invalid/out-of-workspace path just reads
        // `false` here and fails properly inside `handle_diagnostics` below,
        // and a failed-to-start server's `ServerFailedToStart` is likewise
        // reported there by the pull request itself.
        let validated = self.context.translator.validate_path(&file_path).await;
        let route_id = validated.as_ref().ok().and_then(|validated_path| {
            self.context
                .translator
                .diagnostics_route_for_path(validated_path.as_path())
                .server_id()
                .cloned()
        });

        // Sampled before and after the pull: indexing may finish, or a respawn may mark push-degraded, mid-pull.
        let before = {
            let cache = self.context.notification_cache.lock().await;
            RouteSignals::sample(&cache, route_id.as_ref())
        };

        // Merging push-model (flycheck/clippy) diagnostics into the pull
        // result, including the pull-error-but-cache-has-data fallback, is
        // handled inside handle_diagnostics itself -- see its doc comment.
        let result = async {
            let path = validated?;
            self.context
                .translator
                .handle_validated_diagnostics_for_context(
                    &path,
                    context,
                    &self.context.notification_cache,
                    view,
                )
                .await
        }
        .await;

        let after = {
            let cache = self.context.notification_cache.lock().await;
            RouteSignals::sample(&cache, route_id.as_ref())
        };
        let signals = before.union(after);

        self.structured_result(result.map(|(answer, related)| DiagnosticsResponse {
            result: DiagnosticsReportBody::new(answer.result, related),
            availability: answer.availability,
            origin: answer.origin,
            signals,
        }))
    }

    /// Pull diagnostics for one workspace provider.
    #[tool(
        description = "Request a workspace diagnostic report from one configured provider, including unopened files. Dispatcher requires workspace_path. directory_path filters before output limits. Check status and truncated before interpreting an empty report. Ranges are zero-based and use the reported position_encoding.",
        title = "Workspace Diagnostics"
    )]
    async fn get_workspace_diagnostics(
        &self,
        Parameters(WorkspaceDiagnosticsParams {
            server,
            directory_path,
        }): Parameters<WorkspaceDiagnosticsParams>,
    ) -> Result<Json<crate::bridge::WorkspaceDiagnosticsReport>, McpError> {
        if !self
            .context
            .translator
            .has_workspace_diagnostic_server(&server)
        {
            return Err(McpError::invalid_params(
                "server must be a configured server ID",
                None,
            ));
        }
        usage::observe_runtime(&self.context.workspace_roots);
        let directory = if let Some(path) = directory_path {
            let invalid = || {
                McpError::invalid_params(
                    "directory_path must be an absolute path to an existing directory in the selected workspace",
                    None,
                )
            };
            if !path.is_absolute() {
                return Err(invalid());
            }
            let path = parse_client_path(path)?;
            let canonical = self
                .context
                .translator
                .validate_path(&path)
                .await
                .map_err(|_| invalid())?;
            if !tokio::fs::symlink_metadata(canonical.as_path())
                .await
                .is_ok_and(|metadata| metadata.is_dir())
            {
                return Err(invalid());
            }
            Some(canonical)
        } else {
            None
        };
        self.context
            .translator
            .workspace_diagnostics(server, directory.as_ref())
            .await
            .map_err(|error| self.render_error(error))?
            .map(Json)
            .ok_or_else(|| McpError::internal_error("workspace diagnostics unavailable", None))
    }

    /// Capture or compare a bounded caller-held diagnostic observation.
    #[tool(
        description = "Compare one file’s diagnostics with a saved baseline, or capture a baseline for later comparison. Reuse the returned baseline verbatim. mode:refresh synchronizes and pulls; cached reads resident data. Resolved indices mark absence from a complete comparable report. Source freshness is unknown, so verify fixes in the source. Incomplete evidence retains matches and uncertain_removed. Baselines expire when the runtime or server identity changes.",
        title = "Diagnostics Delta"
    )]
    async fn diagnostics_delta(
        &self,
        Parameters(input): Parameters<serde_json::Map<String, serde_json::Value>>,
    ) -> Result<Json<serde_json::Map<String, serde_json::Value>>, McpError> {
        self.diagnostic_delta(serde_json::Value::Object(input))
            .await
            .and_then(|value| {
                value
                    .as_object()
                    .cloned()
                    .map(Json)
                    .ok_or_else(|| McpError::internal_error("invalid delta output", None))
            })
    }

    /// Rename a symbol across the workspace.
    // read-only: returns a proposed WorkspaceEdit, does not apply it -- mcpls
    // has no write-back path today; revisit if that changes.
    #[tool(
        description = "Propose a rename by position or symbol_name. Ambiguous names return candidates. Prepare when supported. status:proposed carries position, preparation and ordered changes. A change with kind is a file operation. not_renameable has no edits. Reject nonempty dropped and check preview.status. full:true returns exact, unredacted edits. Previews redact configured secrets. positions_degraded flags an unreliable target or inexact columns. Analysis freshness is unknown.",
        title = "Rename Symbol"
    )]
    async fn rename_symbol(
        &self,
        Parameters(RenameParams {
            target,
            new_name,
            full,
        }): Parameters<RenameParams>,
    ) -> Result<Json<Addressed<RenameResult>>, McpError> {
        let translator = &self.context.translator;
        let (file_path, target) = parse_target(target.file_path, target.target)?;
        let answer = async {
            let resolved = translator
                .resolve_symbol_target(&file_path, target, AddressableTool::Rename)
                .await?;
            let mut result = translator
                .handle_rename_with_options(
                    file_path,
                    resolved.position,
                    new_name,
                    full,
                    resolved.positions_degraded,
                )
                .await?;
            result.positions_degraded = result.positions_degraded.max(resolved.positions_degraded);
            Ok(Addressed {
                result,
                resolved_symbol: resolved.resolved,
            })
        }
        .await;
        self.structured_result(answer)
    }

    /// Preview edits proposed by the language server for a single file move.
    #[tool(
        description = "Preview dependent edits for moving an existing file to an unused path in an existing directory in the same workspace. Use absolute paths. The source language's server must statically register willRenameFiles for the source. Empty changes without dropped means the server proposed no edits. full:true includes exact normalized raw edits. Nonempty dropped means incomplete. positions_degraded:response means inexact edit columns. Preview diffs use observed source and analysis_freshness is unknown. No files are moved or edited.",
        title = "Preview File Move"
    )]
    async fn preview_file_move(
        &self,
        Parameters(PreviewFileMoveParams {
            file_path,
            new_file_path,
            full,
        }): Parameters<PreviewFileMoveParams>,
    ) -> Result<Json<FileMoveResult>, McpError> {
        let file_path = parse_client_path(file_path)?;
        let new_file_path = parse_client_path(new_file_path)?;
        self.structured_result(
            self.context
                .translator
                .handle_file_move(file_path, new_file_path, full)
                .await,
        )
    }

    /// Get code completion suggestions.
    #[tool(
        description = "Find API members or other completion candidates at the cursor (1-based UTF-16). Ranked by typed-prefix match and sortText. limit is 1..100 (default 20). include_documentation and include_completion_refs default false. Use completion_ref with resolve_completion in the same session. trigger is 1..8 bytes or null. omitted_count/truncated/truncated_fields report local limits. provider_is_incomplete preserves bool|null. positions_degraded:request means an unreliable target. Returns candidates only.",
        title = "Completions"
    )]
    async fn get_completions(
        &self,
        Parameters(CompletionsParams {
            position:
                PositionParams {
                    file_path,
                    line,
                    character,
                },
            trigger,
            limit,
            include_documentation,
            include_completion_refs,
        }): Parameters<CompletionsParams>,
    ) -> Result<Json<CompletionsResult<ListedCompletion>>, McpError> {
        let file_path = parse_client_path(file_path)?;
        let position = parse_position(line, character)?;
        let translator = &self.context.translator;
        if !include_completion_refs {
            let mut result = translator
                .handle_completions(file_path, position, trigger, limit, include_documentation)
                .await
                .map_err(|error| self.render_error(error))?
                .map_items(|display| ListedCompletion {
                    display,
                    completion_ref: None,
                });
            self.bound_completion_list(&mut result)?;
            return Ok(Json(result));
        }

        let (result, origin) = translator
            .handle_selectable_completions(
                file_path,
                position,
                trigger,
                limit,
                include_documentation,
            )
            .await
            .map_err(|error| self.render_error(error))?;
        let origin = origin.map(Arc::new);
        let mut selections = Vec::with_capacity(result.items.len());
        let mut result = result.map_items(|candidate| {
            let selected = candidate.item.zip(origin.as_ref()).map(|(item, origin)| {
                (
                    crate::dispatcher::opaque(),
                    SelectedCompletion {
                        item,
                        origin: Arc::clone(origin),
                    },
                )
            });
            let completion_ref = selected.as_ref().map(|(reference, _)| reference.clone());
            selections.push(selected);
            ListedCompletion {
                display: candidate.display,
                completion_ref,
            }
        });
        self.bound_completion_list(&mut result)?;
        let mut refs = lock_std(&self.completion_refs);
        for (reference, selection) in selections.into_iter().take(result.items.len()).flatten() {
            refs.retain(reference, selection);
        }
        drop(refs);
        Ok(Json(result))
    }

    /// Resolve the selected completion's deferred display fields.
    #[tool(
        description = "Resolve one candidate from get_completions using the original absolute file_path and opaque completion_ref in the same session. Stale reference: list again. Returns status resolved with bounded display fields or unsupported with item:null. No edits or commands.",
        title = "Resolve Completion"
    )]
    async fn resolve_completion(
        &self,
        Parameters(ResolveCompletionParams {
            file_path,
            completion_ref,
        }): Parameters<ResolveCompletionParams>,
    ) -> Result<Json<ResolveCompletionResult>, McpError> {
        let path = parse_client_path(file_path)?;
        let translator = &self.context.translator;
        let path = translator
            .validate_path(&path)
            .await
            .map_err(|error| self.render_error(error))?;
        let selected = lock_std(&self.completion_refs)
            .get(&completion_ref)
            .ok_or_else(completion::stale_reference)?;
        if selected.origin.path != path.as_path() {
            return Err(McpError::invalid_params(
                "completion_ref belongs to a different file_path",
                None,
            ));
        }
        let redactions = translator.server_text_redactions();
        match translator
            .handle_resolve_completion(&path, &selected.origin, &selected.item)
            .await
            .map_err(|error| self.render_error(error))?
        {
            CompletionResolution::Stale => Err(completion::stale_reference()),
            CompletionResolution::Unsupported => Ok(Json(ResolveCompletionResult::new(None))),
            CompletionResolution::Resolved(mut item) => {
                completion::bound_display(&mut item, &redactions);
                Ok(Json(ResolveCompletionResult::new(Some(item))))
            }
        }
    }

    /// Get all symbols in a document.
    #[tool(
        description = concat!("Get symbols in one file with full ranges and the available hierarchy. Providers without hierarchical symbols return a flat list. ", positions_note_response!()),
        title = "Document Symbols"
    )]
    async fn get_document_symbols(
        &self,
        Parameters(DocumentSymbolsParams { file_path }): Parameters<DocumentSymbolsParams>,
    ) -> Result<Json<DocumentSymbolsResult>, McpError> {
        let file_path = parse_client_path(file_path)?;
        self.structured_result(
            self.context
                .translator
                .handle_document_symbols(file_path)
                .await,
        )
    }

    /// Return compact document navigation.
    #[tool(
        description = "List filtered symbols. Use absolute file_path or file_paths (1–32 paths in one workspace) for first pages with shared filters and per-file limit. Batch results are ordered and may contain item errors. Continue an outline with file_path, offset=next_offset, source_revision, any runtime_generation, and the same filters. Restart at offset 0 on stale_continuation. Flat positions are approximate. positions_degraded:response flags inexact columns.",
        title = "Document Outline"
    )]
    async fn get_document_outline(
        &self,
        Parameters(params): Parameters<DocumentOutlineParams>,
    ) -> Result<Json<DocumentOutlineResult>, McpError> {
        let mut result = self.read_document_outline(params).await?;
        if !result.truncated {
            result.source_revision = None;
        }
        Ok(Json(result))
    }

    async fn read_document_outline(
        &self,
        DocumentOutlineParams {
            include_targets,
            file_path,
            query,
            kind_filter,
            offset,
            limit,
            source_revision,
        }: DocumentOutlineParams,
    ) -> Result<DocumentOutlineResult, McpError> {
        if !file_path.is_absolute() {
            return Err(McpError::invalid_params("file_path must be absolute", None));
        }
        let file_path = parse_client_path(file_path)?;
        let kind_filter = parse_kind_filter(kind_filter, KindFilterField::KindFilter)?;
        let translator = &self.context.translator;
        let qualified_query = query
            .as_ref()
            .filter(|query| {
                offset == 0
                    && query.len() <= crate::bridge::MAX_WORKSPACE_QUERY_BYTES
                    && query.contains('.')
                    && query.split('.').all(|segment| !segment.is_empty())
            })
            .cloned();
        let mut result = translator
            .read_document_outline(
                file_path.clone(),
                query,
                kind_filter,
                offset,
                limit,
                source_revision.as_deref(),
            )
            .await
            .map_err(|error| self.render_error(error))?;
        if result.symbols.is_empty()
            && let Some(query) = qualified_query.as_deref()
            && let Some((_, leaf)) = query.rsplit_once('.')
        {
            let named_call = if SymbolName::new(query).is_ok() {
                let symbol_context = prefixed_tool_name(
                    self.context.mcp.tool_prefix.as_ref(),
                    McpTool::GetSymbolContext.name(),
                );
                let qualified_name = serde_json::json!(query);
                format!(
                    " If you know the qualified name, call {symbol_context} with the same \
                     file_path and symbol_name: {qualified_name}."
                )
            } else {
                String::new()
            };
            let leaf = serde_json::json!(leaf);
            result.next_action = Some(format!(
                "Outline query matches a case-sensitive substring of each symbol's own name. \
                 Try query: {leaf} and select the matching name_path.{named_call}"
            ));
        }
        if include_targets {
            let uri = crate::bridge::path_to_uri(file_path.as_path())
                .map_err(|error| self.render_error(error))?;
            let reason = if result.positions_degraded.is_some() {
                Some("positions_degraded")
            } else if result.fidelity == crate::bridge::SymbolFidelity::Flat {
                Some("approximate_position")
            } else {
                None
            };
            let entries = result
                .symbols
                .iter()
                .map(|entry| (uri.clone(), entry.position))
                .collect::<Vec<_>>();
            let targets = translator.portable_targets(entries, reason).await;
            for (entry, target) in result.symbols.iter_mut().zip(targets) {
                match target {
                    Ok(target) => entry.symbol_target = Some(target),
                    Err(reason) => entry.symbol_target_unavailable = Some(reason),
                }
            }
        }
        result.redact_server_text(&translator.server_text_redactions());
        Ok(result)
    }

    /// Format a document according to language server rules.
    // read-only: returns proposed text edits, does not apply them -- mcpls
    // has no write-back path today; revisit if that changes.
    #[tool(
        description = "Propose whole-file formatting as one changes document, including empty successful edits. full:true includes exact normalized edits. Previews mask configured secrets. Raw edits retain unredacted replacement text. Apply only complete edits with verified ranges. positions_degraded:response flags inexact edit columns. Check preview.status. Analysis freshness is unknown.",
        title = "Format Document"
    )]
    async fn format_document(
        &self,
        Parameters(FormatDocumentParams {
            full,
            file_path,
            tab_size,
            insert_spaces,
        }): Parameters<FormatDocumentParams>,
    ) -> Result<Json<FormatDocumentResult>, McpError> {
        let file_path = parse_client_path(file_path)?;
        self.structured_result(
            self.context
                .translator
                .handle_format_document_with_options(file_path, tab_size, insert_spaces, full)
                .await,
        )
    }

    /// Search for symbols across the workspace.
    #[tool(
        description = concat!("Find workspace symbols when you know part of the name but lack the file path. Multi-provider results name the server for each symbol. Outcomes follow config order. For not_started, make a file-scoped request in that language, then retry. For initializing, wait for startup. For unavailable, check server status and logs. include_targets adds portable targets or unavailable reasons. truncated flags omitted matches. Guidance covers empty answers and TypeScript recovery. ", positions_note_response!(), " ", out_of_workspace_note!(), " ", index_coverage_note!()),
        title = "Workspace Symbol Search"
    )]
    async fn workspace_symbol_search(
        &self,
        Parameters(params): Parameters<WorkspaceSymbolParams>,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<Json<WorkspaceSymbolResult>, McpError> {
        self.search_workspace_symbols(
            params,
            context
                .extensions
                .get::<dispatch::IdleWorkspaceSymbolProviders>(),
        )
        .await
    }

    async fn search_workspace_symbols(
        &self,
        WorkspaceSymbolParams {
            include_targets,
            query,
            kind_filter,
            limit,
        }: WorkspaceSymbolParams,
        idle: Option<&dispatch::IdleWorkspaceSymbolProviders>,
    ) -> Result<Json<WorkspaceSymbolResult>, McpError> {
        let kind_filter = parse_kind_filter(kind_filter, KindFilterField::KindFilter)?;
        let query = crate::bridge::WorkspaceQuery::new(query).map_err(client_input_error)?;
        usage::observe_runtime(&self.context.workspace_roots);
        let translator = &self.context.translator;
        let mut result = translator
            .handle_workspace_symbol(query, kind_filter, limit)
            .await
            .map_err(|error| self.render_error(error))?;
        if let Some(idle) = idle {
            for row in &mut result.servers {
                if row.status == WorkspaceSymbolServerStatus::Initializing {
                    let reason = if idle.0.contains(&row.server) {
                        row.status = WorkspaceSymbolServerStatus::NotStarted;
                        WorkspaceSymbolGuidanceReason::NotStarted
                    } else {
                        WorkspaceSymbolGuidanceReason::Initializing
                    };
                    row.guidance = Some(WorkspaceSymbolGuidance::for_reason(reason));
                }
            }
        }
        if include_targets {
            let entries = result
                .symbols
                .iter()
                .map(|entry| (entry.location.uri.clone(), entry.location.range.start))
                .collect::<Vec<_>>();
            let targets = translator
                .portable_targets(
                    entries,
                    result.positions_degraded.map(|_| "positions_degraded"),
                )
                .await;
            for (entry, target) in result.symbols.iter_mut().zip(targets) {
                match target {
                    Ok(target) => entry.symbol_target = Some(target),
                    Err(reason) => entry.symbol_target_unavailable = Some(reason),
                }
            }
        }
        self.structured_result(Ok(result))
    }

    /// Get code actions for a range.
    // read-only: returns proposed CodeAction edits, does not apply them --
    // mcpls has no write-back path today; revisit if that changes.
    #[tool(
        description = "Propose actions for a range in the file. Use kind_filter:quickfix for fixes. edit.changes can include file operations tagged by kind. Reject nonempty edit.dropped and check preview.status. full:true returns exact, unredacted edits. Previews redact configured secrets. positions_degraded flags an unreliable target or inexact columns. truncated flags omitted actions, diagnostics or edits. Analysis freshness is unknown. Run command-only actions separately.",
        title = "Code Actions"
    )]
    async fn get_code_actions(
        &self,
        Parameters(CodeActionsParams {
            full,
            file_path,
            range,
            kind_filter,
        }): Parameters<CodeActionsParams>,
    ) -> Result<Json<CodeActionsResult>, McpError> {
        let file_path = parse_client_path(file_path)?;
        let kind_filter = parse_kind_filter(kind_filter, KindFilterField::KindFilter)?;
        self.structured_result(
            self.context
                .translator
                .handle_code_actions_with_options(
                    file_path,
                    parse_bounded_range(&range)?,
                    kind_filter,
                    full,
                )
                .await,
        )
    }

    /// Traverse a bounded caller or callee graph.
    #[tool(
        description = "Trace calls several levels in direction:incoming or outgoing. Set depth and max_nodes to bound traversal. Use 1-based UTF-16 position, symbol_name, symbol_target, or unchanged item. Edges point caller-to-callee and ranges belong to the caller. call_path_filter selects lexical peer paths. Excludes win. Empty/null is inactive. The root stays and rejected branches are pruned. usage.filtered_relationships counts examined rejections. Freshness is unknown and collection is non-atomic.",
        title = "Call Graph"
    )]
    async fn get_call_graph(
        &self,
        Parameters(params): Parameters<super::tools::CallGraphParams>,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<Json<serde_json::Value>, McpError> {
        self.get_call_graph_with_origin(
            params,
            context
                .extensions
                .get::<crate::bridge::HierarchyOrigin>()
                .cloned(),
            context
                .extensions
                .get::<crate::bridge::HierarchyOrigin>()
                .is_some(),
        )
        .await
    }

    async fn get_call_graph_with_origin(
        &self,
        params: super::tools::CallGraphParams,
        origin: Option<crate::bridge::HierarchyOrigin>,
        authenticated: bool,
    ) -> Result<Json<serde_json::Value>, McpError> {
        let start = match params.target {
            CallHierarchyCallsParams::Item { item } => crate::bridge::CallGraphStart::Item(
                Box::new(parse_hierarchy_item(item)?.with_origin(origin.clone())),
            ),
            CallHierarchyCallsParams::Target(target) => {
                if !target.file_path.is_absolute() {
                    return Err(McpError::invalid_params("file_path must be absolute", None));
                }
                let (path, target) = parse_target(target.file_path, target.target)?;
                crate::bridge::CallGraphStart::Target(path, target)
            }
        };
        let mut result = self
            .context
            .translator
            .handle_call_graph(
                start,
                crate::bridge::CallGraphOptions {
                    direction: params.direction,
                    depth: params.depth,
                    max_nodes: params.max_nodes,
                    authenticated,
                    call_path_filter: params.call_path_filter,
                },
                origin.clone(),
            )
            .await
            .map_err(|error| self.render_error(error))?;
        // Hierarchy identifiers and opaque data follow the existing payload
        // policy. Redaction detection never rewrites reusable provider fields.
        self.context
            .translator
            .server_text_redactions()
            .note_payload_json(&result);
        if !authenticated {
            crate::bridge::call_graph::enforce_final_bytes(&mut result);
        }
        Ok(Json(result))
    }

    /// Get incoming calls (callers).
    #[tool(
        description = "Find direct callers of a symbol. Use an unchanged item or absolute file_path with 1-based UTF-16 coordinates, symbol_name, or symbol_target. Direct results add status/indexing_in_progress and traverse only for a complete, reliable singleton. include_targets:true adds a symbol_target or unavailable reason per call. call_path_filter matches lexical caller paths. Excludes win. Empty/null is inactive. filtered_calls counts examined rejections. Budget cuts set truncated. out_of_workspace is advisory.",
        title = "Incoming Calls"
    )]
    async fn get_incoming_calls(
        &self,
        Parameters(params): Parameters<super::tools::FilteredCallHierarchyCallsParams>,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<Json<CallHierarchyCallsResult<IncomingCallsResult>>, McpError> {
        self.get_incoming_calls_with_origin(
            Parameters(params),
            context
                .extensions
                .get::<crate::bridge::HierarchyOrigin>()
                .cloned(),
            context.extensions.get::<CallTargetWorkspace>(),
        )
        .await
    }

    async fn get_incoming_calls_with_origin(
        &self,
        Parameters(params): Parameters<super::tools::FilteredCallHierarchyCallsParams>,
        origin: Option<crate::bridge::HierarchyOrigin>,
        workspace: Option<&CallTargetWorkspace>,
    ) -> Result<Json<CallHierarchyCallsResult<IncomingCallsResult>>, McpError> {
        self.call_hierarchy_calls(params.target, origin, |item| {
            self.context.translator.handle_incoming_calls_with_targets(
                item,
                params.call_path_filter.as_ref(),
                params.include_targets,
                workspace,
            )
        })
        .await
    }

    /// Get outgoing calls (callees).
    #[tool(
        description = "Find direct callees of a symbol. Use an unchanged item or absolute file_path with 1-based UTF-16 coordinates, symbol_name, or symbol_target. Direct results add status/indexing_in_progress and traverse only for a complete, reliable singleton. include_targets:true adds a symbol_target or unavailable reason per call. call_path_filter matches lexical callee paths. Excludes win. Empty/null is inactive. filtered_calls counts examined rejections. Budget cuts set truncated. out_of_workspace is advisory.",
        title = "Outgoing Calls"
    )]
    async fn get_outgoing_calls(
        &self,
        Parameters(params): Parameters<super::tools::FilteredCallHierarchyCallsParams>,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<Json<CallHierarchyCallsResult<OutgoingCallsResult>>, McpError> {
        self.get_outgoing_calls_with_origin(
            Parameters(params),
            context
                .extensions
                .get::<crate::bridge::HierarchyOrigin>()
                .cloned(),
            context.extensions.get::<CallTargetWorkspace>(),
        )
        .await
    }

    async fn get_outgoing_calls_with_origin(
        &self,
        Parameters(params): Parameters<super::tools::FilteredCallHierarchyCallsParams>,
        origin: Option<crate::bridge::HierarchyOrigin>,
        workspace: Option<&CallTargetWorkspace>,
    ) -> Result<Json<CallHierarchyCallsResult<OutgoingCallsResult>>, McpError> {
        self.call_hierarchy_calls(params.target, origin, |item| {
            self.context.translator.handle_outgoing_calls_with_targets(
                item,
                params.call_path_filter.as_ref(),
                params.include_targets,
                workspace,
            )
        })
        .await
    }

    /// Prepare type hierarchy at a position.
    #[tool(
        description = concat!("Choose a type hierarchy item when several candidates match a position. get_supertypes and get_subtypes already prepare direct requests. Pass the selected item unchanged. The fixed cap sets truncated when candidates are omitted. ", indexing_note!(), " ", positions_note_request!(), " ", out_of_workspace_note!()),
        title = "Prepare Type Hierarchy"
    )]
    async fn prepare_type_hierarchy(
        &self,
        Parameters(PositionParams {
            file_path,
            line,
            character,
        }): Parameters<PositionParams>,
    ) -> Result<Json<Indexed<TypeHierarchyResult>>, McpError> {
        let file_path = parse_client_path(file_path)?;
        self.structured_result(
            self.context
                .translator
                .handle_type_hierarchy_prepare(file_path, parse_position(line, character)?)
                .await,
        )
    }

    /// Get the supertypes (bases) of a type hierarchy item.
    #[tool(
        description = concat!("Find direct supertypes, such as base classes and implemented interfaces. Use absolute file_path with 1-based UTF-16 coordinates or symbol_name with optional symbol_kind/container. Use an unchanged item for one-level traversal. Direct status: ok, no_item, selection_required (multiple or truncated candidates), or preparation_incomplete (degraded positions, takes precedence). Only a complete, reliable singleton traverses. Direct results include indexing_in_progress and name queries include resolved_symbol. Omitted items set truncated. ", positions_note_request!(), " ", out_of_workspace_note!()),
        title = "Supertypes"
    )]
    async fn get_supertypes(
        &self,
        Parameters(params): Parameters<TypeHierarchyWalkParams>,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<Json<TypeHierarchyWalkResult>, McpError> {
        self.get_supertypes_with_origin(
            Parameters(params),
            context
                .extensions
                .get::<crate::bridge::HierarchyOrigin>()
                .cloned(),
        )
        .await
    }

    async fn get_supertypes_with_origin(
        &self,
        Parameters(params): Parameters<TypeHierarchyWalkParams>,
        origin: Option<crate::bridge::HierarchyOrigin>,
    ) -> Result<Json<TypeHierarchyWalkResult>, McpError> {
        self.type_hierarchy_walk(params, origin, |item| {
            self.context.translator.handle_supertypes(item)
        })
        .await
    }

    /// Get the subtypes (derived types) of a type hierarchy item.
    #[tool(
        description = concat!("Find direct subtypes, such as derived classes and implementors. Use absolute file_path with 1-based UTF-16 coordinates or symbol_name with optional symbol_kind/container. Use an unchanged item for one-level traversal. Direct status: ok, no_item, selection_required (multiple or truncated candidates), or preparation_incomplete (degraded positions, takes precedence). Only a complete, reliable singleton traverses. Direct results include indexing_in_progress and name queries include resolved_symbol. Omitted items set truncated. ", positions_note_request!(), " ", out_of_workspace_note!()),
        title = "Subtypes"
    )]
    async fn get_subtypes(
        &self,
        Parameters(params): Parameters<TypeHierarchyWalkParams>,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<Json<TypeHierarchyWalkResult>, McpError> {
        self.get_subtypes_with_origin(
            Parameters(params),
            context
                .extensions
                .get::<crate::bridge::HierarchyOrigin>()
                .cloned(),
        )
        .await
    }

    async fn get_subtypes_with_origin(
        &self,
        Parameters(params): Parameters<TypeHierarchyWalkParams>,
        origin: Option<crate::bridge::HierarchyOrigin>,
    ) -> Result<Json<TypeHierarchyWalkResult>, McpError> {
        self.type_hierarchy_walk(params, origin, |item| {
            self.context.translator.handle_subtypes(item)
        })
        .await
    }

    /// Get all occurrences of the symbol at a position within one file.
    #[tool(
        description = concat!("Mark occurrences of the symbol at the given position in this file as read, write, or text. A fixed cap sets truncated when occurrences are omitted. ", positions_note_request!()),
        title = "Document Highlights"
    )]
    async fn get_document_highlights(
        &self,
        Parameters(PositionParams {
            file_path,
            line,
            character,
        }): Parameters<PositionParams>,
    ) -> Result<Json<DocumentHighlightsResult>, McpError> {
        let file_path = parse_client_path(file_path)?;
        self.structured_result(
            self.context
                .translator
                .handle_document_highlights(file_path, parse_position(line, character)?)
                .await,
        )
    }

    /// Get the chain of ranges enclosing a position.
    #[tool(
        description = "Server-reported enclosing ranges, innermost first; pass them to get_code_actions or format_range. Fixed cap; `truncated: true` means outermost ranges were dropped. Non-UTF-16 only: `positions_degraded: \"request\"` means an inexact query; do not trust the result.",
        title = "Selection Ranges"
    )]
    async fn get_selection_ranges(
        &self,
        Parameters(PositionParams {
            file_path,
            line,
            character,
        }): Parameters<PositionParams>,
    ) -> Result<Json<SelectionRangesResult>, McpError> {
        let file_path = parse_client_path(file_path)?;
        self.structured_result(
            self.context
                .translator
                .handle_selection_range(file_path, parse_position(line, character)?)
                .await,
        )
    }

    /// Get the foldable regions of a file.
    #[tool(
        description = "Foldable blocks, imports, comments and marked regions: 1-based lines, optional columns, `kind`, collapsed text. Sorted by start line, longest first. Fixed cap; `truncated: true` means more exist.",
        title = "Folding Ranges"
    )]
    async fn get_folding_ranges(
        &self,
        Parameters(FoldingRangesParams { file_path, kind }): Parameters<FoldingRangesParams>,
    ) -> Result<Json<FoldingRangesResult>, McpError> {
        let file_path = parse_client_path(file_path)?;
        let kind = parse_kind(kind, KindFilterField::Kind)?;
        self.structured_result(
            self.context
                .translator
                .handle_folding_range(file_path, kind)
                .await,
        )
    }

    /// Format only a range of a document according to language server rules.
    // read-only: returns proposed text edits, does not apply them -- mcpls
    // has no write-back path today; revisit if that changes.
    #[tool(
        description = "Propose formatting as one changes document for a range within the file. The provider may return edits outside that range. full:true includes exact normalized edits. Previews mask configured secrets. Raw edits retain unredacted replacement text. Apply only complete edits with verified ranges. positions_degraded:request means an unreliable range; response means inexact edit columns. Check preview.status. Analysis freshness is unknown.",
        title = "Format Range"
    )]
    async fn format_range(
        &self,
        Parameters(FormatRangeParams {
            full,
            file_path,
            range,
            tab_size,
            insert_spaces,
        }): Parameters<FormatRangeParams>,
    ) -> Result<Json<FormatDocumentResult>, McpError> {
        let file_path = parse_client_path(file_path)?;
        self.structured_result(
            self.context
                .translator
                .handle_format_range_with_options(
                    file_path,
                    parse_bounded_range(&range)?,
                    tab_size,
                    insert_spaces,
                    full,
                )
                .await,
        )
    }

    /// Get cached diagnostics for a file.
    #[tool(
        description = concat!("Diagnostic lines and columns are already 1-based. Columns count UTF-16 code units. Report the returned values directly. Read cached diagnostics for a file without requesting new analysis. The cache contains server notifications and the last full pull report. ServerInitializing is retryable. ServerFailedToStart reports a startup failure. Treat an empty result as clean only when availability is published, indexing_in_progress is false, and push notifications are intact. pending and evicted do not establish cleanliness. push_notifications_degraded flags lost push diagnostics after restart. ", positions_note_response!()),
        title = "Cached Diagnostics"
    )]
    async fn get_cached_diagnostics(
        &self,
        Parameters(CachedDiagnosticsParams { file_path }): Parameters<CachedDiagnosticsParams>,
    ) -> Result<Json<CachedDiagnosticsResponse>, McpError> {
        let file_path = parse_client_path(file_path)?;
        let result = async {
            let (
                _,
                DiagnosticsSnapshot {
                    sources,
                    availability,
                    signals,
                    owner,
                },
            ) = self.diagnostics_snapshot(&file_path).await?;
            let diag_info = sources.merge();
            let encoding = owner.map_or(PositionEncoding::Utf16, |server_id| {
                self.context.translator.position_encoding_for(&server_id)
            });
            let result = Translator::diagnostics_from_cache_entry(
                diag_info.as_ref(),
                encoding,
                self.context.translator.document_tracker(),
            )
            .await;
            Ok::<_, crate::error::Error>(CachedDiagnosticsResponse {
                result,
                availability,
                signals,
            })
        }
        .await;

        self.structured_result(result)
    }

    /// Get recent LSP server log messages.
    #[tool(
        description = "Recent server log messages. Filter by level (error, warning, info, log, debug) for debugging.",
        title = "Server Logs"
    )]
    async fn get_server_logs(
        &self,
        Parameters(ServerLogsParams { limit, min_level }): Parameters<ServerLogsParams>,
    ) -> Result<Json<ServerLogsResult>, McpError> {
        usage::observe_runtime(&self.context.workspace_roots);
        // Logs were redacted at ingestion (`ServerText` for `ServerLogsResult` is a no-op).
        let cache = self.context.notification_cache.lock().await;
        Ok(Json(Translator::handle_server_logs(
            &cache, limit, min_level,
        )))
    }

    /// Get recent LSP server messages.
    #[tool(
        description = "Recent server messages (showMessage notifications). User-facing prompts and status updates.",
        title = "Server Messages"
    )]
    async fn get_server_messages(
        &self,
        Parameters(ServerMessagesParams { limit }): Parameters<ServerMessagesParams>,
    ) -> Result<Json<ServerMessagesResult>, McpError> {
        usage::observe_runtime(&self.context.workspace_roots);
        self.structured_result({
            let cache = self.context.notification_cache.lock().await;
            Translator::handle_server_messages(&cache, limit)
        })
    }

    /// Get signature help at a position.
    #[tool(
        description = concat!("Identify the active signature and parameter at a cursor position inside a call’s argument list. Returns signatures, documentation and active indices. A parameter label may be absent if provider offsets are invalid. ", indexing_note!(), " `positions_degraded: \"request\"` flags an unconverted query position on a non-UTF-16 server. Treat the result as unreliable."),
        title = "Signature Help"
    )]
    async fn get_signature_help(
        &self,
        Parameters(PositionParams {
            file_path,
            line,
            character,
        }): Parameters<PositionParams>,
    ) -> Result<Json<Indexed<SignatureHelpResult>>, McpError> {
        let file_path = parse_client_path(file_path)?;
        self.structured_result(
            self.context
                .translator
                .handle_signature_help(file_path, parse_position(line, character)?)
                .await,
        )
    }

    /// Go to implementation locations.
    #[tool(
        description = concat!("Go from a trait or interface declaration to its implementations. Use absolute file_path with 1-based UTF-16 coordinates or symbol_name. ", location_source_note!()),
        title = "Go to Implementation"
    )]
    async fn go_to_implementation(
        &self,
        Parameters(NavigationParams {
            target,
            context,
            include_source,
            broader_context,
        }): Parameters<NavigationParams>,
    ) -> Result<Json<Addressed<crate::bridge::NavigationResult>>, McpError> {
        let translator = &self.context.translator;
        self.addressed(
            target,
            AddressableTool::Implementation,
            |file_path, position| async move {
                translator
                    .handle_implementation_with_source_context(
                        file_path,
                        position,
                        context,
                        include_source,
                        broader_context,
                    )
                    .await
                    .map(|result| self.format_navigation_locations(result))
            },
        )
        .await
    }

    /// Go to type definition location.
    #[tool(
        description = concat!("Go from an expression or symbol to the definition of its type. Use absolute file_path with 1-based UTF-16 coordinates or symbol_name. ", location_source_note!()),
        title = "Go to Type Definition"
    )]
    async fn go_to_type_definition(
        &self,
        Parameters(NavigationParams {
            target,
            context,
            include_source,
            broader_context,
        }): Parameters<NavigationParams>,
    ) -> Result<Json<Addressed<crate::bridge::NavigationResult>>, McpError> {
        let translator = &self.context.translator;
        self.addressed(
            target,
            AddressableTool::TypeDefinition,
            |file_path, position| async move {
                translator
                    .handle_type_definition_with_source_context(
                        file_path,
                        position,
                        context,
                        include_source,
                        broader_context,
                    )
                    .await
                    .map(|result| self.format_navigation_locations(result))
            },
        )
        .await
    }

    /// Go to declaration location.
    #[tool(
        description = concat!("Go to the symbol’s separate declaration from a position. Use absolute file_path with 1-based UTF-16 coordinates. Some providers return the definition. ", location_source_note!()),
        title = "Go to Declaration"
    )]
    async fn go_to_declaration(
        &self,
        Parameters(DeclarationParams {
            position:
                PositionParams {
                    file_path,
                    line,
                    character,
                },
            context,
            include_source,
            broader_context,
        }): Parameters<DeclarationParams>,
    ) -> Result<Json<crate::bridge::NavigationResult>, McpError> {
        let file_path = parse_client_path(file_path)?;
        self.structured_result(
            self.context
                .translator
                .handle_declaration_with_source_context(
                    file_path,
                    parse_position(line, character)?,
                    context,
                    include_source,
                    broader_context,
                )
                .await
                .map(|result| self.format_navigation_locations(result)),
        )
    }

    /// Append explicit feedback without a workspace or language server.
    #[tool(
        description = "Store explicit mcpls feedback privately on this host. Report concrete mcpls failures, missing capabilities, or useful workarounds once per distinct observation. Skip routine success and duplicates. Do not report feedback-tool failures recursively; reporting failure must not block the user's task. operation: nonblank, max128 UTF-8 bytes; observation: nonblank, max2048 bytes; optional category: friction/missing/useful; optional workaround: nonblank, max2048 bytes. Preserve only text you explicitly supply; do not include secrets or source code. Repeated calls append separate records.",
        title = "Add Feedback",
        annotations(
            title = "Add Feedback",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        )
    )]
    async fn feedback_add(
        &self,
        Parameters(input): Parameters<super::feedback::FeedbackInput>,
    ) -> Result<Json<super::feedback::FeedbackStored>, McpError> {
        super::feedback::add(input).await.map(Json)
    }

    /// List local feedback without a workspace.
    #[tool(
        description = "List private local feedback, newest original append first. Defaults to open reports; state may be open/resolved/all. Copy opaque feedback_id values exactly for resolve/reopen. limit defaults to20 (1..100); offset defaults to0. No workspace or language server is needed.",
        title = "List Feedback",
        annotations(
            title = "List Feedback",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn feedback_list(
        &self,
        Parameters(input): Parameters<super::feedback::ListInput>,
    ) -> Result<Json<super::feedback::Page>, McpError> {
        super::feedback::list(input).await.map(Json)
    }

    /// Resolve local feedback without a workspace.
    #[tool(
        description = "Resolve one open feedback report using an exact feedback_id from feedback_list. Preserve explicit resolution and optional literal task_id/note_id; references cause no lookup or task/note changes and confer no authority. Already resolved reports conflict. After an ambiguous failure, list current state before retrying.",
        title = "Resolve Feedback",
        annotations(
            title = "Resolve Feedback",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        )
    )]
    async fn feedback_resolve(
        &self,
        Parameters(input): Parameters<super::feedback::ResolveInput>,
    ) -> Result<Json<super::feedback::Transition>, McpError> {
        super::feedback::resolve(input).await.map(Json)
    }

    /// Reopen local feedback without a workspace.
    #[tool(
        description = "Reopen one resolved feedback report using an exact feedback_id from feedback_list. Clear its active resolution and task/note references. Already open reports conflict. After an ambiguous failure, list current state before retrying.",
        title = "Reopen Feedback",
        annotations(
            title = "Reopen Feedback",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        )
    )]
    async fn feedback_reopen(
        &self,
        Parameters(input): Parameters<super::feedback::ReopenInput>,
    ) -> Result<Json<super::feedback::Transition>, McpError> {
        super::feedback::reopen(input).await.map(Json)
    }

    /// Restart LSP servers.
    #[tool(
        description = "Stop shared LSP server processes and start fresh ones. This discards in-memory state, interrupts in-flight requests and may kill daemons other clients use. Select servers by ID or all:true. A shutdown can kill the whole process group, while detached processes may survive. Inspect per-server status and reason. A refused restart leaves the old process running. After spawn_failed or initialize_failed the old process is stopped. The next ordinary request routed to that server retries startup. retry_in_ms reports a throttle period. A restarted server may still be indexing. coalesced indicates a recent restart. push_notifications_degraded indicates missing push diagnostics.",
        title = "Restart Server",
        annotations(
            title = "Restart Server",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        )
    )]
    async fn restart_server(
        &self,
        Parameters(RestartServerParams { target }): Parameters<RestartServerParams>,
    ) -> Result<Json<RestartServerResult>, ToolFailure> {
        usage::observe_runtime(&self.context.workspace_roots);
        // Once begun, a restart must reach a defined end state per server, so it
        // is detached from this handler: a cancel after entry does not abandon
        // a server half-restarted.
        let translator = Arc::clone(&self.context.translator);
        let restarted = detached_result(
            crate::util::run_detached(async move { translator.restart_servers(target).await })
                .await,
        )?;
        self.structured_result(restarted)
            .map_err(ToolFailure::Protocol)
    }

    /// Report tool support for the selected context.
    #[tool(
        description = "Check available tools for a selected language in this standalone instance. Use file_path to limit language coverage, or omit it for all languages. Workspace coverage retains its aggregate and workspace diagnostics routes list provider languages. Coverage and runtime_provenance describe the observed state and do not guarantee request success.",
        title = "Tool Support"
    )]
    async fn get_tool_support(
        &self,
        Parameters(ToolSupportParams { file_path }): Parameters<ToolSupportParams>,
    ) -> Result<Json<ToolSupportReport>, McpError> {
        let file_path = file_path.map(parse_client_path).transpose()?;
        let translator = &self.context.translator;
        let file_language = if let Some(path) = file_path.as_ref() {
            translator.language_for_path(path).await.map(Some)
        } else {
            usage::observe_runtime(&self.context.workspace_roots);
            Ok(None)
        };
        let snapshot = translator.tool_support_snapshot();
        self.structured_result(file_language.map(|file_language| {
            let languages =
                file_language.map_or_else(|| snapshot.languages(), |language| vec![language]);
            ToolSupportReport::build(
                &snapshot,
                &languages,
                self.context.mcp.tool_prefix.as_ref(),
                self.context.mcp.tool_profile,
            )
        }))
    }

    /// Get inlay hints for a range.
    #[tool(
        description = concat!("Read inferred types and parameter names shown as inlay hints in a 1-based range. Kind 1 is a type and kind 2 is a parameter. Truncated results omit extra hints. include_targets adds ordered label parts, inline source locations and ephemeral hint_ref values. Listing sends no resolve requests. The end line must exist. ", indexing_note!(), " ", positions_note_request!()),
        title = "Inlay Hints"
    )]
    async fn get_inlay_hints(
        &self,
        Parameters(params): Parameters<InlayHintsParams>,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<Json<Indexed<InlayHintsResult>>, McpError> {
        self.get_inlay_hints_in_workspace(params, context.extensions.get::<CallTargetWorkspace>())
            .await
    }

    async fn get_inlay_hints_in_workspace(
        &self,
        InlayHintsParams {
            file_path,
            range,
            include_targets,
        }: InlayHintsParams,
        workspace: Option<&CallTargetWorkspace>,
    ) -> Result<Json<Indexed<InlayHintsResult>>, McpError> {
        let file_path = parse_client_path(file_path)?;
        let range = parse_range(&range)?;
        let translator = &self.context.translator;
        if !include_targets {
            return self.structured_result(translator.handle_inlay_hints(file_path, range).await);
        }
        let (mut result, selections) = translator
            .list_inlay_hints(file_path, range, true, workspace)
            .await
            .map_err(|error| self.render_error(error))?;
        if let Some(selections) = selections {
            let origin = Arc::new(selections.origin);
            let mut refs = lock_std(&self.inlay_hint_refs);
            for (index, item) in selections.items {
                if let Some(hint) = result.result.hints.get_mut(index) {
                    let reference = crate::dispatcher::opaque();
                    refs.retain(
                        reference.clone(),
                        SelectedHint {
                            item,
                            origin: Arc::clone(&origin),
                        },
                    );
                    hint.hint_ref = Some(reference);
                }
            }
            drop(refs);
        }
        self.structured_result(Ok(result))
    }

    /// Resolve a selected inlay hint's deferred label parts.
    #[tool(
        description = "Resolve one inlay hint using the original absolute file_path and exact hint_ref in the same session. Returns resolved with a hint or unsupported with hint:null. List again if stale. Follow a part location with get_symbol_context and sections:[source].",
        title = "Resolve Inlay Hint"
    )]
    async fn resolve_inlay_hint(
        &self,
        Parameters(params): Parameters<ResolveInlayHintParams>,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<Json<ResolveInlayHintResult>, McpError> {
        self.resolve_inlay_hint_in_workspace(
            params,
            context.extensions.get::<CallTargetWorkspace>(),
        )
        .await
    }

    async fn resolve_inlay_hint_in_workspace(
        &self,
        ResolveInlayHintParams {
            file_path,
            hint_ref,
        }: ResolveInlayHintParams,
        workspace: Option<&CallTargetWorkspace>,
    ) -> Result<Json<ResolveInlayHintResult>, McpError> {
        let path = parse_client_path(file_path)?;
        let translator = &self.context.translator;
        let path = translator
            .validate_path(&path)
            .await
            .map_err(|error| self.render_error(error))?;
        let selected = lock_std(&self.inlay_hint_refs)
            .get(&hint_ref)
            .filter(|selected| selected.origin.path == path.as_path())
            .ok_or_else(inlay_hints::stale_reference)?;
        match translator
            .handle_resolve_inlay_hint(&path, &selected.origin, &selected.item, workspace)
            .await
            .map_err(|error| self.render_error(error))?
        {
            InlayHintResolution::Stale => Err(inlay_hints::stale_reference()),
            InlayHintResolution::Unsupported => Ok(Json(ResolveInlayHintResult::new(None))),
            InlayHintResolution::Resolved(mut hint) => {
                hint.redact_server_text(&translator.server_text_redactions());
                Ok(Json(ResolveInlayHintResult::new(Some(hint))))
            }
        }
    }
}

impl McplsServer {
    /// [`DiagnosticsResourceUri::resolve`] on the blocking pool, so a slow
    /// filesystem cannot stall a runtime worker.
    async fn resolve_resource(&self, raw: &str) -> crate::error::Result<ResolvedResource> {
        let raw = raw.to_owned();
        let roots = self.context.workspace_roots.clone();
        tokio::task::spawn_blocking(move || DiagnosticsResourceUri::resolve(&raw, &roots))
            .await
            .map_err(|source| crate::error::Error::TaskFailed {
                task: crate::error::BackgroundTask::PathValidation,
                source,
            })?
    }

    async fn subscribe_resolved(
        &self,
        request: SubscribeRequestParams,
        context: rmcp::service::RequestContext<RoleServer>,
        resolved: Option<ResolvedResource>,
        lease: Option<crate::dispatcher::Lease>,
    ) -> Result<super::session::SubscriptionRollback, McpError> {
        contain_panic(
            async {
                let session = self.context.session.require_stateful(&context)?;

                // Keyed by the canonical URI: the pump publishes canonical paths only.
                let ResolvedResource {
                    path: validated_path,
                    uri: canonical_uri,
                } = match resolved {
                    Some(resolved) => resolved,
                    None => self
                        .resolve_resource(&request.uri)
                        .await
                        .map_err(|e| self.render_error(e))?,
                };

                // Record the subscription *before* checking the cache. This closes the race where
                // a PublishDiagnostics notification lands between the cache check and the
                // subscription being recorded: if diagnostics arrive before this point, the check
                // below catches them; if they arrive after, `diagnostics_pump`'s own
                // `subs.contains` check already sees this URI as subscribed and delivers the
                // update through the normal push path.
                //
                // The raw request URI is recorded as an alias of the canonical one so a later
                // `unsubscribe` for the same raw URI still resolves even if canonicalizing it then
                // fails, e.g. because the file was deleted since subscribing (#499).
                let rollback = session
                    .begin_subscribe(canonical_uri.clone(), request.uri.clone(), lease)
                    .await
                    .map_err(|e| self.render_error(e.into()))?;
                if !rollback.newly_created() {
                    tracing::debug!(
                        %canonical_uri, "client re-subscribed to already-subscribed resource"
                    );
                }

                // Resolved after recording, mirroring the settle publish in
                // `lib.rs` (which mutates the translator, then snapshots the
                // subscriptions): one side always observes the other, so the
                // client sees either this error or exactly one update. A stray
                // update for the rolled-back URI is harmless. A re-subscribe to
                // an already-subscribed failed route errors too but keeps its
                // earlier subscription; the settle publish already covered it.
                if let Some(failure) = self
                    .context
                    .translator
                    .diagnostics_route_for_path(&validated_path)
                    .into_startup_failure()
                {
                    return Err(
                        self.render_error(crate::error::Error::ServerFailedToStart(failure))
                    );
                }

                // Build the URI from the canonicalized path, matching `read_resource` and
                // what `diagnostics_pump` stores from LSP notifications.
                let lsp_uri = crate::bridge::path_to_uri(&validated_path)
                    .map_err(|e| self.render_error(e))?;
                let has_cached_diagnostics = {
                    let cache = self.context.notification_cache.lock().await;
                    cache.has_diagnostics(&lsp_uri)
                };

                if has_cached_diagnostics
                    && let Err(e) = context
                        .peer
                        .notify_resource_updated(ResourceUpdatedNotificationParam::new(
                            canonical_uri.as_str(),
                        ))
                        .await
                {
                    tracing::warn!(%canonical_uri, error = %e, "Failed to replay cached diagnostics");
                }

                Ok(rollback)
            },
            "subscribe",
        )
        .await
    }

    /// [`render_error`] with the secrets of every live server.
    fn render_error(&self, error: crate::error::Error) -> McpError {
        render_error(error, &self.context.translator.server_text_redactions())
    }

    /// Runs a name-addressable tool: parses the target, resolves a name to a
    /// position, calls `call` there and wraps the answer with the resolved
    /// symbol.
    async fn addressed<T, F, Fut>(
        &self,
        target: SymbolTargetParams,
        tool: AddressableTool,
        call: F,
    ) -> Result<Json<Addressed<T>>, McpError>
    where
        Addressed<T>: Serialize + JsonSchema + ServerText,
        F: FnOnce(ClientPath, Position) -> Fut,
        Fut: Future<Output = crate::error::Result<T>>,
    {
        self.addressed_as(target, tool, call, std::convert::identity)
            .await
    }

    /// As [`Self::addressed`], reshaping the addressed answer with `finish`
    /// before it is returned.
    async fn addressed_as<T, O, F, Fut>(
        &self,
        SymbolTargetParams { file_path, target }: SymbolTargetParams,
        tool: AddressableTool,
        call: F,
        finish: fn(Addressed<T>) -> O,
    ) -> Result<Json<O>, McpError>
    where
        O: Serialize + JsonSchema + ServerText,
        F: FnOnce(ClientPath, Position) -> Fut,
        Fut: Future<Output = crate::error::Result<T>>,
    {
        let (file_path, target) = parse_target(file_path, target)?;
        let answer = self
            .context
            .translator
            .with_resolved_target(file_path, target, tool, call)
            .await;
        self.structured_result(answer.map(finish))
    }

    /// Compose direct preparation and one traversal before rendering server text.
    async fn call_hierarchy_calls<T, F, Fut>(
        &self,
        params: CallHierarchyCallsParams,
        origin: Option<crate::bridge::HierarchyOrigin>,
        walk: F,
    ) -> Result<Json<CallHierarchyCallsResult<T>>, McpError>
    where
        T: Serialize + JsonSchema + ServerText,
        F: FnOnce(CheckedHierarchyItem) -> Fut,
        Fut: Future<Output = crate::error::Result<T>>,
    {
        let target = match params {
            CallHierarchyCallsParams::Item { item } => {
                return self.structured_result(
                    walk(parse_hierarchy_item(item)?.with_origin(origin))
                        .await
                        .map(CallHierarchyCallsResult::Legacy),
                );
            }
            CallHierarchyCallsParams::Target(target) => target,
        };
        if !target.file_path.is_absolute() {
            return Err(McpError::invalid_params("file_path must be absolute", None));
        }
        let (file_path, target) = parse_target(target.file_path, target.target)?;
        let translator = &self.context.translator;
        let prepared = translator
            .with_resolved_target(
                file_path,
                target,
                AddressableTool::PrepareCallHierarchy,
                |file_path, position| translator.handle_call_hierarchy_prepare(file_path, position),
            )
            .await
            .map_err(|error| self.render_error(error))?;
        let Indexed {
            result:
                Addressed {
                    result: mut prepared,
                    resolved_symbol,
                },
            indexing,
        } = hoist_indexing(prepared);
        let result = if prepared.positions_degraded.is_some() {
            DirectCallsResult::Stopped {
                status: PreparationStatus::PreparationIncomplete,
                result: prepared,
            }
        } else if prepared.truncated || prepared.items.len() > 1 {
            DirectCallsResult::Stopped {
                status: PreparationStatus::SelectionRequired,
                result: prepared,
            }
        } else if let Some(item) = prepared.items.pop() {
            // Pass the original item, including opaque data, before any rendering.
            let calls = walk(parse_hierarchy_item(item)?)
                .await
                .map_err(|error| self.render_error(error))?;
            DirectCallsResult::Ok {
                status: CallsStatus::Ok,
                result: calls,
            }
        } else {
            DirectCallsResult::Stopped {
                status: PreparationStatus::NoItem,
                result: prepared,
            }
        };
        self.structured_result(Ok(CallHierarchyCallsResult::Direct(Indexed::new(
            Addressed {
                result,
                resolved_symbol,
            },
            indexing,
        ))))
    }

    /// Resolve and prepare a direct type target before one traversal.
    async fn type_hierarchy_walk<F, Fut>(
        &self,
        params: TypeHierarchyWalkParams,
        origin: Option<crate::bridge::HierarchyOrigin>,
        walk: F,
    ) -> Result<Json<TypeHierarchyWalkResult>, McpError>
    where
        F: FnOnce(CheckedHierarchyItem) -> Fut,
        Fut: Future<Output = crate::error::Result<TypeHierarchyResult>>,
    {
        let target = match params {
            TypeHierarchyWalkParams::Item { item } => {
                return self.structured_result(
                    walk(parse_hierarchy_item(item)?.with_origin(origin))
                        .await
                        .map(TypeHierarchyWalkResult::Legacy),
                );
            }
            TypeHierarchyWalkParams::Target(target) => target,
        };
        if !target.file_path.is_absolute() {
            return Err(McpError::invalid_params("file_path must be absolute", None));
        }
        let (file_path, target) = parse_target(target.file_path, target.target)?;
        let translator = &self.context.translator;
        let prepared = translator
            .with_resolved_target(
                file_path,
                target,
                AddressableTool::PrepareTypeHierarchy,
                |file_path, position| translator.handle_type_hierarchy_prepare(file_path, position),
            )
            .await
            .map_err(|error| self.render_error(error))?;
        let Indexed {
            result:
                Addressed {
                    result: mut prepared,
                    resolved_symbol,
                },
            indexing,
        } = hoist_indexing(prepared);
        let status = if prepared.positions_degraded.is_some() {
            TypeWalkStatus::PreparationIncomplete
        } else if prepared.truncated || prepared.items.len() > 1 {
            TypeWalkStatus::SelectionRequired
        } else if let Some(item) = prepared.items.pop() {
            // Preserve original opaque data until traversal has completed.
            prepared = walk(parse_hierarchy_item(item)?)
                .await
                .map_err(|error| self.render_error(error))?;
            TypeWalkStatus::Ok
        } else {
            TypeWalkStatus::NoItem
        };
        self.structured_result(Ok(TypeHierarchyWalkResult::Direct(Indexed::new(
            Addressed {
                result: DirectTypesResult {
                    status,
                    items: prepared.items,
                    truncated: prepared.truncated,
                    positions_degraded: prepared.positions_degraded,
                },
                resolved_symbol,
            },
            indexing,
        ))))
    }

    /// [`to_structured_tool_result`] with the secrets of every live server
    /// hidden from the result's display prose.
    fn structured_result<T: Serialize + JsonSchema + ServerText>(
        &self,
        result: crate::error::Result<T>,
    ) -> Result<Json<T>, McpError> {
        to_structured_tool_result(result, &self.context.translator.server_text_redactions())
    }

    /// Builds the diagnostics resource payload for `path`; split out of
    /// `read_resource` so tests can drive the real wiring without a
    /// `RequestContext`.
    async fn resource_diagnostics_response(
        &self,
        path: &ClientPath,
    ) -> Result<ResourceDiagnosticsResponse, McpError> {
        let (validated_path, snapshot) = self
            .diagnostics_snapshot(path)
            .await
            .map_err(|e| self.render_error(e))?;
        // Merging the sources (dedupe, sort, size cap) runs after the cache
        // lock is released, since `diagnostics_pump` needs the same lock.
        let diag_info = snapshot.sources.merge();
        Ok(ResourceDiagnosticsResponse::new(
            self.context.translator.open_state(validated_path.as_path()),
            diag_info.as_ref(),
            snapshot.availability,
            snapshot.signals,
        ))
    }

    /// Validates `file_path` against the workspace roots and reads the cache
    /// for it, for the cache-only reads (`get_cached_diagnostics` and the
    /// diagnostics resource).
    ///
    /// The validation is lock-free (the roots are fixed at startup) and the
    /// URI is built from the canonicalized path, since that is how
    /// `diagnostics_pump` keys what it stores. The route is resolved
    /// independently of the cache lookup: a respawn clears
    /// `diagnostics_owner` for the server's entries along with its stale
    /// diagnostics (#359), so the degraded flag can't be keyed on ownership --
    /// the routing identity is what stays stable across a respawn. A server
    /// that failed to start is an error, not an empty list (#535).
    async fn diagnostics_snapshot(
        &self,
        file_path: &ClientPath,
    ) -> crate::error::Result<(crate::bridge::WorkspacePath, DiagnosticsSnapshot)> {
        let (validated_path, uri) =
            Translator::cached_diagnostics_path_and_uri(&self.context.workspace_roots, file_path)
                .await?;
        let route_id = self
            .context
            .translator
            .diagnostics_route_for_path(validated_path.as_path())
            .into_read_result()?;
        let cache = self.context.notification_cache.lock().await;
        let snapshot = DiagnosticsSnapshot {
            owner: cache.diagnostics_owner(&uri).cloned(),
            availability: cache.availability(&uri, route_id.as_ref()),
            signals: RouteSignals::sample(&cache, route_id.as_ref()),
            sources: cache.diagnostic_sources(&uri),
        };
        drop(cache);
        Ok((validated_path, snapshot))
    }

    /// Body of `read_resource`, kept separate so it can run under
    /// [`contain_panic`].
    async fn read_resource_inner(
        &self,
        request: ReadResourceRequestParams,
    ) -> Result<ReadResourceResponse, McpError> {
        let path = parse_uri(&request.uri).map_err(client_input_error)?;
        self.read_resource_path(request, path).await
    }

    async fn read_resource_path(
        &self,
        request: ReadResourceRequestParams,
        path: ClientPath,
    ) -> Result<ReadResourceResponse, McpError> {
        let response = self.resource_diagnostics_response(&path).await?;

        let json = serde_json::to_string(&response)
            .map_err(|e| McpError::internal_error(format!("Serialization error: {e}"), None))?;

        Ok(ReadResourceResult::new(vec![ResourceContents::text(json, request.uri)]).into())
    }
}

/// Runs `handler`, turning a panic in it into an internal MCP error.
///
/// Without this, a panicking request handler sends no response and the client
/// waits for its own timeout (#528).
async fn contain_panic<T>(
    handler: impl Future<Output = Result<T, McpError>>,
    operation: &'static str,
) -> Result<T, McpError> {
    match crate::util::catch_panic(handler).await {
        Ok(result) => result,
        Err(panicked) => {
            tracing::error!(%operation, panic = %panicked.message(), "handler panicked");
            Err(McpError::internal_error(
                format!("{operation} handler panicked"),
                None,
            ))
        }
    }
}

impl McplsServer {
    /// Admits a `subscriptions/listen` request and resolves its URIs.
    ///
    /// Gate order matters: the size check and the empty fast path touch
    /// nothing, the listen slot is taken before any filesystem access, and
    /// the canonicalizing resolution runs off the runtime threads. Returns
    /// `None` when no resource URIs were requested at all; requesting URIs
    /// of which none resolves is an error, not a silent empty stream.
    async fn prepare_listen(
        &self,
        requested: &[String],
        accepted: &[String],
    ) -> crate::error::Result<Option<(ListenPermit, ListenUris)>> {
        if ListenUris::exceeds_budget(requested) {
            return Err(crate::error::Error::ListenFilterTooLarge {
                max: MAX_SUBSCRIPTIONS,
            });
        }
        if requested.is_empty() {
            return Ok(None);
        }
        if accepted.is_empty() {
            return Err(crate::error::Error::NoResolvableListenUris);
        }
        let permit = self.context.session.registry().try_reserve_listen()?;
        let roots = self.context.workspace_roots.clone();
        let accepted = accepted.to_vec();
        let uris = tokio::task::spawn_blocking(move || ListenUris::resolve(&accepted, &roots))
            .await
            .map_err(listen_join_error)?;
        if uris.is_empty() {
            return Err(crate::error::Error::NoResolvableListenUris);
        }
        Ok(Some((permit, uris)))
    }

    /// Reports startup failures of the servers behind a listen's URIs.
    ///
    /// Resolved after registering, like `subscribe`, so a failure settling
    /// concurrently is seen by one side or the other. A failed URI is
    /// published once so the client re-reads and gets the error. If every URI
    /// failed there is nothing to stream, so the registration is dropped and
    /// the first failure is returned (the same rule as "none resolves").
    async fn settle_listen_startup_failures(
        &self,
        registration: ListenRegistration,
        uris: &ListenUris,
    ) -> Result<ListenRegistration, McpError> {
        let failed: Vec<_> = uris
            .canonical()
            .filter_map(|(uri, _)| {
                self.context
                    .translator
                    .diagnostics_route_for_uri(uri)
                    .into_startup_failure()
                    .map(|failure| (uri, failure))
            })
            .collect();
        if let Some(((_, first), _)) = failed.split_first()
            && failed.len() == uris.canonical().count()
        {
            return Err(self.render_error(crate::error::Error::ServerFailedToStart(first.clone())));
        }
        for (uri, _) in &failed {
            registration.publish(uri).await;
        }
        Ok(registration)
    }
}

/// Starts the HTTP listen lease of this request, if its transport attached
/// one; over stdio, or with the lease off, there is no slot and nothing
/// happens.
#[cfg(feature = "transport-http")]
fn start_listen_lease(context: &SubscriptionContext) {
    if let Some(slot) = context
        .request_context()
        .extensions
        .get::<axum::http::request::Parts>()
        .and_then(|parts| {
            parts
                .extensions
                .get::<Arc<crate::transport::ListenLeaseSlot>>()
        })
    {
        slot.start();
    }
}

const fn listen_join_error(source: tokio::task::JoinError) -> crate::error::Error {
    crate::error::Error::TaskFailed {
        task: crate::error::BackgroundTask::ListenResolution,
        source,
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "`#[tool_handler]` expands trait methods without `.await`"
)]
#[tool_handler(router = self.tool_router)]
impl ServerHandler for McplsServer {
    /// Answers the session's one `initialize`; a repeat is `-32600` (#776),
    /// where the SDK default would renegotiate.
    ///
    /// Negotiation runs first so a failed attempt leaves the session
    /// unclaimed and retryable; only the claim winner records the peer info,
    /// with the negotiated version so `context.protocol_version()` matches the
    /// reply.
    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        let result = self.negotiate_initialize(&request)?;
        match self.context.session.claim_handshake() {
            HandshakeClaim::Repeat => Err(McpError::invalid_request(
                "the session is already initialized",
                None,
            )),
            HandshakeClaim::First => {
                let mut request = request;
                request.protocol_version = result.protocol_version.clone();
                context.peer.set_peer_info(request);
                Ok(result)
            }
        }
    }

    /// The SDK default answers every undecodable request with "method not
    /// found" and the method name; see `custom_request::answer`.
    ///
    /// The session kind follows rmcp's rule through its public API: a session
    /// is legacy (opened with `initialize`) unless its protocol version has no
    /// `initialize`. rmcp's own check also looks at whether the session was
    /// opened by `server/discover`, which is not public; a session opened
    /// without `initialize` whose request declares a pre-2026-07-28 version in
    /// `_meta` is therefore read as legacy here.
    async fn on_custom_request(
        &self,
        request: CustomRequest,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<CustomResult, McpError> {
        let kind = if context
            .protocol_version()
            .is_none_or(|version| version.has_initialize())
        {
            SessionKind::Legacy
        } else {
            SessionKind::Modern
        };
        Err(custom_request::answer(&request, kind))
    }

    async fn list_resources(
        &self,
        request: Option<rmcp::model::PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        contain_panic(
            async {
                let (mut open_paths, generation) = if let Some(dispatcher) = &self.dispatcher {
                    let (paths, generation) = dispatcher
                        .resource_paths(self.snapshot_owner.as_ref())
                        .await;
                    (paths, Some(generation))
                } else {
                    (self.context.translator.open_document_paths(), None)
                };
                // `open_document_paths()` is backed by a `HashMap`; sort so pagination
                // cursors resume at a stable, deterministic position across calls.
                open_paths.sort();

                let mut cursor = request.and_then(|r| r.cursor);
                if let (Some(generation), Some(raw)) = (&generation, &cursor) {
                    let (prefix, offset) = raw
                        .split_once(':')
                        .ok_or_else(|| crate::dispatcher::DispatchError::stale().wire())?;
                    if prefix != generation {
                        return Err(crate::dispatcher::DispatchError::stale().wire());
                    }
                    cursor = Some(offset.to_string());
                }
                let (page, next_cursor) =
                    paginate_resource_paths(&open_paths, cursor.as_deref(), RESOURCE_PAGE_SIZE)?;
                let next_cursor = next_cursor.map(|offset| {
                    generation.as_ref().map_or_else(
                        || offset.clone(),
                        |generation| format!("{generation}:{offset}"),
                    )
                });

                let resources: Vec<_> = page
                    .iter()
                    .filter_map(|path| {
                        let uri = make_uri(path)
                            .inspect_err(|e| {
                                tracing::warn!(
                                    path = %path.display(),
                                    error = %e,
                                    "Skipping path in list_resources (make_uri failed)"
                                );
                            })
                            .ok()?;
                        let name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("unknown")
                            .to_string();
                        Some(
                            Resource::new(uri, name)
                                .with_mime_type("application/json")
                                .with_description("LSP diagnostics for this file"),
                        )
                    })
                    .collect();

                Ok(ListResourcesResult {
                    next_cursor,
                    ..ListResourcesResult::with_all_items(resources)
                })
            },
            "list_resources",
        )
        .await
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        if let Some(dispatcher) = &self.dispatcher {
            let (lease, server, resolved) = self.resource_session(&request.uri).await?;
            let path = ClientPath::try_from(resolved.path)
                .map_err(|error| server.render_error(error.into()))?;
            let result = server.read_resource_path(request, path).await;
            dispatcher
                .validate(&lease.resident)
                .await
                .map_err(crate::dispatcher::DispatchError::wire)?;
            return result;
        }
        contain_panic(self.read_resource_inner(request), "read_resource").await
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let mut usage = self.usage.as_ref().and_then(|collector| {
            collector.begin(self.usage_tool(&request.name), self.dispatcher.is_none())
        });
        let tool = request.name.clone();
        let (request_token, peer) = (context.ct.clone(), context.peer.clone());
        let handler = contain_panic(Box::pin(self.dispatch_tool(request, context)), "tool call");
        let result = run_cancellable(
            &request_token,
            &self.stop,
            peer_closed(&peer),
            usage::Call::track(usage.as_ref(), handler),
        )
        .await;
        if let Some(call) = &mut usage {
            call.complete(match &result {
                Ok(Ok(CallToolResponse::Complete(result))) if result.is_error == Some(true) => {
                    Outcome::ToolError
                }
                Ok(Ok(_)) => Outcome::Success,
                Ok(Err(_)) => Outcome::ProtocolError,
                Err(_) => Outcome::Stopped,
            });
        }
        drop(usage);
        match result {
            Ok(result) => result,
            Err(stop) => {
                tracing::debug!(%tool, %stop, "tool call stopped before it finished");
                Ok(stop.into_response())
            }
        }
    }

    /// When cached diagnostics exist, the replay notification is sent to the client
    /// before this call returns its own response; this is legal per JSON-RPC/MCP, which
    /// permits notifications to interleave with in-flight requests, so a conformant
    /// client must demultiplex by request `id` rather than assume response-before-notification ordering.
    /// Over stdio the replay is flushed on the same stream as the response; over HTTP it goes
    /// to the session's standalone GET stream, not the POST response.
    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        let ct = context.ct.clone();
        let peer = context.peer.clone();
        let handler = Box::pin(async {
            if let Some(dispatcher) = &self.dispatcher {
                let (lease, server, resolved) = self.resource_session(&request.uri).await?;
                let resident = lease.resident.clone();
                let snapshot_hold = lease.snapshot_hold.clone();
                if snapshot_hold
                    .as_ref()
                    .is_some_and(|hold| hold.is_cancelled())
                {
                    return Err(McpError::new(
                        ErrorCode(-32800),
                        "subscription request cancelled",
                        None,
                    ));
                }
                let invalid = resident.cancel();
                let registration = async {
                    let mut rollback = server
                        .subscribe_resolved(request, context, Some(resolved), Some(lease))
                        .await?;
                    dispatcher
                        .validate(&resident)
                        .await
                        .map_err(crate::dispatcher::DispatchError::wire)?;
                    if ct.is_cancelled()
                        || peer.is_transport_closed()
                        || snapshot_hold
                            .as_ref()
                            .is_some_and(|hold| hold.is_cancelled())
                    {
                        return Err(McpError::new(
                            ErrorCode(-32800),
                            "subscription request cancelled",
                            None,
                        ));
                    }
                    rollback.commit();
                    drop(rollback);
                    Ok(())
                };
                tokio::select! {
                    biased;
                    ()=invalid.cancelled()=>Err(McpError::new(ErrorCode(-32056), "workspace invalidated while subscribing", Some(serde_json::json!({"code":"workspace_invalidated","retryable":true})))),
                    result=registration=>result,
                }
            } else {
                let mut rollback = self
                    .subscribe_resolved(request, context, None, None)
                    .await?;
                if ct.is_cancelled() || peer.is_transport_closed() {
                    return Err(McpError::new(
                        ErrorCode(-32800),
                        "subscription request cancelled",
                        None,
                    ));
                }
                rollback.commit();
                drop(rollback);
                Ok(())
            }
        });
        run_cancellable(&ct, &self.stop, peer_closed(&peer), handler)
            .await
            .unwrap_or_else(|_| {
                Err(McpError::new(
                    ErrorCode(-32800),
                    "subscription request cancelled",
                    None,
                ))
            })
    }

    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        if self.dispatcher.is_some() {
            parse_uri(&request.uri).map_err(|e| self.render_error(e.into()))?;
            let servers: Vec<_> = self
                .workspace_sessions
                .lock()
                .await
                .values()
                .cloned()
                .collect();
            for server in servers {
                let session = server.context.session.require_stateful(&context)?;
                session.unsubscribe(None, &request.uri).await;
            }
            return Ok(());
        }
        contain_panic(
            async {
                let session = self.context.session.require_stateful(&context)?;

                // Only a malformed URI errors; a deleted file resolves via its alias (#499).
                let canonical = match self.resolve_resource(&request.uri).await {
                    Ok(resolved) => Some(resolved.uri),
                    Err(e) if e.is_unresolvable_resource() => None,
                    Err(e) => return Err(self.render_error(e)),
                };

                if !session.unsubscribe(canonical.as_ref(), &request.uri).await {
                    tracing::debug!(
                        uri = %request.uri,
                        "client unsubscribed from resource with no matching subscription"
                    );
                }
                Ok(())
            },
            "unsubscribe",
        )
        .await
    }

    /// Syntax-only: no filesystem access and no capacity check, so an
    /// unauthenticated caller cannot make this cheap synchronous hook expensive.
    /// The acknowledgment is advisory -- `listen` delivers only for URIs that
    /// still resolve inside the workspace and may be refused for capacity after
    /// the acknowledgment was sent. Always `Some`: `None` would answer
    /// `subscriptions/listen` with method-not-found.
    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        let mut filter = SubscriptionFilter::new();
        filter.resource_subscriptions = requested
            .resource_subscriptions
            .as_deref()
            .and_then(ListenUris::syntactic_filter);
        Some(filter)
    }

    /// Serves one `subscriptions/listen` stream (2026-07-28): request-scoped
    /// delivery of `resources/updated`, echoing each raw URI the client asked
    /// for, until the request is cancelled or its connection closes. Works on
    /// every transport and, unlike `resources/subscribe`, needs no session.
    ///
    /// Over HTTP a stream also ends abruptly after its lease
    /// (`ListenLease`); a live client listens
    /// again and the replay below covers the gap.
    ///
    /// Replay and live delivery are paced (a burst of 32, then 320
    /// notifications per second) on a best-effort basis: rmcp's client has no
    /// end-to-end backpressure, so a stalled transport can compress the
    /// spacing back into a burst. The supported
    /// guarantee is client-side: a client using `Peer::listen_with_capacity`
    /// with a capacity of at least `MAX_SUBSCRIPTIONS` never lags on the
    /// replay alone. Live updates arriving during a replay share that buffer,
    /// so a capacity of at least 2000 (twice `MAX_SUBSCRIPTIONS`) is
    /// recommended.
    ///
    /// Streams are capped at `MAX_LISTEN_STREAMS` (shared by stdio and HTTP,
    /// independent of `max_concurrent_sessions`); beyond it the request fails
    /// with a retryable error after the acknowledgment. Over stdio, closing
    /// the input with a stream open makes rmcp wait out its drain timeout
    /// (a few seconds) because it does not cancel request tokens at EOF.
    async fn listen(&self, context: SubscriptionContext) -> Result<(), McpError> {
        if self.dispatcher.is_some() {
            return self.dispatch_listen(context).await;
        }
        let requested = context
            .requested()
            .resource_subscriptions
            .as_deref()
            .unwrap_or_default();
        let accepted = context
            .accepted()
            .resource_subscriptions
            .as_deref()
            .unwrap_or_default();
        let Some((permit, uris)) = self
            .prepare_listen(requested, accepted)
            .await
            .map_err(|e| self.render_error(e))?
        else {
            return Ok(());
        };

        #[cfg(feature = "transport-http")]
        start_listen_lease(&context);

        let uris = Arc::new(uris);
        let sink = context.sink().clone();
        let registration = permit.register(Arc::clone(&uris), |uris| Target::Sink { sink, uris });

        let registration = self
            .settle_listen_startup_failures(registration, &uris)
            .await?;

        // Registered above, before the cache read, so no publish is lost in between.
        let cached: Vec<&DiagnosticsResourceUri> = {
            let cache = self.context.notification_cache.lock().await;
            uris.canonical()
                .filter(|(_, lsp_uri)| cache.is_listen_replayable(lsp_uri))
                .map(|(uri, _)| uri)
                .collect()
        };
        for uri in cached {
            registration.publish(uri).await;
        }

        context.cancelled().await;
        drop(registration);
        Ok(())
    }

    fn get_info(&self) -> RmcpServerConfig {
        let mut implementation = Implementation::new("mcpls", env!("CARGO_PKG_VERSION"));
        implementation.title = Some(
            self.context
                .mcp
                .title
                .as_ref()
                .map_or_else(|| DEFAULT_SERVER_TITLE.to_string(), ToString::to_string),
        );
        implementation.description = Some(self.context.mcp.description.as_ref().map_or_else(
            || DEFAULT_SERVER_DESCRIPTION.to_string(),
            ToString::to_string,
        ));
        implementation.website_url = Some("https://github.com/bug-ops/mcpls".to_string());

        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_resources_subscribe()
            .build();
        let mut server_info = RmcpServerConfig::new(capabilities);
        server_info.server_info = implementation;
        let mut instructions = self.context.mcp.instructions.as_ref().map_or_else(
            || {
                format!(
                    "{DEFAULT_INSTRUCTIONS} Call {} to see which tools work for which languages. Use {} for concrete mcpls failures, missing capabilities, or useful workarounds once per distinct observation. Skip routine success and duplicates. Never report feedback-tool failures recursively; reporting failure must not block the user's task.",
                    prefixed_tool_name(
                        self.context.mcp.tool_prefix.as_ref(),
                        McpTool::GetToolSupport.name()
                    ),
                    prefixed_tool_name(
                        self.context.mcp.tool_prefix.as_ref(),
                        McpTool::FeedbackAdd.name()
                    )
                )
            },
            ToString::to_string,
        );

        if self.context.project_config_status == ProjectConfigStatus::IgnoredUntrusted {
            instructions.push_str(
                " NOTE: a project-local mcpls.toml was found in the current directory but \
                 ignored as untrusted; the server is running on built-in defaults or a global \
                 config instead. If this repository is trusted, restart mcpls with \
                 --trust-project-config (or MCPLS_TRUST_PROJECT_CONFIG=true) to load it.",
            );
        }
        server_info.instructions = Some(instructions);

        server_info
    }
}

#[cfg(test)]
mod tests {
    include!("server/symbol_refs_tests.rs");
    include!("server/workspace_symbol_guidance_tests.rs");

    use std::assert_matches;
    use std::path::Path;

    use super::*;
    use crate::bridge::resources::ResourceSubscriptions;
    use crate::bridge::{
        Capability, IndexingSignal, LocationContext, LogLevel, NewName, ResultContext, RouteSignals,
    };
    use crate::config::{
        FileExtension, LanguageId, McpDescription, McpInstructions, McpTitle, ServerCommand,
    };
    #[cfg(unix)]
    use crate::config::{PositionEncodings, TimeoutSecs};
    use crate::lsp::JsonRpcError;
    use crate::mcp::tool_support::ToolBackend;
    use crate::test_lsp::client_path;

    #[test]
    fn test_symbol_resolution_error_maps_to_invalid_params_with_the_outcome_as_data() {
        let err = map_bridge_error(crate::error::Error::SymbolResolution(Box::new(
            crate::error::SymbolResolutionData::NotDefinedInFile {
                name: "Config".to_string(),
            },
        )));

        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(
            err.data,
            Some(serde_json::json!({"resolution": "not_defined_in_file", "name": "Config"}))
        );
        assert!(err.message.contains("Config"));
    }

    #[test]
    fn test_server_restarted_error_is_retryable_with_its_own_code() {
        let err = map_bridge_error(crate::error::Error::ServerRestarted {
            server_id: crate::config::ServerId::from_static("rust"),
        });

        assert_eq!(
            err.code,
            ErrorCode(crate::error::SERVER_RESTARTED_ERROR_CODE)
        );
        assert_eq!(err.data, Some(serde_json::json!({"server_id": "rust"})));
    }

    #[test]
    fn test_unknown_server_error_is_invalid_params_listing_configured_ids() {
        let err = map_bridge_error(crate::error::Error::UnknownServers {
            unknown: vec![crate::config::ServerId::from_static("nope")],
            configured: vec![crate::config::ServerId::from_static("rust")],
        });

        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
        assert!(err.message.contains("'nope'") && err.message.contains("'rust'"));
    }

    /// A position-addressed tool call, from the plain position parameters.
    fn at(params: Parameters<PositionParams>) -> Parameters<SymbolTargetParams> {
        Parameters(params.0.into())
    }

    /// As [`at`], for the tools that also take a `context`.
    fn definition(params: Parameters<PositionParams>) -> Parameters<DefinitionParams> {
        Parameters(params.0.into())
    }

    fn nav(params: Parameters<PositionParams>) -> Parameters<NavigationParams> {
        Parameters(params.0.into())
    }

    fn create_test_server() -> McplsServer {
        create_test_server_with_status(ProjectConfigStatus::NotIgnored)
    }

    fn create_test_server_with_status(project_config_status: ProjectConfigStatus) -> McplsServer {
        create_test_server_with_mcp_config(project_config_status, McpConfig::default())
    }

    fn create_test_server_with_mcp_config(
        project_config_status: ProjectConfigStatus,
        mcp: McpConfig,
    ) -> McplsServer {
        let workspace_roots = WorkspaceRoots::default();
        create_test_server_with_workspace_roots(project_config_status, mcp, workspace_roots)
    }

    /// Like [`create_test_server_with_mcp_config`], for tests that exercise a
    /// path-taking tool (e.g. `get_cached_diagnostics`) and so need a real
    /// workspace root -- an empty one now makes `WorkspaceRoots::validate`
    /// fail closed with `Error::NoWorkspaceRoots`.
    fn create_test_server_with_workspace_roots(
        project_config_status: ProjectConfigStatus,
        mcp: McpConfig,
        workspace_roots: WorkspaceRoots,
    ) -> McplsServer {
        let translator = Arc::new(Translator::new());
        let notification_cache = Arc::new(Mutex::new(NotificationCache::new()));
        McplsServer::new(
            translator,
            notification_cache,
            workspace_roots,
            SubscriptionRegistry::new(),
            project_config_status,
            mcp,
        )
    }

    /// Registers a fake client for `id`; keep the returned server alive for
    /// the test. A route to an unregistered, unexpected server reads as
    /// unrouted, so route-dependent tests need a registered one.
    fn register_fake_client(
        translator: &Translator,
        id: &crate::config::ServerId,
    ) -> crate::test_lsp::FakeServer {
        let (client, fake) = crate::test_lsp::fake_lsp_client();
        translator.register_client(id.clone(), client);
        fake
    }

    fn expect_err<T>(result: Result<T, McpError>) -> McpError {
        match result {
            Ok(_) => panic!("expected an error"),
            Err(e) => e,
        }
    }

    /// A server with no LSP servers configured, backed by a real file under
    /// a real workspace root -- so a path-taking tool call clears the
    /// workspace-roots gate and exercises the "no server configured for this
    /// language" handler error downstream of it, rather than stopping at the
    /// gate itself with an unrelated `NoWorkspaceRoots`/`FileIo` error.
    fn create_test_server_with_real_file() -> (McplsServer, tempfile::TempDir, PathBuf) {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let test_file = temp_dir.path().join("file.rs");
        std::fs::write(&test_file, "fn main() {}").unwrap();
        let server = create_test_server_with_workspace_roots(
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
            WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
        );
        (server, temp_dir, test_file)
    }

    /// #424: `Error::WorkspaceIndexing` must map onto the dedicated
    /// `WORKSPACE_INDEXING_ERROR_CODE`, not the generic `INTERNAL_ERROR`
    /// every other variant gets, and must carry `server_id`/`elapsed_secs`
    /// in `data` so a client can act on them mechanically.
    #[test]
    fn test_map_bridge_error_workspace_indexing_uses_dedicated_error_code() {
        let err = crate::error::Error::WorkspaceIndexing {
            server_id: crate::config::ServerId::from_static("rust"),
            elapsed_secs: 30,
        };
        let mcp_err = map_bridge_error(err);

        assert_eq!(
            mcp_err.code,
            ErrorCode(crate::error::WORKSPACE_INDEXING_ERROR_CODE)
        );
        let data = mcp_err.data.unwrap();
        assert_eq!(data["server_id"], "rust");
        assert_eq!(data["elapsed_secs"], 30);
    }

    /// #479: `Error::ServerInitializing` must be distinguishable on the wire
    /// from a crash (`INTERNAL_ERROR`) and from `WorkspaceIndexing`, since
    /// both are retryable but for different reasons.
    #[test]
    fn test_map_bridge_error_server_initializing_uses_dedicated_error_code() {
        let err = crate::error::Error::ServerInitializing {
            server_id: crate::config::ServerId::from_static("python"),
        };
        let mcp_err = map_bridge_error(err);

        assert_eq!(
            mcp_err.code,
            ErrorCode(crate::error::SERVER_INITIALIZING_ERROR_CODE)
        );
        assert_ne!(
            mcp_err.code,
            ErrorCode(crate::error::WORKSPACE_INDEXING_ERROR_CODE)
        );
        let data = mcp_err.data.unwrap();
        assert_eq!(data["server_id"], "python");
    }

    /// Counterpart to the above: a variant with no explicit classification
    /// (neither caller-fault nor retryable) must still map onto the generic
    /// `INTERNAL_ERROR` code, unchanged.
    #[test]
    fn test_map_bridge_error_other_variant_uses_internal_error_code() {
        let err = crate::error::Error::NoServerForLanguage {
            language: LanguageId::from_static("python"),
            file: crate::config::FileKey::Unmappable,
            patterns: std::sync::Arc::default(),
        };
        let mcp_err = map_bridge_error(err);

        assert_eq!(mcp_err.code, ErrorCode::INTERNAL_ERROR);
        assert!(mcp_err.data.is_none());
    }

    /// #479: caller-fault variants that used to fall through to
    /// `INTERNAL_ERROR` (`-32603`) must now map onto `INVALID_PARAMS`
    /// (`-32602`), matching how the resource handlers already classify a
    /// `PathOutsideWorkspace` rejection.
    #[test]
    fn test_map_bridge_error_caller_fault_variants_use_invalid_params() {
        let caller_fault_errors = vec![
            crate::error::Error::NotFileUri(crate::error::EchoedUri::new("bad params")),
            crate::error::Error::PathOutsideWorkspace(PathBuf::from("/etc/passwd")),
            crate::error::Error::NotARegularFile(PathBuf::from("/dev/null")),
            crate::error::Error::NoResolvableListenUris,
            crate::error::Error::DocumentNotFound(PathBuf::from("/missing.rs")),
            crate::error::Error::FileSizeLimitExceeded(crate::util::SizeExceeded {
                size: 100,
                max: std::num::NonZeroU64::new(10).unwrap(),
            }),
            crate::error::Error::InvalidClientPath(crate::bridge::InvalidClientPath::Empty),
        ];

        for err in caller_fault_errors {
            let debug = format!("{err:?}");
            let mcp_err = map_bridge_error(err);
            assert_eq!(
                mcp_err.code,
                ErrorCode::INVALID_PARAMS,
                "expected {debug} to map onto INVALID_PARAMS"
            );
        }
    }

    fn two_server_redactions(secret: &str) -> Redactions {
        Redactions::new([
            ("A_TOKEN".to_owned(), "alpha-secret-111".to_owned()),
            ("B_TOKEN".to_owned(), secret.to_owned()),
        ])
    }

    /// #612: server B's secret inside server A's error message, split by the
    /// client's one 4 KiB cut, leaves no fragment in the tool error or in the
    /// rewritten error's `data`, because it is redacted before the cut.
    #[tokio::test]
    async fn test_error_with_another_servers_secret_across_the_cut_leaves_no_fragment() {
        use tokio::io::BufReader;

        let secret = "bravo-secret-222-padded-to-straddle";
        let union = two_server_redactions(secret);
        let (client, mut fake, _lanes) =
            crate::test_lsp::fake_lsp_client_with_redactions(union.clone());
        let request = tokio::spawn(async move {
            client
                .request::<_, serde_json::Value>(
                    "textDocument/hover",
                    serde_json::json!({}),
                    std::time::Duration::from_secs(30),
                )
                .await
        });
        let mut reader = BufReader::new(&mut fake.write_stdout);
        let wire = crate::test_lsp::read_framed_message(&mut reader).await;
        let pad = "x".repeat(crate::util::MAX_ERROR_MESSAGE_CALLER_BYTES - 20);
        let message = format!("Invalid offset {pad}{secret}");
        crate::test_lsp::write_error_response(
            &mut fake.read_half_stdin,
            &wire["id"],
            -32602,
            &message,
        )
        .await;

        let error = request.await.unwrap().unwrap_err();
        let rendered = render_error(error, &union);

        let data = rendered.data.as_ref().map_or_default(ToString::to_string);
        for text in [rendered.message.to_string(), data] {
            for len in 4..=secret.len() {
                assert!(!text.contains(&secret[..len]), "{len}: {text}");
            }
        }
    }

    /// #720: the error's `Display` no longer repeats its source, so the MCP
    /// boundary renders the chain and the OS cause reaches the client once.
    #[test]
    fn test_map_bridge_error_carries_the_os_cause_once() {
        let file_io = crate::error::Error::FileIo {
            path: PathBuf::from("a.rs"),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "no such file"),
        };
        let mapped = map_bridge_error(file_io);
        assert_eq!(
            mapped.message.matches("no such file").count(),
            1,
            "{}",
            mapped.message
        );
        assert!(mapped.message.contains("a.rs"), "{}", mapped.message);
    }

    /// #735: a spawn failure's OS cause reaches the client once, though it is
    /// no longer part of the variant's own message.
    #[test]
    fn test_map_bridge_error_carries_the_spawn_cause_once() {
        let spawn = crate::error::Error::ServerSpawnFailed {
            command: crate::config::ServerCommand::from_static("rust-analyzer"),
            source: std::io::Error::other("exec format error"),
        };
        let mapped = map_bridge_error(spawn);
        assert_eq!(
            mapped.message.matches("exec format error").count(),
            1,
            "{}",
            mapped.message
        );
    }

    /// #720: a secret carried by a chained cause is still hidden by the funnel.
    #[test]
    fn test_render_error_hides_secrets_in_the_rendered_chain() {
        let redactions = two_server_redactions("bravo-secret-222");
        let file_io = crate::error::Error::FileIo {
            path: PathBuf::from("a.rs"),
            source: std::io::Error::other("denied for bravo-secret-222"),
        };
        let rendered = render_error(file_io, &redactions);
        assert!(
            !rendered.message.contains("bravo-secret-222"),
            "{}",
            rendered.message
        );
        assert!(rendered.message.contains("denied"), "{}", rendered.message);
    }

    /// #612: an embedder's client whose own set lacks another server's
    /// secret still has it hidden by the funnel, in the message and in `data`.
    #[test]
    fn test_render_error_hides_configured_secrets_in_message_and_data() {
        let redactions = two_server_redactions("bravo-secret-222");
        let rendered = render_error(
            crate::error::Error::LspServerError(JsonRpcError {
                code: -32602,
                message: "Invalid offset LineCol { line: 9 } for bravo-secret-222".to_owned(),
                data: None,
            }),
            &redactions,
        );
        let data = rendered.data.as_ref().map(ToString::to_string).unwrap();
        assert!(
            !rendered.message.contains("bravo-secret-222"),
            "{}",
            rendered.message
        );
        assert!(data.contains("[redacted:B_TOKEN]"), "{data}");
        assert!(!data.contains("bravo-secret-222"), "{data}");

        let plain = render_error(
            crate::error::Error::NotFileUri(crate::error::EchoedUri::new("nothing secret")),
            &redactions,
        );
        assert!(
            plain.message.contains("nothing secret"),
            "{}",
            plain.message
        );
    }

    /// #612: with no live server at all, the translator still knows the
    /// startup-wide secrets, so the funnel redacts.
    #[tokio::test]
    async fn test_render_error_redacts_with_no_live_client() {
        let startup = std::sync::Arc::new(two_server_redactions("bravo-secret-222"));
        let translator = Translator::new().with_startup_redactions(startup);
        let server = McplsServer::new(
            Arc::new(translator),
            Arc::new(Mutex::new(NotificationCache::new())),
            WorkspaceRoots::default(),
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        );
        let rendered = server.render_error(crate::error::Error::NotFileUri(
            crate::error::EchoedUri::new("token bravo-secret-222"),
        ));
        assert!(
            !rendered.message.contains("bravo-secret-222"),
            "{}",
            rendered.message
        );
    }

    /// #612: a resource error built from a spawn failure whose text carries
    /// another server's secret is hidden through the server's live set.
    #[tokio::test]
    async fn test_resource_error_from_a_startup_failure_hides_another_servers_secret() {
        let server = create_test_server();
        let (client, _fake, _lanes) = crate::test_lsp::fake_lsp_client_with_redactions(
            two_server_redactions("bravo-secret-222"),
        );
        server
            .context
            .translator
            .register_client(crate::config::ServerId::from_static("a"), client);
        let failure =
            crate::error::Error::ServerFailedToStart(Box::new(crate::error::ServerSpawnFailure {
                server_id: crate::config::ServerId::from_static("b"),
                language_id: crate::config::LanguageId::from_static("python"),
                command: ServerCommand::from_static("pyright"),
                reason: crate::error::StartupFailure::Spawn(Arc::new(
                    crate::error::Error::LspInitFailed {
                        phase: crate::error::InitPhase::Initialize,
                        cause: Box::new(crate::error::Error::LspProtocolError(
                            crate::error::RedactedText::fixed("exited with token bravo-secret-222"),
                        )),
                        hint: None,
                        stderr: None,
                    },
                )),
            }));

        let rendered = server.render_error(failure);

        assert!(
            !rendered.message.contains("bravo-secret-222"),
            "{}",
            rendered.message
        );
        assert!(
            rendered.message.contains("[redacted:B_TOKEN]"),
            "{}",
            rendered.message
        );
    }

    /// #617: the remaining position tools reject out-of-range input too, and a
    /// valid position is not mistaken for invalid parameters.
    #[tokio::test]
    async fn test_remaining_position_tools_reject_bad_input_and_accept_valid_input() {
        let server = create_test_server();
        let position = |line: u32, character: u32| PositionParams {
            file_path: PathBuf::from("/ws/a.rs"),
            line,
            character,
        };
        let range = |start: (u32, u32), end: (u32, u32)| RangeParams {
            start_line: start.0,
            start_character: start.1,
            end_line: end.0,
            end_character: end.1,
        };
        for (line, character) in [(0, 1), (1, 0), (1_000_001, 1)] {
            let results = [
                server
                    .get_signature_help(Parameters(position(line, character)))
                    .await
                    .map(|_| ()),
                server
                    .go_to_implementation(nav(Parameters(position(line, character))))
                    .await
                    .map(|_| ()),
                server
                    .go_to_type_definition(nav(Parameters(position(line, character))))
                    .await
                    .map(|_| ()),
                server
                    .go_to_declaration(Parameters(position(line, character).into()))
                    .await
                    .map(|_| ()),
                server
                    .get_incoming_calls_with_origin(
                        Parameters(
                            CallHierarchyCallsParams::Target(position(line, character).into())
                                .into(),
                        ),
                        None,
                        None,
                    )
                    .await
                    .map(|_| ()),
                server
                    .get_outgoing_calls_with_origin(
                        Parameters(
                            CallHierarchyCallsParams::Target(position(line, character).into())
                                .into(),
                        ),
                        None,
                        None,
                    )
                    .await
                    .map(|_| ()),
                server
                    .prepare_type_hierarchy(Parameters(position(line, character)))
                    .await
                    .map(|_| ()),
                server
                    .get_document_highlights(Parameters(position(line, character)))
                    .await
                    .map(|_| ()),
                server
                    .get_code_actions(Parameters(CodeActionsParams {
                        full: true,
                        file_path: PathBuf::from("/ws/a.rs"),
                        range: range((line, character), (line, character)),
                        kind_filter: None,
                    }))
                    .await
                    .map(|_| ()),
                server
                    .format_range(Parameters(FormatRangeParams {
                        full: true,
                        file_path: PathBuf::from("/ws/a.rs"),
                        range: range((line, character), (line, character)),
                        tab_size: crate::bridge::TabSize::default(),
                        insert_spaces: true,
                    }))
                    .await
                    .map(|_| ()),
            ];
            for result in results {
                assert_eq!(
                    result.unwrap_err().code,
                    ErrorCode::INVALID_PARAMS,
                    "({line}, {character})"
                );
            }
        }

        let control = server
            .get_hover(at(Parameters(position(1, 1))))
            .await
            .map(|_| ());
        assert_ne!(control.unwrap_err().code, ErrorCode::INVALID_PARAMS);
    }

    /// #622: a malformed resource URI is not an unresolvable one, so the
    /// unsubscribe path reports it as invalid params, off the async worker.
    #[tokio::test]
    async fn test_resolve_resource_reports_a_malformed_uri_as_invalid_params() {
        let server = create_test_server();
        let error = server.resolve_resource("file:///a.rs").await.unwrap_err();
        assert!(!error.is_unresolvable_resource(), "{error:?}");
        assert_eq!(map_bridge_error(error).code, ErrorCode::INVALID_PARAMS);
    }

    /// #618: a malformed call hierarchy `item` fails at the parameter
    /// boundary, before any handler runs.
    #[test]
    fn test_malformed_call_hierarchy_item_is_rejected_when_deserializing() {
        for item in [
            serde_json::json!({"invalid": "structure"}),
            serde_json::json!({"name": "f", "kind": "function", "uri": "file:///a.rs"}),
        ] {
            let parsed = serde_json::from_value::<CallHierarchyCallsParams>(
                serde_json::json!({ "item": item }),
            );
            assert!(parsed.is_err());
        }
    }

    /// #636: a hierarchy item with an oversized or reversed range is
    /// `-32602` for every walking tool, before any server is asked.
    #[tokio::test]
    async fn test_hierarchy_tools_reject_out_of_range_item_as_invalid_params() {
        let server = create_test_server();
        let item_json = |range: (u32, u32), selection: (u32, u32)| {
            let at = |(line, character): (u32, u32)| serde_json::json!({"line": line, "character": character});
            serde_json::from_value::<crate::bridge::HierarchyItem>(serde_json::json!({
                "name": "x", "kind": 5, "uri": "file:///ws/a.rs",
                "range": {"start": at(range), "end": at((1_000, 1))},
                "selectionRange": {"start": at(selection), "end": at(selection)},
            }))
            .unwrap()
        };
        for (range, selection) in [
            ((1, 1_000_001), (1, 1)),
            ((1, 1), (1, 1_000_001)),
            ((1, 1), (4_294_967_295, 1)),
            ((1, 1), (1, 4_294_967_295)),
        ] {
            let results = [
                server
                    .get_incoming_calls_with_origin(
                        Parameters(
                            CallHierarchyCallsParams::Item {
                                item: item_json(range, selection),
                            }
                            .into(),
                        ),
                        None,
                        None,
                    )
                    .await
                    .map(|_| ()),
                server
                    .get_outgoing_calls_with_origin(
                        Parameters(
                            CallHierarchyCallsParams::Item {
                                item: item_json(range, selection),
                            }
                            .into(),
                        ),
                        None,
                        None,
                    )
                    .await
                    .map(|_| ()),
                server
                    .get_supertypes_with_origin(
                        Parameters(TypeHierarchyWalkParams::Item {
                            item: item_json(range, selection),
                        }),
                        None,
                    )
                    .await
                    .map(|_| ()),
                server
                    .get_subtypes_with_origin(
                        Parameters(TypeHierarchyWalkParams::Item {
                            item: item_json(range, selection),
                        }),
                        None,
                    )
                    .await
                    .map(|_| ()),
            ];
            for result in results {
                let err = result.unwrap_err();
                assert_eq!(
                    err.code,
                    ErrorCode::INVALID_PARAMS,
                    "{range:?} {selection:?}"
                );
            }
        }
    }

    /// An over-long workspace symbol query is `-32602` naming `query`, before
    /// any server is asked; an empty one is accepted by the boundary.
    #[tokio::test]
    async fn test_workspace_symbol_search_rejects_over_long_query_as_invalid_params() {
        let server = create_test_server();
        let params = |query: String| WorkspaceSymbolParams {
            include_targets: false,
            query,
            kind_filter: None,
            limit: 10,
        };
        let err = server
            .search_workspace_symbols(
                params("q".repeat(crate::bridge::MAX_WORKSPACE_QUERY_BYTES + 1)),
                None,
            )
            .await
            .map(|_| ())
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
        assert!(err.message.contains("query"), "{}", err.message);

        let err = server
            .search_workspace_symbols(params(String::new()), None)
            .await
            .map(|_| ())
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::INTERNAL_ERROR);
    }

    /// The `-32602` text of a typed client-input error names its cause once,
    /// not again as the error's source.
    #[test]
    fn test_typed_input_errors_state_their_message_once_on_the_wire() {
        let too_long = crate::bridge::WorkspaceQuery::new("q".repeat(2_000)).unwrap_err();
        assert_eq!(
            map_bridge_error(too_long.into()).message,
            "invalid tool parameters: `query` exceeds the maximum of 1000 bytes (2000 given)"
        );

        let unknown = crate::bridge::KindFilterInput::<crate::bridge::SymbolKindFilter>::from(
            "nope".to_owned(),
        )
        .into_known(KindFilterField::KindFilter)
        .unwrap_err();
        let inner = unknown.to_string();
        let message = map_bridge_error(unknown.into()).message;
        assert_eq!(message, format!("invalid tool parameters: {inner}"));
        assert_eq!(message.matches("Valid values").count(), 1, "{message}");

        let uri = crate::error::Error::NotFileUri(crate::error::EchoedUri::new("untitled:x"));
        assert_eq!(
            map_bridge_error(uri).message,
            "invalid tool parameters: Invalid URI, expected an absolute file:// URI but got: untitled:x"
        );
    }

    /// An unknown `kind_filter` keeps its `-32602` class, in any case a known
    /// one passes the boundary, and a non-string value is a parameter error.
    #[tokio::test]
    async fn test_kind_filters_reject_unknown_kinds_as_invalid_params() {
        let server = create_test_server();
        let file = std::env::temp_dir().join("a.rs");
        let code_actions = |kind: serde_json::Value| {
            serde_json::from_value::<CodeActionsParams>(serde_json::json!({
                "file_path": file,
                "start_line": 1, "start_character": 1, "end_line": 1, "end_character": 2,
                "kind_filter": kind,
            }))
        };
        let symbols = |kind: serde_json::Value| {
            serde_json::from_value::<WorkspaceSymbolParams>(
                serde_json::json!({"query": "x", "kind_filter": kind}),
            )
        };

        for (kind, rejected) in [
            ("QuickFix", false),
            ("SOURCE.organizeimports", false),
            ("bogus", true),
        ] {
            let params = code_actions(kind.into()).unwrap();
            let code = server
                .get_code_actions(Parameters(params))
                .await
                .map(|_| ())
                .unwrap_err()
                .code;
            assert_eq!(code == ErrorCode::INVALID_PARAMS, rejected, "{kind}");
        }
        for (kind, rejected) in [
            ("Function", false),
            ("function", false),
            ("22", false),
            ("NotAKind", true),
        ] {
            let params = symbols(kind.into()).unwrap();
            let code = server
                .search_workspace_symbols(params, None)
                .await
                .map(|_| ())
                .unwrap_err()
                .code;
            assert_eq!(code == ErrorCode::INVALID_PARAMS, rejected, "{kind}");
        }
        assert!(code_actions(serde_json::json!(3)).is_err());
        assert!(symbols(serde_json::json!(true)).is_err());
    }

    /// #700: `symbol_kind`, `kind` of `get_folding_ranges` and an over-long
    /// `kind_filter` fail as `-32602` like every other kind filter, in any
    /// case, with a bounded message.
    #[tokio::test]
    async fn test_every_kind_filter_input_fails_the_same_way() {
        let server = create_test_server();
        let file = std::env::temp_dir().join("a.rs");
        let references = |kind: &str| {
            serde_json::from_value::<ReferencesParams>(serde_json::json!({
                "file_path": file, "symbol_name": "f", "symbol_kind": kind,
            }))
            .unwrap()
        };
        let folding = |kind: &str| {
            serde_json::from_value::<FoldingRangesParams>(
                serde_json::json!({"file_path": file, "kind": kind}),
            )
            .unwrap()
        };
        let long = "x".repeat(10_000);

        let mut errors = Vec::new();
        for kind in ["NotAKind", long.as_str()] {
            errors.push(
                server
                    .get_references(Parameters(references(kind)))
                    .await
                    .map(|_| ()),
            );
            errors.push(
                server
                    .get_folding_ranges(Parameters(folding(kind)))
                    .await
                    .map(|_| ()),
            );
        }
        let long_symbols = serde_json::from_value::<WorkspaceSymbolParams>(
            serde_json::json!({"query": "x", "kind_filter": long}),
        )
        .unwrap();
        errors.push(
            server
                .search_workspace_symbols(long_symbols, None)
                .await
                .map(|_| ()),
        );
        for error in errors {
            let error = error.unwrap_err();
            assert_eq!(error.code, ErrorCode::INVALID_PARAMS, "{error:?}");
            assert!(error.message.len() < 1_000, "{} bytes", error.message.len());
        }

        for accepted in ["Imports", "IMPORTS", "all"] {
            let outcome = server
                .get_folding_ranges(Parameters(folding(accepted)))
                .await
                .map(|_| ());
            assert_ne!(
                outcome.unwrap_err().code,
                ErrorCode::INVALID_PARAMS,
                "{accepted}"
            );
        }
    }

    /// The diagnostics responses carry `availability`, and `get_diagnostics`
    /// also `origin`, beside the route signals.
    #[test]
    fn test_diagnostics_responses_carry_availability_and_origin() {
        let pulled = serde_json::to_value(DiagnosticsResponse {
            result: DiagnosticsReportBody {
                diagnostics: Vec::new(),
                positions_degraded: None,
                enrichment: None,
            },
            availability: DiagnosticsAvailability::Pending,
            origin: DiagnosticsOrigin::PushCache,
            signals: RouteSignals::default(),
        })
        .unwrap();
        assert_eq!(pulled["availability"], "pending");
        assert_eq!(pulled["origin"], "push_cache");
        assert_eq!(pulled["indexing_in_progress"], false);

        let resource = serde_json::to_value(ResourceDiagnosticsResponse::new(
            DocumentOpenState::Open,
            None,
            DiagnosticsAvailability::Pending,
            RouteSignals::default(),
        ))
        .unwrap();
        assert_eq!(resource["availability"], "pending");
    }

    /// #636: an inverted `range` or `selectionRange` is `-32602`, while a
    /// valid item gets past input validation (no `-32602`).
    #[tokio::test]
    async fn test_hierarchy_tools_reject_inverted_range_and_accept_valid_item() {
        let server = create_test_server();
        let uri = url::Url::from_file_path(std::env::temp_dir().join("a.rs")).unwrap();
        let item = |range_end: (u32, u32), selection_end: (u32, u32)| {
            let at = |(line, character): (u32, u32)| serde_json::json!({"line": line, "character": character});
            serde_json::from_value::<crate::bridge::HierarchyItem>(serde_json::json!({
                "name": "x", "kind": 5, "uri": uri.as_str(),
                "range": {"start": at((5, 1)), "end": at(range_end)},
                "selectionRange": {"start": at((5, 1)), "end": at(selection_end)},
            }))
            .unwrap()
        };
        let call = |item| async {
            server
                .get_incoming_calls_with_origin(
                    Parameters(CallHierarchyCallsParams::Item { item }.into()),
                    None,
                    None,
                )
                .await
                .map(|_| ())
        };
        for (range_end, selection_end) in [((4, 1), (5, 1)), ((9, 1), (4, 1))] {
            let err = call(item(range_end, selection_end)).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::INVALID_PARAMS, "{range_end:?}");
        }
        let err = call(item((9, 1), (5, 4))).await.unwrap_err();
        assert_ne!(err.code, ErrorCode::INVALID_PARAMS, "{err:?}");
    }

    /// #617: a zero or oversized line, or a malformed range, is `-32602` for
    /// every position- and range-taking tool, before any server is asked.
    #[tokio::test]
    async fn test_position_tools_reject_out_of_range_input_as_invalid_params() {
        let server = create_test_server();
        let position = |line: u32, character: u32| PositionParams {
            file_path: PathBuf::from("/ws/a.rs"),
            line,
            character,
        };
        let range = |start: (u32, u32), end: (u32, u32)| RangeParams {
            start_line: start.0,
            start_character: start.1,
            end_line: end.0,
            end_character: end.1,
        };
        for (line, character) in [(0, 1), (1, 0), (1_000_001, 1), (1, 1_000_001)] {
            let results = [
                server
                    .get_hover(at(Parameters(position(line, character))))
                    .await
                    .map(|_| ()),
                server
                    .get_definition(definition(Parameters(position(line, character))))
                    .await
                    .map(|_| ()),
                server
                    .get_references(Parameters(ReferencesParams {
                        include_targets: false,
                        options: crate::bridge::ReferenceOptions::default(),
                        target: position(line, character).into(),
                        include_declaration: false,
                        context: crate::bridge::LocationContext::None,
                    }))
                    .await
                    .map(|_| ()),
                server
                    .rename_symbol(Parameters(RenameParams {
                        full: true,
                        target: position(line, character).into(),
                        new_name: NewName::new("x").unwrap(),
                    }))
                    .await
                    .map(|_| ()),
                server
                    .get_completions(Parameters(CompletionsParams {
                        position: position(line, character),
                        trigger: None,
                        limit: 20,
                        include_documentation: false,
                        include_completion_refs: false,
                    }))
                    .await
                    .map(|_| ()),
                server
                    .get_inlay_hints_in_workspace(
                        InlayHintsParams {
                            include_targets: false,
                            file_path: PathBuf::from("/ws/a.rs"),
                            range: range((line, character), (line, character)),
                        },
                        None,
                    )
                    .await
                    .map(|_| ()),
            ];
            for result in results {
                let err = result.unwrap_err();
                assert_eq!(err.code, ErrorCode::INVALID_PARAMS, "({line}, {character})");
            }
        }

        let reversed = server
            .get_inlay_hints_in_workspace(
                InlayHintsParams {
                    include_targets: false,
                    file_path: PathBuf::from("/ws/a.rs"),
                    range: range((3, 1), (2, 1)),
                },
                None,
            )
            .await;
        assert_eq!(
            reversed.map(|_| ()).unwrap_err().code,
            ErrorCode::INVALID_PARAMS
        );

        let oversized = server
            .format_range(Parameters(FormatRangeParams {
                full: true,
                file_path: PathBuf::from("/ws/a.rs"),
                range: range((1, 1), (10_002, 1)),
                tab_size: crate::bridge::TabSize::default(),
                insert_spaces: true,
            }))
            .await;
        assert_eq!(
            oversized.map(|_| ()).unwrap_err().code,
            ErrorCode::INVALID_PARAMS
        );
    }

    /// #527: a startup failure reaches the client as an internal error that
    /// still carries the spawn failure's install guidance.
    #[test]
    fn test_map_bridge_error_startup_failure_carries_guidance() {
        let error =
            crate::error::Error::ServerFailedToStart(Box::new(crate::error::ServerSpawnFailure {
                server_id: crate::config::ServerId::from_static("rust"),
                language_id: LanguageId::from_static("rust"),
                command: ServerCommand::from_static("rust-analyzer"),
                reason: crate::error::StartupFailure::Spawn(Arc::new(
                    crate::error::Error::ServerNotFound {
                        command: crate::config::ServerCommand::from_static("rust-analyzer"),
                        io: std::io::Error::from(std::io::ErrorKind::NotFound),
                    },
                )),
            }));

        let mapped = map_bridge_error(error);

        assert_eq!(mapped.code, ErrorCode::INTERNAL_ERROR);
        assert!(
            mapped
                .message
                .contains("rustup component add rust-analyzer"),
            "{}",
            mapped.message
        );
    }

    #[tokio::test]
    async fn test_contain_panic_turns_panic_into_internal_error() {
        let result: Result<(), McpError> = contain_panic(
            async {
                panic!("handler boom");
            },
            "tool call",
        )
        .await;

        let error = result.unwrap_err();
        assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);
        assert!(error.message.contains("tool call handler panicked"));
    }

    #[tokio::test]
    async fn test_contain_panic_passes_through_handler_result() {
        let ok = contain_panic(async { Ok(7) }, "read_resource").await;
        assert_eq!(ok.unwrap(), 7);

        let err: Result<(), McpError> = contain_panic(
            async { Err(McpError::invalid_params("bad", None)) },
            "read_resource",
        )
        .await;
        assert_eq!(err.unwrap_err().code, ErrorCode::INVALID_PARAMS);
    }

    /// #465: the rewritten "position out of range" error is `INVALID_PARAMS` and
    /// still exposes the server's raw error as `data`.
    #[test]
    fn test_map_bridge_error_invalid_position_carries_raw_error_as_data() {
        let mcp_err = map_bridge_error(crate::error::Error::LspServerError(JsonRpcError {
            code: -32603,
            message: "Invalid offset LineCol { line: 9, col: 0 }".to_string(),
            data: None,
        }));

        assert_eq!(mcp_err.code, ErrorCode::INVALID_PARAMS);
        assert!(mcp_err.message.contains("position out of range"));
        assert_eq!(
            mcp_err.data,
            Some(serde_json::json!({
                "code": -32603,
                "raw_message": "Invalid offset LineCol { line: 9, col: 0 }"
            }))
        );
    }

    /// #479 follow-up: `WorkspaceServersInitializing` (the no-single-server
    /// counterpart of `ServerInitializing`, see its doc comment) must be
    /// retryable too, sharing `SERVER_INITIALIZING_ERROR_CODE` since it's the
    /// same underlying condition.
    #[test]
    fn test_map_bridge_error_workspace_servers_initializing_is_retryable() {
        let err = crate::error::Error::WorkspaceServersInitializing;
        let mcp_err = map_bridge_error(err);

        assert_eq!(
            mcp_err.code,
            ErrorCode(crate::error::SERVER_INITIALIZING_ERROR_CODE)
        );
    }

    #[tokio::test]
    async fn test_server_info() {
        let server = create_test_server();
        let info = server.get_info();

        assert!(info.capabilities.tools.is_some());
        assert_eq!(info.server_info.name, "mcpls");
        assert!(info.instructions.is_some());
    }

    #[tokio::test]
    async fn test_server_info_omits_ignore_notice_when_not_ignored() {
        let server = create_test_server_with_status(ProjectConfigStatus::NotIgnored);
        let info = server.get_info();

        assert!(!info.instructions.unwrap().contains("ignored as untrusted"));
    }

    #[tokio::test]
    async fn test_server_info_surfaces_ignored_project_config() {
        let server = create_test_server_with_status(ProjectConfigStatus::IgnoredUntrusted);
        let info = server.get_info();

        let instructions = info.instructions.unwrap();
        assert!(instructions.contains("ignored as untrusted"));
        assert!(instructions.contains("--trust-project-config"));
    }

    #[tokio::test]
    async fn test_get_info_default_mcp_config_uses_built_in_text() {
        let server = create_test_server_with_mcp_config(
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        );
        let info = server.get_info();

        assert_eq!(
            info.server_info.title.as_deref(),
            Some(DEFAULT_SERVER_TITLE)
        );
        assert_eq!(
            info.server_info.description.as_deref(),
            Some(DEFAULT_SERVER_DESCRIPTION)
        );
        let instructions = info.instructions.unwrap();
        assert!(instructions.starts_with(DEFAULT_INSTRUCTIONS));
        assert!(instructions.contains("get_tool_support"));
    }

    #[tokio::test]
    async fn test_get_info_default_instructions_name_the_prefixed_tool_support_tool() {
        let mcp = McpConfig {
            tool_prefix: Some("p".parse().unwrap()),
            ..McpConfig::default()
        };
        let info =
            create_test_server_with_mcp_config(ProjectConfigStatus::NotIgnored, mcp).get_info();

        assert!(info.instructions.unwrap().contains("p_get_tool_support"));
    }

    #[tokio::test]
    async fn test_get_info_reflects_configured_mcp_fields() {
        let mcp = McpConfig {
            title: Some(McpTitle::new("Custom Title").unwrap()),
            description: Some(McpDescription::new("Custom description").unwrap()),
            instructions: Some(McpInstructions::new("Custom instructions.").unwrap()),
            tool_prefix: None,
            ..McpConfig::default()
        };
        let server = create_test_server_with_mcp_config(ProjectConfigStatus::NotIgnored, mcp);
        let info = server.get_info();

        assert_eq!(info.server_info.title.as_deref(), Some("Custom Title"));
        assert_eq!(
            info.server_info.description.as_deref(),
            Some("Custom description")
        );
        assert_eq!(info.instructions.as_deref(), Some("Custom instructions."));
    }

    /// Configured `instructions` replace the built-in blurb, but the
    /// untrusted-project-config NOTE must still be appended afterward --
    /// including when `instructions` sits exactly at
    /// `MAX_MCP_INSTRUCTIONS_BYTES`, proving the NOTE is outside the user's
    /// budget rather than truncated to make room for it.
    #[tokio::test]
    async fn test_get_info_appends_ignore_notice_after_configured_instructions_at_cap() {
        let instructions = "a".repeat(crate::config::MAX_MCP_INSTRUCTIONS_BYTES);
        let mcp = McpConfig {
            title: None,
            description: None,
            instructions: Some(McpInstructions::new(instructions.clone()).unwrap()),
            tool_prefix: None,
            ..McpConfig::default()
        };
        let server = create_test_server_with_mcp_config(ProjectConfigStatus::IgnoredUntrusted, mcp);
        let info = server.get_info();

        let returned_instructions = info.instructions.unwrap();
        assert!(returned_instructions.starts_with(&instructions));
        assert!(returned_instructions.contains("ignored as untrusted"));
    }

    #[tokio::test]
    async fn test_hover_tool_with_params() {
        let (server, _temp_dir, test_file) = create_test_server_with_real_file();
        let params = Parameters(PositionParams {
            file_path: PathBuf::from(test_file.to_str().unwrap()),
            line: 1,
            character: 1,
        });

        // No LSP server is registered for any language on this test server,
        // so this fails downstream of the workspace-roots gate with
        // `Error::NoServerForLanguage`/`NoServerConfigured`.
        let result = server.get_hover(at(params)).await;
        assert!(result.is_err());
    }

    /// #417: the fail-closed `Error::NoWorkspaceRoots` path must propagate
    /// correctly through a `#[tool]` handler's full error-mapping chain
    /// (`to_structured_tool_result`/`McpError::internal_error`), not just through the
    /// lower-level `Translator::validate_path`/`WorkspaceRoots::validate`
    /// unit tests -- `create_test_server()` here deliberately keeps the
    /// empty roots that `create_test_server_with_real_file()` (used by the
    /// rest of this test group) sets up a real root to avoid.
    #[tokio::test]
    async fn test_hover_tool_with_params_no_workspace_roots() {
        let server = create_test_server();
        let params = Parameters(PositionParams {
            file_path: PathBuf::from("/test/file.rs"),
            line: 1,
            character: 1,
        });

        let result = server.get_hover(at(params)).await;
        let err = result.err().unwrap();
        assert!(
            err.message.contains("no workspace roots configured"),
            "expected the NoWorkspaceRoots error to propagate through the tool handler, got: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn test_definition_tool_with_params() {
        let (server, _temp_dir, test_file) = create_test_server_with_real_file();
        let params = Parameters(PositionParams {
            file_path: PathBuf::from(test_file.to_str().unwrap()),
            line: 10,
            character: 5,
        });

        let result = server.get_definition(definition(params)).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_references_tool_with_params() {
        let (server, _temp_dir, test_file) = create_test_server_with_real_file();
        let params = Parameters(ReferencesParams {
            include_targets: false,
            options: crate::bridge::ReferenceOptions::default(),
            target: PositionParams {
                file_path: PathBuf::from(test_file.to_str().unwrap()),
                line: 10,
                character: 5,
            }
            .into(),
            include_declaration: false,
            context: LocationContext::None,
        });

        let result = server.get_references(params).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_diagnostics_tool_with_params() {
        let (server, _temp_dir, test_file) = create_test_server_with_real_file();
        let params = Parameters(DiagnosticsParams {
            file_path: PathBuf::from(test_file.to_str().unwrap()),
            context: ResultContext::None,
            include_related: false,
        });

        let result = server.get_diagnostics(params).await;
        assert!(result.is_err());
    }

    /// #445: `get_diagnostics` must flag `indexing_in_progress: true` when the
    /// file's diagnostics-route server has an active `Loading` signal as of
    /// this read, since `handle_diagnostics` itself deliberately stays
    /// ungated (see `routing::IndexingGate`'s doc) -- this is the only place
    /// that signal reaches the caller.
    #[tokio::test]
    async fn test_get_diagnostics_flags_indexing_in_progress() {
        use std::collections::HashMap;
        use std::fs;

        use tempfile::TempDir;
        use tokio::io::BufReader;

        use crate::config::{ServerId, ToolRouter};
        use crate::test_lsp::{fake_lsp_client, read_framed_message, write_response};

        let server_id = ServerId::from_static("rust");
        let dir = TempDir::new().unwrap();
        let mut translator = Translator::new()
            .with_router(ToolRouter::catch_all([(
                server_id.clone(),
                LanguageId::from_static("rust"),
            )]))
            .with_extensions(HashMap::from([(
                FileExtension::from_static("rs"),
                LanguageId::from_static("rust"),
            )]));
        translator
            .set_workspace_roots(WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap());
        let translator = Arc::new(translator);
        let (client, mut fake_server) = fake_lsp_client();
        translator.register_client(server_id.clone(), client);

        let notification_cache = Arc::new(Mutex::new(NotificationCache::new()));
        notification_cache.lock().await.observe_indexing_signal(
            &server_id,
            "experimental/serverStatus",
            Some(&serde_json::json!({"quiescent": false})),
        );

        let path = dir.path().join("lib.rs");
        fs::write(&path, "fn main() {}").unwrap();
        let path_str = path.to_string_lossy().to_string();

        let mcp_server = McplsServer::new(
            Arc::clone(&translator),
            Arc::clone(&notification_cache),
            WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap(),
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        );

        let call = {
            let params = Parameters(DiagnosticsParams {
                file_path: PathBuf::from(path_str),
                context: ResultContext::None,
                include_related: false,
            });
            tokio::spawn(async move { mcp_server.get_diagnostics(params).await })
        };

        let mut wire = BufReader::new(&mut fake_server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let diag_request = read_framed_message(&mut wire).await;
        assert_eq!(diag_request["method"], "textDocument/diagnostic");
        write_response(
            &mut fake_server.read_half_stdin,
            &diag_request["id"],
            serde_json::json!({"kind": "full", "items": []}),
        )
        .await;

        let result = call.await.unwrap().unwrap();
        assert!(result.0.signals.indexing.indexing_in_progress);
        assert_eq!(result.0.result.diagnostics.len(), 0);
    }

    /// Counterpart to the above: once the server has no active `Loading`
    /// signal, `indexing_in_progress` must read back `false`.
    #[tokio::test]
    async fn test_get_diagnostics_indexing_in_progress_false_when_ready() {
        use std::collections::HashMap;
        use std::fs;

        use tempfile::TempDir;
        use tokio::io::BufReader;

        use crate::config::{ServerId, ToolRouter};
        use crate::test_lsp::{fake_lsp_client, read_framed_message, write_response};

        let server_id = ServerId::from_static("rust");
        let dir = TempDir::new().unwrap();
        let mut translator = Translator::new()
            .with_router(ToolRouter::catch_all([(
                server_id.clone(),
                LanguageId::from_static("rust"),
            )]))
            .with_extensions(HashMap::from([(
                FileExtension::from_static("rs"),
                LanguageId::from_static("rust"),
            )]));
        translator
            .set_workspace_roots(WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap());
        let translator = Arc::new(translator);
        let (client, mut fake_server) = fake_lsp_client();
        translator.register_client(server_id.clone(), client);

        let notification_cache = Arc::new(Mutex::new(NotificationCache::new()));

        let path = dir.path().join("lib.rs");
        fs::write(&path, "fn main() {}").unwrap();
        let path_str = path.to_string_lossy().to_string();

        let mcp_server = McplsServer::new(
            Arc::clone(&translator),
            Arc::clone(&notification_cache),
            WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap(),
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        );

        let call = {
            let params = Parameters(DiagnosticsParams {
                file_path: PathBuf::from(path_str),
                context: ResultContext::None,
                include_related: false,
            });
            tokio::spawn(async move { mcp_server.get_diagnostics(params).await })
        };

        let mut wire = BufReader::new(&mut fake_server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let diag_request = read_framed_message(&mut wire).await;
        assert_eq!(diag_request["method"], "textDocument/diagnostic");
        write_response(
            &mut fake_server.read_half_stdin,
            &diag_request["id"],
            serde_json::json!({"kind": "full", "items": []}),
        )
        .await;

        let result = call.await.unwrap().unwrap();
        assert!(!result.0.signals.indexing.indexing_in_progress);
    }

    /// S2 regression: the server is `Loading` when the pull *starts* but
    /// transitions to `Ready` before the pull *settles* -- sampling only
    /// after the pull (the original, buggy shape) would read `false` here,
    /// the exact false negative #445 exists to close. `indexing_in_progress`
    /// must still read `true`, proving the "sample before" half of the OR
    /// actually does its job.
    #[tokio::test]
    async fn test_get_diagnostics_flags_indexing_in_progress_even_if_finished_mid_pull() {
        use std::collections::HashMap;
        use std::fs;

        use tempfile::TempDir;
        use tokio::io::BufReader;

        use crate::config::{ServerId, ToolRouter};
        use crate::test_lsp::{fake_lsp_client, read_framed_message, write_response};

        let server_id = ServerId::from_static("rust");
        let dir = TempDir::new().unwrap();
        let mut translator = Translator::new()
            .with_router(ToolRouter::catch_all([(
                server_id.clone(),
                LanguageId::from_static("rust"),
            )]))
            .with_extensions(HashMap::from([(
                FileExtension::from_static("rs"),
                LanguageId::from_static("rust"),
            )]));
        translator
            .set_workspace_roots(WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap());
        let translator = Arc::new(translator);
        let (client, mut fake_server) = fake_lsp_client();
        translator.register_client(server_id.clone(), client);

        let notification_cache = Arc::new(Mutex::new(NotificationCache::new()));
        notification_cache.lock().await.observe_indexing_signal(
            &server_id,
            "experimental/serverStatus",
            Some(&serde_json::json!({"quiescent": false})),
        );

        let path = dir.path().join("lib.rs");
        fs::write(&path, "fn main() {}").unwrap();
        let path_str = path.to_string_lossy().to_string();

        let mcp_server = McplsServer::new(
            Arc::clone(&translator),
            Arc::clone(&notification_cache),
            WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap(),
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        );

        let call = {
            let params = Parameters(DiagnosticsParams {
                file_path: PathBuf::from(path_str),
                context: ResultContext::None,
                include_related: false,
            });
            tokio::spawn(async move { mcp_server.get_diagnostics(params).await })
        };

        let mut wire = BufReader::new(&mut fake_server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let diag_request = read_framed_message(&mut wire).await;
        assert_eq!(diag_request["method"], "textDocument/diagnostic");

        // Indexing finishes while the pull request is in flight, before the
        // response is written -- the "before" sample already ran, so this
        // must not erase the signal.
        notification_cache.lock().await.observe_indexing_signal(
            &server_id,
            "experimental/serverStatus",
            Some(&serde_json::json!({"quiescent": true})),
        );

        write_response(
            &mut fake_server.read_half_stdin,
            &diag_request["id"],
            serde_json::json!({"kind": "full", "items": []}),
        )
        .await;

        let result = call.await.unwrap().unwrap();
        assert!(
            result.0.signals.indexing.indexing_in_progress,
            "the pre-pull sample must still catch a server that finished indexing mid-pull"
        );
    }

    struct DiagnosticsFixture {
        server: Arc<McplsServer>,
        cache: Arc<Mutex<NotificationCache>>,
        fake: crate::test_lsp::FakeServer,
        server_id: crate::config::ServerId,
        path: PathBuf,
        _dir: tempfile::TempDir,
    }

    fn diagnostics_fixture() -> DiagnosticsFixture {
        use std::collections::HashMap;

        use crate::config::{ServerId, ToolRouter};
        use crate::test_lsp::fake_lsp_client;

        let server_id = ServerId::from_static("rust");
        let dir = tempfile::TempDir::new().unwrap();
        let mut translator = Translator::new()
            .with_router(ToolRouter::catch_all([(
                server_id.clone(),
                LanguageId::from_static("rust"),
            )]))
            .with_extensions(HashMap::from([(
                FileExtension::from_static("rs"),
                LanguageId::from_static("rust"),
            )]));
        translator
            .set_workspace_roots(WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap());
        let translator = Arc::new(translator);
        let (client, fake) = fake_lsp_client();
        translator.register_client(server_id.clone(), client);

        let cache = Arc::new(Mutex::new(NotificationCache::new()));
        let path = dir.path().join("lib.rs");
        std::fs::write(&path, "fn main() {}").unwrap();

        let server = Arc::new(McplsServer::new(
            translator,
            Arc::clone(&cache),
            WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap(),
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        ));
        DiagnosticsFixture {
            server,
            cache,
            fake,
            server_id,
            path,
            _dir: dir,
        }
    }

    /// Answers the `didOpen` + `textDocument/diagnostic` pair a `get_diagnostics`
    /// call sends, running `mid_pull` after the pull request is read and
    /// before it is answered.
    async fn serve_empty_pull<F: std::future::Future<Output = ()>>(
        fake: &mut crate::test_lsp::FakeServer,
        mid_pull: F,
    ) {
        use tokio::io::BufReader;

        use crate::test_lsp::{read_framed_message, write_response};

        let mut wire = BufReader::new(&mut fake.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let diag_request = read_framed_message(&mut wire).await;
        assert_eq!(diag_request["method"], "textDocument/diagnostic");
        mid_pull.await;
        write_response(
            &mut fake.read_half_stdin,
            &diag_request["id"],
            serde_json::json!({"kind": "full", "items": []}),
        )
        .await;
    }

    /// #480: the route is marked push-degraded *after* the pull request was
    /// read (a respawn triggered by the pull itself) -- only the post-pull
    /// sample can see it.
    #[tokio::test]
    async fn test_get_diagnostics_flags_push_degraded_marked_mid_pull() {
        let mut fx = diagnostics_fixture();
        let call = {
            let server = Arc::clone(&fx.server);
            let params = Parameters(DiagnosticsParams {
                file_path: PathBuf::from(fx.path.to_string_lossy().into_owned()),
                context: ResultContext::None,
                include_related: false,
            });
            tokio::spawn(async move { server.get_diagnostics(params).await })
        };

        let cache = Arc::clone(&fx.cache);
        let server_id = fx.server_id.clone();
        serve_empty_pull(&mut fx.fake, async move {
            cache.lock().await.mark_push_degraded(&server_id);
        })
        .await;

        let result = call.await.unwrap().unwrap();
        assert!(
            result.0.signals.push_notifications_degraded,
            "the post-pull sample must catch a push degradation marked mid-pull"
        );
    }

    /// Serialized output of the three diagnostics readers for the fixture's file.
    async fn read_all_diagnostics_readers(
        fx: &mut DiagnosticsFixture,
    ) -> [(&'static str, serde_json::Value); 3] {
        let file_path = fx.path.clone();
        let call = {
            let server = Arc::clone(&fx.server);
            let params = Parameters(DiagnosticsParams {
                file_path: file_path.clone(),
                context: ResultContext::None,
                include_related: false,
            });
            tokio::spawn(async move { server.get_diagnostics(params).await })
        };
        serve_empty_pull(&mut fx.fake, async {}).await;
        let pulled = serde_json::to_value(call.await.unwrap().unwrap().0).unwrap();

        let cached = serde_json::to_value(
            fx.server
                .get_cached_diagnostics(Parameters(CachedDiagnosticsParams { file_path }))
                .await
                .unwrap()
                .0,
        )
        .unwrap();
        let resource = serde_json::to_value(
            fx.server
                .resource_diagnostics_response(&client_path(&fx.path))
                .await
                .unwrap(),
        )
        .unwrap();
        [
            ("get_diagnostics", pulled),
            ("get_cached_diagnostics", cached),
            ("resource", resource),
        ]
    }

    /// #480 + #504: `get_diagnostics`, `get_cached_diagnostics` and the
    /// diagnostics resource must report the same route signals under the same
    /// `snake_case` keys, checked on the serialized JSON each client sees --
    /// both when nothing is wrong and when the route is degraded.
    #[tokio::test]
    async fn test_diagnostics_readers_agree_on_route_signals() {
        let mut healthy = diagnostics_fixture();
        for (reader, json) in read_all_diagnostics_readers(&mut healthy).await {
            assert_eq!(json["push_notifications_degraded"], false, "{reader}");
            assert_eq!(json["indexing_in_progress"], false, "{reader}");
        }

        let mut fx = diagnostics_fixture();
        fx.cache.lock().await.mark_push_degraded(&fx.server_id);
        fx.cache.lock().await.observe_indexing_signal(
            &fx.server_id,
            "experimental/serverStatus",
            Some(&serde_json::json!({"quiescent": false})),
        );
        for (reader, json) in read_all_diagnostics_readers(&mut fx).await {
            assert_eq!(json["push_notifications_degraded"], true, "{reader}");
            assert_eq!(json["indexing_in_progress"], true, "{reader}");
            let skip: &[&str] = if reader == "resource" {
                &["diagnostics"]
            } else {
                &[]
            };
            assert_value_keys_snake_case(&json, skip);
        }
    }

    /// Fails on any object key containing an ASCII uppercase letter, except
    /// inside the subtrees named in `skip_subtrees` (verbatim LSP objects).
    fn assert_value_keys_snake_case(value: &serde_json::Value, skip_subtrees: &[&str]) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, child) in map {
                    assert!(
                        !key.chars().any(|c| c.is_ascii_uppercase()),
                        "non-snake_case key `{key}`"
                    );
                    if !skip_subtrees.contains(&key.as_str()) {
                        assert_value_keys_snake_case(child, skip_subtrees);
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    assert_value_keys_snake_case(item, skip_subtrees);
                }
            }
            _ => {}
        }
    }

    const CAMEL_CASE_ROUND_TRIP_KEY: &str = "selectionRange";

    /// Fails on any `properties` name containing an ASCII uppercase letter,
    /// recursing through every other schema keyword (`$defs`, `items`,
    /// `anyOf`, `oneOf`, ...) without checking their names, since those are
    /// type names and JSON Schema keywords rather than wire keys.
    ///
    /// `selectionRange` is the one deliberate exception: call hierarchy items are
    /// passed back verbatim as LSP `CallHierarchyItem`s.
    fn assert_schema_property_names_snake_case(schema: &serde_json::Value) {
        match schema {
            serde_json::Value::Object(map) => {
                for (key, child) in map {
                    if key == "properties" {
                        let serde_json::Value::Object(properties) = child else {
                            continue;
                        };
                        for (name, property) in properties {
                            assert!(
                                name == CAMEL_CASE_ROUND_TRIP_KEY
                                    || !name.chars().any(|c| c.is_ascii_uppercase()),
                                "non-snake_case schema property `{name}`"
                            );
                            assert_schema_property_names_snake_case(property);
                        }
                    } else {
                        assert_schema_property_names_snake_case(child);
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    assert_schema_property_names_snake_case(item);
                }
            }
            _ => {}
        }
    }

    /// #504 guard. Covers: every tool `outputSchema` (property names only),
    /// the serialized `DiagnosticsResponse`/`CachedDiagnosticsResponse`/
    /// `ResourceDiagnosticsResponse` with both signals set (the resource's raw
    /// LSP `diagnostics` subtree excepted), and the `data` of every
    /// `RetryableErrorData` variant.
    #[test]
    fn test_mcpls_owned_keys_are_snake_case() {
        use crate::config::ServerId;
        use crate::error::RetryableErrorData;

        let tools = serde_json::to_value(McplsServer::build_tool_router(None).list_all()).unwrap();
        let mut visited = 0;
        for tool in tools.as_array().unwrap() {
            if let Some(schema) = tool.get("outputSchema") {
                assert_schema_property_names_snake_case(schema);
                visited += 1;
            }
        }
        assert!(visited > 0, "no outputSchema visited; the guard is a no-op");

        let signals = RouteSignals {
            push_notifications_degraded: true,
            indexing: IndexingSignal {
                indexing_in_progress: true,
            },
        };
        let degraded = Some(crate::bridge::PositionDegradation::Request);
        let pulled = serde_json::to_value(DiagnosticsResponse {
            result: DiagnosticsReportBody {
                diagnostics: Vec::new(),
                positions_degraded: degraded,
                enrichment: None,
            },
            availability: DiagnosticsAvailability::Published,
            origin: DiagnosticsOrigin::Pull,
            signals,
        })
        .unwrap();
        let cached = serde_json::to_value(CachedDiagnosticsResponse {
            result: DiagnosticsResult {
                diagnostics: Vec::new(),
                positions_degraded: degraded,
            },
            availability: DiagnosticsAvailability::Published,
            signals,
        })
        .unwrap();
        let resource = serde_json::to_value(ResourceDiagnosticsResponse::new(
            DocumentOpenState::Open,
            None,
            DiagnosticsAvailability::Pending,
            signals,
        ))
        .unwrap();
        assert_value_keys_snake_case(&pulled, &[]);
        assert_value_keys_snake_case(&cached, &[]);
        assert_value_keys_snake_case(&resource, &["diagnostics"]);

        for data in [
            RetryableErrorData::WorkspaceIndexing {
                server_id: ServerId::from_static("rust"),
                elapsed_secs: 1,
            },
            RetryableErrorData::ServerInitializing {
                server_id: ServerId::from_static("rust"),
            },
            RetryableErrorData::WorkspaceServersInitializing {},
        ] {
            assert_value_keys_snake_case(&serde_json::to_value(&data).unwrap(), &[]);
        }
    }

    /// M2 regression: `get_diagnostics` must resolve the indexing-signal
    /// route from the *canonicalized* path, not the raw client-supplied one
    /// -- a symlink whose extension differs from its target (here `.txt` ->
    /// `.rs`) must still route to the same server the actual pull request
    /// canonicalizes and routes to internally, or the raw-path lookup would
    /// silently resolve no route at all (`plaintext` has none configured)
    /// and always read `indexing_in_progress: false` regardless of the real
    /// server's state.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_get_diagnostics_resolves_indexing_route_through_symlink() {
        use std::collections::HashMap;
        use std::fs;
        use std::os::unix::fs::symlink;

        use tempfile::TempDir;
        use tokio::io::BufReader;

        use crate::config::{ServerId, ToolRouter};
        use crate::test_lsp::{fake_lsp_client, read_framed_message, write_response};

        let server_id = ServerId::from_static("rust");
        let dir = TempDir::new().unwrap();
        let mut translator = Translator::new()
            .with_router(ToolRouter::catch_all([(
                server_id.clone(),
                LanguageId::from_static("rust"),
            )]))
            .with_extensions(HashMap::from([(
                FileExtension::from_static("rs"),
                LanguageId::from_static("rust"),
            )]));
        translator
            .set_workspace_roots(WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap());
        let translator = Arc::new(translator);
        let (client, mut fake_server) = fake_lsp_client();
        translator.register_client(server_id.clone(), client);

        let notification_cache = Arc::new(Mutex::new(NotificationCache::new()));
        notification_cache.lock().await.observe_indexing_signal(
            &server_id,
            "experimental/serverStatus",
            Some(&serde_json::json!({"quiescent": false})),
        );

        let target = dir.path().join("target.rs");
        fs::write(&target, "fn main() {}").unwrap();
        let link = dir.path().join("link.txt");
        symlink(&target, &link).unwrap();
        let path_str = link.to_string_lossy().to_string();

        let mcp_server = McplsServer::new(
            Arc::clone(&translator),
            Arc::clone(&notification_cache),
            WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap(),
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        );

        let call = {
            let params = Parameters(DiagnosticsParams {
                file_path: PathBuf::from(path_str),
                context: ResultContext::None,
                include_related: false,
            });
            tokio::spawn(async move { mcp_server.get_diagnostics(params).await })
        };

        let mut wire = BufReader::new(&mut fake_server.write_stdout);
        let opened = read_framed_message(&mut wire).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        let diag_request = read_framed_message(&mut wire).await;
        assert_eq!(diag_request["method"], "textDocument/diagnostic");
        write_response(
            &mut fake_server.read_half_stdin,
            &diag_request["id"],
            serde_json::json!({"kind": "full", "items": []}),
        )
        .await;

        let result = call.await.unwrap().unwrap();
        assert!(
            result.0.signals.indexing.indexing_in_progress,
            "route resolution must follow the symlink to its .rs target, not \
             stop at the .txt extension of the raw client path"
        );
    }

    #[tokio::test]
    async fn test_rename_tool_with_params() {
        let (server, _temp_dir, test_file) = create_test_server_with_real_file();
        let params = Parameters(RenameParams {
            full: true,
            target: PositionParams {
                file_path: PathBuf::from(test_file.to_str().unwrap()),
                line: 10,
                character: 5,
            }
            .into(),
            new_name: NewName::new("new_name").unwrap(),
        });

        let result = server.rename_symbol(params).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_completions_tool_with_params() {
        let (server, _temp_dir, test_file) = create_test_server_with_real_file();
        let params = Parameters(CompletionsParams {
            position: PositionParams {
                file_path: PathBuf::from(test_file.to_str().unwrap()),
                line: 10,
                character: 5,
            },
            trigger: None,
            limit: 20,
            include_documentation: false,
            include_completion_refs: false,
        });

        let result = server.get_completions(params).await;
        assert!(result.is_err());
    }

    /// Relative outline paths are rejected at the MCP boundary before routing.
    #[tokio::test]
    async fn test_document_outline_rejects_relative_path_over_the_wire() {
        let workspace = tempfile::TempDir::new().unwrap();
        std::fs::write(workspace.path().join("file.rs"), "fn main() {}\n").unwrap();
        let server = server_over(workspace.path());
        let response = tools_call_over_the_wire(
            server,
            serde_json::json!({
                "name": "get_document_outline",
                "arguments": {"file_path": "file.rs"}
            }),
        )
        .await;
        assert_eq!(response["error"]["code"], -32602, "{response}");
        assert_eq!(
            response["error"]["message"], "file_path must be absolute",
            "{response}"
        );
    }

    #[tokio::test]
    async fn test_document_symbols_tool_with_params() {
        let (server, _temp_dir, test_file) = create_test_server_with_real_file();
        let params = Parameters(DocumentSymbolsParams {
            file_path: PathBuf::from(test_file.to_str().unwrap()),
        });

        let result = server.get_document_symbols(params).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_format_document_tool_with_params() {
        let (server, _temp_dir, test_file) = create_test_server_with_real_file();
        let params = Parameters(FormatDocumentParams {
            full: true,
            file_path: PathBuf::from(test_file.to_str().unwrap()),
            tab_size: crate::bridge::TabSize::default(),
            insert_spaces: true,
        });

        let result = server.format_document(params).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_workspace_symbol_search_tool_with_params() {
        let server = create_test_server();
        let params = WorkspaceSymbolParams {
            include_targets: false,
            query: "User".to_string(),
            kind_filter: None,
            limit: 100,
        };
        let result = server.search_workspace_symbols(params, None).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_code_actions_tool_with_params() {
        let (server, _temp_dir, test_file) = create_test_server_with_real_file();
        let params = Parameters(CodeActionsParams {
            full: true,
            file_path: PathBuf::from(test_file.to_str().unwrap()),
            range: RangeParams {
                start_line: 10,
                start_character: 5,
                end_line: 10,
                end_character: 15,
            },
            kind_filter: None,
        });
        let result = server.get_code_actions(params).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_incoming_calls_tool_with_params() {
        let (server, _temp_dir, test_file) = create_test_server_with_real_file();
        let uri = url::Url::from_file_path(&test_file).unwrap().to_string();
        let item = serde_json::json!({
            "name": "test_function",
            "kind": 12,
            "uri": uri,
            "range": {
                "start": {"line": 1, "character": 1},
                "end": {"line": 1, "character": 10}
            },
            "selectionRange": {
                "start": {"line": 1, "character": 1},
                "end": {"line": 1, "character": 10}
            }
        });
        let params = Parameters(
            CallHierarchyCallsParams::Item {
                item: serde_json::from_value(item).unwrap(),
            }
            .into(),
        );
        let result = server
            .get_incoming_calls_with_origin(params, None, None)
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_outgoing_calls_tool_with_params() {
        let (server, _temp_dir, test_file) = create_test_server_with_real_file();
        let uri = url::Url::from_file_path(&test_file).unwrap().to_string();
        let item = serde_json::json!({
            "name": "test_function",
            "kind": 12,
            "uri": uri,
            "range": {
                "start": {"line": 1, "character": 1},
                "end": {"line": 1, "character": 10}
            },
            "selectionRange": {
                "start": {"line": 1, "character": 1},
                "end": {"line": 1, "character": 10}
            }
        });
        let params = Parameters(
            CallHierarchyCallsParams::Item {
                item: serde_json::from_value(item).unwrap(),
            }
            .into(),
        );
        let result = server
            .get_outgoing_calls_with_origin(params, None, None)
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_cached_diagnostics_tool_with_params() {
        use std::fs;

        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let test_file = temp_dir.path().join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        let server = create_test_server_with_workspace_roots(
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
            WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
        );

        let params = Parameters(CachedDiagnosticsParams {
            file_path: PathBuf::from(test_file.to_str().unwrap()),
        });

        let result = server.get_cached_diagnostics(params).await;
        assert!(result.is_ok());

        let output = result.unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&output.0).unwrap();
        assert!(parsed.get("diagnostics").is_some());
    }

    /// `get_cached_diagnostics` end-to-end: a cache entry stored under the
    /// canonical URI (as `diagnostics_pump` would store it) must be found when
    /// requested via a textually non-canonical path -- proving `cached_diagnostics_uri`
    /// still canonicalizes correctly after the lock-scope split, and that
    /// `diagnostics_from_cache_entry` correctly maps a populated entry through
    /// the actual tool call (not just the unit-level helpers directly).
    #[tokio::test]
    async fn test_cached_diagnostics_tool_finds_entry_via_noncanonical_path() {
        use std::fs;

        use tempfile::TempDir;
        use url::Url;

        let temp_dir = TempDir::new().unwrap();
        let subdir = temp_dir.path().join("sub");
        fs::create_dir(&subdir).unwrap();
        let test_file = subdir.join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        let server = create_test_server_with_workspace_roots(
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
            WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
        );

        let canonical_path = test_file.canonicalize().unwrap();
        let uri: lsp_types::Uri =
            lsp_types::Uri::from(Url::from_file_path(&canonical_path).unwrap().as_str());
        let diagnostic = lsp_types::Diagnostic {
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 0,
                    character: 0,
                },
                end: lsp_types::Position {
                    line: 0,
                    character: 1,
                },
            },
            severity: Some(lsp_types::DiagnosticSeverity::Error),
            code: None,
            code_description: None,
            source: None,
            message: "cached error".to_string().into(),
            related_information: None,
            tags: None,
            data: None,
        };
        {
            let mut cache = server.context.notification_cache.lock().await;
            cache.store_diagnostics(
                &crate::config::ServerId::from_static("rust"),
                &uri,
                Some(1),
                vec![diagnostic],
            );
        }

        // Textually distinct from `test_file`, but canonicalizes to the same path.
        let noncanonical = subdir.join("..").join("sub").join("test.rs");
        let params = Parameters(CachedDiagnosticsParams {
            file_path: PathBuf::from(noncanonical.to_str().unwrap()),
        });

        let result = server.get_cached_diagnostics(params).await;
        assert!(result.is_ok());

        let output = result.unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&output.0).unwrap();
        let diagnostics = parsed.get("diagnostics").unwrap().as_array().unwrap();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].get("message").unwrap(), "cached error");
    }

    /// #695: the cache tool and the resource read one snapshot, so for the same
    /// file they report the same diagnostics, availability and signals, for a
    /// cached file and for one nothing was published for.
    #[tokio::test]
    async fn test_cached_tool_and_resource_share_one_snapshot() {
        use std::fs;

        use tempfile::TempDir;
        use url::Url;

        let temp_dir = TempDir::new().unwrap();
        let cached = temp_dir.path().join("cached.rs");
        let silent = temp_dir.path().join("silent.rs");
        fs::write(&cached, "fn main() {}").unwrap();
        fs::write(&silent, "fn main() {}").unwrap();
        let server = create_test_server_with_workspace_roots(
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
            WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
        );
        let uri: lsp_types::Uri = lsp_types::Uri::from(
            Url::from_file_path(cached.canonicalize().unwrap())
                .unwrap()
                .as_str(),
        );
        server
            .context
            .notification_cache
            .lock()
            .await
            .store_diagnostics(
                &crate::config::ServerId::from_static("rust"),
                &uri,
                Some(1),
                vec![lsp_types::Diagnostic {
                    message: "cached error".to_owned().into(),
                    ..lsp_types::Diagnostic::default()
                }],
            );

        for file in [&cached, &silent] {
            let tool = server
                .get_cached_diagnostics(Parameters(CachedDiagnosticsParams {
                    file_path: file.clone(),
                }))
                .await
                .unwrap();
            let tool = serde_json::to_value(&tool.0).unwrap();
            let resource = server
                .resource_diagnostics_response(&client_path(file))
                .await
                .unwrap();
            let resource = serde_json::to_value(&resource).unwrap();

            assert_eq!(tool["availability"], resource["availability"], "{file:?}");
            assert_eq!(
                tool["diagnostics"].as_array().map(Vec::len),
                resource["diagnostics"].as_array().map(Vec::len),
                "{file:?}"
            );
            assert_eq!(
                tool["push_notifications_degraded"],
                resource["push_notifications_degraded"]
            );
        }
    }

    /// #571 RT-010: a root loaded from a config file stays addressable by its
    /// configured symlinked spelling through the tool handler.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_cached_diagnostics_tool_admits_config_loaded_symlinked_root() {
        use std::fs;

        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let base = dunce::canonicalize(temp_dir.path()).unwrap();
        let real = base.join("real");
        fs::create_dir(&real).unwrap();
        fs::write(real.join("main.rs"), "fn main() {}").unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let config_path = base.join("mcpls.toml");
        fs::write(
            &config_path,
            format!(
                "[workspace]\nroots = [{}]\n",
                crate::test_lsp::toml_path_literal(&link)
            ),
        )
        .unwrap();

        let config = crate::config::ServerConfig::load_from(&config_path).unwrap();
        let server = create_test_server_with_workspace_roots(
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
            WorkspaceRoots::from_configured(&config.workspace.roots).unwrap(),
        );

        let result = server
            .get_cached_diagnostics(Parameters(CachedDiagnosticsParams {
                file_path: link.join("main.rs"),
            }))
            .await;

        assert!(result.is_ok(), "rejected: {:?}", result.err());
    }

    /// #290 gap: a cache-only read must resolve the *owner* server's
    /// negotiated encoding, not silently assume UTF-16. Registers the
    /// publishing server as UTF-8 and stores a diagnostic over a real
    /// multibyte line ("héllo") so a UTF-16 assumption would produce a
    /// visibly different (wrong) column: LSP byte offset 3 is MCP column 3
    /// under the registered server's UTF-8 encoding, but would read as raw
    /// column 4 (unconverted passthrough) under the UTF-16 default tested in
    /// `test_cached_diagnostics_tool_no_owner_falls_back_to_utf16` below.
    #[tokio::test]
    async fn test_cached_diagnostics_tool_uses_registered_owner_encoding() {
        use std::fs;

        use tempfile::TempDir;
        use url::Url;

        let temp_dir = TempDir::new().unwrap();
        let test_file = temp_dir.path().join("test.rs");
        fs::write(&test_file, "héllo").unwrap();

        let server = create_test_server_with_workspace_roots(
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
            WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
        );
        let owner = crate::config::ServerId::from_static("rust");
        server.context.translator.register_server(
            owner.clone(),
            crate::lsp::LspServer::new_for_test_with_encoding(
                lsp_types::ServerCapabilities::default(),
                lsp_types::PositionEncodingKind::UTF8,
            ),
        );

        let canonical_path = test_file.canonicalize().unwrap();
        let uri: lsp_types::Uri =
            lsp_types::Uri::from(Url::from_file_path(&canonical_path).unwrap().as_str());
        let diagnostic = lsp_types::Diagnostic {
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 0,
                    character: 0,
                },
                end: lsp_types::Position {
                    line: 0,
                    character: 3,
                },
            },
            severity: Some(lsp_types::DiagnosticSeverity::Error),
            code: None,
            code_description: None,
            source: None,
            message: "multibyte range".to_string().into(),
            related_information: None,
            tags: None,
            data: None,
        };
        {
            let mut cache = server.context.notification_cache.lock().await;
            cache.store_diagnostics(&owner, &uri, Some(1), vec![diagnostic]);
        }

        let params = Parameters(CachedDiagnosticsParams {
            file_path: PathBuf::from(test_file.to_str().unwrap()),
        });
        let result = server.get_cached_diagnostics(params).await;
        assert!(result.is_ok());

        let output = result.unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&output.0).unwrap();
        let diagnostics = parsed.get("diagnostics").unwrap().as_array().unwrap();
        assert_eq!(
            diagnostics[0]["range"]["end"]["character"], 3,
            "byte offset 3 on \"héllo\" is UTF-16 column 3 when converted against the \
             registered UTF-8 owner"
        );
    }

    /// #599: display prose in a tool result is redacted with the secrets of
    /// the live servers, while an edit's text passes through unmodified.
    #[tokio::test]
    async fn test_structured_result_redacts_prose_with_live_server_secrets() {
        use crate::bridge::{FormatDocumentResult, HoverResult, Position2D, Range, TextEdit};
        use crate::redaction::Redactions;

        let server = create_test_server();
        let (client, _fake, _lanes) = crate::test_lsp::fake_lsp_client_with_redactions(
            Redactions::new([("API_TOKEN".to_owned(), "SuperSecretValue123".to_owned())]),
        );
        server
            .context
            .translator
            .register_client(crate::config::ServerId::from_static("rust"), client);

        let hover = server
            .structured_result(Ok(HoverResult {
                contents: "token SuperSecretValue123".to_owned(),
                range: None,
                positions_degraded: None,
            }))
            .unwrap();
        assert_eq!(hover.0.contents, "token [redacted:API_TOKEN]");

        let edits = server
            .structured_result(Ok(FormatDocumentResult {
                changes: vec![crate::bridge::DocumentChanges {
                    uri: "file:///work.rs".into(),
                    edit_count: 1,
                    preview: crate::bridge::EditPreview {
                        status: crate::bridge::PreviewStatus::Complete,
                        diff: Some("SuperSecretValue123".into()),
                        reason: None,
                        redacted: false,
                    },
                    preview_source: None,
                    supplied_version: None,
                    analysis_freshness: crate::bridge::AnalysisFreshness::Unknown,
                    edits: Some(vec![TextEdit {
                        range: Range {
                            start: Position2D::at(1, 1),
                            end: Position2D::at(1, 2),
                        },
                        new_text: "SuperSecretValue123".to_owned(),
                    }]),
                }],
                positions_degraded: None,
            }))
            .unwrap();
        assert_eq!(
            edits.0.changes[0].edits.as_ref().unwrap()[0].new_text,
            "SuperSecretValue123"
        );
    }

    /// #583: a configured secret echoed in a pushed diagnostic never reaches
    /// the cached-diagnostics tool or the diagnostics resource, while the
    /// URIs stay intact.
    #[tokio::test]
    async fn test_diagnostics_redacted_before_tool_and_resource_reads() {
        use tempfile::TempDir;
        use url::Url;

        use crate::lsp::{LspClient, LspNotification};
        use crate::redaction::Redactions;

        let temp_dir = TempDir::new().unwrap();
        let test_file = temp_dir.path().join("test.rs");
        std::fs::write(&test_file, "fn main() {}").unwrap();
        let server = create_test_server_with_workspace_roots(
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
            WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
        );
        let uri = Url::from_file_path(test_file.canonicalize().unwrap())
            .unwrap()
            .to_string();
        let range = serde_json::json!({
            "start": {"line": 0, "character": 0},
            "end": {"line": 0, "character": 1}
        });
        let mut notification = LspNotification::parse(
            "textDocument/publishDiagnostics",
            Some(serde_json::json!({
                "uri": uri,
                "diagnostics": [
                    {
                        "range": range,
                        "message": "plain SuperSecretValue123",
                        "data": {"hint": ["SuperSecretValue123"]}
                    },
                    {
                        "range": range,
                        "message": {"kind": "plaintext", "value": "markup SuperSecretValue123"},
                        "relatedInformation": [{
                            "location": {"uri": "file:///SuperSecretValue123/a.rs", "range": range},
                            "message": "related SuperSecretValue123"
                        }]
                    }
                ]
            })),
        );
        LspClient::redact_notification(
            &mut notification,
            &Redactions::new([("API_TOKEN".to_owned(), "SuperSecretValue123".to_owned())]),
        );
        let LspNotification::PublishDiagnostics(publish) = notification else {
            panic!("expected publishDiagnostics");
        };
        let (uri, _, diagnostics) = publish.into_parts();
        {
            let mut cache = server.context.notification_cache.lock().await;
            cache.store_diagnostics(
                &crate::config::ServerId::from_static("rust"),
                uri.uri(),
                None,
                diagnostics,
            );
        }

        let tool = server
            .get_cached_diagnostics(Parameters(CachedDiagnosticsParams {
                file_path: test_file.clone(),
            }))
            .await
            .unwrap();
        let tool = serde_json::to_string(&tool.0).unwrap();
        let resource = server
            .resource_diagnostics_response(&client_path(&test_file))
            .await
            .unwrap();
        let resource = serde_json::to_string(&resource).unwrap();

        let kept_uri = "file:///SuperSecretValue123/a.rs";
        assert!(resource.contains(kept_uri), "{resource}");
        for output in [tool, resource.replace(kept_uri, "")] {
            assert!(output.contains("[redacted:API_TOKEN]"), "{output}");
            assert!(!output.contains("SuperSecretValue123"), "{output}");
        }
    }

    /// Companion to the test above: when no server is registered under the
    /// cached entry's owner id (or no owner is tracked at all),
    /// `get_cached_diagnostics` must fall back to UTF-16 -- a raw,
    /// unconverted passthrough -- rather than panicking or guessing.
    #[tokio::test]
    async fn test_cached_diagnostics_tool_no_owner_falls_back_to_utf16() {
        use std::fs;

        use tempfile::TempDir;
        use url::Url;

        let temp_dir = TempDir::new().unwrap();
        let test_file = temp_dir.path().join("test.rs");
        fs::write(&test_file, "héllo").unwrap();

        let server = create_test_server_with_workspace_roots(
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
            WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
        );
        // Deliberately not registered with `translator.register_server`.
        let owner = crate::config::ServerId::from_static("rust");

        let canonical_path = test_file.canonicalize().unwrap();
        let uri: lsp_types::Uri =
            lsp_types::Uri::from(Url::from_file_path(&canonical_path).unwrap().as_str());
        let diagnostic = lsp_types::Diagnostic {
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 0,
                    character: 0,
                },
                end: lsp_types::Position {
                    line: 0,
                    character: 3,
                },
            },
            severity: Some(lsp_types::DiagnosticSeverity::Error),
            code: None,
            code_description: None,
            source: None,
            message: "multibyte range".to_string().into(),
            related_information: None,
            tags: None,
            data: None,
        };
        {
            let mut cache = server.context.notification_cache.lock().await;
            cache.store_diagnostics(&owner, &uri, Some(1), vec![diagnostic]);
        }

        let params = Parameters(CachedDiagnosticsParams {
            file_path: PathBuf::from(test_file.to_str().unwrap()),
        });
        let result = server.get_cached_diagnostics(params).await;
        assert!(result.is_ok());

        let output = result.unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&output.0).unwrap();
        let diagnostics = parsed.get("diagnostics").unwrap().as_array().unwrap();
        assert_eq!(
            diagnostics[0]["range"]["end"]["character"], 4,
            "with no registered owner, must fall back to UTF-16 (raw passthrough: \
             character + 1), not the UTF-8-correct column"
        );
    }

    /// #359: `get_cached_diagnostics` must surface `push_notifications_degraded`
    /// when the cached entry's owning server was marked degraded (respawned
    /// with its push notifications discarded), so a caller can tell the
    /// result may be stale rather than treating it as current.
    #[tokio::test]
    async fn test_cached_diagnostics_tool_flags_push_degraded_owner() {
        use std::collections::HashMap;
        use std::fs;

        use tempfile::TempDir;
        use url::Url;

        use crate::config::{ServerId, ToolRouter};

        // A router + extension map is required: the degraded flag is keyed
        // on `Translator::diagnostics_route_for_path` (the file's
        // *routed* server, resolved from its detected language), not on
        // `NotificationCache::diagnostics_owner` -- see #359's C1 fix. This
        // is a fast unit test of that wiring alone; the slower
        // `..._after_real_respawn` test below covers the full path through
        // an actual crash + respawn.
        let owner = ServerId::from_static("rust");
        let notification_cache = Arc::new(Mutex::new(NotificationCache::new()));
        let translator = Arc::new(
            Translator::new()
                .with_router(ToolRouter::catch_all([(
                    owner.clone(),
                    LanguageId::from_static("rust"),
                )]))
                .with_extensions(HashMap::from([(
                    FileExtension::from_static("rs"),
                    LanguageId::from_static("rust"),
                )])),
        );
        let _fake = register_fake_client(&translator, &owner);
        let temp_dir = TempDir::new().unwrap();
        let test_file = temp_dir.path().join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        let server = McplsServer::new(
            translator,
            Arc::clone(&notification_cache),
            WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        );

        let canonical_path = test_file.canonicalize().unwrap();
        let uri: lsp_types::Uri =
            lsp_types::Uri::from(Url::from_file_path(&canonical_path).unwrap().as_str());
        {
            let mut cache = notification_cache.lock().await;
            cache.store_diagnostics(&owner, &uri, Some(1), vec![]);
            cache.mark_push_degraded(&owner);
        }

        let params = Parameters(CachedDiagnosticsParams {
            file_path: PathBuf::from(test_file.to_str().unwrap()),
        });
        let result = server.get_cached_diagnostics(params).await;
        assert!(result.is_ok());

        let output = result.unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&output.0).unwrap();
        assert_eq!(parsed.get("push_notifications_degraded").unwrap(), true);
    }

    /// #445: `get_cached_diagnostics` must surface the same
    /// `indexing_in_progress` signal `get_diagnostics` does -- a cache-only
    /// read is exactly as vulnerable to reflecting a partial index as the
    /// pull-model one.
    #[tokio::test]
    async fn test_cached_diagnostics_tool_flags_indexing_in_progress() {
        use std::collections::HashMap;
        use std::fs;

        use tempfile::TempDir;

        use crate::config::{ServerId, ToolRouter};

        let owner = ServerId::from_static("rust");
        let notification_cache = Arc::new(Mutex::new(NotificationCache::new()));
        notification_cache.lock().await.observe_indexing_signal(
            &owner,
            "experimental/serverStatus",
            Some(&serde_json::json!({"quiescent": false})),
        );
        let translator = Arc::new(
            Translator::new()
                .with_router(ToolRouter::catch_all([(
                    owner.clone(),
                    LanguageId::from_static("rust"),
                )]))
                .with_extensions(HashMap::from([(
                    FileExtension::from_static("rs"),
                    LanguageId::from_static("rust"),
                )])),
        );
        let _fake = register_fake_client(&translator, &owner);
        let temp_dir = TempDir::new().unwrap();
        let server = McplsServer::new(
            translator,
            Arc::clone(&notification_cache),
            WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        );

        let test_file = temp_dir.path().join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        let params = Parameters(CachedDiagnosticsParams {
            file_path: PathBuf::from(test_file.to_str().unwrap()),
        });
        let result = server.get_cached_diagnostics(params).await;
        assert!(result.is_ok());

        let output = result.unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&output.0).unwrap();
        assert_eq!(parsed.get("indexing_in_progress").unwrap(), true);
    }

    /// M2 counterpart for `get_cached_diagnostics`: route resolution must
    /// follow a symlink to its target's extension (`.txt` -> `.rs`), not
    /// stop at the raw client path's extension, or this would silently
    /// resolve no route (`plaintext` has none configured) and always read
    /// `indexing_in_progress: false` regardless of the real server's state.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_cached_diagnostics_tool_resolves_indexing_route_through_symlink() {
        use std::collections::HashMap;
        use std::fs;
        use std::os::unix::fs::symlink;

        use tempfile::TempDir;

        use crate::config::{ServerId, ToolRouter};

        let owner = ServerId::from_static("rust");
        let notification_cache = Arc::new(Mutex::new(NotificationCache::new()));
        notification_cache.lock().await.observe_indexing_signal(
            &owner,
            "experimental/serverStatus",
            Some(&serde_json::json!({"quiescent": false})),
        );
        let translator = Arc::new(
            Translator::new()
                .with_router(ToolRouter::catch_all([(
                    owner.clone(),
                    LanguageId::from_static("rust"),
                )]))
                .with_extensions(HashMap::from([(
                    FileExtension::from_static("rs"),
                    LanguageId::from_static("rust"),
                )])),
        );
        let _fake = register_fake_client(&translator, &owner);
        let temp_dir = TempDir::new().unwrap();
        let server = McplsServer::new(
            translator,
            Arc::clone(&notification_cache),
            WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        );

        let target = temp_dir.path().join("target.rs");
        fs::write(&target, "fn main() {}").unwrap();
        let link = temp_dir.path().join("link.txt");
        symlink(&target, &link).unwrap();

        let params = Parameters(CachedDiagnosticsParams {
            file_path: PathBuf::from(link.to_str().unwrap()),
        });
        let result = server.get_cached_diagnostics(params).await;
        assert!(result.is_ok());

        let output = result.unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&output.0).unwrap();
        assert_eq!(
            parsed.get("indexing_in_progress").unwrap(),
            true,
            "route resolution must follow the symlink to its .rs target, not \
             stop at the .txt extension of the raw client path"
        );
    }

    /// #359 regression: drives the *actual* `respawn_if_dead` path (not a
    /// hand-ordered `store_diagnostics`-then-`mark_push_degraded` call
    /// sequence, which a real respawn never produces, since
    /// `clear_server_diagnostics` removes `diagnostics_owner` for the
    /// crashed server before `mark_push_degraded` runs) and asserts through
    /// the real `get_cached_diagnostics` MCP handler that
    /// `push_notifications_degraded` comes back `true` afterward -- proving
    /// the flag is actually reachable in production, keyed on the stable
    /// routing identity rather than the cleared per-URI ownership map.
    ///
    /// `#[cfg(unix)]`: the fake LSP server is a hand-written `sh` script, no
    /// equivalent on Windows -- mirrors the gating on the respawn tests in
    /// `bridge::translator::respawn`.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_cached_diagnostics_tool_flags_push_degraded_after_real_respawn() {
        use std::collections::HashMap;
        use std::fs;

        use tempfile::TempDir;

        use crate::config::{LspServerConfig, ServerId, ToolRouter};
        use crate::lsp::{LspServer, ServerInitConfig};
        use crate::test_lsp::with_read_preamble;

        let dir = TempDir::new().unwrap();
        let script_path = dir.path().join("crash_after_init.sh");
        // Answers the `initialize` handshake, then exits ~0.3s later --
        // stands in for "was alive, then crashed" without a real language
        // server binary (same shape as `respawn::tests::respawn_tests`'
        // `write_crash_after_init_script`, duplicated here since that
        // module's test helpers are private to it).
        fs::write(
            &script_path,
            with_read_preamble(
                r#"body='{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}'
printf 'Content-Length: %d\r\n\r\n%s' ${#body} "$body"
sleep 0.3
"#,
            ),
        )
        .unwrap();

        let id = ServerId::from_static("rust");
        let config = ServerInitConfig::new(
            LspServerConfig {
                language_id: LanguageId::from_static("rust"),
                command: ServerCommand::from_static("sh").into(),
                args: crate::config::ServerArgs::try_from(vec![
                    script_path.to_string_lossy().to_string(),
                ])
                .unwrap(),
                env: crate::config::ServerEnv::default(),
                file_patterns: vec![],
                initialization_options: None,
                settings: None,
                timeout_seconds: TimeoutSecs::new(5).unwrap(),
                request_timeout_seconds: TimeoutSecs::new(5).unwrap(),
                heuristics: None,
                name: Some(ServerId::from_static("rust")),
                handles: None,
                indexing: crate::bridge::IndexingPolicy::Auto,
            },
            WorkspaceRoots::default(),
            PositionEncodings::DEFAULT,
            std::sync::Arc::default(),
        );

        let seed = LspServer::spawn(config).await.unwrap().server;

        let notification_cache = Arc::new(Mutex::new(NotificationCache::new()));
        let translator = Arc::new(
            Translator::new()
                .with_router(ToolRouter::catch_all([(
                    id.clone(),
                    LanguageId::from_static("rust"),
                )]))
                .with_notification_cache(Arc::clone(&notification_cache))
                .with_extensions(HashMap::from([(
                    FileExtension::from_static("rs"),
                    LanguageId::from_static("rust"),
                )])),
        );
        translator.register_server_complete(seed);

        let server = McplsServer::new(
            Arc::clone(&translator),
            Arc::clone(&notification_cache),
            WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap(),
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        );

        // Drive real respawn attempts (a no-op while the seed is still
        // alive) until one actually observes the crash and marks the
        // diagnostics-route server degraded -- bounded so a broken script
        // fails the test instead of hanging it.
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(2);
        loop {
            let _ = translator.respawn_if_dead(&id).await;
            if notification_cache.lock().await.is_push_degraded(&id) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "server was never observed dead and respawned within the deadline"
            );
            tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
        }

        let test_file = dir.path().join("main.rs");
        fs::write(&test_file, "fn main() {}").unwrap();
        let params = Parameters(CachedDiagnosticsParams {
            file_path: PathBuf::from(test_file.to_str().unwrap()),
        });
        let result = server.get_cached_diagnostics(params).await;
        assert!(result.is_ok());

        let output = result.unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&output.0).unwrap();
        assert_eq!(
            parsed.get("push_notifications_degraded").unwrap(),
            true,
            "a real respawn must be observable through the actual MCP handler, got: {parsed}"
        );
    }

    /// Companion to the test above: an entry from a server that was never
    /// marked degraded must report `push_notifications_degraded: false`.
    #[tokio::test]
    async fn test_cached_diagnostics_tool_reports_not_degraded_by_default() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let test_file = temp_dir.path().join("test.rs");
        std::fs::write(&test_file, "fn main() {}").unwrap();

        let server = create_test_server_with_workspace_roots(
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
            WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap(),
        );

        let params = Parameters(CachedDiagnosticsParams {
            file_path: PathBuf::from(test_file.to_str().unwrap()),
        });
        let result = server.get_cached_diagnostics(params).await;
        assert!(result.is_ok());

        let output = result.unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&output.0).unwrap();
        assert_eq!(parsed.get("push_notifications_degraded").unwrap(), false);
    }

    #[tokio::test]
    async fn test_cached_diagnostics_tool_nonexistent_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let server = create_test_server_with_workspace_roots(
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
            WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap(),
        );
        let params = Parameters(CachedDiagnosticsParams {
            file_path: PathBuf::from(
                dir.path()
                    .join("nonexistent/file.rs")
                    .to_string_lossy()
                    .to_string(),
            ),
        });

        let result = server.get_cached_diagnostics(params).await;
        let err = result.err().unwrap();
        assert!(
            err.message.contains("file I/O error"),
            "expected a file I/O error for a nonexistent path, got: {}",
            err.message
        );
    }

    /// Server whose only language server failed to start, with a real file
    /// under its workspace root.
    fn server_with_failed_rust_server() -> (tempfile::TempDir, std::path::PathBuf, McplsServer) {
        use crate::config::{ServerId, ToolRouter};
        use crate::error::{ServerSpawnFailure, StartupFailure};

        let dir = tempfile::TempDir::new().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let file = root.join("main.rs");
        std::fs::write(&file, "fn main() {}").unwrap();

        let id = ServerId::from_static("rust");
        let translator = Translator::new()
            .with_router(ToolRouter::catch_all([(
                id.clone(),
                LanguageId::from_static("rust"),
            )]))
            .with_extensions(crate::test_lsp::test_extensions());
        translator.record_startup_failures(&[ServerSpawnFailure {
            server_id: id,
            language_id: LanguageId::from_static("rust"),
            command: ServerCommand::from_static("rust-analyzer"),
            reason: StartupFailure::Spawn(Arc::new(crate::error::Error::ServerNotFound {
                command: crate::config::ServerCommand::from_static("rust-analyzer"),
                io: std::io::Error::from(std::io::ErrorKind::NotFound),
            })),
        }]);
        translator.rebind_router(&std::collections::HashSet::new());
        translator.clear_expected_servers();

        let server = McplsServer::new(
            Arc::new(translator),
            Arc::new(Mutex::new(NotificationCache::new())),
            WorkspaceRoots::from_paths(&[root]).unwrap(),
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        );
        (dir, file, server)
    }

    /// #535: a cached read for a language whose server failed to start
    /// reports the failure instead of an empty diagnostics list.
    #[tokio::test]
    async fn test_cached_diagnostics_tool_reports_failed_server_start() {
        let (_dir, file, server) = server_with_failed_rust_server();

        let result = server
            .get_cached_diagnostics(Parameters(CachedDiagnosticsParams {
                file_path: PathBuf::from(file.to_string_lossy().into_owned()),
            }))
            .await;

        let Err(err) = result else {
            panic!("expected the startup failure to be reported");
        };
        assert!(err.message.contains("failed to start"), "{}", err.message);
    }

    /// #535: the diagnostics resource read reports the same failure.
    #[tokio::test]
    async fn test_diagnostics_resource_reports_failed_server_start() {
        let (_dir, file, server) = server_with_failed_rust_server();

        let result = server
            .resource_diagnostics_response(&client_path(file))
            .await;

        let Err(err) = result else {
            panic!("expected the startup failure to be reported");
        };
        assert!(err.message.contains("failed to start"), "{}", err.message);
    }

    #[tokio::test]
    async fn test_server_logs_tool_with_default_params() {
        let server = create_test_server();
        let params = Parameters(ServerLogsParams {
            limit: 50,
            min_level: None,
        });

        let result = server.get_server_logs(params).await;
        assert!(result.is_ok());

        let output = result.unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&output.0).unwrap();
        assert!(parsed.get("logs").is_some());
    }

    #[tokio::test]
    async fn test_server_logs_tool_with_error_level() {
        let server = create_test_server();
        let params = Parameters(ServerLogsParams {
            limit: 10,
            min_level: Some(LogLevel::Error),
        });

        let result = server.get_server_logs(params).await;
        assert!(result.is_ok());

        let output = result.unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&output.0).unwrap();
        let logs = parsed.get("logs").unwrap().as_array().unwrap();
        assert_eq!(logs.len(), 0);
    }

    #[tokio::test]
    async fn test_server_logs_tool_with_warning_level() {
        let server = create_test_server();
        let params = Parameters(ServerLogsParams {
            limit: 100,
            min_level: Some(LogLevel::Warning),
        });

        let result = server.get_server_logs(params).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_server_logs_tool_with_info_level() {
        let server = create_test_server();
        let params = Parameters(ServerLogsParams {
            limit: 50,
            min_level: Some(LogLevel::Info),
        });

        let result = server.get_server_logs(params).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_server_logs_tool_with_debug_level() {
        let server = create_test_server();
        let params = Parameters(ServerLogsParams {
            limit: 20,
            min_level: Some(LogLevel::Debug),
        });

        let result = server.get_server_logs(params).await;
        assert!(result.is_ok());
    }

    #[test]
    fn test_server_logs_params_reject_levels_outside_the_lowercase_enum() {
        for level in ["verbose", "ERROR", "Error", "invalid_level"] {
            let parsed = serde_json::from_value::<ServerLogsParams>(
                serde_json::json!({"limit": 10, "min_level": level}),
            );
            assert!(parsed.is_err(), "{level} was accepted");
        }
        let parsed: ServerLogsParams =
            serde_json::from_value(serde_json::json!({"min_level": "warning"})).unwrap();
        assert_eq!(parsed.min_level, Some(LogLevel::Warning));
        let parsed: ServerLogsParams =
            serde_json::from_value(serde_json::json!({"min_level": "log"})).unwrap();
        assert_eq!(parsed.min_level, Some(LogLevel::Log));
    }

    #[tokio::test]
    async fn test_server_logs_tool_with_zero_limit() {
        let server = create_test_server();
        let params = Parameters(ServerLogsParams {
            limit: 0,
            min_level: None,
        });

        let result = server.get_server_logs(params).await;
        assert!(result.is_ok());

        let output = result.unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&output.0).unwrap();
        let logs = parsed.get("logs").unwrap().as_array().unwrap();
        assert_eq!(logs.len(), 0);
    }

    #[tokio::test]
    async fn test_server_messages_tool_with_default_params() {
        let server = create_test_server();
        let params = Parameters(ServerMessagesParams { limit: 20 });

        let result = server.get_server_messages(params).await;
        assert!(result.is_ok());

        let output = result.unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&output.0).unwrap();
        assert!(parsed.get("messages").is_some());
    }

    #[tokio::test]
    async fn test_server_messages_tool_with_custom_limit() {
        let server = create_test_server();
        let params = Parameters(ServerMessagesParams { limit: 5 });

        let result = server.get_server_messages(params).await;
        assert!(result.is_ok());

        let output = result.unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&output.0).unwrap();
        let messages = parsed.get("messages").unwrap().as_array().unwrap();
        assert_eq!(messages.len(), 0);
    }

    #[tokio::test]
    async fn test_server_messages_tool_with_zero_limit() {
        let server = create_test_server();
        let params = Parameters(ServerMessagesParams { limit: 0 });

        let result = server.get_server_messages(params).await;
        assert!(result.is_ok());

        let output = result.unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&output.0).unwrap();
        let messages = parsed.get("messages").unwrap().as_array().unwrap();
        assert_eq!(messages.len(), 0);
    }

    #[tokio::test]
    async fn test_server_messages_tool_with_large_limit() {
        let server = create_test_server();
        let params = Parameters(ServerMessagesParams { limit: 1000 });

        let result = server.get_server_messages(params).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_get_signature_help_tool_with_params() {
        let (server, _temp_dir, test_file) = create_test_server_with_real_file();
        let params = Parameters(PositionParams {
            file_path: PathBuf::from(test_file.to_str().unwrap()),
            line: 10,
            character: 5,
        });

        let result = server.get_signature_help(params).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_go_to_implementation_tool_with_params() {
        let (server, _temp_dir, test_file) = create_test_server_with_real_file();
        let params = Parameters(PositionParams {
            file_path: PathBuf::from(test_file.to_str().unwrap()),
            line: 10,
            character: 5,
        });

        let result = server.go_to_implementation(nav(params)).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_go_to_type_definition_tool_with_params() {
        let (server, _temp_dir, test_file) = create_test_server_with_real_file();
        let params = Parameters(PositionParams {
            file_path: PathBuf::from(test_file.to_str().unwrap()),
            line: 10,
            character: 5,
        });

        let result = server.go_to_type_definition(nav(params)).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_get_inlay_hints_tool_with_params() {
        let (server, _temp_dir, test_file) = create_test_server_with_real_file();
        let params = InlayHintsParams {
            include_targets: false,
            file_path: PathBuf::from(test_file.to_str().unwrap()),
            range: RangeParams {
                start_line: 1,
                start_character: 1,
                end_line: 10,
                end_character: 1,
            },
        };

        let result = server.get_inlay_hints_in_workspace(params, None).await;
        assert!(result.is_err());
    }

    // ------------------------------------------------------------------
    // Tool annotation tests
    // ------------------------------------------------------------------

    /// Every registered tool must carry `ToolAnnotations` (plus the current-spec
    /// `Tool.title`) so MCP clients can decide when to skip confirmation dialogs
    /// (read-only tools) or must prompt the user (destructive tools) without
    /// invoking the tool first. Sourced from `build_tool_router(None).list_all()`
    /// (not a hand-written list of tool names). This test alone does not catch a
    /// future *mutating* tool that omits `annotations(...)`: `build_tool_router()`'s
    /// central pass (see its doc comment) blanket-labels any such tool
    /// read-only rather than leaving it `None`, so the hint assertions above
    /// always pass. `test_tool_annotation_classifications_match_intent` below
    /// forces a new mutating tool to write down an explicit classification,
    /// though it does not verify that classification is truthful.
    #[test]
    fn test_all_tools_carry_annotations() {
        let tools = McplsServer::build_tool_router(None).list_all();
        assert!(!tools.is_empty(), "no tools registered");

        for tool in &tools {
            assert!(
                tool.title.is_some(),
                "tool `{}` is missing a top-level title",
                tool.name
            );
            let annotations = tool
                .annotations
                .as_ref()
                .unwrap_or_else(|| panic!("tool `{}` is missing annotations", tool.name));
            assert!(
                annotations.title.is_some(),
                "tool `{}` is missing an annotations title",
                tool.name
            );
            assert!(
                annotations.read_only_hint.is_some(),
                "tool `{}` is missing read_only_hint",
                tool.name
            );
            assert!(
                annotations.destructive_hint.is_some(),
                "tool `{}` is missing destructive_hint",
                tool.name
            );
            assert!(
                annotations.idempotent_hint.is_some(),
                "tool `{}` is missing idempotent_hint",
                tool.name
            );
        }
    }

    /// Value-level regression guard for every tool's `(read_only, destructive,
    /// idempotent)` classification, sourced from the live `tool_router` (not
    /// per-tool `*_tool_attr()` calls) so the expected-tool table itself is
    /// checked against the actual registered count.
    #[test]
    fn test_tool_annotation_classifications_match_intent() {
        let tools = McplsServer::build_tool_router(None).list_all();
        let by_name: std::collections::HashMap<&str, &rmcp::model::ToolAnnotations> = tools
            .iter()
            .map(|tool| {
                (
                    tool.name.as_ref(),
                    tool.annotations
                        .as_ref()
                        .unwrap_or_else(|| panic!("tool `{}` is missing annotations", tool.name)),
                )
            })
            .collect();

        // (tool name, read_only_hint, destructive_hint, idempotent_hint)
        let expected: &[(&str, bool, bool, bool)] = &[
            ("get_symbol_context", true, false, true),
            ("get_hover", true, false, true),
            ("get_definition", true, false, true),
            ("get_references", true, false, true),
            ("get_diagnostics", true, false, true),
            ("diagnostics_delta", true, false, true),
            ("rename_symbol", true, false, true),
            ("preview_file_move", true, false, true),
            ("get_completions", true, false, true),
            ("resolve_completion", true, false, true),
            ("get_document_symbols", true, false, true),
            ("get_document_outline", true, false, true),
            ("format_document", true, false, true),
            ("workspace_symbol_search", true, false, true),
            ("get_workspace_diagnostics", true, false, true),
            ("get_code_actions", true, false, true),
            ("get_incoming_calls", true, false, true),
            ("get_outgoing_calls", true, false, true),
            ("get_call_graph", true, false, true),
            ("prepare_type_hierarchy", true, false, true),
            ("get_supertypes", true, false, true),
            ("get_subtypes", true, false, true),
            ("get_document_highlights", true, false, true),
            ("format_range", true, false, true),
            ("get_selection_ranges", true, false, true),
            ("get_folding_ranges", true, false, true),
            ("get_cached_diagnostics", true, false, true),
            ("get_server_logs", true, false, true),
            ("get_server_messages", true, false, true),
            ("get_signature_help", true, false, true),
            ("go_to_implementation", true, false, true),
            ("go_to_type_definition", true, false, true),
            ("get_inlay_hints", true, false, true),
            ("resolve_inlay_hint", true, false, true),
            ("get_tool_support", true, false, true),
            ("go_to_declaration", true, false, true),
            ("restart_server", false, true, false),
            ("feedback_add", false, false, false),
            ("feedback_list", true, false, true),
            ("feedback_resolve", false, false, false),
            ("feedback_reopen", false, false, false),
        ];

        assert_eq!(
            expected.len(),
            tools.len(),
            "expected-classification table is out of sync with the registered tool count"
        );

        for (name, read_only, destructive, idempotent) in expected {
            let annotations = by_name
                .get(name)
                .unwrap_or_else(|| panic!("tool `{name}` not found in tool_router"));
            assert_eq!(
                annotations.read_only_hint,
                Some(*read_only),
                "tool `{name}` read_only_hint mismatch"
            );
            assert_eq!(
                annotations.destructive_hint,
                Some(*destructive),
                "tool `{name}` destructive_hint mismatch"
            );
            assert_eq!(
                annotations.idempotent_hint,
                Some(*idempotent),
                "tool `{name}` idempotent_hint mismatch"
            );
        }
    }

    // ------------------------------------------------------------------
    // Resource handler tests (logic-level, avoiding rmcp::service::RequestContext
    // which requires a live Peer with private fields)
    // ------------------------------------------------------------------

    /// `list_resources` returns an empty vec for a fresh translator with no open documents.
    #[tokio::test]
    async fn test_list_resources_returns_empty_when_no_open_documents() {
        let server = create_test_server();
        let empty = server.context.translator.open_document_paths().is_empty();
        assert!(empty);
    }

    // ------------------------------------------------------------------
    // `paginate_resource_paths` (pagination logic behind `list_resources`)
    // ------------------------------------------------------------------

    fn paths(n: usize) -> Vec<PathBuf> {
        (0..n)
            .map(|i| PathBuf::from(format!("/f{i:04}.rs")))
            .collect()
    }

    #[test]
    fn test_paginate_first_page_under_page_size_has_no_next_cursor() {
        let p = paths(5);
        let (page, next_cursor) = paginate_resource_paths(&p, None, 100).unwrap();
        assert_eq!(page.len(), 5);
        assert!(next_cursor.is_none());
    }

    #[test]
    fn test_paginate_splits_across_pages_when_over_page_size() {
        let p = paths(250);

        let (page1, cursor1) = paginate_resource_paths(&p, None, 100).unwrap();
        assert_eq!(page1.len(), 100);
        assert_eq!(page1.first(), p.first());
        assert_eq!(cursor1.as_deref(), Some("100"));

        let (page2, cursor2) = paginate_resource_paths(&p, cursor1.as_deref(), 100).unwrap();
        assert_eq!(page2.len(), 100);
        assert_eq!(page2.first(), Some(&p[100]));
        assert_eq!(cursor2.as_deref(), Some("200"));

        let (page3, cursor3) = paginate_resource_paths(&p, cursor2.as_deref(), 100).unwrap();
        assert_eq!(page3.len(), 50);
        assert_eq!(page3.first(), Some(&p[200]));
        assert!(cursor3.is_none());
    }

    #[test]
    fn test_paginate_rejects_malformed_cursor() {
        let p = paths(5);
        let result = paginate_resource_paths(&p, Some("not-a-number"), 100);
        assert!(result.is_err());
    }

    #[test]
    fn test_paginate_out_of_range_cursor_yields_empty_page_not_error() {
        let p = paths(5);
        let (page, next_cursor) = paginate_resource_paths(&p, Some("9999"), 100).unwrap();
        assert_eq!(page.len(), 0);
        assert!(next_cursor.is_none());
    }

    /// Regression for a client-controlled cursor near `usize::MAX`: `start + page_size`
    /// must not panic (debug) or silently wrap to a bogus cursor (release).
    #[test]
    fn test_paginate_cursor_near_usize_max_does_not_overflow() {
        let p = paths(5);
        let cursor = usize::MAX.to_string();
        let (page, next_cursor) = paginate_resource_paths(&p, Some(&cursor), 100).unwrap();
        assert_eq!(page.len(), 0);
        assert!(next_cursor.is_none());
    }

    /// `list_resources` overrides `next_cursor` via struct-update syntax on top of
    /// `ListResourcesResult::with_all_items` (which always sets it to `None`) --
    /// confirm the explicit field wins and survives serialization under its
    /// wire name (`nextCursor`, camelCase per `rmcp`'s `paginated_result!`).
    #[test]
    fn test_list_resources_result_next_cursor_survives_struct_update_override() {
        let result = ListResourcesResult {
            next_cursor: Some("100".to_string()),
            ..ListResourcesResult::with_all_items(Vec::new())
        };
        assert_eq!(result.next_cursor.as_deref(), Some("100"));

        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json.get("nextCursor").unwrap(), "100");
    }

    // ------------------------------------------------------------------
    // `ResourceDiagnosticsResponse` (tracked-vs-untracked shape behind
    // `read_resource`)
    // ------------------------------------------------------------------

    fn sample_diagnostic_info(diagnostics: Vec<lsp_types::Diagnostic>) -> DiagnosticInfo {
        use url::Url;

        let uri: lsp_types::Uri =
            lsp_types::Uri::from(Url::parse("file:///sample.rs").unwrap().as_str());
        DiagnosticInfo {
            evidence: crate::bridge::DiagnosticEvidence::default(),
            uri,
            version: Some(DocumentVersion::FIRST),
            diagnostics,
        }
    }

    #[test]
    fn test_resource_diagnostics_response_untracked_is_not_tracked_and_empty() {
        let response = ResourceDiagnosticsResponse::new(
            DocumentOpenState::NotOpen,
            None,
            DiagnosticsAvailability::Pending,
            RouteSignals::default(),
        );
        assert!(!response.tracked);
        assert!(response.version.is_none());
        assert_eq!(response.diagnostics.len(), 0);

        // #132's contract is the wire shape, not the Rust struct -- assert the JSON directly.
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["tracked"], false);
        assert!(json["version"].is_null());
        assert_eq!(json["diagnostics"], serde_json::json!([]));
    }

    #[test]
    fn test_resource_diagnostics_response_tracked_but_no_cache_entry_is_clean() {
        let response = ResourceDiagnosticsResponse::new(
            DocumentOpenState::Open,
            None,
            DiagnosticsAvailability::Pending,
            RouteSignals::default(),
        );
        assert!(response.tracked);
        assert!(response.version.is_none());
        assert_eq!(response.diagnostics.len(), 0);

        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["tracked"], true);
        assert!(json["version"].is_null());
        assert_eq!(json["diagnostics"], serde_json::json!([]));
    }

    #[test]
    fn test_resource_diagnostics_response_tracked_with_diagnostics() {
        let entry = sample_diagnostic_info(vec![lsp_types::Diagnostic {
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 0,
                    character: 0,
                },
                end: lsp_types::Position {
                    line: 0,
                    character: 1,
                },
            },
            severity: Some(lsp_types::DiagnosticSeverity::Error),
            code: None,
            code_description: None,
            source: None,
            message: "boom".to_string().into(),
            related_information: None,
            tags: None,
            data: None,
        }]);
        let response = ResourceDiagnosticsResponse::new(
            DocumentOpenState::Open,
            Some(&entry),
            DiagnosticsAvailability::Published,
            RouteSignals::default(),
        );
        assert!(response.tracked);
        assert_eq!(response.version, Some(DocumentVersion::new(1)));
        assert_eq!(response.diagnostics.len(), 1);
        assert_eq!(response.diagnostics[0].message, "boom".into());

        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["tracked"], true);
        assert_eq!(json["version"], 1);
        assert_eq!(json["diagnostics"][0]["message"], "boom");
    }

    /// A path `read_resource` never opened reports `open_state() == NotOpen`
    /// -- one of the two inputs `ResourceDiagnosticsResponse::new` ORs together.
    #[tokio::test]
    async fn test_read_resource_untracked_path_is_not_open() {
        let server = create_test_server();
        let tracked = server
            .context
            .translator
            .open_state(std::path::Path::new("/never/opened.rs"));
        assert_eq!(tracked, DocumentOpenState::NotOpen);
    }

    #[test]
    fn test_resource_diagnostics_response_new_neither_open_nor_cached_is_untracked() {
        let response = ResourceDiagnosticsResponse::new(
            DocumentOpenState::NotOpen,
            None,
            DiagnosticsAvailability::Pending,
            RouteSignals::default(),
        );
        assert!(!response.tracked);
        assert_eq!(response.diagnostics.len(), 0);
    }

    #[test]
    fn test_resource_diagnostics_response_new_open_but_uncached_is_tracked() {
        let response = ResourceDiagnosticsResponse::new(
            DocumentOpenState::Open,
            None,
            DiagnosticsAvailability::Pending,
            RouteSignals::default(),
        );
        assert!(response.tracked);
        assert_eq!(response.diagnostics.len(), 0);
    }

    /// Regression: an LSP server can publish diagnostics for a file mcpls never
    /// explicitly opened via `DocumentTracker` (e.g. one rust-analyzer analyzes
    /// transitively). `tracked` must still be `true` here -- deriving it from
    /// `document_open` alone would report `tracked: false` while `diagnostics`
    /// is non-empty, contradicting the documented "untracked implies empty
    /// diagnostics" contract.
    #[test]
    fn test_resource_diagnostics_response_new_cached_but_unopened_is_tracked() {
        let entry = sample_diagnostic_info(vec![lsp_types::Diagnostic {
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 0,
                    character: 0,
                },
                end: lsp_types::Position {
                    line: 0,
                    character: 1,
                },
            },
            severity: Some(lsp_types::DiagnosticSeverity::Warning),
            code: None,
            code_description: None,
            source: None,
            message: "transitively analyzed".to_string().into(),
            related_information: None,
            tags: None,
            data: None,
        }]);

        let response = ResourceDiagnosticsResponse::new(
            DocumentOpenState::NotOpen,
            Some(&entry),
            DiagnosticsAvailability::Published,
            RouteSignals::default(),
        );
        assert!(
            response.tracked,
            "a cached diagnostics entry must make the response tracked, \
             even for a file that was never explicitly opened"
        );
        assert_eq!(response.diagnostics.len(), 1);
    }

    /// #359 S2: `read_resource`'s response carries the same
    /// `push_notifications_degraded` signal as `get_cached_diagnostics`, since
    /// both serve the same cache and go dark the same way after a respawn.
    #[test]
    fn test_resource_diagnostics_response_new_flags_push_degraded() {
        let response = ResourceDiagnosticsResponse::new(
            DocumentOpenState::NotOpen,
            None,
            DiagnosticsAvailability::Pending,
            RouteSignals {
                push_notifications_degraded: true,
                indexing: IndexingSignal::default(),
            },
        );
        assert!(response.signals.push_notifications_degraded);

        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["push_notifications_degraded"], true);
    }

    /// #445 counterpart to the push-degraded test above: `read_resource`'s
    /// response carries the same `indexing_in_progress` signal
    /// `get_diagnostics`/`get_cached_diagnostics` surface.
    #[test]
    fn test_resource_diagnostics_response_new_flags_indexing_in_progress() {
        let response = ResourceDiagnosticsResponse::new(
            DocumentOpenState::NotOpen,
            None,
            DiagnosticsAvailability::Pending,
            RouteSignals {
                push_notifications_degraded: false,
                indexing: IndexingSignal {
                    indexing_in_progress: true,
                },
            },
        );
        assert!(response.signals.indexing.indexing_in_progress);

        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["indexing_in_progress"], true);
    }

    /// `parse_uri` rejects `file://` scheme — ensures `read_resource` would return an error.
    #[test]
    fn test_read_resource_rejects_file_scheme() {
        let result = parse_uri("file:///some/file.rs");
        assert!(result.is_err());
    }

    /// `parse_uri` rejects `https://` scheme.
    #[test]
    fn test_subscribe_rejects_https_scheme() {
        let result = parse_uri("https://evil.com/file.rs");
        assert!(result.is_err());
    }

    /// Regression test for `read_resource`'s canonical-path fix: a path reached
    /// through a symlink must resolve, via `WorkspaceRoots::validate`, to the
    /// same URI as its canonical (symlink-resolved) form -- matching what
    /// `diagnostics_pump` stores from LSP notifications. Building `lsp_uri` from
    /// the raw (symlinked) path (the pre-fix behavior) would produce a
    /// mismatched cache key and always miss.
    ///
    /// Uses a real symlink rather than `..` segments: `path_to_uri` re-parses
    /// the URI string through `url::Url::parse` (for RFC 3986 char encoding),
    /// which normalizes away `..` segments regardless of platform -- so a path
    /// differing only by `..` produces the same URI as its canonical form with
    /// or without the fix. Only an actual symlink resolution (which happens in
    /// `canonicalize()`, not in URI string normalization) creates a real
    /// raw-vs-canonical difference. Unix-only: creating symlinks on Windows CI
    /// runners typically requires elevated privileges / Developer Mode.
    #[test]
    #[cfg(unix)]
    fn test_read_resource_canonical_path_matches_pump_cache_key() {
        use std::fs;
        use std::os::unix::fs::symlink;

        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        // Canonicalize the base up front so any symlink-iness already present
        // in the OS temp directory itself (e.g. macOS's `/tmp` -> `/private/tmp`)
        // doesn't leak into the comparison -- the only symlink under test is
        // `link_dir`.
        let base = temp_dir.path().canonicalize().unwrap();
        let real_dir = base.join("real");
        fs::create_dir(&real_dir).unwrap();
        let test_file = real_dir.join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        let link_dir = base.join("link");
        symlink(&real_dir, &link_dir).unwrap();
        let noncanonical = link_dir.join("test.rs");
        assert_ne!(noncanonical, test_file);

        let validated = WorkspaceRoots::from_paths(&[base])
            .unwrap()
            .validate_blocking(&client_path(&noncanonical))
            .map(crate::bridge::WorkspacePath::into_path_buf)
            .unwrap();
        assert_eq!(validated, test_file.canonicalize().unwrap());

        let uri_from_raw_path = crate::bridge::path_to_uri(&noncanonical).unwrap();
        let uri_from_validated_path = crate::bridge::path_to_uri(&validated).unwrap();
        assert_ne!(
            uri_from_raw_path, uri_from_validated_path,
            "raw and canonical paths must differ here, otherwise this test can't \
             detect a regression back to keying off the raw path"
        );
    }

    /// `validate_path` rejects a non-existent path (canonicalize fails).
    #[tokio::test]
    async fn test_validate_path_rejects_nonexistent_path() {
        use crate::error::Error;

        let dir = tempfile::TempDir::new().unwrap();
        let mut translator = Translator::new();
        translator
            .set_workspace_roots(WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap());
        let result = translator
            .validate_path(&client_path(dir.path().join("this/path/does/not/exist.rs")))
            .await;
        assert_matches!(result, Err(Error::FileIo { .. }));
    }

    /// #479 regression: `read_resource`/`subscribe` must still return
    /// `INVALID_PARAMS` (`-32602`), not `INTERNAL_ERROR` (`-32603`), for a
    /// client-supplied path that doesn't exist. Exercised at the same
    /// logic level as the rest of this test group (constructing a live
    /// `rmcp::service::RequestContext` isn't possible in a unit test, see
    /// the note above "Resource handler tests"): `WorkspaceRoots::validate`
    /// is the exact call both handlers make, and `map_bridge_error` is the
    /// exact function both now pipe its `Err` through.
    #[test]
    fn test_read_resource_nonexistent_path_maps_to_invalid_params() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let roots = WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap();
        let missing = temp_dir.path().join("does-not-exist.rs");

        let result = roots
            .validate_blocking(&client_path(missing))
            .map(crate::bridge::WorkspacePath::into_path_buf);
        assert_matches!(result, Err(crate::error::Error::FileIo { .. }));

        let mcp_err = map_bridge_error(result.unwrap_err());
        assert_eq!(mcp_err.code, ErrorCode::INVALID_PARAMS);
    }

    /// #575: a path that runs through a regular file (`<file>/x`) is a
    /// malformed caller path, so it is `INVALID_PARAMS`, not an internal error.
    #[test]
    fn test_path_through_a_regular_file_maps_to_invalid_params() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let file = temp_dir.path().join("main.rs");
        std::fs::write(&file, "fn main() {}").unwrap();
        let roots = WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap();

        let err = roots
            .validate_blocking(&client_path(file.join("x")))
            .map(crate::bridge::WorkspacePath::into_path_buf)
            .unwrap_err();

        assert_matches!(
            err,
            crate::error::Error::MalformedPath { .. } | crate::error::Error::FileIo { .. },
            "{err:?}"
        );
        assert_eq!(map_bridge_error(err).code, ErrorCode::INVALID_PARAMS);
    }

    /// [`tools_call_over_the_wire`] for `get_hover` with `arguments`.
    async fn hover_over_the_wire(
        server: McplsServer,
        arguments: serde_json::Value,
    ) -> serde_json::Value {
        let params = serde_json::json!({"name": "get_hover", "arguments": arguments});
        tools_call_over_the_wire(server, params).await
    }

    /// Serves `server` over an in-memory duplex pipe, performs the MCP
    /// handshake as a raw JSON-RPC client and returns the response to one
    /// `tools/call` with `params`, so parameter parsing and error mapping run
    /// exactly as in production.
    async fn tools_call_over_the_wire(
        server: McplsServer,
        params: serde_json::Value,
    ) -> serde_json::Value {
        request_over_the_wire(server, "tools/call", params).await.0
    }

    #[tokio::test]
    async fn outline_continuation_on_single_workspace_connection() {
        use serde_json::json;

        use crate::test_lsp::{read_framed_message, write_response};

        let mut fixture = support_fixture(
            vec![(
                "rust",
                "rust",
                lsp_types::ServerCapabilities {
                    document_symbol_provider: Some(lsp_types::DocumentSymbolProvider::Bool(true)),
                    ..Default::default()
                },
            )],
            McpConfig::default(),
        );
        let mut fake = fixture.fake_servers.pop().unwrap();
        let responder = tokio::spawn(async move {
            let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
            let range = json!({"start":{"line":0,"character":0},"end":{"line":0,"character":1}});
            let symbols = json!([
                {"name":"alpha", "kind":12, "range":range, "selectionRange":range},
                {"name":"beta", "kind":12, "range":range, "selectionRange":range}
            ]);
            loop {
                let request = read_framed_message(&mut wire).await;
                if request["method"] == "textDocument/documentSymbol" {
                    write_response(&mut fake.read_half_stdin, &request["id"], symbols.clone())
                        .await;
                }
            }
        });
        let outline = |arguments| {
            tools_call_over_the_wire(
                fixture.server.for_new_session(),
                json!({"name":"get_document_outline", "arguments":arguments}),
            )
        };
        let first = outline(json!({"file_path":fixture.file,"limit":1})).await;
        let page = &first["result"]["structuredContent"];
        assert_eq!(page["symbols"][0]["name_path"], json!(["alpha"]));
        assert!(page["source_revision"].is_string());
        assert!(page.get("runtime_generation").is_none());
        let args = json!({"file_path":fixture.file,"limit":1,"offset":page["next_offset"],"source_revision":page["source_revision"]});
        let second = outline(args.clone()).await;
        assert_eq!(
            second["result"]["structuredContent"]["symbols"][0]["name_path"],
            json!(["beta"])
        );

        std::fs::write(&fixture.file, "fn main() { init(); }").unwrap();
        let stale = outline(args).await;
        assert_eq!(stale["error"]["code"], -32602);
        assert_eq!(stale["error"]["data"]["code"], "stale_continuation");
        assert!(
            stale["error"]["message"]
                .as_str()
                .unwrap()
                .contains("offset zero")
        );
        responder.abort();
    }

    #[tokio::test]
    async fn outline_dotted_name_guidance_over_mcp() {
        use serde_json::json;

        use crate::test_lsp::{read_framed_message, write_response};

        let mut fixture = support_fixture(
            vec![(
                "rust",
                "rust",
                capabilities_advertising(Capability::DocumentSymbols),
            )],
            McpConfig {
                tool_prefix: Some("nav".parse().unwrap()),
                ..McpConfig::default()
            },
        );
        let mut fake = fixture.fake_servers.pop().unwrap();
        let responder = tokio::spawn(async move {
            let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
            let range = json!({"start":{"line":0,"character":0},"end":{"line":0,"character":1}});
            let symbols = json!([
                {"name":"Parser", "kind":5, "range":range, "selectionRange":range, "children":[
                    {"name":"parse", "kind":6, "range":range, "selectionRange":range}
                ]},
                {"name":"literal.name", "kind":12, "range":range, "selectionRange":range}
            ]);
            loop {
                let request = read_framed_message(&mut wire).await;
                if request["method"] == "textDocument/documentSymbol" {
                    write_response(&mut fake.read_half_stdin, &request["id"], symbols.clone())
                        .await;
                }
            }
        });
        let outline = |query: &str| {
            tools_call_over_the_wire(
                fixture.server.for_new_session(),
                json!({"name":"nav_get_document_outline", "arguments":{
                    "file_path":fixture.file, "query":query
                }}),
            )
        };
        let response = outline("Parser.parse").await;
        let page = &response["result"]["structuredContent"];
        assert_eq!(page["symbols"], json!([]));
        let hint = page["next_action"].as_str().unwrap();
        assert!(hint.contains(r#"query: "parse""#));
        assert!(hint.contains("name_path"));
        assert!(hint.contains("nav_get_symbol_context"));
        assert!(hint.contains(r#"symbol_name: "Parser.parse""#));

        for (owner_bytes, named_call) in [(250, true), (251, false)] {
            let query = format!("{}.parse", "P".repeat(owner_bytes));
            let response = outline(&query).await;
            let page = &response["result"]["structuredContent"];
            assert_eq!(page["symbols"], json!([]));
            let hint = page["next_action"].as_str().unwrap();
            assert!(hint.contains(r#"query: "parse""#));
            assert_eq!(hint.contains("nav_get_symbol_context"), named_call);
        }

        for (query, names) in [
            ("parse", json!([["Parser", "parse"]])),
            ("literal.name", json!([["literal.name"]])),
            ("absent", json!([])),
            ("Parser..parse", json!([])),
        ] {
            let response = outline(query).await;
            let page = &response["result"]["structuredContent"];
            let paths: Vec<_> = page["symbols"]
                .as_array()
                .unwrap()
                .iter()
                .map(|symbol| &symbol["name_path"])
                .collect();
            assert_eq!(json!(paths), names);
            assert!(page.get("next_action").is_none(), "{page}");
        }
        responder.abort();
    }

    /// As [`tools_call_over_the_wire`] for any `method`; also returns the
    /// byte length of the response line.
    async fn request_over_the_wire(
        server: McplsServer,
        method: &str,
        params: serde_json::Value,
    ) -> (serde_json::Value, usize) {
        use rmcp::ServiceExt as _;
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let serving = tokio::spawn(async move {
            if let Ok(running) = server.serve(tokio::io::split(server_io)).await {
                running.waiting().await.ok();
            }
        });
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut lines = BufReader::new(client_read).lines();
        let send = |message: serde_json::Value| {
            let mut line = message.to_string();
            line.push('\n');
            line
        };

        let initialize = send(serde_json::json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"},
            },
        }));
        client_write.write_all(initialize.as_bytes()).await.unwrap();
        lines.next_line().await.unwrap().unwrap();
        let initialized =
            send(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        client_write
            .write_all(initialized.as_bytes())
            .await
            .unwrap();
        let call = send(serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": method,
            "params": params,
        }));
        client_write.write_all(call.as_bytes()).await.unwrap();

        let response = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let line = lines.next_line().await.unwrap().unwrap();
                let message: serde_json::Value = serde_json::from_str(&line).unwrap();
                if message["id"] == 1 {
                    break (message, line.len());
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no response to {method}"));
        serving.abort();
        response
    }

    /// Peer filtering keeps the root, preserves call sites, and charges duplicate rejections.
    #[tokio::test]
    async fn test_call_path_filter_over_mcp() {
        for tool in ["get_incoming_calls", "get_outgoing_calls", "get_call_graph"] {
            let fixture = hierarchy_wire_fixture();
            let root = hierarchy_lsp_item(&fixture.file);
            let mut excluded = root.clone();
            excluded["uri"] = serde_json::json!("file:///excluded/dependency.rs");
            let field = if tool == "get_incoming_calls" {
                "from"
            } else {
                "to"
            };
            let ranges = serde_json::json!([{"start":{"line":0,"character":3},"end":{"line":0,"character":4}}]);
            let calls = serde_json::json!([
                {field:excluded,"fromRanges":ranges},
                {field:root,"fromRanges":ranges},
                {field:excluded,"fromRanges":ranges}
            ]);
            let (result, requests) = hierarchy_wire_call(
                fixture,
                tool,
                |file| {
                    let mut args = serde_json::json!({"file_path":file,"line":1,"character":4,
                    "call_path_filter":{"include":[file]}});
                    if tool == "get_call_graph" {
                        args["direction"] = serde_json::json!("outgoing");
                    }
                    args
                },
                serde_json::json!([root]),
                calls,
                false,
            )
            .await;
            assert_eq!(result["status"], "ok", "{result}");
            assert_ne!(result["truncated"], true);
            if tool == "get_call_graph" {
                assert_eq!(result["nodes"].as_array().unwrap().len(), 1);
                assert_eq!(result["edges"].as_array().unwrap().len(), 1);
                assert_eq!(result["usage"]["filtered_relationships"], 2);
                assert_eq!(result["usage"]["omitted_relationships"], 0);
                assert_eq!(
                    requests
                        .iter()
                        .filter(|r| r["method"] == "callHierarchy/outgoingCalls")
                        .count(),
                    1
                );
            } else {
                assert_eq!(result["calls"].as_array().unwrap().len(), 1);
                assert_eq!(result["filtered_calls"], 2);
                assert_eq!(
                    result["calls"][0]["from_ranges"][0]["start"]["character"],
                    4
                );
                assert_eq!(result["calls"][0][field]["data"], root["data"]);
            }
        }
    }

    /// Inactive filters preserve results, while component prefixes and exclusions select peers.
    #[tokio::test]
    async fn test_call_path_filter_membership_over_mcp() {
        for case in 0..8 {
            let fixture = hierarchy_wire_fixture();
            let root = hierarchy_lsp_item(&fixture.file);
            let calls = serde_json::json!([{"to":root,"fromRanges":[]}]);
            let (result, _) = hierarchy_wire_call(
                fixture,
                "get_outgoing_calls",
                |file| {
                    let mut args = serde_json::json!({"file_path":file,"line":1,"character":4});
                    let prefix = file.parent().unwrap().to_string_lossy();
                    let filter = match case {
                        0 => return args,
                        1 => serde_json::Value::Null,
                        2 => serde_json::json!({}),
                        3 => serde_json::json!({"include":[format!("{prefix}//./")]}),
                        4 => serde_json::json!({"include":["/nonexistent",file]}),
                        5 => serde_json::json!({"include":[file],"exclude":[file]}),
                        6 => serde_json::json!({"include":[format!("{prefix}-extra")]}),
                        _ => serde_json::json!({"exclude":["/nonexistent"]}),
                    };
                    args["call_path_filter"] = filter;
                    args
                },
                serde_json::json!([root]),
                calls,
                false,
            )
            .await;
            let rejected = matches!(case, 5 | 6);
            assert_eq!(
                result["calls"].as_array().unwrap().len(),
                usize::from(!rejected)
            );
            if case < 3 {
                assert!(result.get("filtered_calls").is_none());
            } else {
                assert_eq!(result["filtered_calls"], usize::from(rejected));
            }
            assert_ne!(result["truncated"], true);
        }
    }

    /// Parent segments must not disappear during file-URI parsing.
    #[tokio::test]
    async fn test_call_path_filter_peer_parent_over_mcp() {
        for middle in ["ghost/../", "ghost/%2e%2E/", "ghost\\..\\"] {
            let fixture = hierarchy_wire_fixture();
            let root = hierarchy_lsp_item(&fixture.file);
            let (prefix, name) = root["uri"].as_str().unwrap().rsplit_once('/').unwrap();
            let mut peer = root.clone();
            peer["uri"] = serde_json::json!(format!("{prefix}/{middle}{name}"));
            let calls = serde_json::json!([{"to":peer,"fromRanges":[]}]);
            let (result, _) = hierarchy_wire_call(
                fixture,
                "get_outgoing_calls",
                |file| {
                    serde_json::json!({"file_path":file,"line":1,"character":4,
                    "call_path_filter":{"include":[file]}})
                },
                serde_json::json!([root]),
                calls,
                false,
            )
            .await;
            assert_eq!(
                result["calls"].as_array().unwrap().len(),
                0,
                "{middle}: {result}"
            );
            assert_eq!(result["filtered_calls"], 1);
        }
    }

    /// Query and fragment text are not native path components.
    #[tokio::test]
    async fn test_call_path_filter_uri_query_over_mcp() {
        let fixture = hierarchy_wire_fixture();
        let root = hierarchy_lsp_item(&fixture.file);
        let mut peer = root.clone();
        peer["uri"] = serde_json::json!(format!("{}?../query#..", root["uri"].as_str().unwrap()));
        let calls = serde_json::json!([{"to":peer,"fromRanges":[]}]);
        let (result, _) = hierarchy_wire_call(
            fixture,
            "get_outgoing_calls",
            |file| {
                serde_json::json!({"file_path":file,"line":1,"character":4,
                "call_path_filter":{"include":[file]}})
            },
            serde_json::json!([root]),
            calls,
            false,
        )
        .await;
        assert_eq!(result["calls"].as_array().unwrap().len(), 1, "{result}");
        assert_eq!(result["calls"][0]["to"]["uri"], peer["uri"]);
        assert_eq!(result["filtered_calls"], 0);
    }

    /// A filter must be an object; Serde positional struct arrays are not valid inputs.
    #[tokio::test]
    async fn test_call_path_filter_rejects_sequences_over_mcp() {
        for name in [
            "get_incoming_calls",
            "get_outgoing_calls",
            "get_call_graph",
            "get_symbol_context",
        ] {
            for filter in [serde_json::json!([]), serde_json::json!([[], []])] {
                let fixture = hierarchy_wire_fixture();
                let mut arguments = serde_json::json!({"file_path":fixture.file,"line":1,"character":4,
                    "call_path_filter":filter});
                if name == "get_call_graph" {
                    arguments["direction"] = serde_json::json!("outgoing");
                }
                let response = tools_call_over_the_wire(
                    fixture.server.for_new_session(),
                    serde_json::json!({"name":name,"arguments":arguments}),
                )
                .await;
                assert_eq!(response["result"]["isError"], true, "{name}: {response}");
                assert!(
                    response["result"]["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .starts_with("failed to deserialize parameters:"),
                    "{name}: {response}"
                );
            }
        }
    }

    /// Invalid filters fail input validation, including on context without outgoing calls.
    #[tokio::test]
    async fn test_call_path_filter_validation_over_mcp() {
        for tool in [
            "get_incoming_calls",
            "get_outgoing_calls",
            "get_call_graph",
            "get_symbol_context",
            "get_supertypes",
            "get_subtypes",
        ] {
            for filter in [
                serde_json::json!({"include":["relative"]}),
                serde_json::json!({"include":["/".repeat(4097)]}),
                serde_json::json!({"include":["/a\u{0}b"]}),
                serde_json::json!({"exclude":null}),
                serde_json::json!({"include":["/a/../b"]}),
                serde_json::json!({"unknown":[]}),
                serde_json::json!({"include":vec!["/a";33]}),
            ] {
                let mut arguments = serde_json::json!({"file_path":"/absent.rs","line":1,"character":1,
                    "call_path_filter":filter});
                if tool == "get_call_graph" {
                    arguments["direction"] = serde_json::json!("outgoing");
                }
                let result = tools_call_over_the_wire(
                    create_test_server(),
                    serde_json::json!({"name":tool,"arguments":arguments}),
                )
                .await;
                assert_eq!(result["result"]["isError"], true, "{tool}: {result}");
                assert!(
                    result["result"]["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .starts_with("failed to deserialize parameters:")
                );
            }
        }
    }

    #[tokio::test]
    async fn test_type_hierarchy_rejects_call_path_filter_over_mcp() {
        for name in ["get_supertypes", "get_subtypes"] {
            let response = tools_call_over_the_wire(create_test_server(), serde_json::json!({
                "name":name,"arguments":{"file_path":"/absent.rs","line":1,"character":1,"call_path_filter":{}}
            })).await;
            assert_eq!(response["result"]["isError"], true, "{response}");
            assert!(
                response["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .starts_with("failed to deserialize parameters:")
            );
        }
    }

    /// Direct queries must distinguish no callable from a callable with no calls,
    /// and must not traverse ambiguous or degraded preparation.
    #[tokio::test]
    async fn test_direct_calls_classify_preparation_over_mcp() {
        // The existing public preparation limit is 10,000 items.
        const MAX_NORMALIZED_LOCATIONS: usize = 10_000;

        for tool in ["get_incoming_calls", "get_outgoing_calls"] {
            for (count, degraded, expected) in [
                (0, false, "no_item"),
                (1, false, "ok"),
                (2, false, "selection_required"),
                (MAX_NORMALIZED_LOCATIONS + 1, false, "selection_required"),
                (0, true, "preparation_incomplete"),
                (1, true, "preparation_incomplete"),
                (2, true, "preparation_incomplete"),
            ] {
                let fixture = hierarchy_wire_fixture();
                let item = hierarchy_lsp_item(&fixture.file);
                let items = serde_json::Value::Array(vec![item; count]);
                let (result, requests) = hierarchy_wire_call(
                    fixture,
                    tool,
                    |file| {
                        serde_json::json!({
                            "file_path": file, "line": 1,
                            "character": if degraded { 15 } else { 4 },
                        })
                    },
                    items,
                    serde_json::json!([]),
                    degraded,
                )
                .await;
                assert_eq!(result["status"], expected, "{tool}: {result}");
                assert_eq!(result["indexing_in_progress"], false);
                let walks = requests
                    .iter()
                    .filter(|request| {
                        request["method"]
                            .as_str()
                            .is_some_and(|method| method.starts_with("callHierarchy/"))
                    })
                    .count();
                if expected == "ok" {
                    assert_eq!(result["calls"], serde_json::json!([]));
                    assert_eq!(walks, 1);
                } else {
                    assert!(result.get("calls").is_none());
                    assert_eq!(
                        result["items"].as_array().unwrap().len(),
                        count.min(MAX_NORMALIZED_LOCATIONS)
                    );
                    assert_eq!(walks, 0, "unsafe preparation must not traverse");
                }
                assert_eq!(
                    result.get("truncated").is_some(),
                    count > MAX_NORMALIZED_LOCATIONS
                );
                if degraded {
                    assert_eq!(result["positions_degraded"], "request");
                }
            }
        }
    }

    /// Direct queries must distinguish no callable from a callable with no calls,
    /// and must not traverse ambiguous or degraded preparation.
    #[tokio::test]
    async fn test_direct_types_classify_preparation_over_mcp() {
        // The existing public preparation limit is 10,000 items.
        const MAX_NORMALIZED_LOCATIONS: usize = 10_000;

        for tool in ["get_supertypes", "get_subtypes"] {
            for (count, degraded, expected) in [
                (0, false, "no_item"),
                (1, false, "ok"),
                (2, false, "selection_required"),
                (MAX_NORMALIZED_LOCATIONS + 1, false, "selection_required"),
                (0, true, "preparation_incomplete"),
                (1, true, "preparation_incomplete"),
                (2, true, "preparation_incomplete"),
                (MAX_NORMALIZED_LOCATIONS + 1, true, "preparation_incomplete"),
            ] {
                let fixture = hierarchy_wire_fixture();
                let item = hierarchy_lsp_item(&fixture.file);
                let items = serde_json::Value::Array(vec![item; count]);
                let (result, requests) = hierarchy_wire_call(
                    fixture,
                    tool,
                    |file| {
                        serde_json::json!({
                            "file_path": file, "line": 1,
                            "character": if degraded { 15 } else { 4 },
                        })
                    },
                    items,
                    serde_json::json!([]),
                    degraded,
                )
                .await;
                assert_eq!(result["status"], expected, "{tool}: {result}");
                assert_eq!(result["indexing_in_progress"], false);
                let walks = requests
                    .iter()
                    .filter(|request| {
                        request["method"]
                            .as_str()
                            .is_some_and(|method| method.starts_with("typeHierarchy/"))
                    })
                    .count();
                if expected == "ok" {
                    assert_eq!(result["items"], serde_json::json!([]));
                    assert_eq!(walks, 1);
                } else {
                    assert_eq!(
                        result["items"].as_array().unwrap().len(),
                        count.min(MAX_NORMALIZED_LOCATIONS)
                    );
                    assert_eq!(walks, 0, "unsafe preparation must not traverse");
                }
                assert_eq!(result["truncated"], count > MAX_NORMALIZED_LOCATIONS);
                if degraded {
                    assert_eq!(result["positions_degraded"], "request");
                }
            }
        }
    }

    /// Graph traversal retains directed call sites, deduplicates recursion,
    /// and rejects expansion when the root itself fills the node budget.
    #[tokio::test]
    async fn test_call_graph_over_mcp() {
        for direction in ["incoming", "outgoing"] {
            for maximum in [1, 30] {
                let fixture = hierarchy_wire_fixture();
                let item = hierarchy_lsp_item(&fixture.file);
                let field = if direction == "incoming" {
                    "from"
                } else {
                    "to"
                };
                let calls = serde_json::json!([{field:item,"fromRanges":[{"start":{"line":0,"character":3},"end":{"line":0,"character":4}}]}]);
                let (result,requests)=hierarchy_wire_call(fixture,"get_call_graph",|file|serde_json::json!({"file_path":file,"line":1,"character":4,"direction":direction,"max_nodes":maximum}),serde_json::json!([item]),calls,false).await;
                assert_eq!(result["status"], "ok", "{result}");
                assert_eq!(result["nodes"].as_array().unwrap().len(), 1);
                assert_eq!(result["usage"]["output_bytes"], result.to_string().len());
                let walks = requests
                    .iter()
                    .filter(|r| {
                        r["method"]
                            .as_str()
                            .is_some_and(|m| m.starts_with("callHierarchy/"))
                    })
                    .count();
                if maximum == 1 {
                    assert_eq!(walks, 0);
                    assert_eq!(result["edges"], serde_json::json!([]));
                    assert_eq!(result["nodes"][0]["expansion_status"], "unexpanded_budget");
                } else {
                    assert_eq!(walks, 1);
                    assert_eq!(result["edges"][0]["caller"], "n0");
                    assert_eq!(result["edges"][0]["callee"], "n0");
                    assert_eq!(result["nodes"][0]["expansion_status"], "expanded");
                    assert_eq!(result["usage"]["ranges_examined"], 1);
                }
            }
        }
    }

    /// A mixed preparation list uses one raw coordinate convention and does
    /// not turn an excluded candidate into an authenticated continuation.
    #[tokio::test]
    async fn test_call_graph_raw_preparation_over_mcp() {
        let fixture = hierarchy_wire_fixture();
        let item = hierarchy_lsp_item(&fixture.file);
        let mut excluded = item.clone();
        excluded["uri"] = serde_json::json!("untitled:excluded");
        let (result,requests)=hierarchy_wire_call(fixture,"get_call_graph",|file|serde_json::json!({"file_path":file,"line":1,"character":4,"direction":"outgoing"}),serde_json::json!([item,excluded]),serde_json::json!([]),false).await;
        assert_eq!(result["status"], "preparation_incomplete");
        assert_eq!(result["positions_encoding"], "utf-16");
        assert_eq!(result["positions_base"], 0);
        assert_eq!(result["nodes"], serde_json::json!([]));
        assert_eq!(result["edges"], serde_json::json!([]));
        let items = result["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        for candidate in items {
            assert_eq!(candidate["range"], item["range"]);
            assert_eq!(candidate["selectionRange"], item["selectionRange"]);
            assert_eq!(candidate["data"], item["data"]);
            assert!(candidate.get("dispatcher_context").is_none());
        }
        assert!(requests.iter().all(|r| {
            !r["method"]
                .as_str()
                .is_some_and(|m| m.starts_with("callHierarchy/"))
        }));
        assert!(
            requests
                .iter()
                .all(|r| r["params"]["textDocument"]["uri"] != "untitled:excluded")
        );
    }

    /// Script the real LSP boundary for call-graph response regressions.
    async fn call_graph_wire_responses(
        direction: &str,
        utf8: bool,
        scenario: impl FnOnce(
            &Path,
        ) -> (
            serde_json::Value,
            std::collections::HashMap<String, serde_json::Value>,
        ),
    ) -> serde_json::Value {
        use crate::test_lsp::{fake_lsp_client, read_framed_message, write_response};
        let mut fixture = hierarchy_wire_fixture();
        std::fs::write(
            &fixture.file,
            if utf8 { "🦀abcdef\n" } else { "fn f() {}\n" },
        )
        .unwrap();
        let (prepared, responses) = scenario(&fixture.file);
        let (client, mut fake) = fake_lsp_client();
        let id = crate::config::ServerId::from_static("rust");
        fixture
            .server
            .context
            .translator
            .register_client(id.clone(), client.clone());
        fixture.server.context.translator.register_server(
            id,
            crate::lsp::LspServer::new_for_test_with_client(
                lsp_types::ServerCapabilities {
                    call_hierarchy_provider: Some(lsp_types::CallHierarchyProvider::Bool(true)),
                    ..Default::default()
                },
                if utf8 {
                    lsp_types::PositionEncodingKind::UTF8
                } else {
                    lsp_types::PositionEncodingKind::UTF16
                },
                client,
            ),
        );
        fixture.fake_servers.clear();
        let responder = tokio::spawn(async move {
            let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
            loop {
                let request = read_framed_message(&mut wire).await;
                if request.get("id").is_none() {
                    continue;
                }
                let response = match request["method"].as_str().unwrap() {
                    "textDocument/prepareCallHierarchy" => prepared.clone(),
                    "callHierarchy/incomingCalls" | "callHierarchy/outgoingCalls" => responses
                        .get(request["params"]["item"]["name"].as_str().unwrap())
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!([])),
                    method => panic!("unexpected LSP request: {method}"),
                };
                write_response(&mut fake.read_half_stdin, &request["id"], response).await;
            }
        });
        let result=tools_call_over_the_wire(fixture.server.for_new_session(),serde_json::json!({"name":"get_call_graph","arguments":{"file_path":fixture.file,"line":1,"character":1,"direction":direction,"depth":2}})).await;
        responder.abort();
        assert!(result.get("error").is_none(), "{result}");
        result["result"]["structuredContent"].clone()
    }

    /// Every merged edge uses raw coordinates if either record cannot convert,
    /// in both directions and regardless of which record arrives first.
    #[tokio::test]
    async fn test_call_graph_merged_range_fidelity_over_mcp() {
        for direction in ["incoming", "outgoing"] {
            for raw_first in [false, true] {
                let mut ranges = vec![
                    serde_json::json!({"start":{"line":0,"character":4},"end":{"line":0,"character":5}}),
                    serde_json::json!({"start":{"line":99,"character":1},"end":{"line":99,"character":2}}),
                ];
                if raw_first {
                    ranges.reverse();
                }
                let expected = ranges.clone();
                let result=call_graph_wire_responses(direction,true,|file| {
                    let mut root=hierarchy_lsp_item(file);root["name"]=serde_json::json!("A");
                    root["range"]=serde_json::json!({"start":{"line":0,"character":0},"end":{"line":0,"character":0}});root["selectionRange"]=root["range"].clone();
                    let mut peer=root.clone();peer["name"]=serde_json::json!("B");
                    let field=if direction=="incoming" {"from"} else {"to"};
                    let records=ranges.into_iter().map(|r|serde_json::json!({field:peer,"fromRanges":[r]})).collect::<Vec<_>>();
                    (serde_json::json!([root]),std::collections::HashMap::from([("A".into(),serde_json::json!(records))]))
                }).await;
                assert_eq!(result["nodes"].as_array().unwrap().len(), 2);
                assert_eq!(result["edges"].as_array().unwrap().len(), 1);
                assert_eq!(result["edges"][0]["positions_base"], 0, "{result}");
                assert_eq!(result["edges"][0]["positions_encoding"], "utf-8");
                assert_eq!(
                    result["edges"][0]["from_ranges"],
                    serde_json::json!(expected)
                );
                assert_eq!(result["usage"]["ranges_examined"], 2);
            }
        }
    }

    /// Invalid relationship ranges fail their branch without retaining an orphan
    /// peer, while a queued independent branch still returns its valid edge.
    #[tokio::test]
    async fn test_call_graph_invalid_range_is_atomic_over_mcp() {
        let result=call_graph_wire_responses("outgoing",false,|file| {
            let make=|name:&str| {let mut item=hierarchy_lsp_item(file);item["name"]=serde_json::json!(name);item};
            let range=serde_json::json!({"start":{"line":0,"character":0},"end":{"line":0,"character":1}});
            let relation=|name:&str|serde_json::json!({"to":make(name),"fromRanges":[range]});
            let mut bad=relation("D");bad["fromRanges"][0]["start"]["line"]=serde_json::json!("invalid");
            (serde_json::json!([make("A")]),std::collections::HashMap::from([("A".into(),serde_json::json!([relation("B"),relation("C")])),("B".into(),serde_json::json!([bad])),("C".into(),serde_json::json!([relation("E")]))]))
        }).await;
        let nodes = result["nodes"].as_array().unwrap();
        assert_eq!(
            nodes
                .iter()
                .map(|n| n["item"]["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["A", "B", "C", "E"]
        );
        assert_eq!(nodes[1]["expansion_status"], "failed");
        assert_eq!(nodes[2]["expansion_status"], "expanded");
        assert_eq!(result["edges"].as_array().unwrap().len(), 3);
        assert_eq!(result["warnings"], serde_json::json!(["branch_failed"]));
        assert!(
            !result["stop_reasons"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("child_truncated"))
        );
        assert_eq!(result["usage"]["omitted_relationships"], 1);
    }

    /// Both direct addressing forms return real relationships and forward opaque
    /// JSON unchanged. Legacy reuse retains the old result shape.
    #[tokio::test]
    async fn test_direct_calls_and_item_reuse_over_mcp() {
        for tool in ["get_incoming_calls", "get_outgoing_calls"] {
            let field = if tool == "get_incoming_calls" {
                "from"
            } else {
                "to"
            };
            for by_name in [false, true] {
                let fixture = hierarchy_wire_fixture();
                let item = hierarchy_lsp_item(&fixture.file);
                let opaque = item["data"].clone();
                let calls = serde_json::json!([{
                    field: item, "fromRanges": [{
                        "start": {"line": 0, "character": 3},
                        "end": {"line": 0, "character": 4},
                    }],
                }]);
                let (result, requests) = hierarchy_wire_call(
                    fixture, tool,
                    |file| if by_name {
                        serde_json::json!({"file_path": file, "symbol_name": "f", "symbol_kind": "function"})
                    } else {
                        serde_json::json!({"file_path": file, "line": 1, "character": 4})
                    },
                    serde_json::json!([item]), calls.clone(), false,
                ).await;
                assert_eq!(result["status"], "ok", "{result}");
                assert_eq!(result["calls"][0][field]["name"], "f");
                assert_eq!(result["calls"][0][field]["data"], opaque);
                assert_eq!(result.get("resolved_symbol").is_some(), by_name);
                let walk = requests
                    .iter()
                    .find(|request| {
                        request["method"]
                            .as_str()
                            .unwrap()
                            .starts_with("callHierarchy/")
                    })
                    .unwrap();
                assert_eq!(walk["params"]["item"]["data"], opaque);
            }
        }
    }

    /// A clamped start stays replayable but cannot alias a valid portable point.
    #[tokio::test]
    async fn test_call_targets_reject_clamped_selection_start_over_mcp() {
        let fixture = hierarchy_wire_fixture();
        let root = hierarchy_lsp_item(&fixture.file);
        let peer_path = fixture.file.with_file_name("peer with space.rs");
        let limit = crate::bridge::MAX_POSITION_VALUE;
        std::fs::write(&peer_path, "a".repeat(limit as usize)).unwrap();
        let canonical_peer = dunce::canonicalize(&peer_path).unwrap();
        let mut exact = hierarchy_lsp_item(&peer_path);
        exact["selectionRange"] = serde_json::json!({
            "start": {"line": 0, "character": limit - 1},
            "end": {"line": 0, "character": limit}
        });
        let mut clamped = exact.clone();
        clamped["selectionRange"]["start"]["character"] = serde_json::json!(limit);
        let (result, _) = hierarchy_wire_call(
            fixture,
            "get_outgoing_calls",
            |file| serde_json::json!({"file_path":file,"line":1,"character":4,"include_targets":true}),
            serde_json::json!([root]),
            serde_json::json!([
                {"to":exact,"fromRanges":[]},
                {"to":clamped,"fromRanges":[]}
            ]),
            false,
        )
        .await;
        let calls = result["calls"].as_array().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["to"], calls[1]["to"]);
        assert_eq!(
            calls[0]["to"]["selectionRange"]["start"]["character"],
            limit
        );
        assert_eq!(
            calls[0]["symbol_target"]["file_path"],
            serde_json::json!(canonical_peer)
        );
        assert!(calls[0].get("symbol_target_unavailable").is_none());
        assert!(calls[1].get("symbol_target").is_none());
        assert_eq!(
            calls[1]["symbol_target_unavailable"]["reason"],
            "position_unverifiable"
        );
    }

    /// Direct type results preserve opaque data for selected-item traversal.
    #[tokio::test]
    async fn test_direct_types_position_name_and_item_reuse_over_mcp() {
        for tool in ["get_supertypes", "get_subtypes"] {
            for by_name in [false, true] {
                let fixture = hierarchy_wire_fixture();
                let item = hierarchy_lsp_item(&fixture.file);
                let opaque = item["data"].clone();
                let (result, requests) = hierarchy_wire_call(
                    fixture, tool,
                    |file| if by_name {
                        serde_json::json!({"file_path": file, "symbol_name": "f", "symbol_kind": "function"})
                    } else {
                        serde_json::json!({"file_path": file, "line": 1, "character": 4})
                    },
                    serde_json::json!([item]), serde_json::json!([item]), false,
                ).await;
                assert_eq!(result["status"], "ok", "{result}");
                assert_eq!(result["items"][0]["data"], opaque);
                assert_eq!(result.get("resolved_symbol").is_some(), by_name);
                let walks: Vec<_> = requests
                    .iter()
                    .filter(|r| {
                        r["method"]
                            .as_str()
                            .is_some_and(|m| m.starts_with("typeHierarchy/"))
                    })
                    .collect();
                assert_eq!(walks.len(), 2);
                assert!(walks.iter().all(|r| r["params"]["item"]["data"] == opaque));
            }
        }
    }

    /// Both forms and statuses are discoverable through the public list endpoint.
    #[tokio::test]
    async fn test_direct_call_schemas_over_mcp() {
        let (listed, _) =
            request_over_the_wire(create_test_server(), "tools/list", serde_json::json!({})).await;
        for name in ["get_incoming_calls", "get_outgoing_calls"] {
            let tool = listed["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == name)
                .unwrap();
            for field in [
                "item",
                "file_path",
                "line",
                "character",
                "symbol_name",
                "symbol_kind",
                "container",
                "include_targets",
            ] {
                assert!(
                    tool["inputSchema"]["properties"].get(field).is_some(),
                    "{name}: {field}"
                );
            }
            assert_eq!(
                tool["inputSchema"]["properties"]["include_targets"],
                serde_json::json!({"type": "boolean", "default": false})
            );
            assert_eq!(
                tool["outputSchema"]["type"], "object",
                "{name}: MCP Tool.outputSchema requires an object root"
            );
            let output = tool["outputSchema"].to_string();
            for status in [
                "ok",
                "no_item",
                "selection_required",
                "preparation_incomplete",
            ] {
                assert!(output.contains(status), "{name}: {status}");
            }
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        }
    }

    /// Static profiles must agree across discovery, support, schemas and dispatch.
    #[tokio::test]
    async fn test_static_profiles_over_mcp() {
        for prefix in [None, Some("p")] {
            let mut agent_tools = Vec::new();
            for profile in [ToolProfile::Agent, ToolProfile::Full] {
                let server = create_test_server_with_mcp_config(
                    ProjectConfigStatus::NotIgnored,
                    McpConfig {
                        tool_profile: profile,
                        tool_prefix: prefix.map(|p| p.parse().unwrap()),
                        ..Default::default()
                    },
                );
                let name =
                    |tool: &str| prefix.map_or_else(|| tool.to_owned(), |p| format!("{p}_{tool}"));
                let (listed, _) = request_over_the_wire(
                    server.for_new_session(),
                    "tools/list",
                    serde_json::json!({}),
                )
                .await;
                let tools = listed["result"]["tools"].as_array().unwrap();
                assert_eq!(
                    tools.len(),
                    if profile == ToolProfile::Agent {
                        38
                    } else {
                        41
                    }
                );
                let supported = tools_call_over_the_wire(
                    server.for_new_session(),
                    serde_json::json!({"name": name("get_tool_support"), "arguments": {}}),
                )
                .await;
                let report = supported["result"]["structuredContent"]["tools"]
                    .as_array()
                    .unwrap();
                assert!(report.iter().all(|tool| matches!(
                    tool["coverage_scope"].as_str(),
                    Some("language" | "workspace" | "local")
                )));
                let mut listed_names: Vec<_> = tools.iter().map(|t| t["name"].clone()).collect();
                let mut supported_names: Vec<_> =
                    report.iter().map(|t| t["name"].clone()).collect();
                listed_names.sort_by_key(ToString::to_string);
                supported_names.sort_by_key(ToString::to_string);
                assert_eq!(listed_names, supported_names);
                if profile == ToolProfile::Agent {
                    agent_tools = tools.clone();
                    let unknown = tools_call_over_the_wire(
                        server.for_new_session(),
                        serde_json::json!({"name": name("unknown"), "arguments": {}}),
                    )
                    .await;
                    for excluded in [
                        "get_folding_ranges",
                        "get_selection_ranges",
                        "prepare_type_hierarchy",
                    ] {
                        let response = tools_call_over_the_wire(
                            server.for_new_session(),
                            serde_json::json!({"name": name(excluded), "arguments": {}}),
                        )
                        .await;
                        assert_eq!(response["error"]["code"], unknown["error"]["code"]);
                        assert!(!listed_names.contains(&serde_json::json!(name(excluded))));
                    }
                } else {
                    for agent in &agent_tools {
                        assert_eq!(
                            tools
                                .iter()
                                .find(|full| full["name"] == agent["name"])
                                .unwrap(),
                            agent
                        );
                    }
                }
            }
        }
    }

    /// Direct queries replace standalone MCP preparation in both inventories.
    #[tokio::test]
    async fn test_removed_call_preparation_over_mcp() {
        for prefix in [None, Some("optics")] {
            let config = McpConfig {
                tool_prefix: prefix.map(|value| value.parse().unwrap()),
                ..Default::default()
            };
            let server =
                create_test_server_with_mcp_config(ProjectConfigStatus::NotIgnored, config);
            let name = |tool: &str| {
                prefix.map_or_else(|| tool.to_owned(), |prefix| format!("{prefix}_{tool}"))
            };
            let (listed, _) = request_over_the_wire(
                server.for_new_session(),
                "tools/list",
                serde_json::json!({}),
            )
            .await;
            let tools = listed["result"]["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 38);
            assert!(
                !tools
                    .iter()
                    .any(|tool| tool["name"] == name("prepare_call_hierarchy"))
            );
            let supported = tools_call_over_the_wire(
                server.for_new_session(),
                serde_json::json!({"name": name("get_tool_support"), "arguments": {}}),
            )
            .await;
            let tools = supported["result"]["structuredContent"]["tools"]
                .as_array()
                .unwrap();
            assert_eq!(tools.len(), 38);
            assert!(
                !tools
                    .iter()
                    .any(|tool| tool["name"] == name("prepare_call_hierarchy"))
            );
            let removed = tools_call_over_the_wire(server.for_new_session(), serde_json::json!({"name": name("prepare_call_hierarchy"), "arguments": {"file_path": "/a.rs", "line": 1, "character": 4}})).await;
            let unknown = tools_call_over_the_wire(
                server.for_new_session(),
                serde_json::json!({"name": name("unknown_tool"), "arguments": {}}),
            )
            .await;
            assert!(removed.get("error").is_some(), "{removed}");
            assert_eq!(removed["error"]["code"], unknown["error"]["code"]);
            assert_eq!(
                removed["error"]["message"]
                    .as_str()
                    .unwrap()
                    .replace(&name("prepare_call_hierarchy"), "unknown_tool"),
                unknown["error"]["message"]
                    .as_str()
                    .unwrap()
                    .replace(&name("unknown_tool"), "unknown_tool")
            );
        }
    }

    /// Invalid direct forms fail before any language-server operation.
    #[tokio::test]
    async fn test_direct_calls_reject_invalid_forms_over_mcp() {
        for tool in ["get_incoming_calls", "get_outgoing_calls"] {
            for arguments in [
                serde_json::json!({}),
                serde_json::json!({"file_path": "/a.rs"}),
                serde_json::json!({"file_path": "/a.rs", "line": 1}),
                serde_json::json!({"file_path": "/a.rs", "character": 1}),
                serde_json::json!({"file_path": "/a.rs", "symbol_kind": "function"}),
                serde_json::json!({"file_path": "/a.rs", "container": "C"}),
                serde_json::json!({"file_path": "/a.rs", "line": 1, "character": 1, "symbol_name": "f"}),
                serde_json::json!({"file_path": "/a.rs", "symbol_name": "f", "unknown": 1}),
                serde_json::json!({"file_path": "relative.rs", "line": 1, "character": 1}),
                serde_json::json!({"file_path": "/a.rs", "line": 0, "character": 1}),
            ] {
                let result = tools_call_over_the_wire(
                    create_test_server(),
                    serde_json::json!({"name": tool, "arguments": arguments}),
                )
                .await;
                assert!(
                    result["error"]["code"] == -32602 || result["result"]["isError"] == true,
                    "{tool}: {result}"
                );
            }
            let fixture = hierarchy_wire_fixture();
            let item = hierarchy_lsp_item(&fixture.file);
            let result = tools_call_over_the_wire(create_test_server(), serde_json::json!({"name": tool, "arguments": {"item": item, "file_path": "/a.rs", "symbol_name": "f"}})).await;
            assert_eq!(result["result"]["isError"], true);
        }
    }

    /// Exercise real MCP decoding, tool routing, redaction, and framed LSP requests.
    async fn completions_wire_call(
        response: serde_json::Value,
        options: serde_json::Value,
    ) -> (serde_json::Value, Vec<serde_json::Value>) {
        use crate::test_lsp::{read_framed_message, write_response};
        let mut fixture = support_fixture(
            vec![(
                "rust",
                "rust",
                lsp_types::ServerCapabilities {
                    completion_provider: Some(lsp_types::CompletionOptions::default()),
                    ..Default::default()
                },
            )],
            McpConfig::default(),
        );
        let (client, mut fake, _lanes) = crate::test_lsp::fake_lsp_client_with_redactions(
            Redactions::new([("API_TOKEN".to_owned(), "synthetic-secret".to_owned())]),
        );
        fixture.fake_servers.clear();
        fixture
            .server
            .context
            .translator
            .register_client(crate::config::ServerId::from_static("rust"), client);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let responder = tokio::spawn(async move {
            let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
            loop {
                let request = read_framed_message(&mut wire).await;
                seen.lock().await.push(request.clone());
                if request.get("id").is_some() {
                    assert_eq!(request["method"], "textDocument/completion");
                    write_response(&mut fake.read_half_stdin, &request["id"], response.clone())
                        .await;
                }
            }
        });
        let mut arguments =
            serde_json::json!({"file_path": fixture.file, "line": 1, "character": 1});
        arguments
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        let result = tools_call_over_the_wire(
            fixture.server.for_new_session(),
            serde_json::json!({"name": "get_completions", "arguments": arguments}),
        )
        .await;
        responder.abort();
        let requests = requests.lock().await.clone();
        (result, requests)
    }

    #[tokio::test]
    async fn test_completions_wire_defaults_projection_and_completeness() {
        let items: Vec<_> = (0..21)
            .map(|n| {
                serde_json::json!({
                    "label": format!("candidate-{n}"), "documentation": "docs", "detail": "",
                })
            })
            .collect();
        for signal in [true, false] {
            let (result, requests) = completions_wire_call(
                serde_json::json!({"isIncomplete": signal, "items": items}),
                serde_json::json!({}),
            )
            .await;
            let value = &result["result"]["structuredContent"];
            assert_eq!(value["items"].as_array().unwrap().len(), 20, "{result}");
            assert_eq!(value["items"][0]["label"], "candidate-0");
            assert_eq!(value["items"][19]["label"], "candidate-8");
            assert_eq!(value["items"][0]["detail"], "");
            assert!(value["items"][0]["documentation"].is_null());
            assert_eq!(value["items"][0]["truncated_fields"], serde_json::json!([]));
            assert!(value["items"][0].get("completion_ref").is_none());
            assert_eq!(value["provider_is_incomplete"], signal);
            assert_eq!(value["omitted_count"], 1);
            assert_eq!(value["truncated"], true);
            let params = &requests
                .iter()
                .find(|r| r["method"] == "textDocument/completion")
                .unwrap()["params"];
            assert_eq!(
                params["position"],
                serde_json::json!({"line": 0, "character": 0})
            );
            assert!(params.get("limit").is_none());
            assert!(params.get("include_documentation").is_none());
        }
        for response in [serde_json::json!([]), serde_json::Value::Null] {
            let (result, _) = completions_wire_call(response, serde_json::json!({})).await;
            let value = &result["result"]["structuredContent"];
            assert!(value["provider_is_incomplete"].is_null(), "{result}");
            assert_eq!(value["items"], serde_json::json!([]));
            assert_eq!(value["omitted_count"], 0);
            assert_eq!(value["truncated"], false);
        }
    }

    async fn serve_selected_completion_provider(
        mut fake: crate::test_lsp::FakeServer,
        items: serde_json::Value,
        seen: Arc<Mutex<Vec<serde_json::Value>>>,
    ) {
        use serde_json::json;

        use crate::test_lsp::{read_framed_message, write_error_response, write_response};

        let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
        loop {
            let request = read_framed_message(&mut wire).await;
            if request.get("id").is_none() {
                continue;
            }
            seen.lock().await.push(request.clone());
            match request["method"].as_str().unwrap() {
                "textDocument/completion" => {
                    write_response(&mut fake.read_half_stdin, &request["id"], items.clone()).await;
                }
                "completionItem/resolve" if request["params"]["data"]["id"] == "first" => {
                    write_response(&mut fake.read_half_stdin, &request["id"], json!({
                        "label":"same", "documentation":{"kind":"markdown","value":"selected docs"},
                        "data":{"id":"first"}, "insertText":"hidden"
                    })).await;
                }
                "completionItem/resolve" => {
                    write_error_response(
                        &mut fake.read_half_stdin,
                        &request["id"],
                        -32802,
                        "provider cancelled selection",
                    )
                    .await;
                }
                method => panic!("unexpected LSP request: {method}"),
            }
        }
    }

    #[tokio::test]
    async fn test_selected_completion_sends_exact_item_once_and_rejects_stale_reference() {
        use rmcp::ServiceExt as _;
        use rmcp::service::ServiceError;
        use serde_json::json;

        let mut fixture = support_fixture(
            vec![(
                "rust",
                "rust",
                lsp_types::ServerCapabilities {
                    completion_provider: Some(lsp_types::CompletionOptions {
                        resolve_provider: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )],
            McpConfig::default(),
        );
        let original = json!({"label":"same", "detail":null, "providerExtension":[1, null],
            "data":{"id":"first"}, "insertText":"insert-only"});
        let duplicate = json!({"label":"same", "data":{"id":"second"}});
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let fake = fixture.fake_servers.pop().unwrap();
        let items = json!([original, duplicate]);
        let responder = tokio::spawn(serve_selected_completion_provider(fake, items, seen));

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let per_session = fixture.server.for_new_session();
        let serving = tokio::spawn(async move {
            per_session
                .serve(tokio::io::split(server_io))
                .await
                .unwrap()
                .waiting()
                .await
                .unwrap();
        });
        let client = ().serve(tokio::io::split(client_io)).await.unwrap();
        let call = |name: &'static str, args: serde_json::Value| {
            client.call_tool(
                CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone()),
            )
        };
        let listed = call(
            "get_completions",
            json!({
                "file_path": fixture.file, "line":1, "character":1, "include_completion_refs":true
            }),
        )
        .await
        .unwrap()
        .structured_content
        .unwrap();
        let select = |reference: &serde_json::Value| {
            json!({
                "file_path": fixture.file, "completion_ref":reference
            })
        };
        let first = &listed["items"][0]["completion_ref"];
        let second = &listed["items"][1]["completion_ref"];
        assert!(
            first.is_string() && second.is_string() && first != second,
            "{listed}"
        );
        assert!(listed["items"][0].get("data").is_none(), "{listed}");

        let error = call("resolve_completion", select(second))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("provider cancelled selection"),
            "{error}"
        );
        let resolved = call("resolve_completion", select(first)).await.unwrap();
        assert_eq!(
            resolved.structured_content.unwrap(),
            json!({
                "status":"resolved","item":{"label":"same","kind":null,"detail":null,
                "documentation":"selected docs","truncated_fields":[]}
            })
        );

        std::fs::write(&fixture.file, "fn replaced() {}").unwrap();
        let error = call("resolve_completion", select(first)).await.unwrap_err();
        assert_matches!(error, ServiceError::McpError(error) if error.code == ErrorCode::INVALID_PARAMS && error.message.contains("stale"));
        let another_session = tools_call_over_the_wire(
            fixture.server.for_new_session(),
            json!({"name":"resolve_completion","arguments":select(second)}),
        )
        .await;
        assert_eq!(
            another_session["error"]["data"]["code"],
            "stale_completion_ref"
        );

        let seen = requests.lock().await;
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert_eq!(seen[0]["method"], "textDocument/completion");
        assert_eq!(seen[1]["params"], duplicate);
        assert_eq!(seen[2]["params"], original);
        responder.abort();
        serving.abort();
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one MCP session exercises listing, exact selected resolution, and staleness"
    )]
    async fn test_selected_inlay_hint_preserves_parts_and_the_original_provider_item() {
        use rmcp::ServiceExt as _;

        use crate::test_lsp::{read_framed_message, write_response};

        let mut fixture = support_fixture(
            vec![(
                "rust",
                "rust",
                lsp_types::ServerCapabilities {
                    inlay_hint_provider: Some(
                        lsp_types::InlayHintOptions {
                            resolve_provider: Some(true),
                            ..Default::default()
                        }
                        .into(),
                    ),
                    ..Default::default()
                },
            )],
            McpConfig::default(),
        );
        let target = fixture.dir.path().join("model.rs");
        std::fs::write(&target, "/*😀*/ struct Ticket;\n").unwrap();
        let target_uri = crate::bridge::path_to_uri(&target).unwrap();
        let location = serde_json::json!({
            "uri": target_uri,
            "range": {
                "start": {"line":0,"character":14},
                "end": {"line":0,"character":20}
            }
        });
        let first = serde_json::json!({
            "position":{"line":0,"character":2},
            "label":[{"value":": "}, {"value":"Ticket", "location":{"uri":target_uri,"range":{}}}],
            "kind":1,
            "data":"first"
        });
        let second = serde_json::json!({
            "position":{"line":0,"character":3},
            "label":[{"value":": "}, {"value":"Ticket"}],
            "kind":1,
            "data":{"id":"second"},
            "tooltip":null,
            "providerExtension":[true,null]
        });
        let mut resolved = second.clone();
        resolved["label"][1]["location"] = location;
        resolved["label"][1]["command"] =
            serde_json::json!({"title":"test command","command":"test.execute"});
        let listed = serde_json::json!([first, second]);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::clone(&seen);
        let mut fake = fixture.fake_servers.pop().unwrap();
        let provider = tokio::spawn(async move {
            let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
            loop {
                let request = read_framed_message(&mut wire).await;
                if request.get("id").is_none() {
                    continue;
                }
                requests.lock().await.push(request.clone());
                let response = match request["method"].as_str().unwrap() {
                    "textDocument/inlayHint" => listed.clone(),
                    "inlayHint/resolve" => resolved.clone(),
                    method => panic!("unexpected LSP request: {method}"),
                };
                write_response(&mut fake.read_half_stdin, &request["id"], response).await;
            }
        });

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let session = fixture.server.for_new_session();
        let serving = tokio::spawn(async move {
            session
                .serve(tokio::io::split(server_io))
                .await
                .unwrap()
                .waiting()
                .await
                .unwrap();
        });
        let client = ().serve(tokio::io::split(client_io)).await.unwrap();
        let call = |name: &'static str, args: serde_json::Value| {
            client.call_tool(
                CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone()),
            )
        };
        let mut args = serde_json::json!({
            "file_path":fixture.file,
            "start_line":1,"start_character":1,"end_line":1,"end_character":13
        });
        let compact = call("get_inlay_hints", args.clone())
            .await
            .unwrap()
            .structured_content
            .unwrap();
        for hint in compact["hints"].as_array().unwrap() {
            assert_eq!(hint["label"], ": Ticket");
            assert!(hint.get("label_parts").is_none() && hint.get("hint_ref").is_none());
        }

        args["include_targets"] = serde_json::json!(true);
        let listed = call("get_inlay_hints", args)
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(
            listed["hints"][0]["label_parts"],
            serde_json::json!([{"value":": "},{"value":"Ticket"}])
        );
        let one = listed["hints"][0]["hint_ref"].as_str().unwrap();
        let two = listed["hints"][1]["hint_ref"].as_str().unwrap();
        assert!(!one.is_empty() && !two.is_empty() && one != two);
        assert_eq!(seen.lock().await.len(), 2);

        let args = serde_json::json!({"file_path":fixture.file,"hint_ref":two});
        let mut relative = args.clone();
        relative["file_path"] = serde_json::json!("a.rs");
        let error = call("resolve_inlay_hint", relative).await.unwrap_err();
        assert!(
            error.to_string().contains("requires an absolute file_path"),
            "{error}"
        );
        assert_eq!(seen.lock().await.len(), 2);

        let reply = call("resolve_inlay_hint", args.clone())
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(
            reply,
            serde_json::json!({
                "status":"resolved",
                "hint":{
                    "position":{"line":1,"character":4},
                    "label":": Ticket",
                    "kind":1,
                    "label_parts":[
                        {"value":": "},
                        {"value":"Ticket","location":{"file_path":target,"line":1,"character":15}}
                    ]
                }
            }),
        );

        std::fs::write(&fixture.file, "fn replaced() {}\n").unwrap();
        let error = call("resolve_inlay_hint", args).await.unwrap_err();
        assert!(
            error.to_string().contains("call get_inlay_hints again"),
            "{error}"
        );
        let requests = seen.lock().await;
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2]["method"], "inlayHint/resolve");
        assert_eq!(requests[2]["params"], second);

        provider.abort();
        serving.abort();
    }

    #[tokio::test]
    async fn test_completions_wire_final_redaction_field_and_json_bounds() {
        let label = format!("{}😀", "l".repeat(511));
        let detail = format!("{}synthetic-secret", "d".repeat(2032));
        let documentation = format!("{}😀", "\\\"".repeat(2047));
        let item =
            serde_json::json!({"label": label, "detail": detail, "documentation": documentation});
        let (result, _) = completions_wire_call(
            serde_json::json!({"isIncomplete": false, "items": vec![item; 100]}),
            serde_json::json!({"limit": 100, "include_documentation": true}),
        )
        .await;
        let value = &result["result"]["structuredContent"];
        let items = value["items"].as_array().unwrap();
        assert!(!items.is_empty() && items.len() < 100, "{result}");
        assert_eq!(items[0]["label"], "l".repeat(511));
        assert_eq!(
            items[0]["detail"],
            format!("{}[redacted:API_TO", "d".repeat(2032))
        );
        assert_eq!(items[0]["documentation"], "\\\"".repeat(2047));
        assert_eq!(
            items[0]["truncated_fields"],
            serde_json::json!(["label", "detail", "documentation"])
        );
        assert_eq!(
            value["omitted_count"].as_u64().unwrap(),
            100 - u64::try_from(items.len()).unwrap()
        );
        assert_eq!(value["truncated"], true);
        assert_eq!(value["provider_is_incomplete"], false);
        assert!(serde_json::to_vec(value).unwrap().len() <= 65536);
        let legacy: serde_json::Value =
            serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(legacy, *value);
        let mut next = value.clone();
        next["items"].as_array_mut().unwrap().push(items[0].clone());
        next["omitted_count"] = serde_json::json!(value["omitted_count"].as_u64().unwrap() - 1);
        assert!(serde_json::to_vec(&next).unwrap().len() > 65536);
    }

    #[tokio::test]
    async fn test_completions_wire_rejects_invalid_options_without_lsp_request() {
        for options in [
            serde_json::json!({"limit": 0}),
            serde_json::json!({"limit": -1}),
            serde_json::json!({"limit": 101}),
            serde_json::json!({"limit": 1.5}),
            serde_json::json!({"limit": null}),
            serde_json::json!({"limit": "20"}),
            serde_json::json!({"include_documentation": null}),
            serde_json::json!({"include_documentation": 1}),
            serde_json::json!({"include_completion_refs": null}),
            serde_json::json!({"include_completion_refs": 1}),
            serde_json::json!({"unexpected": true}),
        ] {
            let (result, requests) = completions_wire_call(serde_json::json!([]), options).await;
            assert!(
                result.get("error").is_some() || result["result"]["isError"] == true,
                "{result}"
            );
            assert!(
                requests
                    .iter()
                    .all(|request| request["method"] != "textDocument/completion")
            );
        }
    }

    fn hierarchy_wire_fixture() -> SupportFixture {
        support_fixture(
            vec![(
                "rust",
                "rust",
                lsp_types::ServerCapabilities {
                    call_hierarchy_provider: Some(lsp_types::CallHierarchyProvider::Bool(true)),
                    type_hierarchy_provider: Some(lsp_types::TypeHierarchyProvider::Bool(true)),
                    document_symbol_provider: Some(lsp_types::DocumentSymbolProvider::Bool(true)),
                    ..Default::default()
                },
            )],
            McpConfig::default(),
        )
    }

    fn hierarchy_lsp_item(file: &Path) -> serde_json::Value {
        let range = serde_json::json!({"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 4}});
        serde_json::json!({
            "name": "f", "kind": 12,
            "uri": url::Url::from_file_path(file).unwrap().as_str(),
            "range": range, "selectionRange": range,
            "data": {"nested": [null, {"selectionRange": "opaque", "token": "unchanged"}]},
        })
    }

    async fn hierarchy_wire_call(
        mut fixture: SupportFixture,
        tool: &str,
        arguments: impl FnOnce(&Path) -> serde_json::Value,
        prepared: serde_json::Value,
        calls: serde_json::Value,
        utf8: bool,
    ) -> (serde_json::Value, Vec<serde_json::Value>) {
        use crate::test_lsp::{read_framed_message, write_response};
        std::fs::write(&fixture.file, "fn f() {} // 😀\n").unwrap();
        if utf8 {
            fixture.server.context.translator.register_server(
                crate::config::ServerId::from_static("rust"),
                crate::lsp::LspServer::new_for_test_with_encoding(
                    lsp_types::ServerCapabilities {
                        call_hierarchy_provider: Some(lsp_types::CallHierarchyProvider::Bool(true)),
                        type_hierarchy_provider: Some(lsp_types::TypeHierarchyProvider::Bool(true)),
                        ..Default::default()
                    },
                    lsp_types::PositionEncodingKind::UTF8,
                ),
            );
        }
        let arguments = arguments(&fixture.file);
        let mut fake = fixture.fake_servers.pop().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let responder = tokio::spawn(async move {
            let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
            loop {
                let request = read_framed_message(&mut wire).await;
                seen.lock().await.push(request.clone());
                let response = match request["method"].as_str().unwrap() {
                    "textDocument/prepareCallHierarchy" | "textDocument/prepareTypeHierarchy" => {
                        prepared.clone()
                    }
                    "callHierarchy/incomingCalls"
                    | "callHierarchy/outgoingCalls"
                    | "typeHierarchy/supertypes"
                    | "typeHierarchy/subtypes" => calls.clone(),
                    "textDocument/documentSymbol" => serde_json::json!([{
                        "name": "f", "kind": 12,
                        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 9}},
                        "selectionRange": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 4}},
                    }]),
                    _ if request.get("id").is_none() => continue,
                    method => panic!("unexpected LSP request: {method}"),
                };
                write_response(&mut fake.read_half_stdin, &request["id"], response).await;
            }
        });
        let result = tools_call_over_the_wire(
            fixture.server.for_new_session(),
            serde_json::json!({"name": tool, "arguments": arguments}),
        )
        .await;
        let direct = &result["result"]["structuredContent"];
        assert_call_item_replays_over_mcp(&fixture.server, tool, &arguments, direct).await;
        if direct["status"] == "ok"
            && direct["items"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
        {
            let reused = tools_call_over_the_wire(
                fixture.server.for_new_session(),
                serde_json::json!({"name": tool, "arguments": {"item": direct["items"][0]}}),
            )
            .await;
            let legacy = &reused["result"]["structuredContent"];
            assert!(legacy.get("status").is_none(), "{reused}");
            assert!(legacy.get("indexing_in_progress").is_none());
            assert!(legacy.get("truncated").is_none());
            assert_eq!(legacy["items"], direct["items"]);
        }
        responder.abort();
        let requests = requests.lock().await.clone();
        assert!(
            result.get("error").is_none() && result["result"]["isError"] != true,
            "{result}"
        );
        (result["result"]["structuredContent"].clone(), requests)
    }

    async fn assert_call_item_replays_over_mcp(
        server: &McplsServer,
        tool: &str,
        arguments: &serde_json::Value,
        direct: &serde_json::Value,
    ) {
        let field = if tool == "get_incoming_calls" {
            "from"
        } else {
            "to"
        };
        if direct["status"] == "ok"
            && direct["calls"]
                .as_array()
                .is_some_and(|calls| !calls.is_empty())
        {
            let item = &direct["calls"][0][field];
            let mut continued = serde_json::json!({
                "item": item,
                "call_path_filter": arguments.get("call_path_filter"),
            });
            if let Some(include_targets) = arguments.get("include_targets") {
                continued["include_targets"] = include_targets.clone();
            }
            let reused = tools_call_over_the_wire(
                server.for_new_session(),
                serde_json::json!({
                    "name": tool, "arguments": continued,
                }),
            )
            .await;
            let legacy = &reused["result"]["structuredContent"];
            assert!(legacy.get("status").is_none(), "{reused}");
            assert!(legacy.get("indexing_in_progress").is_none());
            assert_eq!(legacy["calls"], direct["calls"]);
        }
    }

    /// Sends one `initialize` per entry of `versions` over a fresh in-memory
    /// session, returning the responses in order.
    async fn initialize_sequence_over_the_wire(versions: &[&str]) -> Vec<serde_json::Value> {
        use rmcp::ServiceExt as _;
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        let workspace = tempfile::TempDir::new().unwrap();
        let server = server_over(workspace.path());
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let serving = tokio::spawn(async move {
            if let Ok(running) = server.serve(tokio::io::split(server_io)).await {
                running.waiting().await.ok();
            }
        });
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut lines = BufReader::new(client_read).lines();

        let mut responses = Vec::new();
        for (id, version) in versions.iter().enumerate() {
            let mut line = serde_json::json!({
                "jsonrpc": "2.0", "id": id, "method": "initialize",
                "params": {
                    "protocolVersion": version,
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "0"},
                },
            })
            .to_string();
            line.push('\n');
            client_write.write_all(line.as_bytes()).await.unwrap();
            let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
                .await
                .expect("no response to initialize")
                .unwrap()
                .unwrap();
            responses.push(serde_json::from_str(&line).unwrap());
        }
        serving.abort();
        responses
    }

    /// #776: a second well-formed `initialize` is `-32600`.
    #[tokio::test]
    async fn test_repeated_initialize_is_invalid_request_over_the_wire() {
        let responses = initialize_sequence_over_the_wire(&["2025-06-18", "2025-06-18"]).await;

        assert!(responses[0]["result"].is_object(), "{}", responses[0]);
        assert_eq!(responses[1]["error"]["code"], -32600, "{}", responses[1]);
    }

    /// #750: a served method whose params do not decode is `-32602`, a method
    /// mcpls does not serve stays `-32601`.
    #[tokio::test]
    async fn test_undecodable_requests_are_invalid_params_over_the_wire() {
        let workspace = tempfile::TempDir::new().unwrap();
        for (method, params, code) in [
            (
                "tools/call",
                serde_json::json!({"name": "get_hover", "arguments": []}),
                -32602,
            ),
            ("tools/call", serde_json::json!({"name": 5}), -32602),
            ("tools/call", serde_json::json!({}), -32602),
            ("resources/read", serde_json::json!({}), -32602),
            ("resources/read", serde_json::json!({"uri": 5}), -32602),
            ("resources/subscribe", serde_json::json!({}), -32602),
            ("resources/unsubscribe", serde_json::json!({}), -32602),
            ("initialize", serde_json::json!({}), -32602),
            ("foo/bar", serde_json::json!({}), -32601),
        ] {
            let (response, _) =
                request_over_the_wire(server_over(workspace.path()), method, params.clone()).await;

            assert_eq!(
                response["error"]["code"], code,
                "{method} {params}: {response}"
            );
            if code == -32602 {
                let message = response["error"]["message"].as_str().unwrap_or_default();
                assert!(
                    message.starts_with(&format!("invalid params for `{method}`: ")),
                    "{message:.120}"
                );
            }
        }
    }

    /// #749: a 1 MiB client string echoed in an error leaves the response
    /// within the message cap plus the envelope, the code unchanged.
    #[tokio::test]
    async fn test_oversized_client_strings_stay_bounded_in_error_responses() {
        const ENVELOPE: usize = 512;
        let workspace = tempfile::TempDir::new().unwrap();
        let root = workspace.path().display().to_string();
        let big = "Z".repeat(1 << 20);
        let hover = |file_path: String| {
            (
                "tools/call".to_owned(),
                serde_json::json!({
                    "name": "get_hover",
                    "arguments": {"file_path": file_path, "line": 1, "character": 1},
                }),
                -32602,
            )
        };
        let call =
            |method: &str, params: serde_json::Value, code: i64| (method.to_owned(), params, code);
        let rows = [
            hover(if cfg!(windows) {
                format!(r"C:\{big}")
            } else {
                format!("/{big}")
            }),
            hover(format!("{root}/{}", "a".repeat(5000))),
            hover(format!("{root}/{}", "a".repeat(300_000))),
            call(
                "resources/read",
                serde_json::json!({"uri": format!("lsp-diagnostics://{big}")}),
                -32602,
            ),
            call("resources/read", serde_json::json!({"uri": big}), -32602),
            call(
                "resources/read",
                serde_json::json!({"uri": format!("lsp-diagnostics:///{big}")}),
                -32602,
            ),
            call(
                "resources/subscribe",
                serde_json::json!({"uri": format!("lsp-diagnostics://{big}")}),
                -32602,
            ),
            call(
                "resources/unsubscribe",
                serde_json::json!({"uri": format!("lsp-diagnostics://{big}")}),
                -32602,
            ),
            call("resources/list", serde_json::json!({"cursor": big}), -32602),
            call(&format!("x/{big}"), serde_json::json!({}), -32601),
        ];
        for (index, (method, params, code)) in rows.into_iter().enumerate() {
            let (response, len) =
                request_over_the_wire(server_over(workspace.path()), &method, params).await;

            assert_eq!(response["error"]["code"], code, "{response}");
            assert!(
                len <= crate::util::MAX_ERROR_MESSAGE_CALLER_BYTES + ENVELOPE,
                "{len} bytes for {method:.40}"
            );
            // Rows 1 and 2 are file names whose error text depends on the OS.
            if !matches!(index, 1 | 2) {
                assert!(
                    response["error"]["message"]
                        .as_str()
                        .is_some_and(|message| message.contains(crate::util::TRUNCATION_MARKER)),
                    "no truncation marker in {:.200}",
                    response.to_string()
                );
            }
        }
    }

    /// #575: a malformed `file_path` is reported as `-32602` by the real tool
    /// dispatch (not only by the unit-level parsing and mapping tests): empty,
    /// NUL byte, and a path through a regular file.
    #[tokio::test]
    async fn test_get_hover_malformed_file_path_is_invalid_params_over_the_wire() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let file = temp_dir.path().join("main.rs");
        std::fs::write(&file, "fn main() {}").unwrap();
        let through_file = file.join("x");

        for bad in [
            String::new(),
            format!("{}\u{0}x", file.display()),
            through_file.display().to_string(),
        ] {
            let roots = WorkspaceRoots::from_paths(&[temp_dir.path().to_path_buf()]).unwrap();
            let mut translator = Translator::new();
            translator.set_workspace_roots(roots.clone());
            let server = McplsServer::new(
                Arc::new(translator),
                Arc::new(Mutex::new(NotificationCache::new())),
                roots,
                SubscriptionRegistry::new(),
                ProjectConfigStatus::NotIgnored,
                McpConfig::default(),
            );
            let arguments = serde_json::json!({"file_path": bad, "line": 1, "character": 1});

            let response = hover_over_the_wire(server, arguments).await;

            assert_eq!(response["error"]["code"], -32602, "{bad:?}: {response}");
        }
    }

    fn server_over(workspace: &Path) -> McplsServer {
        let roots = WorkspaceRoots::from_paths(&[workspace.to_path_buf()]).unwrap();
        let mut translator = Translator::new();
        translator.set_workspace_roots(roots.clone());
        McplsServer::new(
            Arc::new(translator),
            Arc::new(Mutex::new(NotificationCache::new())),
            roots,
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        )
    }

    /// #705: an argument name the tool does not declare is a parameter error
    /// (a tool-result error, like every parameter deserialization failure)
    /// naming the field and the accepted ones, before any handler runs, for
    /// each reproduction of the issue and for a nested item input.
    #[tokio::test]
    async fn test_unknown_tool_arguments_are_rejected_naming_the_field() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let file = temp_dir.path().join("main.rs").display().to_string();
        let item = serde_json::json!({
            "name": "f", "kind": 12, "uri": "file:///a.rs",
            "range": {"start": {"line": 1, "character": 1}, "end": {"line": 1, "character": 2}},
            "selectionRange": {"start": {"line": 1, "character": 1}, "end": {"line": 1, "character": 2}},
        });
        let mut nested = item.clone();
        nested["extra"] = true.into();
        let range = |extra: (&str, serde_json::Value)| {
            let mut arguments = serde_json::json!({
                "file_path": file, "start_line": 1, "start_character": 1,
                "end_line": 1, "end_character": 2,
            });
            arguments[extra.0] = extra.1;
            arguments
        };
        let cases = [
            (
                "get_code_actions",
                range(("kinds", serde_json::json!(["quickfix"]))),
                "kinds",
                "kind_filter",
            ),
            (
                "workspace_symbol_search",
                serde_json::json!({"query": "x", "kind": "function"}),
                "kind",
                "kind_filter",
            ),
            (
                "restart_server",
                serde_json::json!({"server_ids": ["rust"]}),
                "server_ids",
                "servers",
            ),
            (
                "get_hover",
                serde_json::json!({"file_path": file, "line": 1, "character": 1, "extra": 1}),
                "extra",
                "character",
            ),
            (
                "get_references",
                serde_json::json!({"file_path": file, "line": 1, "character": 1, "include": true}),
                "include",
                "include_declaration",
            ),
            (
                "get_incoming_calls",
                serde_json::json!({"item": nested}),
                "extra",
                "selectionRange",
            ),
        ];
        for (tool, arguments, unknown, accepted) in cases {
            let server = server_over(temp_dir.path());
            let params = serde_json::json!({"name": tool, "arguments": arguments});

            let response = tools_call_over_the_wire(server, params).await;

            assert_eq!(response["result"]["isError"], true, "{tool}: {response}");
            let message = response["result"]["content"][0]["text"].as_str().unwrap();
            assert!(
                message.contains(&format!("`{unknown}`")),
                "{tool}: {message}"
            );
            assert!(
                message.contains(&format!("`{accepted}`")),
                "{tool}: {message}"
            );
        }
    }

    /// #716: a client key or value of any length is bounded in the rejection.
    #[tokio::test]
    async fn test_over_long_argument_text_is_bounded_in_the_rejection() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let file = temp_dir.path().join("main.rs").display().to_string();
        let long_key = "k".repeat(2048);
        let cases = [
            serde_json::json!({"file_path": file, "line": 1, "character": 1, long_key.clone(): 1}),
            serde_json::json!({"file_path": file, "line": "z".repeat(1 << 20), "character": 1}),
        ];
        for arguments in cases {
            let params = serde_json::json!({"name": "get_hover", "arguments": arguments});

            let response = tools_call_over_the_wire(server_over(temp_dir.path()), params).await;

            assert_eq!(response["result"]["isError"], true, "{response}");
            let message = response["result"]["content"][0]["text"].as_str().unwrap();
            assert!(message.starts_with("failed to deserialize parameters:"));
            assert!(!message.contains(&long_key));
            assert!(message.len() <= crate::util::MAX_ERROR_MESSAGE_CALLER_BYTES + 64);
        }
    }

    /// #705: `_meta` and the other request-level fields sit beside `arguments`
    /// in `params`, so the strict argument types never see them.
    #[tokio::test]
    async fn test_request_meta_is_not_an_unknown_argument() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let file = temp_dir.path().join("main.rs").display().to_string();
        let params = serde_json::json!({
            "name": "get_hover",
            "arguments": {"file_path": file, "line": 1, "character": 1},
            "_meta": {"progressToken": "t"},
        });

        let response = tools_call_over_the_wire(server_over(temp_dir.path()), params).await;

        let message = response.to_string();
        assert!(!message.contains("unknown field"), "{message}");
    }

    /// #496 site 2 regression: a `SubscriptionError::LimitReached`, routed
    /// through `map_bridge_error` the same way `subscribe`'s handler now
    /// does, must classify as `INTERNAL_ERROR` (like `DocumentLimitExceeded`),
    /// not `INVALID_PARAMS` -- it fires on aggregate per-session tracker
    /// state, not this request's params, so it can succeed unchanged once
    /// other subscriptions are dropped.
    #[test]
    fn test_subscription_limit_reached_maps_to_internal_error() {
        let err: crate::error::Error =
            crate::bridge::resources::SubscriptionError::LimitReached.into();
        let mcp_err = map_bridge_error(err);
        assert_eq!(mcp_err.code, ErrorCode::INTERNAL_ERROR);
    }

    /// #499 regression: `unsubscribe`'s best-effort fallback to the raw
    /// request URI must still resolve to the entry `subscribe` created, even
    /// when canonicalizing the raw URI now fails because the file was
    /// deleted since subscribing. Without the alias recorded by
    /// `record_alias` at subscribe time, this fallback used to leak a capped
    /// subscription slot forever.
    #[tokio::test]
    #[cfg(unix)]
    async fn test_unsubscribe_resolves_stale_deleted_file_via_alias() {
        use std::fs;
        use std::os::unix::fs::symlink;

        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let base = temp_dir.path().canonicalize().unwrap();
        let real_dir = base.join("real");
        fs::create_dir(&real_dir).unwrap();
        let test_file = real_dir.join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        let link_dir = base.join("link");
        symlink(&real_dir, &link_dir).unwrap();
        let noncanonical = link_dir.join("test.rs");

        let roots = &WorkspaceRoots::from_paths(std::slice::from_ref(&base)).unwrap();
        let validated = roots
            .validate_blocking(&client_path(&noncanonical))
            .map(crate::bridge::WorkspacePath::into_path_buf)
            .unwrap();
        let raw_uri = make_uri(&noncanonical).unwrap();
        let canonical_uri = DiagnosticsResourceUri::resolve(&raw_uri, roots)
            .unwrap()
            .uri;
        assert_eq!(canonical_uri.as_str(), make_uri(&validated).unwrap());
        assert_ne!(raw_uri, canonical_uri.as_str());

        let subscriptions = ResourceSubscriptions::new();
        subscriptions
            .subscribe(canonical_uri.clone())
            .await
            .unwrap();
        subscriptions
            .record_alias(raw_uri.clone(), &canonical_uri)
            .await;

        // Delete the file (through the real path, not the symlink) so
        // canonicalizing the symlinked path at unsubscribe time fails.
        fs::remove_file(&test_file).unwrap();
        assert!(
            roots
                .validate_blocking(&client_path(&noncanonical))
                .map(crate::bridge::WorkspacePath::into_path_buf)
                .is_err()
        );

        // Mirrors `unsubscribe`'s handler: no canonical URI once
        // canonicalization fails, only the raw one.
        assert!(DiagnosticsResourceUri::resolve(&raw_uri, roots).is_err());
        assert!(subscriptions.unsubscribe(None, &raw_uri).await.is_some());
        assert!(!subscriptions.contains(&canonical_uri).await);
    }

    #[test]
    fn test_unsubscribe_resolution_failures_split_malformed_from_unresolvable() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let roots = WorkspaceRoots::from_paths(std::slice::from_ref(&base)).unwrap();

        let malformed = DiagnosticsResourceUri::resolve("file:///a.rs", &roots).unwrap_err();
        assert!(!malformed.is_unresolvable_resource(), "{malformed:?}");

        let missing = make_uri(&base.join("gone.rs")).unwrap();
        let deleted = DiagnosticsResourceUri::resolve(&missing, &roots).unwrap_err();
        assert!(deleted.is_unresolvable_resource(), "{deleted:?}");

        let outside_path = if cfg!(windows) {
            r"C:\definitely\outside.rs"
        } else {
            "/definitely/outside.rs"
        };
        let outside = make_uri(std::path::Path::new(outside_path)).unwrap();
        let escaped = DiagnosticsResourceUri::resolve(&outside, &roots).unwrap_err();
        assert!(escaped.is_unresolvable_resource(), "{escaped:?}");

        assert!(
            !crate::error::Error::PathToUri(std::path::PathBuf::from("/x"))
                .is_unresolvable_resource()
        );
    }

    /// subscribe cap enforced: after `MAX_SUBSCRIPTIONS` entries, the next call returns `Err`.
    #[tokio::test]
    async fn test_subscription_cap_enforced_in_handler_context() {
        use crate::bridge::resources::MAX_SUBSCRIPTIONS;

        let subscriptions = Arc::new(ResourceSubscriptions::new());
        for i in 0..MAX_SUBSCRIPTIONS {
            subscriptions
                .subscribe(DiagnosticsResourceUri::for_test(&format!(
                    "lsp-diagnostics:///file{i}.rs"
                )))
                .await
                .unwrap();
        }
        let over = subscriptions
            .subscribe(DiagnosticsResourceUri::for_test(
                "lsp-diagnostics:///overflow.rs",
            ))
            .await;
        assert!(over.is_err());
    }

    /// unsubscribing a URI that was never subscribed is a no-op (returns `false`, not an error).
    #[tokio::test]
    async fn test_unsubscribe_nonexistent_is_noop() {
        let subscriptions = Arc::new(ResourceSubscriptions::new());
        let missing = DiagnosticsResourceUri::for_test("lsp-diagnostics:///nonexistent.rs");
        let removed = subscriptions
            .unsubscribe(Some(&missing), missing.as_str())
            .await;
        assert!(removed.is_none());
    }

    /// `for_new_session` gives each HTTP session its own subscription state
    /// (#478): subscribing on one instance must not be visible to another.
    #[tokio::test]
    async fn test_for_new_session_isolates_subscriptions() {
        let server = create_test_server();
        let session_a = server.for_new_session();
        let session_b = server.for_new_session();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);

        session_a
            .context
            .session
            .subscribe_for_test(
                &DiagnosticsResourceUri::for_test("lsp-diagnostics:///a.rs"),
                super::super::Target::Channel(tx),
            )
            .await
            .unwrap();

        assert!(!session_a.context.session.state().is_empty().await);
        assert!(session_b.context.session.state().is_empty().await);
        assert!(server.context.session.state().is_empty().await);
    }

    /// A session leaves the shared registry once its `McplsServer` is
    /// dropped, without any explicit close-time bookkeeping (#478).
    #[tokio::test]
    async fn test_dropped_session_subscriptions_are_reclaimed() {
        let server = create_test_server();
        let registry = server.subscription_registry();
        {
            let session = server.for_new_session();
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            session
                .context
                .session
                .subscribe_for_test(
                    &DiagnosticsResourceUri::for_test("lsp-diagnostics:///a.rs"),
                    super::super::Target::Channel(tx),
                )
                .await
                .unwrap();
            assert_eq!(registry.live_sessions().len(), 1);
        }
        assert!(registry.live_sessions().is_empty());
    }

    fn listen_test_server() -> (McplsServer, tempfile::TempDir, String) {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let file = root.join("main.rs");
        std::fs::write(&file, "fn main() {}").unwrap();
        let uri = make_uri(&file).unwrap();
        let server = create_test_server_with_workspace_roots(
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
            WorkspaceRoots::from_paths(&[root]).unwrap(),
        );
        (server, dir, uri)
    }

    #[test]
    fn test_accepted_subscription_filter_is_always_some_and_syntax_only() {
        let server = create_test_server();
        let mut requested = SubscriptionFilter::new();
        let missing = crate::test_lsp::absolute_uri("no/such/file.rs");
        requested.resource_subscriptions = Some(vec![missing.clone(), "file:///bad.rs".to_owned()]);
        let accepted = server.accepted_subscription_filter(&requested).unwrap();
        assert_eq!(accepted.resource_subscriptions, Some(vec![missing]));

        requested.resource_subscriptions = Some(vec![
            "lsp-diagnostics:///a.rs".to_owned();
            MAX_SUBSCRIPTIONS + 1
        ]);
        let accepted = server.accepted_subscription_filter(&requested).unwrap();
        assert_eq!(accepted.resource_subscriptions, None);
    }

    #[tokio::test]
    async fn test_prepare_listen_rejects_oversized_request() {
        let (server, _dir, uri) = listen_test_server();
        let err = server
            .prepare_listen(&vec![uri.clone(); MAX_SUBSCRIPTIONS + 1], &[uri])
            .await
            .unwrap_err();
        assert_matches!(err, crate::error::Error::ListenFilterTooLarge { .. });
        assert_eq!(map_bridge_error(err).code, ErrorCode::INVALID_PARAMS);
    }

    #[tokio::test]
    async fn test_prepare_listen_rejects_oversized_total_bytes() {
        let (server, _dir, uri) = listen_test_server();
        let long = format!("lsp-diagnostics:///{}", "a".repeat(4096));
        let requested = vec![long; 100];
        let err = server.prepare_listen(&requested, &[uri]).await.unwrap_err();
        assert_matches!(err, crate::error::Error::ListenFilterTooLarge { .. });
    }

    #[tokio::test]
    async fn test_listen_join_error_maps_to_internal_error() {
        let handle = tokio::spawn(std::future::pending::<()>());
        handle.abort();
        let err = listen_join_error(handle.await.unwrap_err());
        assert_eq!(map_bridge_error(err).code, ErrorCode::INTERNAL_ERROR);
    }

    #[tokio::test]
    async fn test_prepare_listen_requested_but_none_accepted_fails() {
        let (server, _dir, _uri) = listen_test_server();
        let bad = "file:///bad.rs".to_owned();
        let err = server
            .prepare_listen(std::slice::from_ref(&bad), &[])
            .await
            .unwrap_err();
        assert_eq!(map_bridge_error(err).code, ErrorCode::INVALID_PARAMS);
    }

    #[tokio::test]
    async fn test_prepare_listen_without_requested_uris_takes_no_slot() {
        let (server, _dir, _uri) = listen_test_server();
        let registry = server.subscription_registry();
        let held: Vec<_> = (0..crate::bridge::resources::MAX_LISTEN_STREAMS)
            .map(|_| registry.try_reserve_listen().unwrap())
            .collect();
        assert!(server.prepare_listen(&[], &[]).await.unwrap().is_none());
        drop(held);
    }

    #[tokio::test]
    async fn test_prepare_listen_reports_exhaustion_as_retryable() {
        let (server, _dir, uri) = listen_test_server();
        let registry = server.subscription_registry();
        let _held: Vec<_> = (0..crate::bridge::resources::MAX_LISTEN_STREAMS)
            .map(|_| registry.try_reserve_listen().unwrap())
            .collect();
        let err = server
            .prepare_listen(std::slice::from_ref(&uri), std::slice::from_ref(&uri))
            .await
            .unwrap_err();
        assert_matches!(err, crate::error::Error::ListenStreamsExhausted { .. });
        assert_eq!(
            map_bridge_error(err).code,
            ErrorCode(crate::error::LISTEN_STREAMS_EXHAUSTED_ERROR_CODE)
        );
    }

    #[tokio::test]
    async fn test_prepare_listen_unresolvable_uris_fail_and_release_the_slot() {
        let (server, _dir, _uri) = listen_test_server();
        let missing = crate::test_lsp::absolute_uri("no/such/file.rs");
        let err = server
            .prepare_listen(
                std::slice::from_ref(&missing),
                std::slice::from_ref(&missing),
            )
            .await
            .unwrap_err();
        assert_eq!(map_bridge_error(err).code, ErrorCode::INVALID_PARAMS);
        let registry = server.subscription_registry();
        let held: Vec<_> = (0..crate::bridge::resources::MAX_LISTEN_STREAMS)
            .map(|_| registry.try_reserve_listen())
            .collect();
        assert!(held.iter().all(Result::is_ok), "the slot must be released");
    }

    #[tokio::test]
    async fn test_prepare_listen_resolves_valid_uris() {
        let (server, _dir, uri) = listen_test_server();
        let (_permit, uris) = server
            .prepare_listen(std::slice::from_ref(&uri), std::slice::from_ref(&uri))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(uris.canonical().count(), 1);
    }

    /// Where the sole `rust` server stands in a [`startup_fixture`].
    #[derive(Clone, Copy)]
    enum RustServerState {
        Starting,
        FailedToStart,
    }

    struct StartupFixture {
        server: McplsServer,
        rust_file: PathBuf,
        python_file: PathBuf,
        roots: WorkspaceRoots,
        _dir: tempfile::TempDir,
    }

    /// A server whose only configured language server (`rust`) is either
    /// still starting or failed to start; `.py` files have no route.
    fn startup_fixture(state: RustServerState) -> StartupFixture {
        use std::collections::{HashMap, HashSet};

        use crate::config::{ServerId, ToolRouter};
        use crate::error::{ServerSpawnFailure, StartupFailure};

        let dir = tempfile::TempDir::new().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let rust_file = root.join("main.rs");
        let python_file = root.join("script.py");
        std::fs::write(&rust_file, "fn main() {}").unwrap();
        std::fs::write(&python_file, "pass").unwrap();

        let id = ServerId::from_static("rust");
        let mut translator = Translator::new()
            .with_extensions(HashMap::from([
                (
                    FileExtension::from_static("rs"),
                    LanguageId::from_static("rust"),
                ),
                (
                    FileExtension::from_static("py"),
                    LanguageId::from_static("python"),
                ),
            ]))
            .with_router(ToolRouter::catch_all([(
                id.clone(),
                LanguageId::from_static("rust"),
            )]));
        translator
            .set_workspace_roots(WorkspaceRoots::from_paths(std::slice::from_ref(&root)).unwrap());
        match state {
            RustServerState::Starting => translator.set_expected_servers(HashSet::from([id])),
            RustServerState::FailedToStart => {
                translator.record_startup_failures(&[ServerSpawnFailure {
                    server_id: id,
                    language_id: LanguageId::from_static("rust"),
                    command: ServerCommand::from_static("rust-analyzer"),
                    reason: StartupFailure::Spawn(Arc::new(crate::error::Error::ServerNotFound {
                        command: crate::config::ServerCommand::from_static("rust-analyzer"),
                        io: std::io::Error::from(std::io::ErrorKind::NotFound),
                    })),
                }]);
                translator.rebind_router(&HashSet::new());
            }
        }
        let server = McplsServer::new(
            Arc::new(translator),
            Arc::new(Mutex::new(NotificationCache::new())),
            WorkspaceRoots::from_paths(std::slice::from_ref(&root)).unwrap(),
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        );
        StartupFixture {
            server,
            rust_file,
            python_file,
            roots: WorkspaceRoots::from_paths(&[root]).unwrap(),
            _dir: dir,
        }
    }

    async fn read_cached(
        fx: &StartupFixture,
        path: &Path,
    ) -> Result<Json<CachedDiagnosticsResponse>, McpError> {
        fx.server
            .get_cached_diagnostics(Parameters(CachedDiagnosticsParams {
                file_path: PathBuf::from(path.to_string_lossy().into_owned()),
            }))
            .await
    }

    /// The errors the cached-diagnostics tool and the resource read return
    /// for the fixture's Rust file.
    async fn cache_reader_errors(fx: &StartupFixture) -> [McpError; 2] {
        [
            expect_err(read_cached(fx, &fx.rust_file).await),
            expect_err(
                fx.server
                    .resource_diagnostics_response(&client_path(&fx.rust_file))
                    .await,
            ),
        ]
    }

    /// #545: a still-starting server is a retryable error on both cache
    /// readers, not an empty (apparently clean) list.
    #[tokio::test]
    async fn test_cache_readers_report_server_initializing() {
        let fx = startup_fixture(RustServerState::Starting);
        let expected = ErrorCode(crate::error::SERVER_INITIALIZING_ERROR_CODE);

        for err in cache_reader_errors(&fx).await {
            assert_eq!(err.code, expected);
        }
    }

    #[tokio::test]
    async fn test_workspace_diagnostics_distinguishes_initializing_and_failed_servers() {
        let call = || serde_json::json!({"name":"get_workspace_diagnostics","arguments":{"server":"rust"}});
        let starting = startup_fixture(RustServerState::Starting);
        let response = tools_call_over_the_wire(starting.server, call()).await;
        assert_eq!(
            response["error"]["code"],
            crate::error::SERVER_INITIALIZING_ERROR_CODE
        );
        assert_eq!(response["error"]["data"]["server_id"], "rust");

        let failed = startup_fixture(RustServerState::FailedToStart);
        let response = tools_call_over_the_wire(failed.server, call()).await;
        assert_eq!(
            response["result"]["structuredContent"],
            serde_json::json!({
                "server":"rust","status":"failed","truncated":false,"diagnostics":[],
                "failure": {
                    "reason": "provider_unavailable",
                    "retryable": false,
                    "next_action": "Check workspace status and provider logs before retrying the workspace diagnostic pull."
                }
            })
        );
    }

    /// #535: a server that failed to start is reported by both cache readers
    /// with the spawn failure's detail.
    #[tokio::test]
    async fn test_cache_readers_report_server_failed_to_start() {
        let fx = startup_fixture(RustServerState::FailedToStart);

        for err in cache_reader_errors(&fx).await {
            assert!(err.message.contains("rust-analyzer"), "{}", err.message);
            assert_ne!(
                err.code,
                ErrorCode(crate::error::SERVER_INITIALIZING_ERROR_CODE)
            );
        }
    }

    /// A file whose language has no configured server still reads as an empty
    /// cache: there is no server whose failure could be reported.
    #[tokio::test]
    async fn test_cache_readers_keep_empty_result_for_unrouted_language() {
        let fx = startup_fixture(RustServerState::FailedToStart);

        let tool = read_cached(&fx, &fx.python_file).await.unwrap();
        let resource = fx
            .server
            .resource_diagnostics_response(&client_path(fx.python_file))
            .await
            .unwrap();

        assert_eq!(tool.0.result.diagnostics.len(), 0);
        assert_eq!(resource.diagnostics.len(), 0);
    }

    fn register_listen(
        fx: &StartupFixture,
        files: &[&Path],
    ) -> (
        ListenRegistration,
        Arc<ListenUris>,
        tokio::sync::mpsc::Receiver<String>,
    ) {
        let accepted: Vec<String> = files.iter().map(|f| make_uri(f).unwrap()).collect();
        let uris = Arc::new(ListenUris::resolve(&accepted, &fx.roots));
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let registration = fx
            .server
            .subscription_registry()
            .try_reserve_listen()
            .unwrap()
            .register(Arc::clone(&uris), |_| Target::Channel(tx));
        (registration, uris, rx)
    }

    /// #535 listen: when every URI's server failed to start there is nothing
    /// to stream, so the listen errors and releases its slot.
    #[tokio::test]
    async fn test_listen_settle_errors_when_every_uri_failed_to_start() {
        let fx = startup_fixture(RustServerState::FailedToStart);
        let (registration, uris, _rx) = register_listen(&fx, &[&fx.rust_file]);

        let err = fx
            .server
            .settle_listen_startup_failures(registration, &uris)
            .await
            .unwrap_err();

        assert!(err.message.contains("rust-analyzer"), "{}", err.message);
        let registry = fx.server.subscription_registry();
        let held: Vec<_> = (0..crate::bridge::resources::MAX_LISTEN_STREAMS)
            .map(|_| registry.try_reserve_listen())
            .collect();
        assert!(held.iter().all(Result::is_ok), "the slot must be released");
    }

    /// A listen mixing a failed URI with a healthy one keeps streaming and
    /// publishes exactly the failed URI, so the client re-reads the error.
    #[tokio::test]
    async fn test_listen_settle_publishes_only_failed_uris_in_a_mixed_listen() {
        let fx = startup_fixture(RustServerState::FailedToStart);
        let (registration, uris, mut rx) = register_listen(&fx, &[&fx.rust_file, &fx.python_file]);

        let registration = fx
            .server
            .settle_listen_startup_failures(registration, &uris)
            .await
            .unwrap();

        let published = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(published, make_uri(&fx.rust_file).unwrap());
        assert!(rx.try_recv().is_err(), "the healthy URI must not publish");
        drop(registration);
    }

    /// A listen whose servers are merely starting streams as normal: updates
    /// follow once they register.
    #[tokio::test]
    async fn test_listen_settle_ignores_starting_servers() {
        let fx = startup_fixture(RustServerState::Starting);
        let (registration, uris, mut rx) = register_listen(&fx, &[&fx.rust_file]);

        let registration = fx
            .server
            .settle_listen_startup_failures(registration, &uris)
            .await
            .unwrap();

        assert!(rx.try_recv().is_err());
        drop(registration);
    }

    /// Server capabilities advertise resources support.
    #[tokio::test]
    async fn test_server_capabilities_include_resources() {
        let server = create_test_server();
        let info = server.get_info();
        assert!(info.capabilities.resources.is_some());
    }

    /// Dump the current tool surface to stdout so it can be captured into
    /// `tool_surface.json`. Not part of the regular suite.
    #[test]
    #[ignore = "run manually to (re)generate tool_surface.json"]
    fn dump_tool_surface() {
        let tools = McplsServer::build_tool_router(None).list_all();
        println!("{}", serde_json::to_string_pretty(&tools).unwrap());
    }

    /// Pins the client-visible tool surface (name, description, title,
    /// annotations, input schema) exposed by `build_tool_router(None).list_all()`.
    /// `serde_json::Value` comparison, not string comparison, so key
    /// order/whitespace drift doesn't cause false failures -- only an actual
    /// change to what an MCP client sees does.
    #[test]
    fn test_tool_surface_matches_golden_snapshot() {
        let tools = McplsServer::build_tool_router(None).list_all();
        let actual = serde_json::to_value(&tools).unwrap();
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("tool_surface.json")).unwrap();
        assert_eq!(
            actual, expected,
            "client-visible tool surface changed -- update tool_surface.json only if the \
             change is intentional"
        );
    }

    #[test]
    fn test_agent_tool_surface_matches_golden_snapshot() {
        let tools = McplsServer::build_profile_tool_router(None, ToolProfile::Agent).list_all();
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("tool_surface_agent.json")).unwrap();
        assert_eq!(serde_json::to_value(tools).unwrap(), expected);
    }

    /// Only the six enrichment tools declare `context`, with exactly the
    /// two closed values; `get_cached_diagnostics` must not.
    #[test]
    fn test_context_param_is_declared_only_on_enrichment_tools() {
        let tools = McplsServer::build_tool_router(None).list_all();
        let with_context: std::collections::BTreeSet<&str> = tools
            .iter()
            .filter(|tool| {
                tool.input_schema
                    .get("properties")
                    .is_some_and(|p| p.get("context").is_some())
            })
            .map(|tool| tool.name.as_ref())
            .collect();
        assert_eq!(
            with_context,
            std::collections::BTreeSet::from([
                "get_definition",
                "get_diagnostics",
                "get_references",
                "go_to_declaration",
                "go_to_implementation",
                "go_to_type_definition",
            ])
        );
        let schema = serde_json::to_string(
            &tools
                .iter()
                .find(|tool| tool.name == "get_references")
                .unwrap()
                .input_schema,
        )
        .unwrap();
        assert!(schema.contains("enclosing_symbol") && schema.contains("\"none\""));
    }

    /// `context` accepts its closed values (`symbol_source` only on the location
    /// tools), defaults to `none`, and rejects anything else before a handler runs.
    #[test]
    fn test_context_param_deserialization() {
        let base = |context: Option<&str>| {
            let mut value = serde_json::json!({"file_path": "/a.rs", "line": 1, "character": 1});
            if let Some(context) = context {
                value["context"] = context.into();
            }
            value
        };
        let parse = |value| serde_json::from_value::<NavigationParams>(value);

        assert_eq!(parse(base(None)).unwrap().context, LocationContext::None);
        assert_eq!(
            parse(base(Some("enclosing_symbol"))).unwrap().context,
            LocationContext::EnclosingSymbol
        );
        assert_eq!(
            parse(base(Some("symbol_source"))).unwrap().context,
            LocationContext::SymbolSource
        );
        assert!(parse(base(Some("bogus"))).is_err());
        assert!(serde_json::from_value::<ReferencesParams>(base(Some("bogus"))).is_err());
        assert!(
            serde_json::from_value::<DiagnosticsParams>(serde_json::json!({
                "file_path": "/a.rs",
                "context": "symbol_source",
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<DiagnosticsParams>(serde_json::json!({
                "file_path": "/a.rs",
                "context": "bogus",
            }))
            .is_err()
        );
    }

    /// Every tool advertises an `outputSchema`, i.e. every handler returns
    /// `Result<Json<T>, McpError>`.
    #[test]
    fn test_every_tool_has_output_schema() {
        let tools = McplsServer::build_tool_router(None).list_all();
        assert!(!tools.is_empty(), "no tools registered");

        for tool in &tools {
            assert!(
                tool.output_schema.is_some(),
                "tool `{}` has no output_schema",
                tool.name
            );
        }
    }

    /// MCP 2025 clients require explicit object roots on advertised schemas.
    #[tokio::test]
    async fn test_tool_schema_object_roots_over_mcp() {
        use crate::config::{DispatcherConfig, ServerConfig};
        use crate::dispatcher::Dispatcher;

        for (dispatcher_mode, tool_profile, prefix, expected_count) in [
            (false, ToolProfile::Agent, None, 38),
            (false, ToolProfile::Full, None, 41),
            (true, ToolProfile::Agent, None, 39),
            (true, ToolProfile::Full, None, 42),
            (true, ToolProfile::Agent, Some("test"), 39),
        ] {
            let mcp = McpConfig {
                tool_profile,
                tool_prefix: prefix.map(|prefix| prefix.parse().unwrap()),
                ..Default::default()
            };
            let mut server =
                create_test_server_with_mcp_config(ProjectConfigStatus::NotIgnored, mcp.clone());
            let dispatcher = dispatcher_mode.then(|| {
                Dispatcher::new(ServerConfig {
                    mcp,
                    dispatcher: Some(DispatcherConfig {
                        enabled: true,
                        ..Default::default()
                    }),
                    lsp_servers: Vec::new(),
                    ..Default::default()
                })
                .unwrap()
            });
            if let Some(dispatcher) = &dispatcher {
                server = server.with_dispatcher(dispatcher.clone());
            }
            let (listed, _) =
                request_over_the_wire(server, "tools/list", serde_json::json!({})).await;
            if let Some(dispatcher) = dispatcher {
                dispatcher.shutdown().await;
            }

            let tools = listed["result"]["tools"].as_array().unwrap();
            assert_eq!(tools.len(), expected_count);
            let workspace_status = prefix.map_or_else(
                || "get_workspace_status".to_owned(),
                |prefix| format!("{prefix}_get_workspace_status"),
            );
            let status = tools.iter().find(|tool| tool["name"] == workspace_status);
            if dispatcher_mode {
                let status = status.expect("dispatcher catalog is missing workspace status");
                assert_eq!(
                    status["outputSchema"]["type"], "object",
                    "{workspace_status}: outputSchema"
                );
            } else {
                assert!(status.is_none(), "{workspace_status}: standalone catalog");
            }
            for tool in tools {
                let name = &tool["name"];
                assert_eq!(tool["inputSchema"]["type"], "object", "{name}: inputSchema");
                if let Some(output) = tool.get("outputSchema") {
                    assert_eq!(output["type"], "object", "{name}: outputSchema");
                }
            }
        }
    }

    /// The composed result variants and tool removal are visible over MCP.
    #[tokio::test]
    async fn test_rename_proposal_surface_over_mcp() {
        let (listed, _) =
            request_over_the_wire(create_test_server(), "tools/list", serde_json::json!({})).await;
        let tools = listed["result"]["tools"].as_array().unwrap();
        assert!(!tools.iter().any(|tool| tool["name"] == "prepare_rename"));
        let rename = tools
            .iter()
            .find(|tool| tool["name"] == "rename_symbol")
            .unwrap();
        assert_eq!(rename["outputSchema"]["type"], "object");
        let output = rename["outputSchema"].to_string();
        for field in [
            "proposed",
            "not_renameable",
            "preparation",
            "position",
            "unsupported",
            "default_behavior",
        ] {
            assert!(
                output.contains(field),
                "missing rename schema field {field}"
            );
        }
        let (removed, _) = request_over_the_wire(create_test_server(), "tools/call", serde_json::json!({"name": "prepare_rename", "arguments": {"file_path": "/ws/a.rs", "line": 1, "character": 1}})).await;
        assert!(
            removed.get("error").is_some(),
            "removed tool must return an unknown-tool error: {removed}"
        );
    }

    #[tokio::test]
    async fn test_reference_files_reject_symbol_source_before_addressing() {
        use tokio::io::AsyncReadExt as _;

        let mut fixture = support_fixture(
            vec![(
                "rust",
                "rust",
                lsp_types::ServerCapabilities {
                    references_provider: Some(lsp_types::ReferencesProvider::Bool(true)),
                    document_symbol_provider: Some(lsp_types::DocumentSymbolProvider::Bool(true)),
                    ..Default::default()
                },
            )],
            McpConfig::default(),
        );
        let provider = &mut fixture.fake_servers[0].write_stdout;
        for mut arguments in [
            serde_json::json!({"file_path": fixture.file, "symbol_name": "missing"}),
            serde_json::json!({"symbol_target": {"file_path": fixture.file, "symbol_ref": "opaque"}}),
        ] {
            arguments["mode"] = serde_json::json!("files");
            arguments["context"] = serde_json::json!("symbol_source");
            let call = tools_call_over_the_wire(
                fixture.server.for_new_session(),
                serde_json::json!({"name": "get_references", "arguments": arguments}),
            );
            let reply = tokio::select! {
                biased;
                message = provider.read_u8() => panic!("unexpected LSP activity: {message:?}"),
                reply = call => reply,
            };
            assert_eq!(reply["error"]["code"], -32602);
            assert_eq!(
                reply["error"]["message"],
                "context:symbol_source requires mode:locations"
            );
        }
    }

    // ------------------------------------------------------------------
    // get_tool_support tests
    // ------------------------------------------------------------------

    const CAPABILITY_REFUSAL: &str = "does not support capability";

    /// `McpTool` must name exactly the tools the macro-generated router
    /// registers, so the report can neither omit nor invent a tool.
    #[test]
    fn test_mcp_tool_catalogue_matches_declared_router() {
        let mut declared: Vec<String> = McplsServer::unshaped_tool_router()
            .map
            .keys()
            .map(ToString::to_string)
            .collect();
        let mut catalogued: Vec<String> = McpTool::ALL
            .iter()
            .map(|tool| tool.name().to_string())
            .collect();
        declared.sort_unstable();
        catalogued.sort_unstable();
        assert_eq!(declared, catalogued);
    }

    /// Server advertising exactly `capability` (an `{}` options object where
    /// LSP has no boolean form, `true` otherwise), built from the LSP field
    /// name so it cross-checks `Capability::name` against `is_supported`.
    fn capabilities_advertising(capability: Capability) -> lsp_types::ServerCapabilities {
        let json = match capability {
            Capability::Completions | Capability::SignatureHelp => {
                serde_json::json!({ capability.as_str(): {} })
            }
            Capability::PrepareRename => {
                serde_json::json!({ "renameProvider": { "prepareProvider": true } })
            }
            Capability::WorkspaceDiagnostics => serde_json::json!({
                "diagnosticProvider": {"interFileDependencies": true, "workspaceDiagnostics": true}
            }),
            Capability::FileMove => serde_json::json!({
                "workspace": {"fileOperations": {"willRename": {"filters": [
                    {"scheme": "file", "pattern": {"glob": "**/*.{RS,TS}", "matches": "file", "options": {"ignoreCase": true}}}
                ]}}}
            }),
            _ => serde_json::json!({ capability.as_str(): true }),
        };
        serde_json::from_value(json).unwrap()
    }

    struct SupportFixture {
        server: McplsServer,
        dir: tempfile::TempDir,
        file: PathBuf,
        fake_servers: Vec<crate::test_lsp::FakeServer>,
    }

    #[rstest::rstest]
    #[case(None)]
    #[case(Some(27))]
    #[tokio::test]
    async fn file_move_preview_returns_the_provider_edit_over_mcp(#[case] version: Option<i32>) {
        use serde_json::json;

        use crate::test_lsp::{read_framed_message, write_response};

        let mut fixture = support_fixture(
            vec![(
                "rust",
                "rust",
                capabilities_advertising(Capability::FileMove),
            )],
            McpConfig {
                tool_prefix: Some("local".parse().unwrap()),
                ..Default::default()
            },
        );
        let (listed, _) =
            request_over_the_wire(fixture.server.for_new_session(), "tools/list", json!({})).await;
        let tool = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "local_preview_file_move")
            .unwrap();
        let version_schema = &tool["outputSchema"]["$defs"]["SuppliedVersion"];
        assert_eq!(version_schema["required"], json!(["version"]));
        assert_eq!(
            version_schema["properties"]["version"]["type"],
            json!(["integer", "null"])
        );

        let canonical_root = dunce::canonicalize(fixture.dir.path()).unwrap();
        let original = std::fs::read(&fixture.file).unwrap();
        let destination = canonical_root.join("moved #1.txt");
        let old_uri = crate::bridge::path_to_uri(&canonical_root.join("a.rs")).unwrap();
        let new_uri = crate::bridge::path_to_uri(&destination).unwrap();
        let importer = canonical_root.join("main.rs");
        let importer_source = "mod a;\n";
        std::fs::write(&importer, importer_source).unwrap();
        let importer_uri = crate::bridge::path_to_uri(&importer).unwrap();
        let mut fake = fixture.fake_servers.pop().unwrap();

        let arguments = json!({
            "name": "local_preview_file_move",
            "arguments": {"file_path": fixture.file, "new_file_path": destination, "full": true}
        });
        let call = tools_call_over_the_wire(fixture.server.for_new_session(), arguments);
        let response = async {
            let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
            let request = loop {
                let message = read_framed_message(&mut wire).await;
                if message.get("id").is_some() {
                    break message;
                }
                assert_ne!(message["method"], "workspace/didRenameFiles");
            };
            assert_eq!(request["method"], "workspace/willRenameFiles");
            assert_eq!(
                request["params"],
                json!({"files": [{"oldUri": old_uri, "newUri": new_uri}]})
            );
            assert!(new_uri.as_ref().ends_with("/moved%20%231.txt"));
            write_response(
                &mut fake.read_half_stdin,
                &request["id"],
                json!({"documentChanges": [{
                    "textDocument": {"uri": importer_uri, "version": version},
                    "edits": [{
                        "range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 5}},
                        "newText": "moved"
                    }]
                }]}),
            ).await;
        };
        let (reply, ()) = tokio::join!(call, response);
        let proposal = &reply["result"]["structuredContent"];
        assert_eq!(proposal["changes"][0]["uri"], importer_uri.as_ref());
        assert_eq!(proposal["changes"][0]["edit_count"], 1);
        assert_eq!(proposal["changes"][0]["analysis_freshness"], "unknown");
        assert_eq!(
            proposal["changes"][0]["supplied_version"],
            json!({"version": version})
        );
        assert_eq!(proposal["changes"][0]["preview"]["status"], "complete");
        assert_eq!(
            proposal["changes"][0]["edits"][0],
            json!({
                "range": {"start": {"line": 1, "character": 5}, "end": {"line": 1, "character": 6}},
                "new_text": "moved"
            })
        );
        assert!(proposal.get("dropped").is_none());
        assert_eq!(std::fs::read(&fixture.file).unwrap(), original);
        assert_eq!(std::fs::read_to_string(importer).unwrap(), importer_source);
        assert!(!destination.exists());
    }

    #[tokio::test]
    async fn file_move_preview_surfaces_provider_cancellation_over_mcp() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use serde_json::json;

        use crate::test_lsp::{read_framed_message, write_error_response, write_response};

        let mut fixture = support_fixture(
            vec![(
                "rust",
                "rust",
                capabilities_advertising(Capability::FileMove),
            )],
            McpConfig::default(),
        );
        let mut fake = fixture.fake_servers.pop().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let observed = count.clone();
        let responder = tokio::spawn(async move {
            let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
            loop {
                let message = read_framed_message(&mut wire).await;
                if message["method"] != "workspace/willRenameFiles" {
                    continue;
                }
                let id = &message["id"];
                if observed.fetch_add(1, Ordering::Relaxed) == 0 {
                    write_error_response(
                        &mut fake.read_half_stdin,
                        id,
                        -32802,
                        "provider cancelled move",
                    )
                    .await;
                } else {
                    write_response(&mut fake.read_half_stdin, id, serde_json::Value::Null).await;
                    break;
                }
            }
        });
        let reply = tools_call_over_the_wire(
            fixture.server.for_new_session(),
            json!({"name": "preview_file_move", "arguments": {
                "file_path": fixture.file,
                "new_file_path": fixture.file.with_file_name("moved.rs")
            }}),
        )
        .await;
        responder.abort();
        assert_eq!(count.load(Ordering::Relaxed), 1, "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("provider cancelled move")),
            "{reply}"
        );
    }

    #[rstest::rstest]
    #[case(None, true)]
    #[case(Some(crate::config::LocationFormat::Relative), true)]
    #[case(Some(crate::config::LocationFormat::Relative), false)]
    #[tokio::test]
    async fn definition_wire_preserves_absolute_uris_or_round_trips_relative_locations(
        #[case] location_format: Option<crate::config::LocationFormat>,
        #[case] include_internal: bool,
    ) {
        use serde_json::json;

        use crate::test_lsp::{read_framed_message, write_response};

        let mut fixture = support_fixture(
            vec![(
                "rust",
                "rust",
                capabilities_advertising(Capability::Definition),
            )],
            McpConfig {
                location_format: location_format.unwrap_or_default(),
                ..McpConfig::default()
            },
        );
        let root = dunce::canonicalize(fixture.dir.path()).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let internal_uri = url::Url::from_file_path(root.join("two words.rs")).unwrap();
        let external_uri = url::Url::from_file_path(outside.path().join("dependency.rs")).unwrap();
        let expected = if include_internal {
            vec![internal_uri.as_str(), external_uri.as_str()]
        } else {
            vec![external_uri.as_str()]
        };
        let payload =
            json!(expected.iter().map(|uri| json!({
            "uri": uri,
            "range": { "start": {"line":0,"character":0}, "end": {"line":0,"character":1} }
        })).collect::<Vec<_>>());
        let mut fake = fixture.fake_servers.pop().unwrap();
        let responder = tokio::spawn(async move {
            let mut reader = tokio::io::BufReader::new(&mut fake.write_stdout);
            assert_eq!(
                read_framed_message(&mut reader).await["method"],
                "textDocument/didOpen"
            );
            let request = read_framed_message(&mut reader).await;
            assert_eq!(request["method"], "textDocument/definition");
            write_response(&mut fake.read_half_stdin, &request["id"], payload).await;
        });

        let response = tools_call_over_the_wire(
            fixture.server,
            json!({
                "name": "get_definition",
                "arguments": {"file_path": fixture.file, "line": 1, "character": 1}
            }),
        )
        .await;
        responder.await.unwrap();
        let result = &response["result"]["structuredContent"];
        let locations = result["locations"].as_array().unwrap();
        assert_eq!(locations.len(), expected.len(), "{response}");
        let uris: Vec<_> = locations
            .iter()
            .map(|item| item["uri"].as_str().unwrap())
            .collect();
        if location_format.is_some() && include_internal {
            let base = url::Url::from_directory_path(&root).unwrap();
            assert_eq!(result["workspace_root"], base.as_str());
            assert_eq!(uris[0], "two%20words.rs");
            assert_eq!(base.join(uris[0]).unwrap().as_str(), expected[0]);
            assert_eq!(uris[1], expected[1]);
        } else {
            assert!(result.get("workspace_root").is_none(), "{result}");
            assert_eq!(uris, expected);
        }
    }

    /// One live (registered, non-dead) catch-all server per `(id, language,
    /// capabilities)` entry, behind a real workspace file `a.rs`.
    fn support_fixture(
        servers: Vec<(&str, &str, lsp_types::ServerCapabilities)>,
        mcp: McpConfig,
    ) -> SupportFixture {
        use crate::config::{LanguageId, ServerId, ToolRouter};
        use crate::lsp::LspServer;
        use crate::test_lsp::fake_lsp_client;

        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("a.rs");
        std::fs::write(&file, "fn main() {}").unwrap();
        let mut translator = Translator::new()
            .with_router(ToolRouter::catch_all(servers.iter().map(
                |(id, language, _)| {
                    (
                        ServerId::new(*id).unwrap(),
                        LanguageId::new(*language).unwrap(),
                    )
                },
            )))
            .with_extensions(
                std::collections::HashMap::from([
                    (
                        FileExtension::from_static("rs"),
                        LanguageId::from_static("rust"),
                    ),
                    (
                        FileExtension::from_static("py"),
                        LanguageId::from_static("python"),
                    ),
                ])
                .into_iter()
                .chain(servers.iter().map(|(_, language, _)| {
                    (
                        FileExtension::new(*language).unwrap(),
                        LanguageId::new(*language).unwrap(),
                    )
                }))
                .collect::<std::collections::HashMap<_, _>>(),
            );
        translator
            .set_workspace_roots(WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap());
        let mut fake_servers = Vec::new();
        for (id, _, caps) in servers {
            let (client, fake) = fake_lsp_client();
            translator.register_client(ServerId::new(id).unwrap(), client.clone());
            translator.register_server(
                ServerId::new(id).unwrap(),
                LspServer::new_for_test_with_client(
                    caps,
                    lsp_types::PositionEncodingKind::UTF16,
                    client,
                ),
            );
            fake_servers.push(fake);
        }
        let server = McplsServer::new(
            Arc::new(translator),
            Arc::new(Mutex::new(NotificationCache::new())),
            WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap(),
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            mcp,
        );
        SupportFixture {
            server,
            dir,
            file,
            fake_servers,
        }
    }

    /// Calls the real handler for `tool` with canned params against `file`,
    /// discarding the payload. The exhaustive match makes a new `McpTool`
    /// variant fail to compile until it is wired into the parity matrix.
    #[expect(
        clippy::too_many_lines,
        reason = "one arm per tool; splitting would only scatter the exhaustive match"
    )]
    async fn call_tool(server: &McplsServer, tool: McpTool, file: &Path) -> Result<(), McpError> {
        let file_path = file.to_str().unwrap().to_string();
        let position = || PositionParams {
            file_path: PathBuf::from(file_path.clone()),
            line: 1,
            character: 1,
        };
        let range = || RangeParams {
            start_line: 1,
            start_character: 1,
            end_line: 1,
            end_character: 2,
        };
        let item = || {
            let uri = url::Url::from_file_path(file).unwrap().to_string();
            let range = serde_json::json!({
                "start": {"line": 1, "character": 1},
                "end": {"line": 1, "character": 10}
            });
            CallHierarchyCallsParams::Item {
                item: serde_json::from_value(serde_json::json!({
                    "name": "f", "kind": 12, "uri": uri,
                    "range": range, "selectionRange": range
                }))
                .unwrap(),
            }
        };
        let type_item = || {
            let uri = url::Url::from_file_path(file).unwrap().to_string();
            let at = |character| crate::bridge::Position2D::at(1, character);
            TypeHierarchyWalkParams::Item {
                item: crate::bridge::HierarchyItem {
                    name: "T".to_string(),
                    kind: 5,
                    detail: None,
                    uri: uri.into(),
                    range: crate::bridge::Range {
                        start: at(1),
                        end: at(11),
                    },
                    selection_range: crate::bridge::Range {
                        start: at(1),
                        end: at(2),
                    },
                    data: None,
                    out_of_workspace: false,
                },
            }
        };
        match tool {
            McpTool::GetSymbolContext => server
                .get_symbol_context(Parameters(crate::mcp::tools::SymbolContextParams {
                    call_path_filter: None,
                    target: position().into(),
                    resolve: crate::mcp::tools::ContextResolve::Direct,
                    sections: vec!["source".into()],
                }))
                .await
                .map(|_| ()),
            McpTool::GetHover => server
                .get_hover(Parameters(position().into()))
                .await
                .map(|_| ()),
            McpTool::GetDefinition => server
                .get_definition(Parameters(position().into()))
                .await
                .map(|_| ()),
            McpTool::GetReferences => server
                .get_references(Parameters(ReferencesParams {
                    include_targets: false,
                    options: crate::bridge::ReferenceOptions::default(),
                    target: position().into(),
                    include_declaration: false,
                    context: crate::bridge::LocationContext::None,
                }))
                .await
                .map(|_| ()),
            McpTool::GetDiagnostics => server
                .get_diagnostics(Parameters(DiagnosticsParams {
                    file_path: PathBuf::from(file_path.clone()),
                    context: ResultContext::None,
                    include_related: false,
                }))
                .await
                .map(|_| ()),
            McpTool::GetWorkspaceDiagnostics => server
                .get_workspace_diagnostics(Parameters(WorkspaceDiagnosticsParams {
                    server: crate::config::ServerId::from_static("rust"),
                    directory_path: None,
                }))
                .await
                .map(|_| ()),
            McpTool::DiagnosticsDelta => server
                .diagnostics_delta(Parameters(
                    serde_json::json!({"file_path":file_path,"action":"capture"})
                        .as_object()
                        .unwrap()
                        .clone(),
                ))
                .await
                .map(|_| ()),
            McpTool::RenameSymbol => server
                .rename_symbol(Parameters(RenameParams {
                    full: true,
                    target: position().into(),
                    new_name: NewName::new("renamed").unwrap(),
                }))
                .await
                .map(|_| ()),
            McpTool::PreviewFileMove => server
                .preview_file_move(Parameters(PreviewFileMoveParams {
                    file_path: file.to_path_buf(),
                    new_file_path: file.with_file_name("moved.rs"),
                    full: false,
                }))
                .await
                .map(|_| ()),
            McpTool::GetCompletions => server
                .get_completions(Parameters(CompletionsParams {
                    position: position(),
                    trigger: None,
                    limit: 20,
                    include_documentation: false,
                    include_completion_refs: false,
                }))
                .await
                .map(|_| ()),
            McpTool::ResolveCompletion => server
                .resolve_completion(Parameters(ResolveCompletionParams {
                    file_path: file.to_path_buf(),
                    completion_ref: "unavailable".to_owned(),
                }))
                .await
                .map(|_| ()),
            McpTool::GetDocumentSymbols => server
                .get_document_symbols(Parameters(DocumentSymbolsParams {
                    file_path: PathBuf::from(file_path.clone()),
                }))
                .await
                .map(|_| ()),
            McpTool::GetDocumentOutline => server
                .get_document_outline(Parameters(DocumentOutlineParams {
                    include_targets: false,
                    file_path: PathBuf::from(file_path.clone()),
                    query: None,
                    kind_filter: None,
                    offset: 0,
                    limit: 100,
                    source_revision: None,
                }))
                .await
                .map(|_| ()),
            McpTool::FormatDocument => server
                .format_document(Parameters(FormatDocumentParams {
                    full: true,
                    file_path: PathBuf::from(file_path.clone()),
                    tab_size: crate::bridge::TabSize::default(),
                    insert_spaces: true,
                }))
                .await
                .map(|_| ()),
            McpTool::WorkspaceSymbolSearch => server
                .search_workspace_symbols(
                    WorkspaceSymbolParams {
                        include_targets: false,
                        query: "main".to_string(),
                        kind_filter: None,
                        limit: 10,
                    },
                    None,
                )
                .await
                .map(|_| ()),
            McpTool::GetCodeActions => server
                .get_code_actions(Parameters(CodeActionsParams {
                    full: true,
                    file_path: PathBuf::from(file_path.clone()),
                    range: range(),
                    kind_filter: None,
                }))
                .await
                .map(|_| ()),
            McpTool::GetIncomingCalls => server
                .get_incoming_calls_with_origin(Parameters(item().into()), None, None)
                .await
                .map(|_| ()),
            McpTool::GetCallGraph => server
                .get_call_graph_with_origin(
                    super::super::tools::CallGraphParams {
                        call_path_filter: None,
                        target: item(),
                        direction: crate::bridge::CallGraphDirection::Outgoing,
                        depth: 2,
                        max_nodes: 30,
                    },
                    None,
                    false,
                )
                .await
                .map(|_| ()),
            McpTool::GetOutgoingCalls => server
                .get_outgoing_calls_with_origin(Parameters(item().into()), None, None)
                .await
                .map(|_| ()),
            McpTool::PrepareTypeHierarchy => server
                .prepare_type_hierarchy(Parameters(position()))
                .await
                .map(|_| ()),
            McpTool::GetSupertypes => server
                .get_supertypes_with_origin(Parameters(type_item()), None)
                .await
                .map(|_| ()),
            McpTool::GetSubtypes => server
                .get_subtypes_with_origin(Parameters(type_item()), None)
                .await
                .map(|_| ()),
            McpTool::GetDocumentHighlights => server
                .get_document_highlights(Parameters(position()))
                .await
                .map(|_| ()),
            McpTool::GetFoldingRanges => server
                .get_folding_ranges(Parameters(FoldingRangesParams {
                    file_path: PathBuf::from(file_path.clone()),
                    kind: KindFilterInput::default(),
                }))
                .await
                .map(|_| ()),
            McpTool::GetSelectionRanges => server
                .get_selection_ranges(Parameters(position()))
                .await
                .map(|_| ()),
            McpTool::FormatRange => server
                .format_range(Parameters(FormatRangeParams {
                    full: true,
                    file_path: PathBuf::from(file_path.clone()),
                    range: range(),
                    tab_size: crate::bridge::TabSize::default(),
                    insert_spaces: true,
                }))
                .await
                .map(|_| ()),
            McpTool::GetCachedDiagnostics => server
                .get_cached_diagnostics(Parameters(CachedDiagnosticsParams {
                    file_path: PathBuf::from(file_path.clone()),
                }))
                .await
                .map(|_| ()),
            McpTool::GetServerLogs => server
                .get_server_logs(Parameters(ServerLogsParams {
                    limit: 1,
                    min_level: None,
                }))
                .await
                .map(|_| ()),
            McpTool::GetServerMessages => server
                .get_server_messages(Parameters(ServerMessagesParams { limit: 1 }))
                .await
                .map(|_| ()),
            McpTool::GetSignatureHelp => server
                .get_signature_help(Parameters(position()))
                .await
                .map(|_| ()),
            McpTool::GoToImplementation => server
                .go_to_implementation(Parameters(position().into()))
                .await
                .map(|_| ()),
            McpTool::GoToDeclaration => server
                .go_to_declaration(Parameters(position().into()))
                .await
                .map(|_| ()),
            McpTool::GoToTypeDefinition => server
                .go_to_type_definition(Parameters(position().into()))
                .await
                .map(|_| ()),
            McpTool::GetInlayHints => server
                .get_inlay_hints_in_workspace(
                    InlayHintsParams {
                        include_targets: false,
                        file_path: PathBuf::from(file_path.clone()),
                        range: range(),
                    },
                    None,
                )
                .await
                .map(|_| ()),
            McpTool::ResolveInlayHint => server
                .resolve_inlay_hint_in_workspace(
                    ResolveInlayHintParams {
                        file_path: file.to_path_buf(),
                        hint_ref: "unavailable".to_owned(),
                    },
                    None,
                )
                .await
                .map(|_| ()),
            McpTool::GetToolSupport => server
                .get_tool_support(Parameters(ToolSupportParams::default()))
                .await
                .map(|_| ()),
            // Invalid feedback exercises the local handler without writing to
            // the user's state directory during the capability parity matrix.
            McpTool::FeedbackAdd => server
                .feedback_add(Parameters(
                    serde_json::from_value(
                        serde_json::json!({"operation":"", "observation":"test"}),
                    )
                    .unwrap(),
                ))
                .await
                .map(|_| ()),
            McpTool::FeedbackList => server
                .feedback_list(Parameters(
                    serde_json::from_value(serde_json::json!({"limit":0})).unwrap(),
                ))
                .await
                .map(|_| ()),
            McpTool::FeedbackResolve => server
                .feedback_resolve(Parameters(
                    serde_json::from_value(
                        serde_json::json!({"feedback_id":"", "resolution":"test"}),
                    )
                    .unwrap(),
                ))
                .await
                .map(|_| ()),
            McpTool::FeedbackReopen => server
                .feedback_reopen(Parameters(
                    serde_json::from_value(serde_json::json!({"feedback_id":""})).unwrap(),
                ))
                .await
                .map(|_| ()),
            McpTool::RestartServer => server
                .restart_server(Parameters(
                    serde_json::from_value(serde_json::json!({"servers": ["unconfigured"]}))
                        .unwrap(),
                ))
                .await
                .map(|_| ())
                .map_err(|failure| match failure {
                    ToolFailure::Protocol(error) => error,
                    ToolFailure::Stopped(stop) => panic!("unexpected stop: {stop}"),
                }),
        }
    }

    /// The report and enforcement must agree for every tool under every
    /// single-capability server: a tool is reported `capability_not_advertised`
    /// iff its real handler is refused with `CapabilityNotSupported`.
    /// Advertising one capability at a time (plus none) is what catches a
    /// tool mapped to the wrong `ToolKind`, which an empty-capability table
    /// cannot. The client is live because `respawn_if_dead` runs before
    /// `require_capability`; tools passing the gate then fail on the silent
    /// fake server, which is irrelevant to the comparison.
    #[tokio::test(start_paused = true)]
    async fn test_tool_support_report_matches_enforcement_for_every_capability() {
        use crate::bridge::RouteSupport;

        let advertised_cases = std::iter::once(None).chain(Capability::ALL.map(Some));
        for advertised in advertised_cases {
            let caps = advertised.map_or_else(
                lsp_types::ServerCapabilities::default,
                capabilities_advertising,
            );
            let fixture =
                support_fixture(vec![("rust", "rust", caps.clone())], McpConfig::default());
            let snapshot = fixture.server.context.translator.tool_support_snapshot();

            for tool in McpTool::ALL {
                let refused = call_tool(&fixture.server, tool, &fixture.file)
                    .await
                    .is_err_and(|e| e.message.contains(CAPABILITY_REFUSAL));
                let (reported, expected_refusal) = match tool.spec().backend {
                    ToolBackend::Local => (None, false),
                    ToolBackend::Document(kind) => (
                        Some(snapshot.document_support_gated(
                            &LanguageId::from_static("rust"),
                            kind,
                            tool.capability(),
                        )),
                        tool.capability()
                            .is_some_and(|cap| !cap.is_supported(&caps)),
                    ),
                    ToolBackend::Workspace(kind) => (
                        Some(snapshot.workspace_support(kind)),
                        tool.capability()
                            .is_some_and(|cap| !cap.is_supported(&caps)),
                    ),
                    // The named workspace pull reports unsupported in its typed response.
                    ToolBackend::WorkspaceDiagnostics => continue,
                };
                let report_says_refused =
                    matches!(reported, Some(RouteSupport::CapabilityNotAdvertised { .. }));
                assert_eq!(
                    refused,
                    report_says_refused,
                    "{} with only {advertised:?} advertised: handler refused={refused}, \
                     report={reported:?}",
                    tool.name()
                );
                assert_eq!(
                    refused,
                    expected_refusal,
                    "{} with only {advertised:?} advertised",
                    tool.name()
                );
                assert!(
                    !matches!(
                        reported,
                        Some(RouteSupport::Initializing | RouteSupport::NoServer)
                    ),
                    "{} reported {reported:?} for a live server",
                    tool.name()
                );
            }
        }
    }

    async fn report_json(server: &McplsServer, file_path: Option<PathBuf>) -> serde_json::Value {
        let text = server
            .get_tool_support(Parameters(ToolSupportParams { file_path }))
            .await
            .unwrap();
        serde_json::to_value(&text.0).unwrap()
    }

    fn tool_entry<'a>(report: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
        report["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("tool `{name}` missing from report"))
    }

    #[tokio::test]
    async fn test_get_tool_support_distinguishes_all_some_none_and_always() {
        let hover = lsp_types::ServerCapabilities {
            hover_provider: Some(lsp_types::HoverProvider::Bool(true)),
            ..Default::default()
        };
        let fixture = support_fixture(
            vec![
                ("rust-srv", "rust", hover),
                ("py-srv", "python", lsp_types::ServerCapabilities::default()),
            ],
            McpConfig::default(),
        );
        let report = report_json(&fixture.server, None).await;

        assert_eq!(report["languages"], serde_json::json!(["python", "rust"]));
        assert_eq!(report["tools"].as_array().unwrap().len(), 38);

        let hover = tool_entry(&report, "get_hover");
        assert_eq!(hover["coverage"], "some");
        assert_eq!(
            hover["routes"],
            serde_json::json!([
                {"languages": ["python"], "status": "capability_not_advertised",
                 "server": "py-srv", "capability": "hoverProvider"},
                {"languages": ["rust"], "status": "supported", "server": "rust-srv"},
            ])
        );

        let diagnostics = tool_entry(&report, "get_diagnostics");
        assert_eq!(diagnostics["coverage"], "all");
        assert_eq!(
            diagnostics["routes"],
            serde_json::json!([
                {"languages": ["python"], "status": "push_only", "server": "py-srv"},
                {"languages": ["rust"], "status": "push_only", "server": "rust-srv"},
            ]),
            "servers advertising no diagnosticProvider answer from the push cache"
        );

        let workspace = tool_entry(&report, "workspace_symbol_search");
        assert_eq!(workspace["coverage"], "none");
        assert!(workspace["routes"][0].get("languages").is_none());

        let logs = tool_entry(&report, "get_server_logs");
        assert_eq!(logs["coverage"], "always");
        assert!(logs.get("routes").is_none());
    }

    #[tokio::test]
    async fn test_get_tool_support_file_path_restricts_languages() {
        let fixture = support_fixture(
            vec![
                ("rust-srv", "rust", lsp_types::ServerCapabilities::default()),
                ("py-srv", "python", lsp_types::ServerCapabilities::default()),
            ],
            McpConfig::default(),
        );
        let response = tools_call_over_the_wire(
            fixture.server.for_new_session(),
            serde_json::json!({"name": "get_tool_support", "arguments": {"file_path": fixture.file}}),
        )
        .await;
        let report = &response["result"]["structuredContent"];
        assert_eq!(report["languages"], serde_json::json!(["rust"]));
        assert_eq!(
            tool_entry(report, "get_hover")["coverage_scope"],
            "language"
        );
        assert_eq!(
            tool_entry(report, "get_server_logs")["coverage_scope"],
            "local"
        );
        let diagnostics = tool_entry(report, "get_workspace_diagnostics");
        assert_eq!(diagnostics["coverage_scope"], "workspace");
        assert_eq!(diagnostics["coverage"], "none");
        assert_eq!(
            diagnostics["routes"],
            serde_json::json!([
                {"server":"rust-srv","languages":["rust"],"status":"capability_not_advertised",
                 "capability":"diagnosticProvider.workspaceDiagnostics"},
                {"server":"py-srv","languages":["python"],"status":"capability_not_advertised",
                 "capability":"diagnosticProvider.workspaceDiagnostics"}
            ])
        );

        let outside = fixture
            .server
            .get_tool_support(Parameters(ToolSupportParams {
                file_path: Some(PathBuf::from("/definitely/not/in/workspace.rs")),
            }))
            .await;
        assert!(outside.is_err());
        drop(fixture.dir);
    }

    #[tokio::test]
    async fn test_get_tool_support_uses_prefixed_tool_names() {
        let mcp = McpConfig {
            tool_prefix: Some("p".parse().unwrap()),
            ..McpConfig::default()
        };
        let fixture = support_fixture(
            vec![("rust", "rust", lsp_types::ServerCapabilities::default())],
            mcp,
        );
        let report = report_json(&fixture.server, None).await;
        assert_eq!(tool_entry(&report, "p_get_hover")["coverage"], "none");
    }

    /// #676: the languages are those a file can be detected as through the
    /// map built from the config, among them an extensionless name and the
    /// derived `typescriptreact`.
    #[tokio::test]
    async fn test_get_tool_support_lists_languages_through_the_config_built_map() {
        use crate::config::{ServerConfig, ToolRouter};

        let config: ServerConfig = toml::from_str(
            r#"
            [[lsp_servers]]
            language_id = "typescript"
            command = "typescript-language-server"
            file_patterns = ["**/*.ts", "**/*.tsx"]

            [[lsp_servers]]
            language_id = "make"
            command = "make-lsp"
            file_patterns = ["**/Makefile", "**/*.mk"]
            "#,
        )
        .unwrap();
        let translator = Translator::new()
            .with_extensions(config.build_effective_language_map())
            .with_router(ToolRouter::from_configs(config.lsp_servers.iter()).unwrap());
        let dir = tempfile::TempDir::new().unwrap();
        let server = McplsServer::new(
            Arc::new(translator),
            Arc::new(Mutex::new(NotificationCache::new())),
            WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap(),
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        );

        let report = report_json(&server, None).await;

        assert_eq!(
            report["languages"],
            serde_json::json!(["make", "typescript", "typescriptreact"])
        );
    }

    #[tokio::test]
    async fn test_get_tool_support_with_nothing_configured_reports_no_languages() {
        let server = create_test_server();
        let report = report_json(&server, None).await;
        assert_eq!(report["languages"], serde_json::json!([]));
        assert_eq!(tool_entry(&report, "get_hover")["coverage"], "none");
        assert_eq!(tool_entry(&report, "get_server_logs")["coverage"], "always");
    }

    /// A language whose only server failed to spawn is still listed, as
    /// `no_server`, rather than silently dropped from the report.
    #[tokio::test]
    async fn test_get_tool_support_lists_language_whose_server_failed_to_spawn() {
        use std::collections::HashSet;

        use crate::config::ServerId;

        let fixture = support_fixture(
            vec![
                ("rust", "rust", lsp_types::ServerCapabilities::default()),
                ("py-srv", "python", lsp_types::ServerCapabilities::default()),
            ],
            McpConfig::default(),
        );
        fixture
            .server
            .context
            .translator
            .rebind_router(&HashSet::from([ServerId::from_static("rust")]));
        let report = report_json(&fixture.server, None).await;
        assert_eq!(report["languages"], serde_json::json!(["python", "rust"]));
        assert_eq!(
            tool_entry(&report, "get_hover")["routes"][0],
            serde_json::json!({"languages": ["python"], "status": "no_server"})
        );
    }

    /// Languages sharing one outcome collapse into a single route entry.
    #[tokio::test]
    async fn test_get_tool_support_groups_languages_with_identical_status() {
        let none = lsp_types::ServerCapabilities::default;
        let fixture = support_fixture(
            vec![
                ("a-srv", "alpha", none()),
                ("b-srv", "beta", none()),
                ("c-srv", "gamma", none()),
            ],
            McpConfig::default(),
        );
        let report = report_json(&fixture.server, None).await;
        let routes = tool_entry(&report, "get_hover")["routes"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(routes.len(), 3);

        fixture
            .server
            .context
            .translator
            .rebind_router(&std::collections::HashSet::new());
        let report = report_json(&fixture.server, None).await;
        assert_eq!(
            tool_entry(&report, "get_hover")["routes"],
            serde_json::json!([
                {"languages": ["alpha", "beta", "gamma"], "status": "no_server"}
            ])
        );
    }

    /// With every other configured server advertising nothing, each
    /// capability advertised by the one target server (mid config order)
    /// must be reported and enforced for exactly that server's language.
    #[tokio::test(start_paused = true)]
    async fn test_tool_support_report_matches_enforcement_with_one_server_among_many() {
        use crate::bridge::RouteSupport;

        for advertised in Capability::ALL {
            let fixture = support_fixture(
                vec![
                    ("a-srv", "alpha", lsp_types::ServerCapabilities::default()),
                    ("rust", "rust", capabilities_advertising(advertised)),
                    ("z-srv", "zeta", lsp_types::ServerCapabilities::default()),
                ],
                McpConfig::default(),
            );
            let snapshot = fixture.server.context.translator.tool_support_snapshot();

            for tool in McpTool::ALL {
                let refused = call_tool(&fixture.server, tool, &fixture.file)
                    .await
                    .is_err_and(|e| e.message.contains(CAPABILITY_REFUSAL));
                let reported = match tool.spec().backend {
                    ToolBackend::Local | ToolBackend::WorkspaceDiagnostics => continue,
                    ToolBackend::Document(kind) => snapshot.document_support_gated(
                        &LanguageId::from_static("rust"),
                        kind,
                        tool.capability(),
                    ),
                    ToolBackend::Workspace(kind) => snapshot.workspace_support(kind),
                };
                assert_eq!(
                    refused,
                    matches!(reported, RouteSupport::CapabilityNotAdvertised { .. }),
                    "{} with only {advertised:?} on rust: refused={refused}, report={reported:?}",
                    tool.name()
                );
                match tool.spec().backend {
                    ToolBackend::Document(_) => assert_eq!(
                        refused,
                        tool.capability().is_some_and(
                            |cap| !cap.is_supported(&capabilities_advertising(advertised))
                        ),
                        "{} with only {advertised:?} on rust",
                        tool.name()
                    ),
                    // Workspace search asks every catch-all: it is supported
                    // when "rust" advertises it, else the first server's gap.
                    ToolBackend::Workspace(_) => assert_eq!(
                        reported,
                        if advertised == Capability::WorkspaceSymbols {
                            RouteSupport::Supported {
                                server: crate::config::ServerId::from_static("rust"),
                            }
                        } else {
                            RouteSupport::CapabilityNotAdvertised {
                                server: crate::config::ServerId::from_static("a-srv"),
                                capability: Capability::WorkspaceSymbols,
                            }
                        }
                    ),
                    ToolBackend::Local | ToolBackend::WorkspaceDiagnostics => {}
                }
            }
        }
    }

    /// Before registration completes, an expected server reads as
    /// `initializing`/`unknown`, not as unsupported.
    #[tokio::test]
    async fn test_get_tool_support_reports_expected_unregistered_server_as_unknown() {
        use std::collections::HashSet;

        use crate::config::{ServerId, ToolRouter};

        let translator = Translator::new()
            .with_router(ToolRouter::catch_all([(
                ServerId::from_static("rust"),
                LanguageId::from_static("rust"),
            )]))
            .with_extensions(std::collections::HashMap::from([(
                FileExtension::from_static("rs"),
                LanguageId::from_static("rust"),
            )]));
        translator.set_expected_servers(HashSet::from([ServerId::from_static("rust")]));
        let server = McplsServer::new(
            Arc::new(translator),
            Arc::new(Mutex::new(NotificationCache::new())),
            WorkspaceRoots::default(),
            SubscriptionRegistry::new(),
            ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        );
        let report = report_json(&server, None).await;
        let hover = tool_entry(&report, "get_hover");
        assert_eq!(hover["coverage"], "unknown");
        assert_eq!(hover["routes"][0]["status"], "initializing");
    }

    // ------------------------------------------------------------------
    // tool_prefix tests
    // ------------------------------------------------------------------

    /// Pins that `ToolRouter::disable_route`/`with_disabled` are unreachable
    /// today, which is what makes `build_tool_router`'s rename pass safe to
    /// skip re-keying the private `disabled` set (see its doc comment). If
    /// this ever fails, a `disable_route` call was added somewhere and the
    /// rename pass needs to be updated to preserve disabled state across
    /// the rekey.
    #[test]
    fn test_no_route_is_ever_disabled() {
        let router = McplsServer::build_tool_router(None);
        for name in router.map.keys() {
            assert!(
                !router.is_disabled(name),
                "route {name} is unexpectedly disabled"
            );
        }
    }

    /// Every currently-registered tool name must fit within
    /// `MAX_TOOL_NAME_BYTES`, the constant the `MAX_MCP_TOOL_PREFIX_BYTES`
    /// safety margin is derived from (see the compile-time assertion next
    /// to it). A future tool name that grows past this fails here, with a
    /// clear pointer to `MAX_TOOL_NAME_BYTES`, rather than surfacing as a
    /// confusing prefix-length failure far away in `config`.
    #[test]
    fn test_registered_tool_names_fit_max_tool_name_bytes() {
        let router = McplsServer::build_tool_router(None);
        for tool in router.list_all() {
            assert!(
                tool.name.len() <= MAX_TOOL_NAME_BYTES,
                "tool `{}` is {} bytes, exceeding MAX_TOOL_NAME_BYTES ({MAX_TOOL_NAME_BYTES}); \
                 bump MAX_TOOL_NAME_BYTES and re-check its compile-time assertion against \
                 MAX_MCP_TOOL_PREFIX_BYTES",
                tool.name,
                tool.name.len()
            );
        }
    }

    /// A configured prefix rewrites only `name` -- every other field
    /// (description, title, annotations, input schema, output schema) stays
    /// identical to the unprefixed golden snapshot, and no route is gained
    /// or lost.
    #[test]
    fn test_build_tool_router_with_prefix_renames_only_name() {
        let prefix: ToolPrefix = "optics".parse().unwrap();
        let unprefixed = McplsServer::build_tool_router(None).list_all();
        let prefixed = McplsServer::build_tool_router(Some(&prefix)).list_all();

        assert_eq!(unprefixed.len(), prefixed.len());
        for (before, after) in unprefixed.iter().zip(prefixed.iter()) {
            assert_eq!(after.name, format!("optics_{}", before.name));
            assert_eq!(after.description, before.description);
            assert_eq!(after.title, before.title);
            assert_eq!(after.annotations, before.annotations);
            assert_eq!(after.input_schema, before.input_schema);
            assert_eq!(after.output_schema, before.output_schema);
        }
    }

    /// The map key for every route must equal its own `attr.name` --
    /// `ToolRouter::call` dispatches by looking up `map` with the
    /// requested name, so a mismatch here would silently break routing to
    /// unreachable dead entries under their pre-rename key.
    #[test]
    fn test_build_tool_router_map_keys_match_route_names() {
        let prefix: ToolPrefix = "optics".parse().unwrap();
        let router = McplsServer::build_tool_router(Some(&prefix));
        for (key, route) in &router.map {
            assert_eq!(key.as_ref(), route.attr.name.as_ref());
        }
    }

    /// The single test proving the prefix threads end-to-end from the
    /// public `McplsServer::new` constructor, not just from calling
    /// `build_tool_router` directly -- every other test above calls
    /// `build_tool_router` in isolation, so this is the one that would
    /// catch a wiring mistake in `new` (e.g. forgetting to read
    /// `mcp.tool_prefix` before `mcp` is moved into `BridgeContext::new`).
    #[tokio::test]
    async fn test_new_threads_configured_tool_prefix_end_to_end() {
        let mcp = McpConfig {
            tool_prefix: Some("p".parse().unwrap()),
            ..McpConfig::default()
        };
        let server = create_test_server_with_mcp_config(ProjectConfigStatus::NotIgnored, mcp);

        assert!(server.get_tool("p_get_hover").is_some());
        assert!(server.get_tool("get_hover").is_none());
    }
    /// Public discovery envelopes keep exact points through all six consumers.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one public matrix verifies producer-consumer identity and rejection without dispatch"
    )]
    async fn portable_targets_roundtrip_and_reject_stale_over_mcp() {
        use sha2::{Digest, Sha256};

        use crate::test_lsp::{read_framed_message, write_response};
        let mut fixture = support_fixture(
            vec![(
                "rust",
                "rust",
                lsp_types::ServerCapabilities {
                    document_symbol_provider: Some(lsp_types::DocumentSymbolProvider::Bool(true)),
                    workspace_symbol_provider: Some(lsp_types::WorkspaceSymbolProvider::Bool(true)),
                    hover_provider: Some(lsp_types::HoverProvider::Bool(true)),
                    definition_provider: Some(lsp_types::DefinitionProvider::Bool(true)),
                    references_provider: Some(lsp_types::ReferencesProvider::Bool(true)),
                    call_hierarchy_provider: Some(lsp_types::CallHierarchyProvider::Bool(true)),
                    ..Default::default()
                },
            )],
            McpConfig::default(),
        );
        let original = "mod a { fn same() {} }\nmod b { fn same() {} }\n";
        std::fs::write(&fixture.file, original).unwrap();
        let uri = crate::bridge::path_to_uri(&fixture.file)
            .unwrap()
            .to_string();
        let mut fake = fixture.fake_servers.pop().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let responder = tokio::spawn(async move {
            let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
            loop {
                let request = read_framed_message(&mut wire).await;
                if request.get("id").is_none() {
                    continue;
                }
                seen.lock().await.push(request.clone());
                let point = request["params"]["position"].clone();
                let range =
                    serde_json::json!({"start":point,"end":{"line":point["line"],"character":15}});
                let item = serde_json::json!({"name":"same","kind":12,"uri":uri,"range":range,"selectionRange":range,"data":{"point":point,"opaque":[1,{"x":true}]}});
                let result = match request["method"].as_str().unwrap() {
                    "textDocument/documentSymbol" => serde_json::json!((0..2).map(|line| serde_json::json!({
                        "name":"same","kind":12,"range":{"start":{"line":line,"character":8},"end":{"line":line,"character":20}},
                        "selectionRange":{"start":{"line":line,"character":11},"end":{"line":line,"character":15}}
                    })).collect::<Vec<_>>()),
                    "workspace/symbol" => serde_json::json!((0..if request["params"]["query"] == "many" { 17 } else { 2 }).map(|line| serde_json::json!({"name":"same","kind":12,"location":{"uri":uri,"range":{"start":{"line":line % 2,"character":11},"end":{"line":line % 2,"character":15}}}})).collect::<Vec<_>>()),
                    "textDocument/hover" => serde_json::json!({"contents":format!("point:{}:{}",point["line"],point["character"])}),
                    "textDocument/definition" | "textDocument/references" => serde_json::json!([{"uri":uri,"range":range}]),
                    "textDocument/prepareCallHierarchy" => serde_json::json!([item]),
                    "callHierarchy/incomingCalls" => serde_json::json!([{"from":request["params"]["item"],"fromRanges":[]}]),
                    "callHierarchy/outgoingCalls" => serde_json::json!([{"to":request["params"]["item"],"fromRanges":[]}]),
                    method => panic!("unexpected semantic request: {method}"),
                };
                write_response(&mut fake.read_half_stdin, &request["id"], result).await;
            }
        });
        for enabled in [false, true] {
            let before = requests.lock().await.len();
            let response = tools_call_over_the_wire(fixture.server.for_new_session(), serde_json::json!({
                "name":"workspace_symbol_search", "arguments":{"query":"many","include_targets":enabled}
            })).await;
            let symbols = response["result"]["structuredContent"]["symbols"]
                .as_array()
                .expect("retained symbol list");
            assert_eq!(symbols.len(), 17);
            assert_eq!(
                requests.lock().await.len(),
                before + 1,
                "enrichment adds no semantic operation"
            );
            for (index, entry) in symbols.iter().enumerate() {
                if !enabled {
                    assert!(
                        entry.get("symbol_target").is_none()
                            && entry.get("symbol_target_unavailable").is_none()
                    );
                } else if index < 16 {
                    assert!(entry["symbol_target"].is_object(), "{entry}");
                } else {
                    assert_eq!(
                        entry["symbol_target_unavailable"]["reason"],
                        "budget_exhausted"
                    );
                }
            }
        }
        let producers = [
            (
                "workspace_symbol_search",
                serde_json::json!({"query":"same","include_targets":true}),
                "symbols",
                1,
            ),
            (
                "get_document_outline",
                serde_json::json!({"file_path":fixture.file,"include_targets":true}),
                "symbols",
                1,
            ),
            (
                "get_definition",
                serde_json::json!({"file_path":fixture.file,"line":2,"character":12,"include_targets":true}),
                "locations",
                0,
            ),
            (
                "get_symbol_context",
                serde_json::json!({"file_path":fixture.file,"line":2,"character":12,"sections":["source"]}),
                "",
                0,
            ),
        ];
        let consumers = [
            "get_symbol_context",
            "get_hover",
            "get_definition",
            "get_references",
            "get_incoming_calls",
            "get_outgoing_calls",
        ];
        let mut target = serde_json::Value::Null;
        for (producer, arguments, list, index) in producers {
            let response = tools_call_over_the_wire(
                fixture.server.for_new_session(),
                serde_json::json!({"name":producer,"arguments":arguments}),
            )
            .await;
            let result = &response["result"]["structuredContent"];
            target = if list.is_empty() {
                result["symbol_target"].clone()
            } else {
                result[list][index]["symbol_target"].clone()
            };
            assert!(target.is_object(), "{producer}: {response}");
            let reference: serde_json::Value =
                serde_json::from_str(target["symbol_ref"].as_str().unwrap()).unwrap();
            let context = fixture.server.context.translator.symbol_ref_test_context();
            let file = std::fs::canonicalize(&fixture.file).unwrap();
            let binding =
                serde_json::to_vec(&serde_json::json!(["mcpls-symbol-ref-v2", context, file]))
                    .unwrap();
            assert_eq!(
                reference,
                serde_json::json!([
                    2,
                    format!("{:x}", Sha256::digest(binding)),
                    format!("{:x}", Sha256::digest(original.as_bytes())),
                    2,
                    12
                ])
            );
            if producer == "get_symbol_context" {
                assert!(result.get("symbol_ref").is_none(), "{response}");
                assert!(result.get("symbol_ref_unavailable").is_none(), "{response}");
            }
            let legacy = serde_json::json!({
                "version":1,"context":context,"file":file,
                "line":2,"character":12,"sha256":reference[2]
            })
            .to_string();
            for addressing in [
                serde_json::json!({"symbol_target":target}),
                serde_json::json!({"file_path":fixture.file,"symbol_ref":target["symbol_ref"]}),
                serde_json::json!({"symbol_target":{"file_path":fixture.file,"symbol_ref":legacy}}),
                serde_json::json!({"file_path":fixture.file,"symbol_ref":legacy}),
            ] {
                for consumer in consumers {
                    if consumer.ends_with("_calls") && addressing.get("symbol_ref").is_some() {
                        continue;
                    }

                    let before = requests.lock().await.len();
                    let mut arguments = addressing.clone();
                    if consumer == "get_symbol_context" {
                        arguments["sections"] = serde_json::json!(["hover"]);
                    }
                    let response = tools_call_over_the_wire(
                        fixture.server.for_new_session(),
                        serde_json::json!({"name":consumer,"arguments":arguments}),
                    )
                    .await;
                    assert!(
                        response.get("error").is_none(),
                        "{producer} -> {consumer}: {response}"
                    );
                    let result = &response["result"]["structuredContent"];
                    assert!(result.is_object(), "{response}");
                    let observed = requests.lock().await;
                    let semantic = observed
                        .iter()
                        .skip(before)
                        .find(|request| request["params"].get("position").is_some())
                        .expect("consumer dispatched original point");
                    assert_eq!(
                        semantic["params"]["position"],
                        serde_json::json!({"line":1,"character":11}),
                        "{producer} -> {consumer}"
                    );
                    if consumer == "get_hover" || consumer == "get_symbol_context" {
                        assert!(result.to_string().contains("point:1:11"), "{response}");
                    }
                    if consumer.ends_with("_calls") {
                        let walk = observed.last().unwrap();
                        assert_eq!(
                            walk["params"]["item"]["data"]["point"],
                            serde_json::json!({"line":1,"character":11})
                        );
                        assert_eq!(
                            walk["params"]["item"]["data"]["opaque"],
                            serde_json::json!([1,{"x":true}])
                        );
                        assert!(result.to_string().contains("same"), "{response}");
                    }
                    drop(observed);
                }
            }
        }
        for consumer in consumers {
            for (field, value) in [
                ("file_path", serde_json::json!(fixture.file)),
                ("symbol_ref", serde_json::json!("extra")),
                ("line", serde_json::json!(2)),
                ("character", serde_json::json!(12)),
                ("symbol_name", serde_json::json!("same")),
                ("symbol_kind", serde_json::json!(12)),
                ("container", serde_json::json!("b")),
                ("item", serde_json::json!({})),
            ] {
                let before = requests.lock().await.len();
                let mut arguments = serde_json::json!({"symbol_target":target});
                arguments[field] = value;
                let response = tools_call_over_the_wire(
                    fixture.server.for_new_session(),
                    serde_json::json!({"name":consumer,"arguments":arguments}),
                )
                .await;
                assert!(
                    response.get("error").is_some() || response["result"]["isError"] == true,
                    "{consumer} mixed {field}: {response}"
                );
                assert_eq!(
                    requests.lock().await.len(),
                    before,
                    "mixed addressing must not dispatch"
                );
            }
        }
        let valid: serde_json::Value =
            serde_json::from_str(target["symbol_ref"].as_str().unwrap()).unwrap();
        let mut rejected_refs = vec![
            (serde_json::json!([2]), "invalid_symbol_ref"),
            (
                serde_json::json!([2, valid[1], valid[2], 2, 12, 0]),
                "invalid_symbol_ref",
            ),
            (
                serde_json::json!([3, valid[1], valid[2], 2, 12]),
                "invalid_symbol_ref",
            ),
            (
                serde_json::json!([2, valid[1], valid[2], 0, 12]),
                "invalid_symbol_ref",
            ),
            (
                serde_json::json!([2, valid[1], valid[2], 2, 4_294_967_296_u64]),
                "invalid_symbol_ref",
            ),
            (
                serde_json::json!([2, valid[1], valid[2], 2, 1000]),
                "unverifiable_target",
            ),
            (
                serde_json::json!([2, "0".repeat(64), valid[2], 2, 12]),
                "symbol_ref_context_mismatch",
            ),
            (
                serde_json::json!([2, valid[1], "f".repeat(64), 2, 12]),
                "stale_target",
            ),
            (
                serde_json::json!([2, valid[1], "A".repeat(64), 2, 12]),
                "invalid_symbol_ref",
            ),
            (
                serde_json::json!([2, "A".repeat(64), valid[2], 2, 12]),
                "invalid_symbol_ref",
            ),
        ];
        let legacy = serde_json::json!({
            "version":1,"context":fixture.server.context.translator.symbol_ref_test_context(),
            "file":std::fs::canonicalize(&fixture.file).unwrap(),
            "line":2,"character":12,"sha256":valid[2]
        });
        let mut extra_field = legacy.clone();
        extra_field["extra"] = serde_json::json!(true);
        rejected_refs.push((extra_field, "invalid_symbol_ref"));
        let mut uppercase_legacy = legacy.clone();
        uppercase_legacy["sha256"] = serde_json::json!(valid[2].as_str().unwrap().to_uppercase());
        rejected_refs.push((uppercase_legacy, "stale_target"));
        rejected_refs.push((
            serde_json::json!([
                1,
                legacy["context"],
                legacy["file"],
                2,
                12,
                legacy["sha256"]
            ]),
            "invalid_symbol_ref",
        ));
        for (reference, kind) in rejected_refs {
            for consumer in consumers {
                let before = requests.lock().await.len();
                let response = tools_call_over_the_wire(
                    fixture.server.for_new_session(),
                    serde_json::json!({"name":consumer,"arguments":{"symbol_target":{
                        "file_path":fixture.file,"symbol_ref":reference.to_string()
                    }}}),
                )
                .await;
                assert_eq!(
                    response["error"]["data"]["kind"], kind,
                    "{consumer}: {response}"
                );
                assert_eq!(
                    requests.lock().await.len(),
                    before,
                    "rejection must not dispatch"
                );
            }
        }
        let outside = tempfile::TempDir::new().unwrap();
        let outside_file = outside.path().join("outside.rs");
        std::fs::write(&outside_file, original).unwrap();
        for consumer in consumers {
            for reference in [target["symbol_ref"].as_str().unwrap(), "broken", ""] {
                let before = requests.lock().await.len();
                let response = tools_call_over_the_wire(
                    fixture.server.for_new_session(),
                    serde_json::json!({"name":consumer,"arguments":{"symbol_target":{
                        "file_path":outside_file,"symbol_ref":reference
                    }}}),
                )
                .await;
                assert!(
                    response["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("path outside workspace"),
                    "{consumer}: {response}"
                );
                assert!(
                    response["error"]
                        .get("data")
                        .and_then(|data| data.get("kind"))
                        .is_none(),
                    "{response}"
                );
                assert_eq!(
                    requests.lock().await.len(),
                    before,
                    "unauthorized references must not dispatch"
                );
            }
        }
        let other_file = fixture.dir.path().join("other.rs");
        std::fs::write(&other_file, original).unwrap();
        let response = tools_call_over_the_wire(
            fixture.server.for_new_session(),
            serde_json::json!({"name":"get_hover","arguments":{"symbol_target":{
                "file_path":other_file,"symbol_ref":target["symbol_ref"]
            }}}),
        )
        .await;
        assert_eq!(
            response["error"]["data"]["kind"], "symbol_ref_context_mismatch",
            "{response}"
        );
        std::fs::write(&fixture.file, original.replace("same", "away")).unwrap();
        for consumer in consumers {
            let before = requests.lock().await.len();
            let response = tools_call_over_the_wire(
                fixture.server.for_new_session(),
                serde_json::json!({"name":consumer,"arguments":{"symbol_target":target}}),
            )
            .await;
            assert_eq!(
                response["error"]["data"]["kind"], "stale_target",
                "{consumer}: {response}"
            );
            assert_eq!(
                requests.lock().await.len(),
                before,
                "rejected target must not dispatch"
            );
        }
        responder.abort();
    }

    /// Public MCP source bundles preserve original file bytes and independent statuses.
    /// Definition mode follows one reliable target and leaves ambiguous candidates untouched.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one public workflow checks definition resolution and query-reference accounting"
    )]
    async fn symbol_context_definition_resolves_once_and_rejects_ambiguity() {
        use crate::test_lsp::{read_framed_message, write_response};
        for duplicates in [false, true] {
            let mut fixture = support_fixture(
                vec![(
                    "rust",
                    "rust",
                    lsp_types::ServerCapabilities {
                        definition_provider: Some(lsp_types::DefinitionProvider::Bool(true)),
                        document_symbol_provider: Some(lsp_types::DocumentSymbolProvider::Bool(
                            true,
                        )),
                        hover_provider: Some(lsp_types::HoverProvider::Bool(true)),
                        ..Default::default()
                    },
                )],
                McpConfig::default(),
            );
            let definition = fixture.dir.path().join("definition.rs");
            std::fs::write(&definition, "fn target() {}\n").unwrap();
            let definition_uri = url::Url::from_file_path(&definition).unwrap().to_string();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let methods = seen.clone();
            let mut fake = fixture.fake_servers.pop().unwrap();
            let responder = tokio::spawn(async move {
                let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
                loop {
                    let request = read_framed_message(&mut wire).await;
                    if request.get("id").is_none() {
                        continue;
                    }
                    methods
                        .lock()
                        .await
                        .push(request["method"].as_str().unwrap().to_owned());
                    let result = match request["method"].as_str().unwrap() {
                        "textDocument/definition" => {
                            let location = serde_json::json!({"uri":definition_uri,"range":{"start":{"line":0,"character":3},"end":{"line":0,"character":9}}});
                            if duplicates {
                                serde_json::json!([location, location])
                            } else {
                                serde_json::json!([location])
                            }
                        }
                        "textDocument/documentSymbol" => {
                            serde_json::json!([{"name":"target","kind":12,
                            "range":{"start":{"line":0,"character":0},"end":{"line":1,"character":0}},
                            "selectionRange":{"start":{"line":0,"character":3},"end":{"line":0,"character":9}}}])
                        }
                        "textDocument/hover" => {
                            assert_eq!(request["params"]["textDocument"]["uri"], definition_uri);
                            serde_json::json!({"contents":"target docs"})
                        }
                        method => panic!("unexpected semantic request {method}"),
                    };
                    write_response(&mut fake.read_half_stdin, &request["id"], result).await;
                }
            });
            let response = tools_call_over_the_wire(fixture.server.for_new_session(), serde_json::json!({
                "name":"get_symbol_context","arguments":{"file_path":fixture.file,"line":1,"character":4,"resolve":"definition"}
            })).await;
            let bundle = &response["result"]["structuredContent"];
            assert!(bundle.get("symbol_ref").is_none(), "{response}");
            assert!(bundle.get("symbol_ref_unavailable").is_none(), "{response}");
            assert_eq!(
                bundle["query"]["file_path"],
                serde_json::json!(fixture.file),
                "{response}"
            );
            if duplicates {
                assert_eq!(
                    bundle["resolution"]["reason"], "multiple_definitions",
                    "{response}"
                );
                assert!(bundle["target"].is_null());
                assert_eq!(
                    bundle["sections"]["source"]["reason"],
                    "resolution_not_resolved"
                );
                assert_eq!(*seen.lock().await, vec!["textDocument/definition"]);
            } else {
                assert_eq!(bundle["resolution"]["status"], "resolved", "{response}");
                assert_eq!(bundle["target"]["file_path"], serde_json::json!(definition));
                assert_eq!(
                    bundle["sections"]["source"]["data"]["text"],
                    "fn target() {}\n"
                );
                assert_eq!(
                    bundle["sections"]["source"]["data"]["completeness"],
                    "complete_symbol"
                );
                assert_eq!(
                    bundle["sections"]["hover"]["data"]["contents"],
                    "target docs"
                );
            }
            if duplicates {
                let direct = tools_call_over_the_wire(fixture.server.for_new_session(), serde_json::json!({
                    "name":"get_symbol_context","arguments":{"file_path":fixture.file,"line":1,"character":4,"sections":["source"]}
                })).await;
                let reference =
                    direct["result"]["structuredContent"]["symbol_target"]["symbol_ref"]
                        .as_str()
                        .unwrap();
                seen.lock().await.clear();
                let reused = tools_call_over_the_wire(fixture.server.for_new_session(), serde_json::json!({
                    "name":"get_symbol_context","arguments":{"file_path":fixture.file,"symbol_ref":reference,"resolve":"definition","sections":["source"]}
                })).await;
                let source = &reused["result"]["structuredContent"]["sections"]["source"];
                assert_eq!(source["reason"], "resolution_not_resolved", "{reused}");
                assert_eq!(
                    source["source_acquisition_bytes"],
                    std::fs::metadata(&fixture.file).unwrap().len()
                );
                assert_eq!(*seen.lock().await, vec!["textDocument/definition"]);
            }
            responder.abort();
        }
    }

    /// Oversized selected metadata returns a bounded failure without target fanout.
    #[tokio::test]
    async fn symbol_context_definition_bounds_selected_metadata() {
        use crate::test_lsp::{read_framed_message, write_response};
        for oversized in [false, true] {
            let mut fixture = support_fixture(
                vec![(
                    "rust",
                    "rust",
                    lsp_types::ServerCapabilities {
                        definition_provider: Some(lsp_types::DefinitionProvider::Bool(true)),
                        document_symbol_provider: Some(lsp_types::DocumentSymbolProvider::Bool(
                            true,
                        )),
                        hover_provider: Some(lsp_types::HoverProvider::Bool(true)),
                        ..Default::default()
                    },
                )],
                McpConfig::default(),
            );
            let uri = format!(
                "file:///outside/{}.rs",
                if oversized {
                    "x".repeat(70_000)
                } else {
                    "target".into()
                }
            );
            let seen = Arc::new(Mutex::new(Vec::new()));
            let methods = seen.clone();
            let mut fake = fixture.fake_servers.pop().unwrap();
            let responder = tokio::spawn(async move {
                let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
                loop {
                    let request = read_framed_message(&mut wire).await;
                    if request.get("id").is_none() {
                        continue;
                    }
                    methods
                        .lock()
                        .await
                        .push(request["method"].as_str().unwrap().to_owned());
                    assert_eq!(
                        request["method"], "textDocument/definition",
                        "unexpected target fanout"
                    );
                    write_response(&mut fake.read_half_stdin, &request["id"], serde_json::json!([
                        {"uri":uri,"range":{"start":{"line":0,"character":3},"end":{"line":0,"character":9}}}
                    ])).await;
                }
            });
            let response = tools_call_over_the_wire(fixture.server.for_new_session(), serde_json::json!({
                "name":"get_symbol_context","arguments":{"file_path":fixture.file,"line":1,"character":4,"resolve":"definition"}
            })).await;
            let result = &response["result"];
            let bundle = &result["structuredContent"];
            assert!(serde_json::to_vec(result).unwrap().len() <= 131_072);
            assert_eq!(
                bundle["query"]["file_path"],
                serde_json::json!(fixture.file)
            );
            assert_eq!(bundle["resolution"]["status"], "unavailable");
            assert_eq!(bundle["resolution"]["provider_truncated"], false);
            if oversized {
                assert_eq!(bundle["resolution"]["reason"], "response_budget");
                assert_eq!(bundle["truncated"], true);
                assert!(bundle["target"].is_null());
                assert_eq!(bundle["resolution"]["candidates"], serde_json::json!([]));
            } else {
                assert_eq!(bundle["resolution"]["reason"], "target_unavailable");
                assert_eq!(bundle["target"]["file_path"], "/outside/target.rs");
            }
            for section in ["source", "hover"] {
                assert_eq!(
                    bundle["sections"][section]["reason"],
                    "resolution_not_resolved"
                );
            }
            assert!(bundle.get("symbol_ref").is_none());
            assert!(bundle.get("symbol_target").is_none());
            assert_eq!(*seen.lock().await, vec!["textDocument/definition"]);
            responder.abort();
        }
    }

    #[tokio::test]
    async fn symbol_context_preserves_source_and_null_hover() {
        use sha2::{Digest, Sha256};

        use crate::test_lsp::{read_framed_message, write_response};
        let mut fixture = support_fixture(
            vec![(
                "rust",
                "rust",
                lsp_types::ServerCapabilities {
                    document_symbol_provider: Some(lsp_types::DocumentSymbolProvider::Bool(true)),
                    hover_provider: Some(lsp_types::HoverProvider::Bool(true)),
                    ..Default::default()
                },
            )],
            McpConfig::default(),
        );
        let original = "// before\r\nfn main() {\r\n    run();\r\n}\r\n// after";
        std::fs::write(&fixture.file, original).unwrap();
        let mut fake = fixture.fake_servers.pop().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let methods = seen.clone();
        let responder = tokio::spawn(async move {
            let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
            loop {
                let request = read_framed_message(&mut wire).await;
                if request.get("id").is_none() {
                    continue;
                }
                methods
                    .lock()
                    .await
                    .push(request["method"].as_str().unwrap().to_owned());
                let response = match request["method"].as_str().unwrap() {
                    "textDocument/documentSymbol" => serde_json::json!([{
                        "name":"main","kind":12,
                        "range":{"start":{"line":1,"character":0},"end":{"line":4,"character":0}},
                        "selectionRange":{"start":{"line":1,"character":3},"end":{"line":1,"character":7}}
                    }]),
                    "textDocument/hover" => serde_json::Value::Null,
                    method => panic!("unrequested semantic operation {method}"),
                };
                write_response(&mut fake.read_half_stdin, &request["id"], response).await;
            }
        });
        let response=tools_call_over_the_wire(fixture.server.for_new_session(),serde_json::json!({
            "name":"get_symbol_context","arguments":{"file_path":fixture.file,"symbol_name":"main"}
        })).await;
        let bundle = &response["result"]["structuredContent"];
        assert_eq!(bundle["target"]["range_fidelity"], "symbol", "{response}");
        assert_eq!(
            bundle["sections"]["source"]["data"]["text"],
            "fn main() {\r\n    run();\r\n}\r\n"
        );
        assert_eq!(
            bundle["sections"]["source"]["data"]["sha256"],
            format!("{:x}", Sha256::digest(original.as_bytes()))
        );
        assert_eq!(
            bundle["sections"]["source"]["data"]["completeness"],
            "complete_symbol"
        );
        assert_eq!(
            bundle["sections"]["source"]["source_acquisition_bytes"],
            original.len() * 2
        );
        assert_eq!(bundle["sections"]["hover"]["status"], "empty");
        assert_eq!(bundle["analysis_freshness"], "unknown");
        assert_eq!(bundle["atomic_snapshot"], false);
        assert_eq!(bundle["sections"].as_object().unwrap().len(), 2);
        assert_eq!(
            *seen.lock().await,
            vec![
                "textDocument/documentSymbol",
                "textDocument/documentSymbol",
                "textDocument/hover"
            ]
        );
        assert_eq!(std::fs::read_to_string(&fixture.file).unwrap(), original);
        responder.abort();
    }

    /// Reusable targets reject changed tracked source before any semantic request.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one public MCP workflow covers reuse, staleness, and restoration with the same fixture"
    )]
    async fn symbol_ref_roundtrip_and_stale_source_over_mcp() {
        use crate::test_lsp::{read_framed_message, write_response};
        let mut fixture = support_fixture(
            vec![(
                "rust",
                "rust",
                lsp_types::ServerCapabilities {
                    document_symbol_provider: Some(lsp_types::DocumentSymbolProvider::Bool(true)),
                    hover_provider: Some(lsp_types::HoverProvider::Bool(true)),
                    definition_provider: Some(lsp_types::DefinitionProvider::Bool(true)),
                    references_provider: Some(lsp_types::ReferencesProvider::Bool(true)),
                    ..Default::default()
                },
            )],
            McpConfig::default(),
        );
        let original = "// 😀\nfn main() {}\n";
        std::fs::write(&fixture.file, original).unwrap();
        let mut fake = fixture.fake_servers.pop().unwrap();
        let responder = tokio::spawn(async move {
            let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
            loop {
                let request = read_framed_message(&mut wire).await;
                if request.get("id").is_none() {
                    continue;
                }
                let result = match request["method"].as_str().unwrap() {
                    "textDocument/hover" => serde_json::json!({"contents":"target docs"}),
                    "textDocument/documentSymbol"
                    | "textDocument/definition"
                    | "textDocument/references" => serde_json::json!([]),
                    method => panic!("unexpected method {method}"),
                };
                write_response(&mut fake.read_half_stdin, &request["id"], result).await;
            }
        });
        let response = tools_call_over_the_wire(fixture.server.for_new_session(), serde_json::json!({
            "name":"get_symbol_context", "arguments":{"file_path":fixture.file,"line":2,"character":4,"sections":["source"]}
        })).await;
        let reference = response["result"]["structuredContent"]["symbol_target"]["symbol_ref"]
            .as_str()
            .expect("issued reference")
            .to_owned();
        let mut split_surrogate: serde_json::Value = serde_json::from_str(&reference).unwrap();
        split_surrogate[3] = serde_json::json!(1);
        split_surrogate[4] = serde_json::json!(5);
        let invalid_point = tools_call_over_the_wire(
            fixture.server.for_new_session(),
            serde_json::json!({"name":"get_hover","arguments":{
                "file_path":fixture.file,"symbol_ref":split_surrogate.to_string()
            }}),
        )
        .await;
        assert_eq!(
            invalid_point["error"]["data"]["kind"],
            "unverifiable_target"
        );
        for name in [
            "get_hover",
            "get_definition",
            "get_references",
            "get_symbol_context",
        ] {
            let response = tools_call_over_the_wire(
                fixture.server.for_new_session(),
                serde_json::json!({
                    "name":name,"arguments":{"file_path":fixture.file,"symbol_ref":reference}
                }),
            )
            .await;
            assert!(response.get("error").is_none(), "{response}");
            assert!(
                response["result"].get("structuredContent").is_some(),
                "{response}"
            );
            let explicit = tools_call_over_the_wire(
                fixture.server.for_new_session(),
                serde_json::json!({
                    "name":name,"arguments":{"file_path":fixture.file,"line":2,"character":4}
                }),
            )
            .await;
            let mut reused = response["result"]["structuredContent"].clone();
            let mut expected = explicit["result"]["structuredContent"].clone();
            if name == "get_symbol_context" {
                assert_eq!(
                    reused["sections"]["source"]["source_acquisition_bytes"],
                    original.len() * 3
                );
                assert_eq!(
                    expected["sections"]["source"]["source_acquisition_bytes"],
                    original.len() * 2
                );
                reused["sections"]["source"]
                    .as_object_mut()
                    .unwrap()
                    .remove("source_acquisition_bytes");
                expected["sections"]["source"]
                    .as_object_mut()
                    .unwrap()
                    .remove("source_acquisition_bytes");
            }
            assert_eq!(reused, expected, "{name}");
        }
        std::fs::write(&fixture.file, original.replace("main", "away")).unwrap();
        for name in [
            "get_hover",
            "get_definition",
            "get_references",
            "get_symbol_context",
        ] {
            let response = tools_call_over_the_wire(
                fixture.server.for_new_session(),
                serde_json::json!({
                    "name":name,"arguments":{"file_path":fixture.file,"symbol_ref":reference}
                }),
            )
            .await;
            assert_eq!(
                response["error"]["data"]["kind"], "stale_target",
                "{response}"
            );
        }
        std::fs::write(&fixture.file, original).unwrap();
        let response = tools_call_over_the_wire(
            fixture.server.for_new_session(),
            serde_json::json!({
                "name":"get_hover","arguments":{"file_path":fixture.file,"symbol_ref":reference}
            }),
        )
        .await;
        assert!(response.get("error").is_none(), "{response}");
        responder.abort();
    }

    /// Missing semantic capabilities leave source useful, with honest range uncertainty.
    #[tokio::test]
    async fn symbol_context_source_survives_unsupported_semantics_and_bounds_bytes() {
        let fixture = support_fixture(
            vec![("rust", "rust", lsp_types::ServerCapabilities::default())],
            McpConfig::default(),
        );
        let source = format!("fn main() {{}}\n{}", "x".repeat(20_000));
        std::fs::write(&fixture.file, &source).unwrap();
        let response=tools_call_over_the_wire(fixture.server.for_new_session(),serde_json::json!({
            "name":"get_symbol_context","arguments":{"file_path":fixture.file,"line":1,"character":4,
                "sections":["highlights","hover","source","diagnostics","inlay_hints"]}
        })).await;
        let bundle = &response["result"]["structuredContent"];
        assert_eq!(
            bundle["sections"]["source"]["status"], "partial",
            "{response}"
        );
        assert_eq!(bundle["sections"]["source"]["reason"], "text_budget");
        assert_eq!(
            bundle["sections"]["source"]["data"]["text"],
            "fn main() {}\n"
        );
        assert_eq!(bundle["sections"]["hover"]["status"], "unsupported");
        for name in ["diagnostics", "inlay_hints", "highlights"] {
            assert_eq!(bundle["sections"][name]["status"], "unavailable");
            assert_eq!(bundle["sections"][name]["reason"], "range_unavailable");
        }
        assert_eq!(bundle["target"]["range_fidelity"], "unknown");
        assert_eq!(bundle["truncated"], true);
        assert!(serde_json::to_vec(&response["result"]).unwrap().len() <= 131_072);
        std::fs::write(&fixture.file, "x".repeat(1_048_577)).unwrap();
        let oversized=tools_call_over_the_wire(fixture.server.for_new_session(),serde_json::json!({
            "name":"get_symbol_context","arguments":{"file_path":fixture.file,"line":1,"character":4,"sections":["source"]}
        })).await;
        let bundle = &oversized["result"]["structuredContent"];
        assert!(bundle.get("symbol_ref").is_none(), "{oversized}");
        assert!(
            bundle.get("symbol_ref_unavailable").is_none(),
            "{oversized}"
        );
        assert!(bundle.get("symbol_target").is_none(), "{oversized}");
        assert_eq!(
            bundle["symbol_target_unavailable"]["reason"],
            "source_unavailable"
        );
        assert_eq!(
            oversized["result"]["structuredContent"]["sections"]["source"]["reason"],
            "file_too_large"
        );
    }

    /// Invalid section and targeting envelopes never invoke a provider.
    #[tokio::test]
    async fn symbol_context_rejects_invalid_public_requests() {
        for extra in [
            serde_json::json!({"sections":[]}),
            serde_json::json!({"sections":["source","source"]}),
            serde_json::json!({"sections":["unknown"]}),
            serde_json::json!({"budget":100}),
            serde_json::json!({"resolve":null}),
            serde_json::json!({"resolve":"recursive"}),
            serde_json::json!({"symbol_name":"main"}),
        ] {
            let mut arguments = serde_json::json!({"file_path":"/a.rs","line":1,"character":4});
            arguments
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let result = tools_call_over_the_wire(
                create_test_server(),
                serde_json::json!({"name":"get_symbol_context","arguments":arguments}),
            )
            .await;
            assert!(
                result.get("error").is_some() || result["result"]["isError"] == true,
                "{result}"
            );
        }
    }
    /// Unknown ranges use a clipped centered window, including short file edges.
    #[tokio::test]
    async fn symbol_context_clips_centered_source_at_file_edges() {
        let fixture = support_fixture(
            vec![("rust", "rust", lsp_types::ServerCapabilities::default())],
            McpConfig::default(),
        );
        let source = format!("1\n2\n3\n4\n5\n{}\n7\n8\n9\n10", "x".repeat(20_000));
        std::fs::write(&fixture.file, source).unwrap();
        for (line, start, text) in [(1, 1, "1\n2\n3\n"), (10, 8, "8\n9\n10")] {
            let response=tools_call_over_the_wire(fixture.server.for_new_session(),serde_json::json!({
                "name":"get_symbol_context","arguments":{"file_path":fixture.file,"line":line,"character":1,"sections":["source"]}
            })).await;
            let source = &response["result"]["structuredContent"]["sections"]["source"];
            assert_eq!(source["status"], "partial", "{response}");
            assert_eq!(source["reason"], "range_unavailable");
            assert_eq!(source["data"]["start_line"], start);
            assert_eq!(source["data"]["text"], text);
        }
    }

    /// Bundles retain provider order and a published empty cache after a failed pull.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "exercise bundle and unchanged standalone outcomes against the same provider and cache"
    )]
    async fn symbol_context_diagnostics_preserve_bundle_policy_and_standalone_compatibility() {
        use crate::test_lsp::{read_framed_message, write_error_response, write_response};
        for failed in [false, true] {
            let mut fixture = support_fixture(
                vec![(
                    "rust",
                    "rust",
                    lsp_types::ServerCapabilities {
                        document_symbol_provider: Some(lsp_types::DocumentSymbolProvider::Bool(
                            true,
                        )),
                        ..Default::default()
                    },
                )],
                McpConfig::default(),
            );
            std::fs::write(&fixture.file, "fn main() {\n}\n").unwrap();
            if failed {
                let uri = crate::bridge::path_to_uri(&fixture.file).unwrap();
                fixture
                    .server
                    .context
                    .notification_cache
                    .lock()
                    .await
                    .store_diagnostics(
                        &crate::config::ServerId::from_static("rust"),
                        &uri,
                        Some(1),
                        vec![],
                    );
            }
            let mut fake = fixture.fake_servers.pop().unwrap();
            let responder = tokio::spawn(async move {
                let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
                loop {
                    let request = read_framed_message(&mut wire).await;
                    if request.get("id").is_none() {
                        continue;
                    }
                    let response = match request["method"].as_str().unwrap() {
                        "textDocument/documentSymbol" => {
                            serde_json::json!([{"name":"main","kind":12,
                            "range":{"start":{"line":0,"character":0},"end":{"line":1,"character":1}},
                            "selectionRange":{"start":{"line":0,"character":3},"end":{"line":0,"character":7}}}])
                        }
                        "textDocument/diagnostic" if failed => {
                            write_error_response(
                                &mut fake.read_half_stdin,
                                &request["id"],
                                -32603,
                                "failed pull",
                            )
                            .await;
                            continue;
                        }
                        "textDocument/diagnostic" => serde_json::json!({"kind":"full","items":[
                            {"message":"later-first","range":{"start":{"line":1,"character":0},"end":{"line":1,"character":1}}},
                            {"message":"earlier-second","range":{"start":{"line":0,"character":4},"end":{"line":0,"character":5}}}
                        ]}),
                        method => panic!("unexpected request {method}"),
                    };
                    write_response(&mut fake.read_half_stdin, &request["id"], response).await;
                }
            });
            let response=tools_call_over_the_wire(fixture.server.for_new_session(),serde_json::json!({
                "name":"get_symbol_context","arguments":{"file_path":fixture.file,"line":1,"character":4,"sections":["diagnostics"]}
            })).await;
            let section = &response["result"]["structuredContent"]["sections"]["diagnostics"];
            if failed {
                assert_eq!(section["status"], "partial", "{response}");
                assert_eq!(section["reason"], "pull_failed");
                assert_eq!(section["data"]["origin"], "cache_after_failed_pull");
                assert_eq!(section["data"]["availability"], "published");
                assert_eq!(section["data"]["diagnostics"], serde_json::json!([]));
            } else {
                assert_eq!(section["status"], "ok", "{response}");
                assert_eq!(section["data"]["diagnostics"][0]["message"], "later-first");
                assert_eq!(
                    section["data"]["diagnostics"][1]["message"],
                    "earlier-second"
                );
            }
            let standalone = tools_call_over_the_wire(
                fixture.server.for_new_session(),
                serde_json::json!({
                    "name":"get_diagnostics","arguments":{"file_path":fixture.file}
                }),
            )
            .await;
            if failed {
                assert!(
                    standalone.get("error").is_some() || standalone["result"]["isError"] == true,
                    "{standalone}"
                );
            } else {
                assert_eq!(
                    standalone["result"]["structuredContent"]["diagnostics"][0]["message"],
                    "earlier-second"
                );
            }
            responder.abort();
        }
    }

    /// Source windows preserve logical EOF lines without changing bytes or prefix budgets.
    #[tokio::test]
    async fn symbol_context_source_logical_line_boundary_matrix() {
        use sha2::{Digest, Sha256};
        let fixture = support_fixture(
            vec![("rust", "rust", lsp_types::ServerCapabilities::default())],
            McpConfig::default(),
        );
        let mut cases = vec![(String::new(), 1, 1, String::new(), "range_unavailable")];
        for separator in ["\n", "\r\n", "\r"] {
            let text = format!("α🦀{separator}b{separator}c{separator}");
            for line in [1, 3] {
                cases.push((text.clone(), line, 1, text.clone(), "range_unavailable"));
            }
            cases.push((
                text,
                4,
                2,
                format!("b{separator}c{separator}"),
                "range_unavailable",
            ));
            let text = format!("α🦀{separator}b{separator}c");
            cases.push((text.clone(), 3, 1, text, "range_unavailable"));
            for line in [1, 2] {
                cases.push((
                    separator.to_owned(),
                    line,
                    1,
                    separator.to_owned(),
                    "range_unavailable",
                ));
            }
            cases.push((
                format!("a{separator}{}{separator}", "x".repeat(20_000)),
                1,
                1,
                format!("a{separator}"),
                "text_budget",
            ));
        }
        for (text, line, start, expected, reason) in cases {
            std::fs::write(&fixture.file, &text).unwrap();
            let response = tools_call_over_the_wire(
                fixture.server.for_new_session(),
                serde_json::json!({
                    "name":"get_symbol_context","arguments":{"file_path":fixture.file,
                        "line":line,"character":1,"sections":["source"]}
                }),
            )
            .await;
            let bundle = &response["result"]["structuredContent"];
            let section = &bundle["sections"]["source"];
            assert_eq!(
                section["status"], "partial",
                "line {line}, text {text:?}: {response}"
            );
            assert_eq!(section["reason"], reason);
            assert_eq!(section["data"]["text"], expected);
            assert_eq!(section["data"]["start_line"], start);
            assert_eq!(section["data"]["completeness"], "excerpt");
            assert_eq!(
                section["data"]["sha256"],
                format!("{:x}", Sha256::digest(text.as_bytes()))
            );
            assert_eq!(bundle["truncated"], reason == "text_budget");
        }
        let (client, _fake, _lanes) =
            crate::test_lsp::fake_lsp_client_with_redactions(crate::redaction::Redactions::new([
                ("TEST_TOKEN".to_owned(), "line-token-secret".to_owned()),
            ]));
        fixture
            .server
            .context
            .translator
            .register_client(crate::config::ServerId::from_static("rust"), client);
        let text = format!("line-token-secret\n{}\n", "x".repeat(20_000));
        std::fs::write(&fixture.file, &text).unwrap();
        let response = tools_call_over_the_wire(
            fixture.server.for_new_session(),
            serde_json::json!({
                "name":"get_symbol_context","arguments":{"file_path":fixture.file,
                    "line":1,"character":1,"sections":["source"]}
            }),
        )
        .await;
        let source = &response["result"]["structuredContent"]["sections"]["source"];
        assert_eq!(source["status"], "partial", "{response}");
        assert_eq!(source["reason"], "text_budget");
        assert_eq!(source["data"]["text"], "[redacted:TEST_TOKEN]\n");
        assert_eq!(source["data"]["redacted"], true);
        assert_eq!(
            source["data"]["sha256"],
            format!("{:x}", Sha256::digest(text.as_bytes()))
        );
    }
}
