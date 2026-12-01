//! Workspace selection wraps the unchanged per-runtime tool implementations.

use std::collections::HashSet;
use std::path::Path;

use serde_json::{Value, json};

#[cfg(feature = "transport-http")]
use super::start_listen_lease;
use super::{
    Arc, CallToolRequestParams, CallToolResponse, ErrorCode, ListenUris, McpError, McplsServer,
    PathBuf, ResolvedResource, RoleServer, SubscriptionContext, Target, ToolCallContext,
    ToolRouter, parse_client_path, parse_uri,
};
use crate::bridge::{Translator, file_move_parent};
use crate::config::ServerId;
use crate::dispatcher::{CallTargetWorkspace, DispatchError, Lease};
use crate::mcp::tool_support::CoverageScope;

#[derive(Clone)]
pub(super) struct IdleWorkspaceSymbolProviders(pub(super) HashSet<ServerId>);

fn selector(
    arguments: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<PathBuf>, McpError> {
    arguments
        .get(key)
        .map(|value| {
            value.as_str().map(PathBuf::from).ok_or_else(|| {
                McpError::invalid_params(
                    format!("{key} must be an absolute path string"),
                    Some(json!({"code":"workspace_invalid","retryable":false})),
                )
            })
        })
        .transpose()
}

fn completed(value: Value) -> CallToolResponse {
    rmcp::model::CallToolResult::structured(value).into()
}

fn workspace_diagnostics_server(
    arguments: &serde_json::Map<String, Value>,
) -> Result<crate::config::ServerId, McpError> {
    if arguments
        .keys()
        .any(|key| !matches!(key.as_str(), "server" | "workspace_path" | "directory_path"))
    {
        return Err(McpError::invalid_params(
            "workspace diagnostics accepts only server, workspace_path, and directory_path",
            None,
        ));
    }
    arguments
        .get("server")
        .and_then(Value::as_str)
        .and_then(|id| crate::config::ServerId::new(id.to_owned()).ok())
        .ok_or_else(|| McpError::invalid_params("server must be a configured server ID", None))
}

async fn canonical_move_endpoint(path: &Path) -> Result<PathBuf, McpError> {
    let (parent, name) = file_move_parent(path).map_err(|_| DispatchError::invalid(path).wire())?;
    let canonical = tokio::fs::canonicalize(parent)
        .await
        .map_err(|_| DispatchError::invalid(path).wire())?;
    Ok(canonical.join(name))
}

fn hierarchy(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if let Some(properties) = map.get_mut("properties").and_then(Value::as_object_mut)
                && properties.contains_key("selectionRange")
                && properties.contains_key("uri")
            {
                properties.insert("dispatcher_context".into(), json!({"type":"string"}));
            }
            for child in map.values_mut() {
                hierarchy(child);
            }
        }
        Value::Array(array) => {
            for child in array {
                hierarchy(child);
            }
        }
        _ => {}
    }
}

fn add_configured_route(routes: &mut Vec<Value>, route: &Value, scope: &Value) {
    if routes.contains(route) {
        return;
    }
    // The same diagnostic provider ID can occur in several workspace profiles.
    // Keep the existing row and collect its language labels across alternatives.
    if scope == "workspace"
        && let Some(languages) = route["languages"].as_array()
        && let Some(existing) = routes.iter_mut().find(|existing| {
            existing["server"] == route["server"]
                && existing["status"] == route["status"]
                && existing["capability"] == route["capability"]
        })
        && let Some(existing_languages) = existing["languages"].as_array_mut()
    {
        for language in languages {
            if !existing_languages.contains(language) {
                existing_languages.push(language.clone());
            }
        }
    } else {
        routes.push(route.clone());
    }
}

pub(super) fn shape_workspace_schemas(router: &mut ToolRouter<McplsServer>) {
    for route in router.map.values_mut() {
        let name = route.attr.name.as_ref();
        let mut schema = (*route.attr.input_schema).clone();
        if matches!(
            name,
            "workspace_symbol_search"
                | "get_workspace_diagnostics"
                | "get_server_logs"
                | "get_server_messages"
                | "restart_server"
                | "get_tool_support"
        ) && let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut)
        {
            properties.insert("workspace_path".into(), json!({"type":"string"}));
        }
        if name == "get_document_outline"
            && let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut)
        {
            properties.insert("runtime_generation".into(), json!({"type":"string"}));
        }
        let mut value = Value::Object(schema);
        hierarchy(&mut value);
        if let Value::Object(schema) = value {
            route.attr.input_schema = Arc::new(schema);
        }
        if let Some(output) = &mut route.attr.output_schema {
            let mut value = Value::Object((**output).clone());
            hierarchy(&mut value);
            if let Value::Object(schema) = value {
                *output = Arc::new(schema);
            }
        }
    }
}

impl McplsServer {
    pub(super) async fn dispatch_tool(
        &self,
        mut request: CallToolRequestParams,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if self.tool_router.has_route(request.name.as_ref()) {
            match self.unprefixed(&request.name) {
                "get_diagnostics" => {
                    let arguments = request.arguments.get_or_insert_default();
                    if let Some(paths) = super::diagnostics_batch::paths(arguments)? {
                        return self.diagnostics_batch(paths, arguments, &context.ct).await;
                    }
                }
                "get_document_outline" => {
                    let arguments = request.arguments.get_or_insert_default();
                    if let Some((paths, params)) = super::outline_batch::parse(arguments)? {
                        return self.outline_batch(paths, params).await;
                    }
                }
                _ => {}
            }
        }
        self.dispatch_single_tool(request, context).await
    }

    pub(super) fn require_dispatcher(
        &self,
    ) -> Result<&Arc<crate::dispatcher::Dispatcher>, McpError> {
        self.dispatcher
            .as_ref()
            .ok_or_else(|| McpError::invalid_params("dispatcher mode is disabled", None))
    }

    fn configured_support(
        &self,
        dispatcher: &crate::dispatcher::Dispatcher,
    ) -> Result<CallToolResponse, McpError> {
        let mut languages = std::collections::BTreeSet::new();
        let mut grouped = std::collections::BTreeMap::<String, Vec<Value>>::new();
        for config in dispatcher.configured_profiles() {
            // Without a selected workspace these are alternatives, not one live router.
            for alternative in &config.lsp_servers {
                let router = crate::config::ToolRouter::from_configs([alternative])
                    .map_err(|e| self.render_error(e))?;
                let translator = crate::bridge::Translator::new()
                    .with_router(router)
                    .with_extensions(config.build_effective_language_map());
                translator.set_expected_servers(std::iter::once(alternative.id()).collect());
                let snapshot = translator.tool_support_snapshot();
                let languages_in_profile = snapshot.languages();
                languages.extend(languages_in_profile.iter().map(ToString::to_string));
                let report = super::ToolSupportReport::build(
                    &snapshot,
                    &languages_in_profile,
                    self.context.mcp.tool_prefix.as_ref(),
                    self.context.mcp.tool_profile,
                );
                let report = serde_json::to_value(report)
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                for tool in report
                    .get("tools")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let Some(name) = tool.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let entries = grouped.entry(name.to_string()).or_default();
                    for route in tool
                        .get("routes")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        add_configured_route(entries, route, &tool["coverage_scope"]);
                    }
                }
            }
        }
        // An alternative with no claim must not negate another possible route.
        for routes in grouped.values_mut() {
            let mut possible = std::collections::BTreeSet::new();
            let mut workspace_possible = false;
            for route in routes
                .iter()
                .filter(|route| route["status"] == "initializing")
            {
                if let Some(languages) = route["languages"].as_array() {
                    possible.extend(
                        languages
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned),
                    );
                } else {
                    workspace_possible = true;
                }
            }
            routes.retain_mut(|route| {
                if route["status"] != "no_server" {
                    return true;
                }
                route["languages"]
                    .as_array_mut()
                    .map_or(!workspace_possible, |languages| {
                        languages.retain(|language| {
                            !language
                                .as_str()
                                .is_some_and(|language| possible.contains(language))
                        });
                        !languages.is_empty()
                    })
            });
        }
        let tools = self
            .tool_router
            .list_all()
            .iter()
            .map(|tool| {
                let plain = self.unprefixed(&tool.name);
                // The dispatcher adds the local workspace status tool.
                let scope = super::McpTool::ALL
                    .iter()
                    .find(|kind| kind.name() == plain)
                    .map_or(CoverageScope::Local, |kind| kind.spec().backend.coverage_scope());
                if scope == CoverageScope::Local {
                    json!({"name":tool.name,"coverage":"always","coverage_scope":scope})
                } else {
                    let routes = grouped.remove(tool.name.as_ref()).unwrap_or_default();
                    let unknown = routes.iter().any(|route| route["status"] == "initializing");
                    let coverage = if unknown { "unknown" } else { "none" };
                    json!({"name":tool.name,"coverage":coverage,"coverage_scope":scope,"routes":routes})
                }
            })
            .collect::<Vec<_>>();
        Ok(completed(
            json!({"basis":"configured","languages":languages,"tools":tools,"runtime_provenance":super::super::runtime_provenance::current()}),
        ))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "input validation must precede workspace acquisition and demand"
    )]
    pub(super) async fn dispatch_single_tool(
        &self,
        mut request: CallToolRequestParams,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if !self.tool_router.has_route(request.name.as_ref()) {
            return self
                .tool_router
                .call(ToolCallContext::new(self, request, context))
                .await;
        }
        let name = self.unprefixed(&request.name).to_string();
        // Local tools manage their own state without starting an analyzer.
        if matches!(
            name.as_str(),
            "feedback_add"
                | "feedback_list"
                | "feedback_resolve"
                | "feedback_reopen"
                | "open_snapshot"
                | "close_snapshot"
        ) {
            return self
                .tool_router
                .call(ToolCallContext::new(self, request, context))
                .await;
        }
        let scoped = matches!(
            name.as_str(),
            "workspace_symbol_search"
                | "get_workspace_diagnostics"
                | "get_server_logs"
                | "get_server_messages"
                | "restart_server"
                | "get_tool_support"
        );
        let arguments = request.arguments.get_or_insert_default();
        if name == "resolve_completion" {
            super::completion::validate_resolve_arguments(arguments)?;
        }
        if name == "resolve_inlay_hint" {
            super::inlay_hints::validate_resolve_arguments(arguments)?;
        }
        if name == "get_workspace_diagnostics" {
            workspace_diagnostics_server(arguments)?;
            if arguments
                .get("directory_path")
                .is_some_and(|value| !value.is_null() && !value.is_string())
            {
                return Err(McpError::invalid_params(
                    "directory_path must be an absolute path string",
                    None,
                ));
            }
        }
        if name == "get_references"
            && arguments.get("mode").and_then(Value::as_str) == Some("files")
            && arguments.get("context").and_then(Value::as_str) == Some("symbol_source")
        {
            // Reject before selecting a workspace or resolving a named or opaque target.
            return Err(self.render_error(crate::Error::SymbolSourceRequiresLocations));
        }
        if name == "get_call_graph" {
            // Graph selectors inherit null-as-absent addressing. Required
            // direction and the new numeric options still reject null.
            arguments.retain(|key, value| {
                !value.is_null()
                    || !matches!(
                        key.as_str(),
                        "file_path"
                            | "line"
                            | "character"
                            | "symbol_name"
                            | "symbol_kind"
                            | "container"
                            | "item"
                            | "symbol_target"
                    )
            });
        }
        let envelope = arguments
            .get("symbol_target")
            .filter(|value| !value.is_null());
        if envelope.is_some()
            && !matches!(
                name.as_str(),
                "get_symbol_context"
                    | "get_hover"
                    | "get_definition"
                    | "get_references"
                    | "get_incoming_calls"
                    | "get_outgoing_calls"
                    | "get_call_graph"
            )
        {
            return Err(McpError::invalid_params(
                "symbol_target is not supported by this tool",
                None,
            ));
        }
        let envelope_file = if let Some(envelope) = envelope {
            if [
                "file_path",
                "symbol_ref",
                "line",
                "character",
                "symbol_name",
                "symbol_kind",
                "container",
                "item",
            ]
            .iter()
            .any(|key| arguments.get(*key).is_some_and(|value| !value.is_null()))
            {
                return Err(McpError::invalid_params(
                    "symbol_target cannot be combined with legacy addressing fields or item",
                    None,
                ));
            }
            let envelope: crate::bridge::SymbolTargetEnvelope =
                serde_json::from_value(envelope.clone())
                    .map_err(|error| McpError::invalid_params(error.to_string(), None))?;
            if !envelope.file_path.is_absolute() {
                return Err(McpError::invalid_params(
                    "symbol_target.file_path must be absolute",
                    None,
                ));
            }
            Some(envelope.file_path)
        } else {
            None
        };
        if name == "diagnostics_delta" {
            super::diagnostics_delta::validate(&Value::Object(arguments.clone()))?;
        }
        let workspace = if scoped {
            selector(arguments, "workspace_path")?
        } else {
            None
        };
        let Some(dispatcher) = &self.dispatcher else {
            if scoped {
                arguments.remove("workspace_path");
            }
            if name == "get_document_outline" {
                arguments.remove("runtime_generation");
            }
            if let Some(item) = arguments.get_mut("item").and_then(Value::as_object_mut) {
                item.remove("dispatcher_context");
            }
            if let Some(workspace) = workspace {
                if !workspace.is_dir() {
                    return Err(McpError::invalid_params(
                        "workspace_path must identify an existing directory",
                        Some(json!({"code":"workspace_invalid","retryable":false})),
                    ));
                }
                let client = parse_client_path(workspace)?;
                self.context
                    .workspace_roots
                    .validate(&client)
                    .await
                    .map_err(|e| self.render_error(e))?;
                arguments.remove("workspace_path");
            }
            return self
                .tool_router
                .call(ToolCallContext::new(self, request, context))
                .await;
        };
        let file = if envelope_file.is_some() {
            envelope_file.clone()
        } else if name == "get_tool_support"
            && arguments.get("file_path").is_some_and(Value::is_null)
        {
            None
        } else {
            selector(arguments, "file_path")?
        };
        if name == "get_workspace_status" {
            return self
                .tool_router
                .call(ToolCallContext::new(self, request, context))
                .await;
        }
        if name == "get_tool_support" && file.is_none() && workspace.is_none() {
            return self.configured_support(dispatcher);
        }

        let move_destination = if name == "preview_file_move" {
            Some(
                selector(arguments, "new_file_path")?
                    .ok_or_else(|| McpError::invalid_params("new_file_path is required", None))?,
            )
        } else {
            None
        };
        let (lease, origin) = self
            .select_tool_runtime(
                dispatcher,
                arguments,
                file.as_ref(),
                workspace.as_ref(),
                move_destination.as_deref(),
            )
            .await?;
        // Identity selection uses canonical paths; the scoped translator must
        // receive that same spelling after approval, including symlink aliases.
        let file = if let Some(file) = file {
            let canonical = if let Some(destination) = &move_destination {
                arguments.insert(
                    "new_file_path".into(),
                    json!(canonical_move_endpoint(destination).await?),
                );
                canonical_move_endpoint(&file).await?
            } else {
                tokio::fs::canonicalize(&file)
                    .await
                    .map_err(|_| DispatchError::invalid(&file).wire())?
            };
            if envelope_file.is_some() {
                if let Some(envelope) = arguments
                    .get_mut("symbol_target")
                    .and_then(Value::as_object_mut)
                {
                    envelope.insert("file_path".into(), json!(canonical));
                }
            } else {
                arguments.insert("file_path".into(), json!(canonical));
            }
            Some(canonical)
        } else {
            None
        };
        let resident = &lease.resident;
        if name == "get_document_outline" {
            let generation = arguments.remove("runtime_generation");
            if generation
                .as_ref()
                .is_some_and(|g| g.as_str() != Some(resident.generation.as_str()))
                || arguments.get("offset").and_then(Value::as_u64).unwrap_or(0) > 0
                    && generation.is_none()
            {
                return Err(DispatchError::stale_outline_generation().wire());
            }
        }
        if scoped {
            arguments.remove("workspace_path");
        }
        self.invoke_tool(lease, origin, file, name, request, context)
            .await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "resident validation, producing-server binding and final response budget share one lifecycle boundary"
    )]
    async fn invoke_tool(
        &self,
        lease: Lease,
        origin: Option<(crate::config::ServerId, String)>,
        file: Option<PathBuf>,
        name: String,
        request: CallToolRequestParams,
        mut context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let dispatcher = self.require_dispatcher()?;
        let resident = &lease.resident;
        dispatcher
            .validate(resident)
            .await
            .map_err(DispatchError::wire)?;
        let local_only = name == "diagnostics_delta"
            && request
                .arguments
                .as_ref()
                .is_some_and(|args| args.get("mode").is_some_and(|v| v == "cached"))
            || request
                .arguments
                .as_ref()
                .is_some_and(|arguments| arguments.get("item").is_some_and(|item| !item.is_null()))
            || matches!(
                name.as_str(),
                "get_server_logs"
                    | "get_server_messages"
                    | "get_cached_diagnostics"
                    | "resolve_completion"
                    | "resolve_inlay_hint"
                    | "restart_server"
            );
        let tool = super::McpTool::ALL
            .iter()
            .find(|tool| tool.name() == name)
            .and_then(|tool| match tool.spec().backend {
                super::super::tool_support::ToolBackend::Document(kind)
                | super::super::tool_support::ToolBackend::Workspace(kind) => Some(kind),
                super::super::tool_support::ToolBackend::Local
                | super::super::tool_support::ToolBackend::WorkspaceDiagnostics => None,
            });
        if name == "get_workspace_diagnostics" {
            let arguments = request.arguments.as_ref().ok_or_else(|| {
                McpError::invalid_params("server must be a configured server ID", None)
            })?;
            let server_id = workspace_diagnostics_server(arguments)?;
            resident
                .demand_named(dispatcher, &server_id)
                .await
                .map_err(|_| {
                    McpError::internal_error("workspace diagnostics provider unavailable", None)
                })?;
        } else if name == "get_tool_support"
            && let Some(file) = &file
        {
            let tools = super::McpTool::ALL.into_iter().filter_map(|tool| {
                if tool.enabled(self.context.mcp.tool_profile)
                    && let super::super::tool_support::ToolBackend::Document(kind) =
                        tool.spec().backend
                {
                    Some(kind)
                } else {
                    None
                }
            });
            resident
                .demand_file_support(dispatcher, file, tools)
                .await
                .map_err(DispatchError::wire)?;
        } else {
            resident
                .demand(dispatcher, file.as_deref(), local_only, tool)
                .await
                .map_err(DispatchError::wire)?;
        }
        let server = self.runtime_session(&lease).await?;
        if name == "workspace_symbol_search" {
            context
                .extensions
                .insert(IdleWorkspaceSymbolProviders(resident.idle_servers().await));
        }
        // Keep the token-checked connection through every dispatch await.
        let continuation = origin.is_some();
        let (origin, expected_incarnation) = origin.unzip();
        let bundle_calls = name == "get_symbol_context"
            && request
                .arguments
                .as_ref()
                .and_then(|args| args.get("sections"))
                .and_then(Value::as_array)
                .is_some_and(|sections| sections.iter().any(|section| section == "outgoing_calls"));
        // A definition may select another language's call-hierarchy route.
        // Keep its pre-request connection identity for the usual replacement guard.
        let bundle_router = server.context.translator.router_snapshot();
        let bundle_origins: std::collections::HashMap<_, _> = if bundle_calls {
            bundle_router
                .configured_languages()
                .iter()
                .filter_map(|language| {
                    let origin = bundle_router
                        .resolve(language.as_ref(), crate::config::ToolKind::CallHierarchy)?;
                    Some((origin.clone(), resident.incarnation(origin)?))
                })
                .collect()
        } else {
            std::collections::HashMap::new()
        };
        // A selected item follows the provider and generation retained by its handler.
        let binding_tool = if matches!(name.as_str(), "resolve_completion" | "resolve_inlay_hint") {
            None
        } else if bundle_calls {
            Some(crate::config::ToolKind::CallHierarchy)
        } else {
            tool
        };
        let mut origin = if let Some(origin) = origin {
            Some(origin)
        } else if let (Some(file), Some(tool)) = (&file, binding_tool) {
            let path = crate::bridge::ClientPath::try_from(file.clone())
                .map_err(|_| DispatchError::invalid(file).wire())?;
            let language = server
                .context
                .translator
                .language_for_path(&path)
                .await
                .map_err(|error| server.render_error(error))?;
            Translator::dispatcher_document_route(
                &server.context.translator.router_snapshot(),
                &language,
                tool,
            )
        } else {
            None
        };
        let mut incarnation = expected_incarnation.or_else(|| {
            origin
                .as_ref()
                .and_then(|origin| resident.incarnation(origin))
        });
        if continuation || name == "get_call_graph" && origin.is_some() && incarnation.is_some() {
            let authenticated = origin
                .as_ref()
                .zip(incarnation.as_ref())
                .and_then(|(origin, incarnation)| {
                    server
                        .context
                        .translator
                        .hierarchy_origin(origin, incarnation)
                })
                .ok_or_else(|| DispatchError::stale().wire())?;
            context.extensions.insert(authenticated);
        }
        if name == "resolve_inlay_hint"
            || matches!(
                name.as_str(),
                "get_incoming_calls" | "get_outgoing_calls" | "get_inlay_hints"
            ) && request
                .arguments
                .as_ref()
                .and_then(|args| args.get("include_targets"))
                .and_then(Value::as_bool)
                == Some(true)
        {
            context
                .extensions
                .insert(CallTargetWorkspace::new(dispatcher, &lease));
        }
        let mut result = tokio::select! {
            ()=resident.cancel().cancelled_owned()=>return Err(McpError::new(ErrorCode(-32056),"workspace invalidated while request was pending",Some(json!({"code":"workspace_invalidated","retryable":true})))),
            result=server.tool_router.call(ToolCallContext::new(server.as_ref(),request,context))=>result?,
        };
        dispatcher
            .validate(resident)
            .await
            .map_err(DispatchError::wire)?;
        if let CallToolResponse::Complete(output) = &mut result
            && let Some(value) = &mut output.structured_content
        {
            if name == "get_tool_support" {
                value["basis"] = json!("runtime");
                value["workspace_path"] = json!(resident.root());
                value["runtime_generation"] = json!(resident.generation);
            }
            if name == "get_document_outline" {
                value["runtime_generation"] = json!(resident.generation);
            }
            if bundle_calls
                && value
                    .get("sections")
                    .and_then(|sections| sections.get("outgoing_calls"))
                    .and_then(|section| section.get("data"))
                    .is_some_and(|data| data.get("calls").is_some() || data.get("items").is_some())
            {
                let target_file = value
                    .get("target")
                    .and_then(|target| target.get("file_path"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| DispatchError::stale().wire())?;
                let target = crate::bridge::ClientPath::try_from(PathBuf::from(target_file))
                    .map_err(|_| DispatchError::stale().wire())?;
                let language = server
                    .context
                    .translator
                    .language_for_path(&target)
                    .await
                    .map_err(|error| server.render_error(error))?;
                origin = Translator::dispatcher_document_route(
                    &bundle_router,
                    &language,
                    crate::config::ToolKind::CallHierarchy,
                );
                incarnation = origin
                    .as_ref()
                    .and_then(|origin| bundle_origins.get(origin))
                    .cloned();
                if origin.is_none() || incarnation.is_none() {
                    return Err(DispatchError::stale().wire());
                }
            }
            if let (Some(origin), Some(incarnation)) = (&origin, &incarnation) {
                if resident.incarnation(origin).as_ref() != Some(incarnation)
                    && name != "get_call_graph"
                {
                    return Err(DispatchError::stale().wire());
                }
                if name == "get_call_graph" {
                    if resident.incarnation(origin).as_ref() == Some(incarnation)
                        && !value["stop_reasons"]
                            .as_array()
                            .is_some_and(|r| r.iter().any(|v| v == "server_changed"))
                    {
                        if let Some(nodes) = value["nodes"].as_array_mut() {
                            for node in nodes {
                                if node["positions_base"] == 1
                                    && node["expansion_status"] != "excluded_scope"
                                {
                                    self.bind_items(&mut node["item"], &lease, origin, incarnation)
                                        .await;
                                }
                            }
                        }
                        if value.get("positions_degraded").is_none()
                            && let Some(items) = value.get_mut("items")
                        {
                            self.bind_items(items, &lease, origin, incarnation).await;
                        }
                    }
                } else if bundle_calls {
                    if let Some(data) = value
                        .get_mut("sections")
                        .and_then(|sections| sections.get_mut("outgoing_calls"))
                        .and_then(|section| section.get_mut("data"))
                    {
                        self.bind_items(data, &lease, origin, incarnation).await;
                    }
                } else {
                    self.bind_items(value, &lease, origin, incarnation).await;
                }
            }
            if name == "get_symbol_context" {
                super::symbol_context::enforce_response_budget(value);
            }
            if name == "get_call_graph" {
                crate::bridge::call_graph::enforce_final_bytes(value);
            }
            output.content = vec![rmcp::model::ContentBlock::text(value.to_string())];
        }
        Ok(result)
    }

    async fn select_tool_runtime(
        &self,
        dispatcher: &Arc<crate::dispatcher::Dispatcher>,
        arguments: &mut serde_json::Map<String, Value>,
        file: Option<&PathBuf>,
        workspace: Option<&PathBuf>,
        move_destination: Option<&Path>,
    ) -> Result<(Lease, Option<(crate::config::ServerId, String)>), McpError> {
        let item = arguments.get_mut("item").filter(|item| !item.is_null());
        let continuation = if let Some(item) = item {
            let token = item
                .get("dispatcher_context")
                .and_then(Value::as_str)
                .ok_or_else(|| DispatchError::stale().wire())?
                .to_string();
            item.as_object_mut()
                .ok_or_else(|| DispatchError::stale().wire())?
                .remove("dispatcher_context");
            let contexts = self.hierarchy_contexts.lock().await;
            let (generation, original, origin, incarnation) = contexts
                .get(&token)
                .cloned()
                .ok_or_else(|| DispatchError::stale().wire())?;
            drop(contexts);
            if *item != original {
                return Err(DispatchError::stale().wire());
            }
            Some((generation, origin, incarnation))
        } else {
            None
        };
        let (lease, origin) = if let Some((generation, origin, incarnation)) = continuation {
            let lease = dispatcher
                .existing(&generation, self.snapshot_owner.as_ref())
                .await
                .map_err(DispatchError::wire)?;
            crate::usage::observe_selection(lease.resident.root());
            dispatcher
                .validate(&lease.resident)
                .await
                .map_err(|_| DispatchError::stale().wire())?;
            if lease.resident.incarnation(&origin).as_ref() != Some(&incarnation) {
                return Err(DispatchError::stale().wire());
            }
            (lease, Some((origin, incarnation)))
        } else {
            let selection = if let Some(file) = file {
                let selected = dispatcher
                    .select_for(file.clone(), false, self.snapshot_owner.as_ref())
                    .await
                    .map_err(DispatchError::wire)?;
                if let Some(workspace) = workspace {
                    let other = dispatcher
                        .select_for(workspace.clone(), true, self.snapshot_owner.as_ref())
                        .await
                        .map_err(DispatchError::wire)?;
                    if selected.root() != other.root() {
                        return Err(McpError::invalid_params(
                            "file_path and workspace_path select different workspaces",
                            Some(json!({"code":"workspace_invalid","retryable":false})),
                        ));
                    }
                }
                if let Some(destination) = move_destination {
                    let (parent, _) = file_move_parent(destination)
                        .map_err(|_| DispatchError::invalid(destination).wire())?;
                    let other = dispatcher
                        .select_for(parent.to_path_buf(), true, self.snapshot_owner.as_ref())
                        .await
                        .map_err(DispatchError::wire)?;
                    if !selected.same_workspace(&other) {
                        return Err(McpError::invalid_params(
                            "file_path and new_file_path select different workspaces",
                            Some(json!({"code":"workspace_invalid","retryable":false})),
                        ));
                    }
                }
                selected
            } else if let Some(workspace) = workspace {
                dispatcher
                    .select_for(workspace.clone(), true, self.snapshot_owner.as_ref())
                    .await
                    .map_err(DispatchError::wire)?
            } else {
                return Err(McpError::invalid_params(
                    "workspace_path is required for this operation in dispatcher mode",
                    Some(json!({"code":"workspace_required","retryable":false})),
                ));
            };
            (
                dispatcher
                    .acquire(selection, self.snapshot_owner.as_ref())
                    .await
                    .map_err(DispatchError::wire)?,
                None,
            )
        };
        Ok((lease, origin))
    }

    pub(super) async fn dispatch_listen(
        &self,
        context: SubscriptionContext,
    ) -> Result<(), McpError> {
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
        if ListenUris::exceeds_budget(requested) {
            return Err(
                self.render_error(crate::bridge::resources::SubscriptionError::LimitReached.into())
            );
        }
        let _global = self
            .context
            .session
            .registry()
            .try_reserve_listen()
            .map_err(|e| self.render_error(e.into()))?;
        let mut runtimes = std::collections::BTreeMap::new();
        for raw in accepted {
            let (lease, server, resolved) = self.resource_session(raw).await?;
            let (_, _, uris) = runtimes
                .entry(lease.resident.generation.clone())
                .or_insert((lease, server, Vec::new()));
            uris.push((raw.clone(), resolved));
        }
        #[cfg(feature = "transport-http")]
        start_listen_lease(&context);
        let mut registrations = Vec::new();
        for (lease, server, resolved) in runtimes.values_mut() {
            let uris = Arc::new(ListenUris::from_resolved(std::mem::take(resolved)));
            let sink = context.sink().clone();
            let registration = server
                .context
                .session
                .registry()
                .try_reserve_listen()
                .map_err(|error| server.render_error(error.into()))?
                .register(uris.clone(), |uris| Target::Sink { sink, uris });
            let registration = server
                .settle_listen_startup_failures(registration, &uris)
                .await?;
            self.require_dispatcher()?
                .validate(&lease.resident)
                .await
                .map_err(DispatchError::wire)?;
            let cached = {
                let cache = server.context.notification_cache.lock().await;
                uris.canonical()
                    .filter(|(_, uri)| cache.is_listen_replayable(uri))
                    .map(|(uri, _)| uri.clone())
                    .collect::<Vec<_>>()
            };
            for uri in cached {
                registration.publish(&uri).await;
            }
            registrations.push(registration);
        }
        if runtimes.is_empty() {
            return Ok(());
        }
        let invalidations = runtimes
            .values()
            .flat_map(|(lease, _, _)| {
                let resident = &lease.resident;
                let hold = lease.snapshot_hold.as_deref().cloned();
                [resident.cancel(), resident.listen_closed()]
                    .into_iter()
                    .chain(hold)
                    .map(|token| Box::pin(token.cancelled_owned()))
            })
            .collect::<Vec<_>>();
        let result = tokio::select! {
            ()=context.cancelled()=>Ok(()),
            _=futures::future::select_all(invalidations)=>Err(McpError::new(ErrorCode(-32056),"workspace invalidated during diagnostic listen",Some(json!({"code":"workspace_invalidated","retryable":true})))),
        };
        drop(registrations);
        drop(runtimes);
        result
    }

    pub(super) async fn resource_session(
        &self,
        uri: &str,
    ) -> Result<(Lease, Arc<Self>, ResolvedResource), McpError> {
        let path = parse_uri(uri).map_err(|e| self.render_error(e.into()))?;
        let dispatcher = self.require_dispatcher()?;
        let selection = dispatcher
            .select_for(
                path.as_path().to_path_buf(),
                false,
                self.snapshot_owner.as_ref(),
            )
            .await
            .map_err(DispatchError::wire)?;
        let lease = dispatcher
            .acquire(selection, self.snapshot_owner.as_ref())
            .await
            .map_err(DispatchError::wire)?;
        let canonical = tokio::fs::canonicalize(path.as_path())
            .await
            .map_err(|_| DispatchError::invalid(path.as_path()).wire())?;
        lease
            .resident
            .demand(
                dispatcher,
                Some(&canonical),
                false,
                Some(crate::config::ToolKind::Diagnostics),
            )
            .await
            .map_err(DispatchError::wire)?;
        let server = self.runtime_session(&lease).await?;
        let canonical_uri = crate::bridge::resources::make_uri(&canonical)
            .map_err(|error| server.render_error(error.into()))?;
        let resolved = server
            .resolve_resource(&canonical_uri)
            .await
            .map_err(|error| server.render_error(error))?;
        Ok((lease, server, resolved))
    }

    pub(super) async fn runtime_session(&self, lease: &Lease) -> Result<Arc<Self>, McpError> {
        let mut sessions = self.workspace_sessions.lock().await;
        let generation = &lease.resident.generation;
        let hold = &lease.snapshot_hold;
        if let Some(server) = sessions.get(generation) {
            let same_hold = match (hold, &server.snapshot_hold_token) {
                (Some(admitted), Some(cached)) => Arc::ptr_eq(admitted, cached),
                (None, None) => true,
                _ => false,
            };
            if same_hold && hold.as_ref().is_none_or(|hold| !hold.is_cancelled()) {
                return Ok(server.clone());
            }
            if server
                .snapshot_hold_token
                .as_ref()
                .is_some_and(|old| old.is_cancelled())
            {
                // A new hold can replace a child after close. Clear the old
                // subscriptions before that child leaves the session map.
                server.context.session.clear_subscriptions().await;
            }
        }
        let mut server = lease
            .resident
            .server(self.require_dispatcher()?)
            .await
            .map_err(DispatchError::wire)?
            .with_stop(self.stop.clone());
        server.diagnostics_generation.clone_from(generation);
        server.completion_refs = self.completion_refs.clone();
        server.inlay_hint_refs = self.inlay_hint_refs.clone();
        server.snapshot_hold_token.clone_from(hold);
        let server = Arc::new(server);
        if let Some(hold) = hold {
            let invalid = lease.resident.cancel();
            if hold.is_cancelled() || invalid.is_cancelled() {
                // Requests admitted before close can finish without attaching
                // a child session to a later hold of the same runtime.
                return Ok(server);
            }
            self.reap_snapshot_session(generation.clone(), &server, hold.clone(), invalid);
        }
        sessions.insert(generation.clone(), server.clone());
        drop(sessions);
        Ok(server)
    }

    fn reap_snapshot_session(
        &self,
        generation: String,
        server: &Arc<Self>,
        hold: Arc<tokio_util::sync::CancellationToken>,
        invalid: tokio_util::sync::CancellationToken,
    ) {
        let sessions = Arc::downgrade(&self.workspace_sessions);
        let context = server.context.clone();
        let server = Arc::downgrade(server);
        tokio::spawn(async move {
            tokio::select! {
                () = hold.cancelled() => {},
                () = invalid.cancelled() => {},
            }
            context.session.clear_subscriptions().await;
            let Some(server) = server.upgrade() else {
                return;
            };
            if let Some(sessions) = sessions.upgrade() {
                let mut sessions = sessions.lock().await;
                if sessions
                    .get(&generation)
                    .is_some_and(|cached| Arc::ptr_eq(cached, &server))
                {
                    sessions.remove(&generation);
                }
            }
        });
    }

    pub(super) async fn clear_released_snapshot_subscriptions(&self) {
        let sessions: Vec<_> = self
            .workspace_sessions
            .lock()
            .await
            .values()
            .filter(|server| {
                server
                    .snapshot_hold_token
                    .as_ref()
                    .is_some_and(|hold| hold.is_cancelled())
            })
            .cloned()
            .collect();
        for server in sessions {
            server.context.session.clear_subscriptions().await;
        }
    }

    async fn bind_items(
        &self,
        value: &mut Value,
        lease: &Lease,
        origin: &crate::config::ServerId,
        incarnation: &str,
    ) {
        let mut pending = vec![value];
        while let Some(value) = pending.pop() {
            match value {
                Value::Object(object) => {
                    if object.contains_key("uri")
                        && object.contains_key("selectionRange")
                        && object.contains_key("range")
                        && object.contains_key("name")
                    {
                        let token = crate::dispatcher::opaque();
                        self.hierarchy_contexts.lock().await.insert(
                            token.clone(),
                            (
                                lease.resident.generation.clone(),
                                Value::Object(object.clone()),
                                origin.clone(),
                                incarnation.to_owned(),
                            ),
                        );
                        object.insert("dispatcher_context".into(), Value::String(token));
                    } else {
                        pending.extend(object.values_mut());
                    }
                }
                Value::Array(items) => pending.extend(items.iter_mut()),
                _ => {}
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod connection_tests {
    use std::process::Command;

    use rmcp::ServiceExt as _;

    use super::*;

    fn init_repo(root: &std::path::Path) -> std::io::Result<()> {
        std::fs::create_dir(root)?;
        assert!(
            Command::new("git")
                .arg("init")
                .arg(root)
                .output()?
                .status
                .success()
        );
        Ok(())
    }

    /// A completed MCP restart rejects old items without forwarding their opaque data.
    #[tokio::test]
    async fn hierarchy_continuation_rejects_replacement_connection() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("repo");
        init_repo(&root).unwrap();
        std::fs::write(root.join("file.py"), "x=1\n").unwrap();
        std::fs::write(root.join("marker"), "AUTHORED CONNECTION").unwrap();
        let events = temp.path().join("events.jsonl");
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/dispatcher_lsp.py");
        let profile = temp.path().join("profile.toml");
        std::fs::write(&profile, format!("[[lsp_servers]]\nlanguage_id='python'\ncommand='/usr/bin/python3'\nargs=[{script:?},{events:?}]\nfile_patterns=['*.py']\n")).unwrap();
        let config: crate::config::ServerConfig = toml::from_str(&format!("[dispatcher]\nenabled=true\n[[dispatcher.repositories]]\npath={root:?}\nprofile={profile:?}\n")).unwrap();
        let dispatcher = crate::dispatcher::Dispatcher::new(config.clone()).unwrap();
        let prototype = McplsServer::new(
            Arc::new(crate::bridge::Translator::new()),
            Arc::new(tokio::sync::Mutex::new(
                crate::bridge::NotificationCache::new(),
            )),
            crate::bridge::WorkspaceRoots::default(),
            crate::mcp::SubscriptionRegistry::new(),
            config.project_config_status,
            config.mcp,
        )
        .with_dispatcher(dispatcher.clone());
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = prototype.for_new_session();
        let task = tokio::spawn(async move {
            let service = server.serve(tokio::io::split(server_io)).await.unwrap();
            let _ = service.waiting().await;
        });
        let client = ().serve(tokio::io::split(client_io)).await.unwrap();
        let prepared = client
            .peer()
            .call_tool(
                CallToolRequestParams::new("get_incoming_calls").with_arguments(
                    json!({"file_path":root.join("file.py"),"line":1,"character":1})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            )
            .await
            .unwrap()
            .structured_content
            .unwrap();
        let item = prepared["calls"][0]["from"].clone();
        assert!(item["dispatcher_context"].is_string());
        let followed = client
            .peer()
            .call_tool(
                CallToolRequestParams::new("get_incoming_calls")
                    .with_arguments(json!({"item":item}).as_object().unwrap().clone()),
            )
            .await
            .unwrap();
        assert_eq!(
            followed.structured_content.unwrap()["calls"][0]["from"]["data"],
            item["data"]
        );
        // Each operation crosses the complete MCP tools/call boundary.
        client
            .peer()
            .call_tool(
                CallToolRequestParams::new("restart_server").with_arguments(
                    json!({"workspace_path":root,"servers":["python"]})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            )
            .await
            .unwrap();
        let before = std::fs::read_to_string(&events).unwrap().lines().count();
        let error = client
            .peer()
            .call_tool(
                CallToolRequestParams::new("get_incoming_calls")
                    .with_arguments(json!({"item":item}).as_object().unwrap().clone()),
            )
            .await
            .unwrap_err();
        match error {
            rmcp::ServiceError::McpError(error) => {
                assert_eq!(error.data.unwrap()["code"], "stale_continuation");
            }
            other => panic!("expected stale_continuation, got {other:?}"),
        }
        let later: Vec<Value> = std::fs::read_to_string(&events)
            .unwrap()
            .lines()
            .skip(before)
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(
            !later
                .iter()
                .any(|event| event["method"] == "callHierarchy/incomingCalls"),
            "old opaque item reached the replacement: {later:?}"
        );
        dispatcher.shutdown().await;
        client.cancel().await.unwrap();
        task.await.unwrap();
    }
}
