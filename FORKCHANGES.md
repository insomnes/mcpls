# Fork changes

This fork is version `0.10.0+insomnes.1`. It merges the complete upstream
[v0.10.0](https://github.com/bug-ops/mcpls/releases/tag/v0.10.0) release at
`accbb51bc2dbf4ada6b0773f34f976fd85325685` with fork commit
`80a6dcc6c95912f673087e4c60277055b1d4dc08`. Both histories remain in the merge.

## Upstream behavior included

- The five location tools support `context:"symbol_source"`. The symbol-body pass
  uses bounded tracked text and deduplicates spans within the retained locations.
  The 16 MiB scan budget permits one cut to cross the limit.
- The bridge uses typed positions, URIs, workspace queries, parameter errors, and
  a shared five-level log and message enumeration.
- The LSP client limits `workspace/configuration` replies to 256 items and 4 MiB.
  The fork counts the serialized array, including brackets and commas, before
  copying settings.
- Permanent path failures skip diagnostic URI retries. Clears and lost publications
  still invalidate cached evidence through the resolver's fallback. Resource updates
  resume after a delivery task panic while the subscription registry remains valid.
- Both lockfiles select `rmcp` and `rmcp-macros` 3.10.0. The upstream release also
  includes bounded panic reporting, runtime log changes, and CI checks.

## Deliberate fork differences

- Oversized LSP requests with complete bounded ID and method tokens receive `-32600` even when params never closes. Oversized responses retain their closed-object attribution rule. Existing framing, notification silence and diagnostic-loss behavior remain.
- Client tool declarations retain finite reference-source alternatives, degradation literals and resolved-symbol fields through local schema normalization. Body and excerpt outcomes have distinct tags and retain their declared fields.

- Unix LSP launch remains native: accepted environment keys and values, command paths (including `=`), argv, working directory and stdio are preserved. Missing commands, nonexecutable commands and missing shebang interpreters retain native startup errors and restart reason `spawn_failed`. Abrupt parent death before watchdog binding can leave servers or descendants alive; this startup gap remains. After binding, the existing watchdog cleans up attributable and already-recorded descendants, including `setsid` descendants. Ancestry must remain attributable at discovery: a kernel orphaned-group SIGHUP/SIGCONT transition can kill the native leader before the first snapshot and leave reparented helpers unknown. An independent leader exit can cause the same limit. These gaps remain; native signal behavior is unchanged. Anchor and watchdog failure fallbacks retain their documented limits.

- The public Rust field `LspServerConfig.initialization_options` remains `Option<serde_json::Value>`. Private boundary adapters reject nested TOML datetimes. Settings and parent configuration Debug output redact values; initialization and configuration transmission preserve valid values.
- Every completion response is ranked before count or byte cuts, including responses with at most 100 candidates. Defaults remain 20 items and no documentation. Existing 65536-byte compact output and field-clipping limits, omission metadata, and provider completeness remain independent.
- `get_completions` returns inline detail when the provider supplies it. Set
  `include_documentation: true` for inline documentation. For deferred fields,
  request `include_completion_refs: true` and pass one reference and its original
  file to `resolve_completion` in the same session. It returns bounded display
  fields from the original provider. List again if the reference becomes stale.
- Set `include_targets: true` on `get_inlay_hints` to receive ordered label
  parts and any verified locations in the selected workspace. Pass one
  `hint_ref` and the original absolute `file_path` to `resolve_inlay_hint` in
  the same session. Resolve uses the issuing provider connection. Follow an
  emitted location through `get_symbol_context` with `sections: ["source"]`.
- For positive `get_document_outline` offsets, pass the previous page's
  `source_revision` and, in dispatcher mode, `runtime_generation`. Restart
  at offset zero on `stale_continuation`. When a dotted first-page query
  misses, the tool suggests a leaf-name query and, when valid, a qualified
  `get_symbol_context` request.
- `workspace_symbol_search` distinguishes zero provider candidates from
  candidates removed by the kind filter. If TypeScript lacks project context,
  the tool suggests outlining a source file in that project before retrying.
  Dispatcher results distinguish idle (`not_started`) providers from providers
  still `initializing`. Use a file-scoped request to start an idle provider.
- Diagnostic deltas qualify removals only from complete comparable evidence. Lost pushes remain visible as evicted evidence even when an older pull remains cached; uncertain removals stay conservative. Fresh recovery can restore ordinary comparisons.
- `get_diagnostics` accepts `include_related: true` for single-file and batch
  requests. It returns bounded related messages from the provider and verified
  locations in the selected workspace. Batch limits prioritize primary diagnostics.
  If a batch spans authorized workspaces with UTF-8 roots, `batch_workspace_conflict`
  reports the canonical roots and input indices so clients can split the request.
- `get_workspace_diagnostics` pulls fresh workspace diagnostics from one
  configured server. Use `directory_path` to filter findings before output
  limits. Failed reports include a reason, a retryable flag, and a next action.
  When a finding includes `navigation_position`, pass its line and character
  with `file_path` to a position-based tool. In standalone mode, retry
  `ServerInitializing` (`-32051`) while the provider starts. In dispatcher mode,
  check `get_workspace_status` for startup failures or backoff.
- `get_tool_support` reports `coverage_scope` as `language`, `workspace`, or
  `local`. A file selector narrows language coverage. Workspace coverage stays
  aggregated across applicable routes, and workspace diagnostics routes list
  each provider's configured languages.
- The dispatcher starts TSX and JSX providers on demand. It uses the configured
  React route for the tool and falls back to the base TypeScript or JavaScript
  route when the React route is absent. See [dispatcher configuration](book/src/advanced/worktree-service.md)
  for provider selection and checkout-specific Terraform and Bash setup.
- `get_references` accepts `include_targets:true` to attach portable occurrence targets or unavailable reasons to retained locations. Files mode omits portable targets. Copy each complete target into definition or context navigation without reconstructing coordinates.
- `get_incoming_calls` and `get_outgoing_calls` accept `include_targets:true`.
  Copy a retained call's `symbol_target` into `get_symbol_context` with
  `sections: ["source"]` to open the caller or callee. In dispatcher mode,
  the peer's file must select the runtime that returned the call.
- Portable symbol targets retain their existing format, consumers, workspace and source validation, runtime binding, and acquisition budgets. Multi-server symbols normalize with each producer's encoding before target acquisition.
- The fork retains its exact `globset = 0.4.20` pin and Unicode regex matching for Watchman registration patterns.
- `preview_file_move` proposes dependent edits for a single file move within one workspace. It uses the source language's `file_move` route and checks the server's static `workspace/willRenameFiles` filters. If the provider cancels the request, the tool returns the error after one attempt.
- By default, mcpls records each stdio or HTTP `tools/call` that reaches the
  handler once. A diagnostics batch counts as one call. Local SQLite history
  stores hourly counts and durations by workspace, tool, and outcome, with
  a daily rollup. Calls without a unique eligible workspace use `unattributed`.
  Set `MCPLS_USAGE=0` before startup to disable collection for that process.
  See [Local MCP Tool Usage](book/src/reference/tool-usage.md) for the stored fields and queries.
- Shared HTTP workspaces, workspace isolation, Watchman, call graphs, bounded
  navigation and edit previews, private local feedback, and both tool profiles
  are retained. See [Tool catalog](book/src/tools/overview.md#tool-catalog) for
  mode and profile differences. The unprefixed catalog allows 172500 compact
  bytes total, 9000 per tool, and 35000 for schema descriptions.

## Navigation source options

- Use `{"include_source":true}` for the legacy location excerpt in `source`.
- Use `{"broader_context":true}` for the same bounded excerpt in `broader_context`.
  When both flags are true, the excerpt appears once in `broader_context`.
- Use `{"context":"symbol_source","broader_context":true}` for the bounded body
  outcome in `source` and the location excerpt in `broader_context`.
  `include_source:true` also selects the excerpt when combined with symbol source.
- Reference file summaries support excerpts on selected examples within the
  65,536-byte summary limit. Symbol bodies require `mode:"locations"` and
  `same_as.item` indexes refer to the final locations array.

Location excerpts observe tracked or contained disk text, use the starting line
and up to two lines on either side, and apply configured redaction. The go-to
tools include the SHA-256 of the complete observed file with text excerpts.
A body or excerpt can be unavailable independently. Neither source mode verifies
analyzed freshness. See [Code Intelligence](book/src/tools/code-intelligence.md#optional-navigation-source)
for details and limits.

Release and registry publication are disabled for this fork. Existing workflow files remain available. The package version identifies the adopted release and fork revision; installation receipts use the full commit SHA and binary digest for exact provenance.

Subsequent accepted fork releases increment `insomnes.N`. The upstream base version changes only after deliberate adoption of a complete upstream release.
