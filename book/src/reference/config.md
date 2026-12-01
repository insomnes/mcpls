# Configuration Reference

In this chapter you find every key of `mcpls.toml`, with type, default and rules. For a guided introduction read [Configuration](../guide/configuration.md) first. Unknown keys are rejected at startup.

## File structure

```text
[mcp]                   # optional presentation overrides
[workspace]             # optional workspace settings and limits
[[workspace.language_extensions]]   # optional, repeatable
[[lsp_servers]]         # one table per language server
[lsp_servers.heuristics]
[lsp_servers.initialization_options]
[lsp_servers.settings]
[lsp_servers.env]
```

Where the file is found is described in [Command Line and Environment](cli.md#--config).

## `[mcp]`

Controls the tool catalog and the text mcpls reports about itself. Every field is optional. `serverInfo.name`, `version` and `website_url` are not configurable.

| Key | Overrides | Default | Maximum |
|-----|-----------|---------|---------|
| `title` | `serverInfo.title` | `MCPLS - MCP to LSP Bridge` | 128 bytes |
| `description` | `serverInfo.description` | The crate description | 1024 bytes |
| `instructions` | `ServerInfo.instructions` | Built-in capability text | 4096 bytes |
| `tool_profile` | [Tool catalog profile](../tools/overview.md#tool-catalog) (`agent` or `full`) | `agent` | — |
| `location_format` | [URI format for navigation results](#location_format) (`uri` or `relative`) | `uri` | — |
| `tool_prefix` | Every tool name, as `{tool_prefix}_{tool}` | No prefix | 32 bytes |

Limits are in UTF-8 bytes. A whitespace-only value is rejected as empty; omit the key instead. `instructions` replaces the built-in text rather than appending to it. `tool_prefix` may contain only ASCII letters, digits, `_` and `-`, and must start and end with a letter or digit.

### `location_format`

Set `location_format = "relative"` under `[mcp]` to shorten eligible location URIs. The default `"uri"` preserves the full URI. In dispatcher mode, set it in the daemon configuration. See [Relative location URIs](../tools/overview.md#relative-location-uris).

## `[workspace]`

### `roots`

Array of strings. Default `[]`, meaning the process working directory.

Directories the servers analyze. Each must exist and is canonicalized before any server starts. An empty string is rejected. A relative root resolves against the directory of the config file when the file was named explicitly (`--config`, `MCPLS_CONFIG`, or a trusted project-local file), and against the process working directory when the file came from the user config directory. A file path is also accepted under a root-level system symlink spelling of a root (for example `/tmp/proj` for a root at `/private/tmp/proj` on macOS); links deeper in the tree are not admitted.

### `[workspace.file_watching]`

Client file watching is disabled by default. Enable the Linux Watchman backend in each workspace profile:

```toml
[workspace.file_watching]
backend = "watchman" # "disabled" or "watchman"
command = "watchman" # executable name or absolute path; never shell text
```

Install Watchman separately and use a stable executable path. Unknown backends and empty commands are rejected. Existing workspace trust rules apply to executable selection. Disabled mode starts no backend and preserves server-managed watching and request-time document synchronization.

Manage exclusions in each authorized root's `.watchmanconfig`:

```json
{"ignore_dirs":[".agnt-tsks"]}
```

`ignore_dirs` uses Watchman's root-relative directory semantics. On Linux local filesystems, excluded trees consume no parent-owned native watches. mcpls never modifies this file. An independently authorized child worktree can use its own root and exclusions. `WATCHMAN_CONFIG_FILE` selects global settings and cannot replace root exclusions.

For explicit enrollment, use the standalone Python 3.11+ helper from a checkout:

```bash
python3 scripts/setup-watch-exclusions.py \
  --profile "$HOME/.config/mcpls/profiles/rust.toml" \
  --root /srv/projects/example
```

The selected TOML workspace profile must set `workspace.file_watching.backend = "watchman"`.
The helper never executes the profile's commands. `--root` must name one existing
absolute directory without symlink components. The helper rejects symlink and
non-regular `.watchmanconfig` files. Run setup while other operators and tools are
not editing the root policy; concurrent edits are unsupported.

The default is a dry run with no writes. Add `--apply` to write the proposed
configuration. Each successful invocation prints one JSON object containing
`root`, `changed`, `applied`, `ignore_dirs`, and `backup`. `changed` reports a
configuration difference; `applied` reports whether this invocation wrote it.
`backup` is a path or `null`.

For a missing file or missing `ignore_dirs` key, the helper seeds this ordered list:

```json
[".agnt-tsks", "target", ".venv", "venv", "node_modules", "__pycache__",
 ".pytest_cache", ".mypy_cache", ".ruff_cache", ".tox", ".nox", ".uv-cache",
 ".uv_cache", ".hypothesis", ".next", ".nuxt", ".turbo", ".pnpm-store"]
```

An existing `ignore_dirs` array, including `[]`, is authoritative. The helper does
not merge defaults into it. It preserves existing order and duplicates. Add exact
paths with repeated `--exclude`; remove all exact matches with repeated `--include`:

```bash
python3 scripts/setup-watch-exclusions.py \
  --profile "$HOME/.config/mcpls/profiles/rust.toml" \
  --root /srv/projects/example \
  --exclude packages/web/node_modules --include target --apply
```

`--include` also removes a seeded default. Supplying the same path to both options
is an error. Later runs without overrides retain earlier additions and removals.
Identical invocations preserve the complete file bytes and create no backup.

Paths are literal, root-relative, and slash-separated. `node_modules` excludes
only that root-level tree; list `packages/web/node_modules` explicitly for a nested
tree. The helper never scans for nested directory names or traverses excluded
trees. New paths cannot contain empty, `.` or `..` components, backslashes, NUL,
or glob syntax (`*`, `?`, `[` or `]`). Absolute paths, `.git`, and `.git`
descendants are rejected. Existing legacy strings remain unchanged unless removed.

Changes preserve unrelated JSON values and the file's Unix permission mode.
Malformed JSON, non-object JSON, and invalid `ignore_dirs` arrays fail without
replacement. Before replacing an existing policy, the helper saves its original
bytes and mode under
`${XDG_STATE_HOME:-$HOME/.local/state}/mcpls/watch-config-backups/` in a private
directory. The backup location must be outside the selected root. A failed backup
leaves the policy unchanged. New policies use mode `0600` and need no backup.

To restore an existing policy, use the exact `backup` path from the JSON receipt:

```bash
cp --preserve=mode -- /absolute/backup/.watchmanconfig /srv/projects/example/.watchmanconfig
```

To roll back a newly created policy, remove its `.watchmanconfig`. Keep backups
until the resulting watcher behavior is confirmed. The helper never starts or
restarts a watcher. After changing an already active root policy, restart its
workspace runtime or service through the authorized operational procedure.
Exclusions reduce filesystem watching; language servers can still analyze
dependencies through their own configuration and import resolution.

Each workspace runtime owns a private, ephemeral Watchman daemon shared by its language servers and HTTP sessions. mcpls supports standard string glob registrations and WatchKind masks. RelativePattern objects are unsupported. Native watching does not follow directory symlinks outside authorized roots.

Enabled startup fails explicitly if Watchman is missing, its root configuration is malformed, or the platform is unsupported. Backend disconnect, cancellation, overflow, or a fresh instance after baseline makes affected LSP requests unavailable. Other workspace runtimes remain independent. No polling or native fallback is used. Restart the workspace runtime or mcpls service after restoring the backend. Restart also applies configuration and exclusion changes. To roll back, set `backend = "disabled"` and restart.

Filesystem notifications describe delivered changes, not completed language-server analysis. Indexing can finish later. Request-time `didOpen` and `didChange` synchronization remains active.

### `position_encodings`

Array of `"utf-8"`, `"utf-16"`, `"utf-32"`. Default `["utf-8", "utf-16"]`.

Encodings offered to each server during `initialize`, in order. Must be non-empty. See [Positions and Encodings](../advanced/positions.md).

### `heuristics_max_depth`

Integer, at most 64. Default `10`.

How deep the recursive project-marker search goes.

### `max_documents`

Integer. Default `100`; `0` disables the limit.

Documents kept open at once. At the limit the least recently used unlocked document is closed; if every document is in use, the call fails with a "document limit exceeded" error.

### `max_file_size`

Integer, bytes. Default `10485760` (10 MiB); `0` disables the limit. Values above `1073741824` (1 GiB) are rejected.

Largest file mcpls opens; larger files fail with a "file size limit exceeded" error.

### `max_concurrent_server_starts`

Integer, at least 1. Default `8`.

Servers starting at the same time. Others start as earlier ones finish `initialize`, in configuration order.

### `indexing_ready_timeout_seconds`

Integer, above 3 and below 60. Default `30`.

How long whole-workspace queries (hover, definition, references, rename, completions, code actions, call hierarchy) wait for the routed server to finish indexing, once a readiness signal has shown that indexing is in progress.

### `language_extensions`

Array of tables with `extensions` (array of strings, no leading dot, case-sensitive) and `language_id`. Default: the 30 mappings below.

```toml
[[workspace.language_extensions]]
extensions = ["py", "pyi", "pyw"]
language_id = "python"
```

Supplying any mapping replaces the defaults, so include every language you use.

#### Default language mappings

| Language | Extensions | Language ID |
|----------|-----------|-------------|
| Rust | rs | rust |
| Python | py, pyw, pyi | python |
| JavaScript | js, mjs, cjs | javascript |
| TypeScript | ts, mts, cts | typescript |
| TypeScript React | tsx | typescriptreact |
| JavaScript React | jsx | javascriptreact |
| Go | go | go |
| C | c, h | c |
| C++ | cpp, cc, cxx, hpp, hh, hxx | cpp |
| Java | java | java |
| Ruby | rb | ruby |
| PHP | php | php |
| Swift | swift | swift |
| Kotlin | kt, kts | kotlin |
| Scala | scala, sc | scala |
| Zig | zig | zig |
| Lua | lua | lua |
| Shell | sh, bash, zsh | shellscript |
| JSON | json | json |
| TOML | toml | toml |
| YAML | yaml, yml | yaml |
| XML | xml | xml |
| HTML | html, htm | html |
| CSS | css | css |
| SCSS | scss | scss |
| Less | less | less |
| Markdown | md, markdown | markdown |
| C# | cs | csharp |
| F# | fs, fsi, fsx | fsharp |
| R | r, R | r |

## `[[lsp_servers]]`

One table per language server.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `language_id` | string | required | Language identifier sent to the server |
| `command` | string | required | Executable, on `PATH` or absolute |
| `args` | array of strings | `[]` | Command-line arguments; must not contain a NUL byte. For `clangd`, mcpls appends result-limit and log options you did not write ([details](../guide/language-servers.md)) |
| `file_patterns` | array of strings | `[]` | Files this server serves ([forms](#file_patterns)) |
| `timeout_seconds` | integer, 1 to 900 | `30` | The `initialize` handshake |
| `request_timeout_seconds` | integer, 1 to 900 | `30` | Each LSP request behind a tool call |
| `initialization_options` | table | none | Sent in `initialize` |
| `settings` | table | none | Pushed after `initialized` |
| `env` | table of strings | `{}` | Environment variables for the server, size-limited ([`env`](#env)) |
| `heuristics` | table | none | Project markers |
| `name` | string | the `language_id` | Routing identity |
| `handles` | array of strings | unset (catch-all) | Routing values this server serves |
| `indexing` | `"disabled"` | unset | Opt out of indexing gating |
| `selection` | `"explicit"` or `"auto"` | `"explicit"` | Native TypeScript 7 selection |

### `file_patterns`

mcpls routes a file by its extension, or by its name when it has none, so a pattern only maps one extension or one extensionless name to this server's `language_id`.

- A final segment `*.EXT`, where `EXT` is letters, digits, `_`, `-` or `+`, for example `**/*.rs`. The directory part (`**/`, `src/**/`) is accepted and ignored.
- One pattern per extension: `["**/*.cpp", "**/*.h"]`. Brace expansion is not supported.
- An extensionless file by bare name, `NAME` or `**/NAME`, such as `Makefile`. The name is letters, digits, `_`, `-` or `+`, case-sensitive, with no directory part other than `**/`.
- Everything else is rejected at startup with an error naming the entry and pattern: character classes, `?`, `src/**`, `**/*`, dotfiles and dotted names (`.eslintrc`, `Makefile.am`), single files (`src/main.rs`) and multi-part extensions (`**/*.tar.gz`).

A file with no mapping fails with `no LSP server configured for language: plaintext`, followed by the file's extension or name and the configured patterns.

### `timeout_seconds` and `request_timeout_seconds`

`timeout_seconds` bounds the `initialize` handshake only. Raise it for servers that load a large project before answering, such as OmniSharp on a big solution.

`request_timeout_seconds` bounds one request attempt. Under the [request retry policy](../advanced/lifecycle.md#4-steady-state), a retry sequence can use four attempts with backoffs of 0.5, 1 and 2 seconds. A respawn can add up to `timeout_seconds` for a new handshake. A file-move preview sends one `workspace/willRenameFiles` request. Completion attempts are capped at 10 seconds. The shutdown request during teardown uses a fixed 5 seconds.

### `initialization_options` and `settings`

Free-form tables in the server's own vocabulary. Top-level dotted keys expand into nested objects, while keys inside values are left untouched. An empty `settings` table is rejected. A TOML datetime in either table is a load error, because JSON has no datetime type; write it as a string.

```toml
[lsp_servers.initialization_options]
cargo.features = "all"

[lsp_servers.settings]
"python.analysis.typeCheckingMode" = "strict"
```

For `typescript-language-server`, mcpls adds `tsserver.path` automatically unless you set it, or set other options without it ([TypeScript](../advanced/typescript.md)).

### `env`

The server does not inherit mcpls's environment. It is cleared, then `PATH`, `HOME`, `USERPROFILE`, `TMPDIR`, `TEMP`, `TMP` and the Windows system variables are passed on, and then `env` is applied and can override any of them. Setting `PATH` replaces the passthrough value. On Unix, your `PATH` is searched first, so a bare `command` becomes unresolvable unless your `PATH` contains it; Windows falls back to the parent's `PATH`. To add a directory, give an absolute `command` instead.

The table is checked when the configuration loads, and a violation names the server and the variable:

- A name or value must not contain a NUL byte, and a name must not contain `=`.
- One entry (`NAME=value` plus a terminator) is at most 128 KiB, or 32767 characters on Windows.
- The whole table is at most 128 KiB, which leaves room for the inherited environment and the arguments.
- On Windows, names that differ only in case, such as `Path` and `PATH`, are one variable and count as a duplicate.

Values are never printed in logs or debug output.

### `heuristics`

```toml
[lsp_servers.heuristics]
project_markers = ["Cargo.toml", "rust-toolchain.toml"]
```

The server is applicable when any marker matches. For each workspace root, mcpls checks for markers at the root first. It then searches recursively up to `heuristics_max_depth` and skips directories such as `node_modules`, `target`, and `.git`. An empty list or no table makes the server applicable to every workspace.

When the workspace root is a Git checkout root, the recursive search respects `.gitignore` and local `.git/info/exclude` rules. Linked worktrees use the shared `info/exclude` file. For a workspace rooted below the checkout, the parent checkout's `info/exclude` and ancestor `.gitignore` files fall outside the search.

### `name`

The routing identity, used by `--allow-server`, `restart_server` and error messages. Two servers may share a `language_id`, but each needs a distinct identity.

### `handles`

Restricts a server to exactly the listed routing values; unset means catch-all, serving every tool no other server claims for that language. The values are routing identifiers, not tool names:

| `handles` value | Tools it governs |
|-----------------|------------------|
| `hover` | `get_hover` |
| `definition` | `get_definition` |
| `type_definition` | `go_to_type_definition` |
| `declaration` | `go_to_declaration` |
| `implementation` | `go_to_implementation` |
| `references` | `get_references` |
| `diagnostics` | `get_diagnostics` and `get_cached_diagnostics` |
| `rename` | `rename_symbol` |
| `file_move` | `preview_file_move` |
| `completions` | `get_completions`, `resolve_completion` |
| `signature_help` | `get_signature_help` |
| `document_symbols` | `get_document_symbols` |
| `workspace_symbols` | `workspace_symbol_search` |
| `format_document` | `format_document` |
| `format_range` | `format_range` |
| `code_actions` | `get_code_actions` |
| `call_hierarchy` | `get_incoming_calls`, `get_outgoing_calls`, `get_call_graph` |
| `type_hierarchy` | `prepare_type_hierarchy`, `get_supertypes`, `get_subtypes` |
| `document_highlights` | `get_document_highlights` |
| `inlay_hints` | `get_inlay_hints`, `resolve_inlay_hint` |
| `selection_range` | `get_selection_ranges` |
| `folding_range` | `get_folding_ranges` |

The hierarchy values each govern one route, because an item is meaningful only to the server that produced it. Both diagnostics tools share a route so they are always answered by the same server.

Rules:

- At most one server per language may omit `handles`, and a tool may be claimed by one server per language.
- If two servers for one language are both applicable in the same workspace and share an identity, both omit `handles`, or both claim a tool, mcpls refuses to start and names the entries. Mutually exclusive `heuristics` make a pair unambiguous.
- If the server a tool is routed to fails to spawn, the tool falls back to the language's catch-all, if one is running. Otherwise it reports that no server is available, and never falls back to a server that declined it through `handles`.
- When a language has no catch-all, mcpls logs a warning naming the routing values no server claims.
- `workspace_symbol_search` has no language. It is sent to every server that claims `workspace_symbols` and to every catch-all, merged in config order, and fails only if none of them answers.

### `indexing`

Set to `"disabled"` to exempt this server from indexing-readiness gating, for a server whose readiness signal is unreliable or too slow to use as a gate.

### `selection`

Valid only on a `typescript-language-server` command, and written on the generated default `typescript` entry. `"auto"` lets mcpls replace `command` and `args` with the native TypeScript 7 server. See [TypeScript](../advanced/typescript.md#option-2-let-mcpls-choose).

## Complete examples

### Python, Go and TypeScript

```toml
[workspace]
roots = ["/Users/you/projects/myapp"]

[[lsp_servers]]
language_id = "python"
command = "pyright-langserver"
args = ["--stdio"]
file_patterns = ["**/*.py"]
timeout_seconds = 45

[lsp_servers.initialization_options]
python.analysis.typeCheckingMode = "basic"
python.analysis.autoSearchPaths = true

[[lsp_servers]]
language_id = "go"
command = "gopls"
file_patterns = ["**/*.go"]

[lsp_servers.initialization_options]
analyses.unusedparams = true
staticcheck = true

[[lsp_servers]]
language_id = "typescript"
command = "typescript-language-server"
args = ["--stdio"]
file_patterns = ["**/*.ts", "**/*.tsx", "**/*.js", "**/*.jsx"]

[lsp_servers.initialization_options]
preferences.quotePreference = "single"
preferences.importModuleSpecifierPreference = "relative"
```

### Everything at once

```toml
[mcp]
title = "My Custom Bridge"
description = "Internal LSP bridge for Acme Corp"
instructions = "Use get_hover before get_definition."
tool_prefix = "optics"

[workspace]
roots = ["/path/to/project"]
position_encodings = ["utf-8", "utf-16"]
heuristics_max_depth = 10
max_documents = 100
max_file_size = 10485760
max_concurrent_server_starts = 8
indexing_ready_timeout_seconds = 30

[[workspace.language_extensions]]
extensions = ["nu"]
language_id = "nushell"

[[lsp_servers]]
language_id = "rust"
command = "rust-analyzer"
args = []
file_patterns = ["**/*.rs"]
timeout_seconds = 30
request_timeout_seconds = 30

[lsp_servers.heuristics]
project_markers = ["Cargo.toml", "rust-toolchain.toml"]

[lsp_servers.initialization_options]
cargo.features = "all"
checkOnSave.command = "clippy"
```

## What's Next

If a configuration does not behave as you expect, see [Troubleshooting](../guide/troubleshooting.md).

## Worktree dispatcher

`[dispatcher]` mode uses approved Git repositories, non-Git roots, or automatic parent policies and service-selected profiles. See [Shared Worktree Service](../advanced/worktree-service.md) for configuration, path interpretation, lifecycle limits, and reload behavior. Enabled dispatcher mode rejects top-level `[workspace]` and `[[lsp_servers]]`.

`dispatcher.max_open_snapshots` is the maximum number of Git snapshots per process. It defaults to 8 and accepts a positive integer. The limit includes snapshots in creation and cleanup. See [Review two Git commits](../advanced/worktree-service.md#review-two-git-commits).

Optional `[[dispatcher.auto_workspaces]]` entries contain absolute `path` and `profile` fields. The default list is empty. Each `path` must be an existing parent directory; overlapping parents use the most specific policy. Automatic profiles must omit `workspace.roots` or set it to `["."]` and cannot set Rust `initialization_options.linkedProjects`. Explicit approvals take priority. Incoming canonical file paths select temporary roots by nearest ancestor project marker, Git root inside the parent, or containing directory. Markers do not suppress language demand for automatic contexts. These contexts use the existing limits above, including the default 600-second idle timeout, and disappear after cleanup. For automatic contexts in untrusted mode, executable/helper paths inside any automatic parent remain untrusted, even outside the selected root; `--allow-server` does not waive executable restrictions. In untrusted mode, all service profiles must resolve outside every automatic parent. Policy changes require restart. See [Automatic temporary workspaces](../advanced/worktree-service.md#automatic-temporary-workspaces) for access boundaries and root selection.

### Rust API compatibility

This fork keeps `LspServerConfig.initialization_options` as `Option<serde_json::Value>` and preserves the settings field type. Configuration adapters reject TOML datetimes, including nested array and object values. Valid initialization options and settings reach the language server unchanged. Parent configuration and settings Debug output redact their values.
