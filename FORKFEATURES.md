# Fork features

The `local-patches` branch builds on upstream [mcpls v0.10.0](https://github.com/bug-ops/mcpls/tree/accbb51bc2dbf4ada6b0773f34f976fd85325685).
Its Cargo package version is `0.11.0+insomnes.1` and includes selected backports
from [upstream v0.11.0](https://github.com/bug-ops/mcpls/tree/cac105cb11ab0559a75e544f0c76317b007206e0).
See [Accepting upstream changes](UPSTREAMACCEPTANCE.md) for the fork's maintenance procedure.

## Navigation and edits

- `get_document_outline` filters and pages symbols within a file. Use
  `file_paths` to read the first pages of up to 32 files in one approved
  workspace with shared filters. The batch returns an outcome for each file
  within a 128 KiB response limit. Continue a truncated outline with
  `file_path` and that file's continuation fields.
  [Document outlines](book/src/tools/code-intelligence.md#get_document_outline)
- `get_symbol_context` returns selected sections for one symbol, such as its
  source, hover information, or outgoing calls. To follow a result from an
  outline, symbol search, definition, reference, or call, request
  `include_targets: true` and pass the returned `symbol_target` to
  `get_symbol_context`. [Symbol context and portable targets](book/src/tools/symbol-context.md)
- `get_references` can group matches by file or filter them by path. On
  references and go-to results, `broader_context: true` requests the lines
  around each location and can be combined with `context: "symbol_source"`.
  [References and source excerpts](book/src/tools/code-intelligence.md#optional-navigation-source)
- `get_incoming_calls` and `get_outgoing_calls` accept a name or position
  directly, replacing standalone `prepare_call_hierarchy`. Use `get_call_graph`
  to follow callers or callees across multiple levels. [Call hierarchy](book/src/tools/hierarchies.md)
- Completion lists are ranked and bounded. Use `resolve_completion` for deferred
  details or documentation and `resolve_inlay_hint` for deferred label locations.
  Each takes a reference from the original list and the original file path in
  the same session. [Completions and inlay hints](book/src/tools/code-intelligence.md#get_completions)
- `rename_symbol` prepares the rename internally when supported, replacing
  standalone `prepare_rename`. Rename, formatting, and code actions return diff
  previews by default. Request `full: true` for raw edits. `preview_file_move`
  shows dependent edits, such as import updates, before the client moves a file.
  [Edit previews](book/src/tools/refactoring.md)

## Diagnostics

`get_diagnostics` accepts a batch of files from one workspace and can include
related locations. `get_workspace_diagnostics` pulls findings from one provider,
including for unopened files. `diagnostics_delta` compares one file with a saved
baseline. If the new report is incomplete, missing findings are marked uncertain.
[Diagnostics](book/src/tools/diagnostics.md)

## Running the fork

- One HTTP dispatcher can serve multiple approved worktrees with separate
  language servers and diagnostic caches. `get_workspace_status` reports their
  state. In an established HTTP session, pass a full local Git commit ID and
  workspace path to `open_snapshot`. Use the returned worktree path with the
  usual navigation tools. `close_snapshot` releases the session’s hold. The
  last release removes the worktree. [Worktree service and Git snapshots](book/src/advanced/worktree-service.md)
- The default `agent` profile omits folding ranges, selection ranges, and
  standalone type hierarchy preparation. Select `full` to expose those tools.
  Use `tools/list` for the connected instance’s catalog. [Tool profiles](book/src/tools/overview.md#tool-catalog)
- On Linux, workspaces can opt into Watchman for file change notifications.
  [File watching](book/src/reference/config.md#workspacefile_watching)
- Feedback tools store and track explicit reports locally. By default, mcpls
  also records aggregate tool counts and durations in SQLite. Set `MCPLS_USAGE=0`
  before startup to disable usage collection. [Feedback](book/src/tools/overview.md#local-feedback) · [Usage data](book/src/reference/tool-usage.md)
