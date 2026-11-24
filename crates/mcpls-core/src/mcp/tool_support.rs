//! Typed catalogue of the MCP tool surface and the `get_tool_support` report.
//!
//! [`McpTool`] names every tool exactly once and declares, via
//! [`McpTool::spec`], its name and which LSP route (if any) serves it, so the
//! report is derived from the same routing vocabulary the bridge enforces with.

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Serialize, Serializer};

use crate::bridge::{Capability, MemberStatus, MemberSupport, RouteSupport, ToolSupportSnapshot};
use crate::config::{LanguageId, ServerId, ToolKind, ToolPrefix, ToolProfile};
use crate::redaction::{Redactions, ServerText};

/// Where a tool's request is served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolBackend {
    /// Routed per file, by the language of the file argument.
    Document(ToolKind),
    /// Routed workspace-wide, without a language.
    Workspace(ToolKind),
    /// Routed directly to one configured provider, independently of file routes.
    WorkspaceDiagnostics,
    /// Answered by mcpls itself; needs no language server.
    Local,
}

/// Whether coverage refers to report languages, workspace routes, or local service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub(super) enum CoverageScope {
    Language,
    Workspace,
    Local,
}

impl ToolBackend {
    pub(super) const fn coverage_scope(self) -> CoverageScope {
        match self {
            Self::Document(_) => CoverageScope::Language,
            Self::Workspace(_) | Self::WorkspaceDiagnostics => CoverageScope::Workspace,
            Self::Local => CoverageScope::Local,
        }
    }
}

/// The static description of one [`McpTool`]: the single record from which
/// [`McpTool::name`] and [`McpTool::spec`] are derived.
#[derive(Debug, Clone, Copy)]
pub(super) struct ToolSpec {
    /// The unprefixed MCP tool name.
    pub(super) name: &'static str,
    /// The route serving the tool.
    pub(super) backend: ToolBackend,
}

/// Every MCP tool mcpls exposes, one variant per `#[tool]` handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum McpTool {
    GetSymbolContext,
    GetHover,
    GetDefinition,
    GetReferences,
    GetDiagnostics,
    GetWorkspaceDiagnostics,
    DiagnosticsDelta,
    RenameSymbol,
    PreviewFileMove,
    GetCompletions,
    ResolveCompletion,
    GetDocumentSymbols,
    GetDocumentOutline,
    FormatDocument,
    WorkspaceSymbolSearch,
    GetCodeActions,
    GetIncomingCalls,
    GetOutgoingCalls,
    GetCallGraph,
    PrepareTypeHierarchy,
    GetSupertypes,
    GetSubtypes,
    GetDocumentHighlights,
    FormatRange,
    GetSelectionRanges,
    GetFoldingRanges,
    GetCachedDiagnostics,
    GetServerLogs,
    GetServerMessages,
    GetSignatureHelp,
    GoToImplementation,
    GoToTypeDefinition,
    GetInlayHints,
    ResolveInlayHint,
    GetToolSupport,
    GoToDeclaration,
    RestartServer,
    FeedbackAdd,
    FeedbackList,
    FeedbackResolve,
    FeedbackReopen,
}

impl McpTool {
    /// Every tool, in registration order.
    pub(super) const ALL: [Self; 41] = [
        Self::GetSymbolContext,
        Self::GetHover,
        Self::GetDefinition,
        Self::GetReferences,
        Self::GetDiagnostics,
        Self::GetWorkspaceDiagnostics,
        Self::DiagnosticsDelta,
        Self::RenameSymbol,
        Self::PreviewFileMove,
        Self::GetCompletions,
        Self::ResolveCompletion,
        Self::GetDocumentSymbols,
        Self::GetDocumentOutline,
        Self::FormatDocument,
        Self::WorkspaceSymbolSearch,
        Self::GetCodeActions,
        Self::GetIncomingCalls,
        Self::GetOutgoingCalls,
        Self::GetCallGraph,
        Self::PrepareTypeHierarchy,
        Self::GetSupertypes,
        Self::GetSubtypes,
        Self::GetDocumentHighlights,
        Self::FormatRange,
        Self::GetSelectionRanges,
        Self::GetFoldingRanges,
        Self::GetCachedDiagnostics,
        Self::GetServerLogs,
        Self::GetServerMessages,
        Self::GetSignatureHelp,
        Self::GoToImplementation,
        Self::GoToTypeDefinition,
        Self::GetInlayHints,
        Self::ResolveInlayHint,
        Self::GetToolSupport,
        Self::GoToDeclaration,
        Self::RestartServer,
        Self::FeedbackAdd,
        Self::FeedbackList,
        Self::FeedbackResolve,
        Self::FeedbackReopen,
    ];

    /// Whether this tool belongs to the configured static catalog.
    pub(super) const fn enabled(self, profile: ToolProfile) -> bool {
        matches!(profile, ToolProfile::Full)
            || !matches!(
                self,
                Self::GetFoldingRanges | Self::GetSelectionRanges | Self::PrepareTypeHierarchy
            )
    }

    /// Byte length of the longest unprefixed tool name.
    #[expect(
        clippy::indexing_slicing,
        reason = "the loop condition keeps `i` below `ALL.len()`"
    )]
    pub(super) const MAX_NAME_BYTES: usize = {
        let mut max = 0;
        let mut i = 0;
        while i < Self::ALL.len() {
            let len = Self::ALL[i].name().len();
            if len > max {
                max = len;
            }
            i += 1;
        }
        max
    };

    /// The name and route of this tool.
    pub(super) const fn spec(self) -> ToolSpec {
        use ToolBackend::{Document, Local, Workspace};
        let (name, backend) = match self {
            Self::GetSymbolContext => ("get_symbol_context", Local),
            Self::GetHover => ("get_hover", Document(ToolKind::Hover)),
            Self::GetDefinition => ("get_definition", Document(ToolKind::Definition)),
            Self::GetReferences => ("get_references", Document(ToolKind::References)),
            Self::GetDiagnostics => ("get_diagnostics", Document(ToolKind::Diagnostics)),
            Self::GetWorkspaceDiagnostics => (
                "get_workspace_diagnostics",
                ToolBackend::WorkspaceDiagnostics,
            ),
            Self::DiagnosticsDelta => ("diagnostics_delta", Document(ToolKind::Diagnostics)),
            Self::RenameSymbol => ("rename_symbol", Document(ToolKind::Rename)),
            Self::PreviewFileMove => ("preview_file_move", Document(ToolKind::FileMove)),
            Self::GetCompletions => ("get_completions", Document(ToolKind::Completions)),
            Self::ResolveCompletion => ("resolve_completion", Document(ToolKind::Completions)),
            Self::GetDocumentSymbols => {
                ("get_document_symbols", Document(ToolKind::DocumentSymbols))
            }
            Self::GetDocumentOutline => {
                ("get_document_outline", Document(ToolKind::DocumentSymbols))
            }
            Self::FormatDocument => ("format_document", Document(ToolKind::FormatDocument)),
            Self::WorkspaceSymbolSearch => (
                "workspace_symbol_search",
                Workspace(ToolKind::WorkspaceSymbols),
            ),
            Self::GetCodeActions => ("get_code_actions", Document(ToolKind::CodeActions)),
            Self::GetIncomingCalls => ("get_incoming_calls", Document(ToolKind::CallHierarchy)),
            Self::GetOutgoingCalls => ("get_outgoing_calls", Document(ToolKind::CallHierarchy)),
            Self::GetCallGraph => ("get_call_graph", Document(ToolKind::CallHierarchy)),
            Self::PrepareTypeHierarchy => {
                ("prepare_type_hierarchy", Document(ToolKind::TypeHierarchy))
            }
            Self::GetSupertypes => ("get_supertypes", Document(ToolKind::TypeHierarchy)),
            Self::GetSubtypes => ("get_subtypes", Document(ToolKind::TypeHierarchy)),
            Self::GetDocumentHighlights => (
                "get_document_highlights",
                Document(ToolKind::DocumentHighlights),
            ),
            Self::FormatRange => ("format_range", Document(ToolKind::FormatRange)),
            Self::GetSelectionRanges => {
                ("get_selection_ranges", Document(ToolKind::SelectionRange))
            }
            Self::GetFoldingRanges => ("get_folding_ranges", Document(ToolKind::FoldingRange)),
            Self::GetCachedDiagnostics => ("get_cached_diagnostics", Local),
            Self::GetServerLogs => ("get_server_logs", Local),
            Self::GetServerMessages => ("get_server_messages", Local),
            Self::GetSignatureHelp => ("get_signature_help", Document(ToolKind::SignatureHelp)),
            Self::GoToImplementation => {
                ("go_to_implementation", Document(ToolKind::Implementation))
            }
            Self::GoToTypeDefinition => {
                ("go_to_type_definition", Document(ToolKind::TypeDefinition))
            }
            Self::GetInlayHints => ("get_inlay_hints", Document(ToolKind::InlayHints)),
            Self::ResolveInlayHint => ("resolve_inlay_hint", Document(ToolKind::InlayHints)),
            Self::GetToolSupport => ("get_tool_support", Local),
            Self::GoToDeclaration => ("go_to_declaration", Document(ToolKind::Declaration)),
            Self::RestartServer => ("restart_server", Local),
            Self::FeedbackAdd => ("feedback_add", Local),
            Self::FeedbackList => ("feedback_list", Local),
            Self::FeedbackResolve => ("feedback_resolve", Local),
            Self::FeedbackReopen => ("feedback_reopen", Local),
        };
        ToolSpec { name, backend }
    }

    /// The unprefixed MCP tool name.
    pub(super) const fn name(self) -> &'static str {
        self.spec().name
    }

    /// The capability this tool's call is gated on, or `None` when it is
    /// ungated or answered locally.
    pub(super) const fn capability(self) -> Option<Capability> {
        // A continuation checks its retained provider, and reports an
        // unsupported resolve as a result.
        if matches!(self, Self::ResolveCompletion | Self::ResolveInlayHint) {
            return None;
        }
        match self.spec().backend {
            ToolBackend::Document(kind) | ToolBackend::Workspace(kind) => {
                Capability::for_tool(kind)
            }
            ToolBackend::WorkspaceDiagnostics => Some(Capability::WorkspaceDiagnostics),
            ToolBackend::Local => None,
        }
    }
}

/// The client-visible name of `name` under an optional configured prefix.
pub(super) fn prefixed_tool_name(prefix: Option<&ToolPrefix>, name: &str) -> String {
    prefix.map_or_else(|| name.to_string(), |prefix| format!("{prefix}_{name}"))
}

/// How widely a tool is usable within its coverage scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ToolCoverage {
    /// Supported across the coverage scope.
    All,
    /// Supported for part of the coverage scope.
    #[serde(rename = "some")]
    Partial,
    /// Unsupported across the coverage scope (or nothing is configured).
    #[serde(rename = "none")]
    Unsupported,
    /// Not supported anywhere yet, but at least one server is still initializing.
    Unknown,
    /// Answered by mcpls itself; independent of language servers.
    Always,
}

impl ToolCoverage {
    fn from_routes<'a>(routes: impl Iterator<Item = &'a RouteSupport>) -> Self {
        let (mut total, mut supported, mut initializing) = (0_usize, 0_usize, false);
        for route in routes {
            total = total.saturating_add(1);
            match route {
                RouteSupport::Supported { .. } | RouteSupport::PushOnly { .. } => {
                    supported = supported.saturating_add(1);
                }
                RouteSupport::Initializing => initializing = true,
                RouteSupport::CapabilityNotAdvertised { .. } | RouteSupport::NoServer => {}
            }
        }
        if total == 0 {
            Self::Unsupported
        } else if supported == total {
            Self::All
        } else if supported > 0 {
            Self::Partial
        } else if initializing {
            Self::Unknown
        } else {
            Self::Unsupported
        }
    }
}

/// One route as the report spells it: the wire shape of [`RouteSupport`] and
/// [`MemberSupport`], where a fan-out member's server is optional so both
/// serialize alike.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
enum RouteStatus {
    /// The routed server is registered and advertises the tool's capability.
    Supported {
        /// The routed server.
        server: ServerId,
    },
    /// Registered and publishing diagnostics without a pull provider: answers come from the push cache.
    PushOnly {
        /// The routed server.
        server: ServerId,
    },
    /// Registered but does not advertise the capability.
    CapabilityNotAdvertised {
        /// The routed server.
        server: ServerId,
        /// The capability the server does not advertise.
        capability: Capability,
    },
    /// The routed server is still initializing, or its capabilities are unknown.
    Initializing {
        /// Set for fan-out members only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "ServerId")]
        server: Option<ServerId>,
    },
    /// Failed to start or died; this check does not restart it.
    Unavailable {
        /// The server.
        server: ServerId,
    },
    /// No server is routed for this tool.
    NoServer,
}

impl From<&RouteSupport> for RouteStatus {
    fn from(support: &RouteSupport) -> Self {
        match support {
            RouteSupport::Supported { server } => Self::Supported {
                server: server.clone(),
            },
            RouteSupport::PushOnly { server } => Self::PushOnly {
                server: server.clone(),
            },
            RouteSupport::CapabilityNotAdvertised { server, capability } => {
                Self::CapabilityNotAdvertised {
                    server: server.clone(),
                    capability: *capability,
                }
            }
            RouteSupport::Initializing => Self::Initializing { server: None },
            RouteSupport::NoServer => Self::NoServer,
        }
    }
}

impl From<&MemberSupport> for RouteStatus {
    fn from(member: &MemberSupport) -> Self {
        let server = member.server().clone();
        match member.status() {
            MemberStatus::Supported => Self::Supported { server },
            MemberStatus::CapabilityNotAdvertised { capability } => Self::CapabilityNotAdvertised {
                server,
                capability: *capability,
            },
            MemberStatus::Initializing => Self::Initializing {
                server: Some(server),
            },
            MemberStatus::Unavailable => Self::Unavailable { server },
        }
    }
}

/// A route with its configured language labels.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(super) struct LanguageGroup {
    languages: Vec<LanguageId>,
    #[serde(flatten)]
    support: RouteStatus,
}

/// The routes of one tool in the report.
///
/// Serializes as a flat array. Document routes and workspace diagnostics
/// providers carry language labels. Other workspace routes omit them.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ToolRoutes {
    /// Document routes grouped by support, or diagnostics providers in config order.
    WithLanguages(Vec<LanguageGroup>),
    /// Workspace-wide tool: its one route.
    Workspace(RouteSupport),
    /// Workspace-wide tool asked of several servers: one route per server, in
    /// config order.
    FanOut(Vec<MemberSupport>),
}

impl ToolRoutes {
    /// Group `routes` (one per language) by identical support, keeping the
    /// order in which each distinct support is first seen.
    fn grouped(routes: Vec<(LanguageId, RouteSupport)>) -> Self {
        let mut groups: Vec<LanguageGroup> = Vec::new();
        for (language, support) in routes {
            let support = RouteStatus::from(&support);
            match groups.iter_mut().find(|group| group.support == support) {
                Some(group) => group.languages.push(language),
                None => groups.push(LanguageGroup {
                    languages: vec![language],
                    support,
                }),
            }
        }
        Self::WithLanguages(groups)
    }
}

/// One support route.
#[derive(JsonSchema)]
#[expect(
    dead_code,
    reason = "describes the wire shape for schema generation only"
)]
struct RouteShape {
    /// Languages grouped by status, or configured languages of a workspace diagnostics provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    languages: Option<Vec<LanguageId>>,
    #[serde(flatten)]
    support: RouteStatus,
}

impl JsonSchema for ToolRoutes {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("ToolRoutes")
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        <Vec<RouteShape>>::json_schema(generator)
    }
}

impl Serialize for ToolRoutes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::WithLanguages(groups) => serializer.collect_seq(groups),
            Self::Workspace(support) => {
                serializer.collect_seq(std::iter::once(RouteStatus::from(support)))
            }
            Self::FanOut(members) => serializer.collect_seq(members.iter().map(RouteStatus::from)),
        }
    }
}

/// One tool in the report.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ToolEntry {
    name: String,
    coverage: ToolCoverage,
    coverage_scope: CoverageScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    routes: Option<ToolRoutes>,
}

/// The `get_tool_support` response.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ToolSupportReport {
    runtime_provenance: &'static super::runtime_provenance::RuntimeProvenance,
    languages: Vec<LanguageId>,
    tools: Vec<ToolEntry>,
}

impl ToolSupportReport {
    /// Build the report over `languages` (the domain of every per-document
    /// tool) from `snapshot`, naming tools as clients see them under `prefix`.
    pub(super) fn build(
        snapshot: &ToolSupportSnapshot,
        languages: &[LanguageId],
        prefix: Option<&ToolPrefix>,
        profile: ToolProfile,
    ) -> Self {
        let tools = McpTool::ALL
            .iter()
            .filter(|tool| tool.enabled(profile))
            .map(|tool| {
                let spec = tool.spec();
                let (coverage, routes) = match spec.backend {
                    ToolBackend::Local => (ToolCoverage::Always, None),
                    ToolBackend::Document(kind) => {
                        let routes: Vec<_> = languages
                            .iter()
                            .map(|language| {
                                (
                                    language.clone(),
                                    snapshot.document_support_gated(
                                        language,
                                        kind,
                                        tool.capability(),
                                    ),
                                )
                            })
                            .collect();
                        let coverage = ToolCoverage::from_routes(routes.iter().map(|(_, s)| s));
                        let push_only = routes
                            .iter()
                            .any(|(_, s)| matches!(s, RouteSupport::PushOnly { .. }));
                        (
                            coverage,
                            (coverage != ToolCoverage::All || push_only)
                                .then(|| ToolRoutes::grouped(routes)),
                        )
                    }
                    ToolBackend::Workspace(kind) => {
                        let support = snapshot.workspace_support(kind);
                        let coverage = ToolCoverage::from_routes(std::iter::once(&support));
                        let members = snapshot.workspace_members(kind);
                        let routes = if members.is_empty() {
                            (coverage != ToolCoverage::All)
                                .then_some(ToolRoutes::Workspace(support))
                        } else {
                            Some(ToolRoutes::FanOut(members))
                        };
                        (coverage, routes)
                    }
                    ToolBackend::WorkspaceDiagnostics => {
                        let members = snapshot.workspace_diagnostic_members();
                        let supported = members
                            .iter()
                            .filter(|member| matches!(member.status(), MemberStatus::Supported))
                            .count();
                        let coverage = if members.is_empty() {
                            ToolCoverage::Unsupported
                        } else if supported == members.len() {
                            ToolCoverage::All
                        } else if supported > 0 {
                            ToolCoverage::Partial
                        } else if members
                            .iter()
                            .any(|member| matches!(member.status(), MemberStatus::Initializing))
                        {
                            ToolCoverage::Unknown
                        } else {
                            ToolCoverage::Unsupported
                        };
                        let routes = members
                            .iter()
                            .map(|member| LanguageGroup {
                                languages: snapshot.configured_languages_for(member.server()),
                                support: RouteStatus::from(member),
                            })
                            .collect();
                        (coverage, Some(ToolRoutes::WithLanguages(routes)))
                    }
                };
                ToolEntry {
                    name: prefixed_tool_name(prefix, spec.name),
                    coverage,
                    coverage_scope: spec.backend.coverage_scope(),
                    routes,
                }
            })
            .collect();
        Self {
            runtime_provenance: super::runtime_provenance::current(),
            languages: languages.to_vec(),
            tools,
        }
    }
}

// Languages and tool names come from configuration, not from a server.
impl ServerText for ToolSupportReport {
    fn redact_server_text(&mut self, _redactions: &Redactions) {
        let Self {
            runtime_provenance: _,
            languages: _,
            tools: _,
        } = self;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ServerId;

    fn supported() -> RouteSupport {
        RouteSupport::Supported {
            server: ServerId::from_static("s"),
        }
    }

    #[test]
    fn coverage_distinguishes_all_some_none_unknown() {
        let missing = RouteSupport::NoServer;
        assert_eq!(
            ToolCoverage::from_routes([].iter()),
            ToolCoverage::Unsupported
        );
        assert_eq!(
            ToolCoverage::from_routes([supported(), supported()].iter()),
            ToolCoverage::All
        );
        assert_eq!(
            ToolCoverage::from_routes([supported(), missing.clone()].iter()),
            ToolCoverage::Partial
        );
        assert_eq!(
            ToolCoverage::from_routes([supported(), RouteSupport::Initializing].iter()),
            ToolCoverage::Partial
        );
        assert_eq!(
            ToolCoverage::from_routes([missing.clone(), RouteSupport::Initializing].iter()),
            ToolCoverage::Unknown
        );
        assert_eq!(
            ToolCoverage::from_routes([missing, RouteSupport::NoServer].iter()),
            ToolCoverage::Unsupported
        );
    }

    #[test]
    fn coverage_serializes_to_spec_names() {
        let names: Vec<String> = [
            ToolCoverage::All,
            ToolCoverage::Partial,
            ToolCoverage::Unsupported,
            ToolCoverage::Unknown,
            ToolCoverage::Always,
        ]
        .iter()
        .map(|c| {
            serde_json::to_value(c)
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
        assert_eq!(names, ["all", "some", "none", "unknown", "always"]);
    }

    #[test]
    fn tool_names_are_unique() {
        let mut names: Vec<&str> = McpTool::ALL.iter().map(|t| t.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), McpTool::ALL.len());
    }

    #[test]
    fn prefixed_tool_name_joins_with_underscore() {
        let prefix: ToolPrefix = "optics".parse().unwrap();
        assert_eq!(
            prefixed_tool_name(Some(&prefix), "get_hover"),
            "optics_get_hover"
        );
        assert_eq!(prefixed_tool_name(None, "get_hover"), "get_hover");
    }

    #[test]
    fn document_routes_group_identical_support_in_first_seen_order() {
        let none = RouteSupport::NoServer;
        let routes = ToolRoutes::grouped(vec![
            (LanguageId::from_static("c"), none.clone()),
            (LanguageId::from_static("go"), supported()),
            (LanguageId::from_static("java"), none),
            (LanguageId::from_static("rust"), supported()),
        ]);
        assert_eq!(
            serde_json::to_value(&routes).unwrap(),
            serde_json::json!([
                {"languages": ["c", "java"], "status": "no_server"},
                {"languages": ["go", "rust"], "status": "supported", "server": "s"},
            ])
        );
    }

    #[test]
    fn push_only_route_serializes_as_push_only_with_its_server() {
        let push_only = RouteSupport::PushOnly {
            server: ServerId::from_static("ts"),
        };
        assert_eq!(
            serde_json::to_value(RouteStatus::from(&push_only)).unwrap(),
            serde_json::json!({"status": "push_only", "server": "ts"})
        );
        assert_eq!(
            ToolCoverage::from_routes([&push_only].into_iter()),
            ToolCoverage::All
        );
    }

    fn conforms(
        root: &serde_json::Value,
        schema: &serde_json::Value,
        value: &serde_json::Value,
    ) -> bool {
        if let Some(target) = schema["$ref"].as_str() {
            let name = target.trim_start_matches("#/$defs/");
            return conforms(root, &root["$defs"][name], value);
        }
        if schema["type"] == "null" && !value.is_null() {
            return false;
        }
        for keyword in ["oneOf", "anyOf"] {
            if let Some(branches) = schema[keyword].as_array()
                && !branches.iter().any(|branch| conforms(root, branch, value))
            {
                return false;
            }
        }
        if let (Some(object), Some(required)) = (value.as_object(), schema["required"].as_array())
            && !required
                .iter()
                .all(|key| key.as_str().is_some_and(|key| object.contains_key(key)))
        {
            return false;
        }
        if let (Some(object), Some(properties)) =
            (value.as_object(), schema["properties"].as_object())
            && !properties.iter().all(|(key, property)| {
                object
                    .get(key)
                    .is_none_or(|child| conforms(root, property, child))
            })
        {
            return false;
        }
        match (value.as_array(), schema.get("items")) {
            (Some(items), Some(item_schema)) => {
                items.iter().all(|item| conforms(root, item_schema, item))
            }
            _ => true,
        }
    }

    #[test]
    fn serialized_report_conforms_to_the_published_output_schema() {
        let tool = crate::mcp::server::McplsServer::build_tool_router(None)
            .list_all()
            .into_iter()
            .find(|tool| tool.name == "get_tool_support")
            .unwrap();
        let schema = serde_json::Value::Object((*tool.output_schema.unwrap()).clone());
        let entry = |name: &str, coverage_scope, routes| ToolEntry {
            name: name.to_owned(),
            coverage: ToolCoverage::Partial,
            coverage_scope,
            routes: Some(routes),
        };
        let member = MemberSupport::new(ServerId::from_static("s"), MemberStatus::Supported);
        let report = ToolSupportReport {
            runtime_provenance: super::super::runtime_provenance::current(),
            languages: vec![LanguageId::from_static("rust")],
            tools: vec![
                entry(
                    "document",
                    CoverageScope::Language,
                    ToolRoutes::WithLanguages(vec![LanguageGroup {
                        languages: vec![LanguageId::from_static("rust")],
                        support: RouteStatus::from(&RouteSupport::NoServer),
                    }]),
                ),
                entry(
                    "workspace",
                    CoverageScope::Workspace,
                    ToolRoutes::Workspace(RouteSupport::NoServer),
                ),
                entry(
                    "fan_out",
                    CoverageScope::Workspace,
                    ToolRoutes::FanOut(vec![member]),
                ),
            ],
        };
        let value = serde_json::to_value(&report).unwrap();
        assert!(conforms(&schema, &schema, &value), "{value}\n{schema}");
    }

    #[test]
    fn workspace_route_serializes_without_languages() {
        assert_eq!(
            serde_json::to_value(ToolRoutes::Workspace(RouteSupport::NoServer)).unwrap(),
            serde_json::json!([{"status": "no_server"}])
        );
    }

    #[test]
    fn fan_out_routes_serialize_one_entry_per_server_without_languages() {
        let member = |server: &'static str, status| {
            MemberSupport::new(ServerId::from_static(server), status)
        };
        let routes = ToolRoutes::FanOut(vec![
            member("s", MemberStatus::Supported),
            member("b", MemberStatus::Initializing),
            member("c", MemberStatus::Unavailable),
            member(
                "d",
                MemberStatus::CapabilityNotAdvertised {
                    capability: Capability::WorkspaceSymbols,
                },
            ),
        ]);
        assert_eq!(
            serde_json::to_value(&routes).unwrap(),
            serde_json::json!([
                {"status": "supported", "server": "s"},
                {"status": "initializing", "server": "b"},
                {"status": "unavailable", "server": "c"},
                {
                    "status": "capability_not_advertised",
                    "server": "d",
                    "capability": "workspaceSymbolProvider",
                },
            ])
        );
    }

    #[test]
    fn an_anonymous_initializing_route_omits_the_server() {
        assert_eq!(
            serde_json::to_value(RouteStatus::from(&RouteSupport::Initializing)).unwrap(),
            serde_json::json!({"status": "initializing"})
        );
    }
}
