//! Translation layer between MCP and LSP protocols.
//!
//! This module handles the bidirectional conversion between
//! MCP tool calls and LSP requests/responses.

mod client_path;
mod encoding;
mod indexing;
mod notifications;
mod published_uri;
pub mod resources;
mod signals;
mod state;
mod translator;
pub(crate) use translator::{
    CompletionOrigin, CompletionResolution, DiagnosticsView, MAX_NORMALIZED_LOCATIONS,
    RelatedDiagnostics, WorkspaceDiagnosticsReport,
};
mod workspace_roots;

pub use client_path::{ClientPath, InvalidClientPath};
pub use encoding::{InvalidPositionEncoding, LspLine, OffsetError, PositionEncoding, Utf16Column};
// Not part of the crate's public API surface (unlike `IndexingPolicy`/`IndexingState`
// above, both referenced from public signatures) -- these three exist only
// for `config`'s default-value/validation wiring, so `pub(crate)` avoids
// widening the public surface and keeps `indexing.rs`'s own intra-doc links
// to private items (`IndexingTracker::state`, `PROGRESS_LATCH_IDLE`) valid.
pub(crate) use indexing::{
    DEFAULT_INDEXING_READY_TIMEOUT_SECS, INDEXING_STALENESS_BOUND, IndexingReset, PROGRESS_SETTLE,
};
pub use indexing::{IndexingPolicy, IndexingState};
#[cfg(test)]
pub(crate) use notifications::DiagnosticEvidence;
pub(crate) use notifications::{
    BoundedDiagnostics, DiagnosticsKey, MAX_DIAGNOSTIC_ENTRIES, PushWrite, diagnostics_cache_key,
    on_lifecycle,
};
pub use notifications::{
    DiagnosticInfo, DiagnosticSources, LogEntry, LogLevel, NotificationCache, ReportedSeverity,
    ServerMessage, apply_lifecycle_notification,
};
#[cfg(test)]
pub(crate) use published_uri::resolve_one;
pub(crate) use published_uri::{Publication, PublicationKind, PublishedPathResolver};
pub use signals::{Indexed, IndexingSignal, RouteSignals};
pub use state::{
    Access, DocumentOpenState, DocumentTracker, DocumentVersion, OpenRequest, ResourceLimits,
    path_to_uri, uri_to_path,
};
pub(crate) use state::{InFlightGuard, LinePresence, Opening, try_path_to_uri};
#[cfg(test)]
pub(crate) use translator::MAX_FAILED_PULLS_PER_STATE;
pub use translator::{
    AddressableTool, Addressed, AnalysisFreshness, BoundedRange, CallGraphDirection, Capability,
    CheckedHierarchyItem, CodeActionKindFilter, Completion, CompletionTrigger, CompletionsResult,
    Contextual, ContextualDiagnostic, ContextualLocation, Diagnostic, DiagnosticsAnswer,
    DiagnosticsAvailability, DiagnosticsOrigin, DiagnosticsResult, DocumentChanges,
    DocumentDiagnosticsResult, DocumentHighlightEntry, DocumentHighlightKind,
    DocumentHighlightsResult, DocumentOutlineResult, DocumentSymbolsResult, DroppedEdits,
    EditPreview, EnclosingSymbol, EnclosingSymbolOutcome, EnrichmentSummary, FoldingKind,
    FoldingKindFilter, FoldingRangesResult, FoldingRegion, FormatDocumentResult, HierarchyItem,
    HoverResult, IndexCoverage, InvalidHierarchyItem, InvalidKindFilter, InvalidPosition,
    InvalidRange, InvalidTabSize, InvalidTextField, ItemIndex, KindFilter, KindFilterField,
    KindFilterInput, Location, LocationContext, LocationSource, LocationsResult,
    MAX_COLLAPSED_TEXT_BYTES, MAX_NEW_NAME_LENGTH, MAX_POSITION_VALUE, MAX_RANGE_LINES,
    MAX_RESTART_SERVER_IDS, MAX_SELECTION_CHAIN, MAX_SERVER_ID_BYTES, MAX_SYMBOL_NAME_BYTES,
    MAX_TAB_SIZE, MAX_TRIGGER_CHARACTER_BYTES, MAX_WORKSPACE_QUERY_BYTES, MemberStatus,
    MemberSupport, NavigationLocation, NavigationObservation, NavigationResult, NavigationSource,
    NewName, NotComputedReason, OutlineSymbol, Position, Position2D, PositionDegradation,
    PositionRange, PositionSource, PrepareRenameOutcome, PrepareRenameResult, PreviewSource,
    PreviewStatus, Range, ReferenceFile, ReferenceFileLimits, ReferenceFileSummary,
    ReferenceLocation, ReferenceLocationsResult, ReferenceMode, ReferenceOptions, ReferenceSource,
    ReferencesResult, RejectedKindFilter, Rejection, RenameOutcome, RenamePreparation,
    RenameResult, ResolvedSymbol, ResolvedTarget, RestartFailure, RestartOutcome,
    RestartServerResult, RestartTarget, ResultContext, RouteSupport, SelectionRangesResult,
    ServerIds, ServerIdsError, ServerRestartEntry, SourceOrigin, SourceOutcome, SourceSkipReason,
    SourceUnavailableReason, SuppliedVersion, Symbol, SymbolFidelity, SymbolKindFilter, SymbolName,
    SymbolQuery, SymbolTarget, SymbolTargetEnvelope, SymbolTargetUnavailable, TabSize, TextEdit,
    TextField, Translator, TypeHierarchyResult, UnavailableReason, WorkspaceQuery,
};
pub(crate) use translator::{
    CallGraphOptions, CallGraphStart, CallHierarchyPrepareResult, CallPathFilter,
    CodeActionsResult, DiagnosticsRole, FileMoveResult, HierarchyOrigin, IncomingCallsResult,
    InlayHintEntry, InlayHintResolution, InlayHintsResult, Interest, MAX_COMPANION_FILES,
    MAX_RETAINED_INLAY_HINTS, MAX_SWEPT_FILES_PER_TICK, NotificationReceivers, NotificationWiring,
    OutgoingCallsResult, SWEEP_INTERVAL, SelectionOrigin, ServerLogsResult, ServerMessagesResult,
    ServerStatus as WorkspaceSymbolServerStatus, SignatureHelpResult, SweepContext, SweepMemo,
    ToolSupportSnapshot, WorkspaceSymbolGuidance, WorkspaceSymbolGuidanceReason,
    WorkspaceSymbolResult, call_graph,
};
#[cfg(test)]
pub(crate) use workspace_roots::{CanonicalizeFn, ProcessCwd};
pub(crate) use workspace_roots::{
    EditUriVerdict, file_move_parent, join_relative_root, lexically_normalize, paths_equal_exact,
    probe_root, strip_root_exact,
};
pub use workspace_roots::{WorkspacePath, WorkspaceRoots};
