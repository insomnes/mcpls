# Code Intelligence

In this chapter you learn the tools for reading code: types, definitions, usages, outlines and completions. They answer "what is this, where does it come from, and who uses it". Addressing and result flags are explained in [Tools Overview](overview.md).

## Prerequisites

- You know how to [address code](overview.md#addressing-code).

## get_hover

Returns the type signature and documentation for the symbol at a position.

Arguments: `file_path`, and `line` with `character` or `symbol_name` (with optional `symbol_kind`, `container`).

```json
{ "file_path": "/work/app/src/models.rs", "line": 10, "character": 5 }
```

```json
{
  "contents": "```rust\nstruct User {\n    id: u64,\n    name: String,\n}\n```\n\nUser information structure.",
  "range": {
    "start": { "line": 10, "character": 5 },
    "end": { "line": 10, "character": 9 }
  }
}
```

The result is `null` when the server has no hover information for that position. Hover works best with statically typed languages.

## get_definition

Returns where a symbol is defined, across files and crates.

Arguments: the same addressing as `get_hover`, plus optional `context` (see [enclosing-symbol context](overview.md#enclosing-symbol-context) and [symbol source](overview.md#symbol-source)).

```json
{ "file_path": "/work/app/src/billing.rs", "symbol_name": "process_payment" }
```

```json
{
  "locations": [
    {
      "uri": "file:///work/app/src/billing.rs",
      "range": {
        "start": { "line": 23, "character": 1 },
        "end": { "line": 23, "character": 14 }
      }
    }
  ]
}
```

Several definitions produce several locations. A position without a definition produces an empty `locations` array.

### Optional navigation source

`get_definition`, `get_references`, `go_to_implementation`,
`go_to_type_definition`, and `go_to_declaration` accept boolean `include_source`
and `broader_context`. Both flags default to `false`. Declaration takes a
position. The other tools also accept symbol names.

| Options | Location fields |
|---------|-----------------|
| Default or `context:"enclosing_symbol"`, with both flags false | No source fields |
| `include_source:true` | Excerpt in `source` |
| `broader_context:true` with either value of `include_source` | Excerpt in `broader_context` |
| `context:"symbol_source"` with both flags false | Symbol body outcome in `source` |
| `context:"symbol_source"` with either excerpt flag true | Body in `source` and one excerpt in `broader_context` |

```json
{"file_path":"/work/app/src/billing.rs","symbol_name":"process_payment","context":"symbol_source","broader_context":true}
```

Body outcomes follow the [symbol-source contract](overview.md#symbol-source).
A body or excerpt can be unavailable independently. Excerpts use `status`
`text` or `unavailable`. For the four go-to tools, text includes the fields below.
Text includes `text`, `start_line` (1-based), `origin` (`tracked` or `disk`),
`sha256`, and `shortened`. The lowercase SHA-256 identifies the complete unredacted
observed file bytes, including bytes outside the excerpt. It does not identify
an analyzed snapshot or prove current disk freshness. Tracked source takes
precedence over a contained disk read; duplicate canonical files share one observation.

The preferred window includes the location's starting line and up to two lines
on each side. Columns and the location's ending line do not select source.
Original UTF-8 and LF, CRLF, and CR separators remain, except configured secret
redaction. No final newline is added. Empty source has line 1; a final separator
permits a trailing empty line. File boundaries alone do not set `shortened`.
When the window cannot fit, the whole target line is tried with `shortened:true`.
The excerpt never guarantees a complete definition body.

Limits per request are 100 candidate positions, 16 distinct attempted files,
1 MiB per complete file, 4 MiB aggregate acquisition/copy allowance including
charged growth lookahead, 2 KiB per excerpt, 64 KiB total finally redacted text,
and 2 MiB added compact JSON. Failed reads can reserve allowance conservatively.
The best-effort two-second deadline stops new acquisition and read chunks;
an in-flight OS operation can overrun it. These limits do not bound the original
LSP request or total response time. Final configured secret redaction preserves
the same text limits, with whole-line fallback or an unavailable outcome.

Unavailable outcomes contain only `status` and `reason`: `candidate_limit`,
`file_limit`, `source_budget`, `text_budget`, `deadline`, `access_denied`,
`read_failed`, `file_too_large`, `invalid_utf8`, or `line_unavailable`.
They respectively mean the candidate cap, file cap, acquisition allowance,
display allowance, deadline, containment authorization, file I/O, file size,
UTF-8 decoding, or source line prevented text. Candidate positions beyond 100
always report `candidate_limit`. Partial successes and failures coexist.

The selected workspace context authorizes source; external paths, non-file URIs,
and symlink escapes yield `access_denied`. Lexical `out_of_workspace` remains
advisory. Source failures preserve locations, order, duplicates, ranges,
`resolved_symbol`, enclosing context, `positions_degraded`, and `truncated`.
Disabled source omits the field and additional acquisition, copying, and hashing.
Source alone adds no LSP opens or semantic requests. Observations are read-only
and have no atomic consistency guarantee with LSP locations or later reads.

## get_references

Returns references reported by the language server, in server order, including duplicates.
When the call overlaps project loading, mcpls can retry once after loading ends. `indexing_in_progress: true` means the result may reflect a partial workspace index. This flag applies to both locations and files mode.

Arguments: addressing as above, `mode` (`"locations"` by default, or `"files"`),
`include_declaration` (default `false`), optional `context`,
`limit` (default 10, integer 1 through 10000), optional absolute `path_filter`,
`include_source`, `broader_context`, and `include_targets` (all default `false`).
Relative filters are rejected. Explicit null or non-boolean target flags fail.

With `include_targets:true`, each retained location has `symbol_target` or
`symbol_target_unavailable.reason`. Copy the complete envelope unchanged into
`get_definition` or `get_symbol_context`; it addresses that occurrence's
`range.start`. Existing source and enclosing context options remain independent.
Files mode accepts the flag without target fields or target acquisition.
See [portable target budgets, reasons, and lifecycle](symbol-context.md#copy-a-portable-target).

```json
{
  "file_path": "/work/app/src/errors.rs",
  "symbol_name": "Timeout",
  "container": "ApiError",
  "limit": 20,
  "path_filter": "/work/app/src/handlers",
  "context": "enclosing_symbol"
}
```

The filter selects that exact file or descendants by lexical path components.
It decodes file URIs and collapses `.` and `..` without resolving symlinks.
It supports no globs. Non-file URIs do not match a filter.
In locations mode, filtering scans the complete received response before applying the limit.
`matched_count` counts matching locations in that response, independently of `limit`.
`truncated: true` means matching locations were omitted. Neither field guarantees workspace-wide coverage.
The ordered prefix is not a representative usage audit. Continuation is deferred;
there is no cursor or offset. Increase `limit` or narrow `path_filter` for follow-up queries.
Smaller output does not guarantee less work by the LSP backend.


Use default `mode:"locations"` for a small set of occurrences or exact positions.
No preliminary files query is needed. Use `mode:"files"` to choose the next file
to inspect or compare reported counts per file. Summary metadata can make files
mode larger than a small locations response. The default mode is
`"locations"`; explicit `null` and unknown modes fail. In files mode, `locations`
is empty and `file_summary.files` contains groups in first-seen provider order.
Each group has the exact provider `uri`, `count` including duplicates, and the
first matching `example` with the usual location, warning, context, and optional
source fields. Different URI spellings remain separate, even for the same file.

`limit` bounds groups in this mode, with the same default 10 and range 1..10000.
Filtering precedes grouping. Counts include all matching locations in the
processed prefix, even when their groups are omitted from output. The summary
reports `received_count`, `processed_count` (including nonmatching locations),
`file_count`, `omitted_file_count`, `counts_complete`, `output_truncated`,
`counting_basis:"received_locations_including_duplicates"`, and `limits`.

Processing stops before exceeding 100000 locations, 8388608 aggregate UTF-8 URI
bytes, or 10000 distinct matching URIs. With `counts_complete:false`, group
counts, `matched_count`, and `file_count` are lower bounds for the received array.
These counts never guarantee complete workspace coverage. Group limits alone do
not make counts incomplete. `output_truncated:true` means known groups were
omitted by `limit` or the byte budget. Top-level `truncated:true` also covers
incomplete processing. An empty provider response retains `index_coverage`;
a nonempty response emptied by filtering does not.

The compact UTF-8 JSON for the entire `file_summary`, including example context
and source, is limited to 65536 bytes. Output keeps a prefix of whole groups.
Only selected examples receive normalization and optional enrichment; final byte
trimming can omit some selected groups. Existing source and context limits apply.
The `limits` fields are `max_processed_locations`, `max_uri_bytes`, `max_files`,
and `max_output_bytes`, with the values above. This bounds additional local work
and output; it does not bound the already received LSP response or backend work.

For a supported file URI, `file_path` is an absolute lexical path. When choosing
a file, query files first, then pass the chosen `file_path` as `path_filter` with `mode:"locations"`
to inspect details. For example, use `{"mode":"files","limit":5}` with your
symbol address, then add `{"path_filter":"/work/app/src/usage.rs"}` to a new
locations query. URI aliases can map to the same filter path. Unsupported URIs
remain visible with `file_path:null` and
`path_filter_unavailable:"unsupported_uri"`. This also applies when the decoded
path cannot be represented as a UTF-8 JSON string. Requested source failures remain
explicit. Source and positions do not form an atomic snapshot.

Each location preserves `uri`, `range`, advisory `out_of_workspace`, and optional `enclosing_symbol`.
The excerpt appears in `source` or `broader_context` as shown in the
[options table](#optional-navigation-source). It has one of these shapes:

```json
{"status":"text","text":"fn usage() {\n    call();\n}\n","start_line":10,"origin":"disk","shortened":false}
```

```json
{"status":"unavailable","reason":"access_denied"}
```

Text includes the reference's starting line and up to two lines on either side.
`start_line` is 1-based. Unicode and LF, CRLF, and CR line endings are preserved.
`origin` is `tracked` for text last synchronized to the server, or `disk` for a contained file read.
These snapshots are not atomic with the server's locations.
External paths and symlink escapes disclose no source, regardless of `out_of_workspace`.
Source enrichment does not open LSP documents or use a persistent cache.
With both excerpt flags false, the excerpt pass performs no reads or copies.
In files mode the excerpt applies to the selected examples.
`context:"symbol_source"` requires `mode:"locations"`.
Files mode rejects that context with `-32602` before acquiring source.
With `context` omitted or `"none"`, enclosing-symbol enrichment is also skipped.
Necessary document synchronization and position normalization still occur.
To request the previous defaults explicitly, use `"limit":100,"include_source":true`.

Fixed source limits per request are 100 candidate locations, 16 distinct files,
1 MiB per file, 4 MiB total read/copy allowance, 2 KiB per excerpt, and 64 KiB total excerpt text.
Each selected file is read or copied once, including duplicate references.
Failed reads and lookahead consume the allowance. A two-second best-effort deadline
stops further enrichment; an uninterruptible OS call can exceed it.
When a full window exceeds the remaining text allowance, the reference line alone
is returned with `shortened: true`. An oversized reference line is unavailable.
Failures and exhausted limits preserve locations with explicit reasons:
`candidate_limit`, `file_limit`, `source_budget`, `text_budget`, `deadline`,
`access_denied`, `read_failed`, `file_too_large`, `invalid_utf8`, or `line_unavailable`.

Only an originally empty server response carries `index_coverage`.
A filter-empty result from a nonempty response does not carry this note.
`synced_documents` counts documents currently synced to the server process;
`server_restarted` stays true after a restart or respawn.
Servers can index only opened documents, so an empty answer is not proof that a symbol is unused.

## get_document_symbols

Returns the outline of one file as a hierarchy of symbols (types, functions, fields) with their ranges.

```json
{ "file_path": "/work/app/src/models.rs" }
```

Use it to understand a file before reading it, or to find the exact name for a `symbol_name` argument. Each symbol has a numeric `kind` such as `5` (class or struct), `6` (method), `8` (field), `11` (interface or trait) and `12` (function).

## workspace_symbol_search

Searches symbol names across the whole workspace, with partial and fuzzy matching. It needs no file, so it is the way in when you only know a name.

Arguments: `query` (required, at most 1,000 bytes; a longer one fails with `-32602` naming `query`), `limit` (default 100, capped by the server) and `kind_filter` (a kind name such as `function` or `class`, or the numeric LSP kind).

```json
{ "query": "SessionManager", "kind_filter": "struct" }
```

This tool has no document to route on, so mcpls asks every server that may answer it: each server that claims `workspace_symbols` in `handles`, plus every catch-all server (one that omits `handles`), whatever its language. A server whose `handles` omit the tool is never asked, and neither is one that untrusted-workspace mode refused. With a single such server the result is exactly as described above.

With two or more eligible servers, requests run concurrently under each server's `request_timeout_seconds`. The merged response waits for all outcomes, so a slow peer can delay it until that peer's deadline. Successful results remain available when another server fails or times out. The result also carries:

- `server` on every symbol: the server that produced it.
- `servers` lists eligible servers in config order. The `outcome` is `answered`, `not_started`, `initializing`, `unavailable`, `timed_out`, `failed`, or `capability_not_advertised`. For `unavailable`, use `restart_server` to recover a provider that failed to start or died.
- An `answered` row includes `symbols`, the count of navigable symbols before applying `kind_filter` and `limit`. When the count is zero, the row carries its own `index_coverage` note. The top-level `index_coverage` is omitted in multi-provider results. An `answered` row includes `indexing_in_progress: true` if the provider was still loading its index while it answered. Its results can be incomplete.

In dispatcher mode, `not_started` means an eligible lazy provider was idle
when sampled. Repeating a search with a ready provider that supports workspace
symbols leaves idle peers idle. Make a file-scoped request with the absolute
path of a source file in the idle provider's language, then retry. Use the tool
name advertised by `tools/list`. For `initializing`, retry after startup.
Startup can advance during a search.

Symbols are concatenated in configuration order. Exact duplicates within each producer are removed before the retained-result budget is consumed. Identical symbols from different producers remain separate, each with its own `server`. `kind_filter` and one global `limit` apply to the merged set (`truncated: true` marks a cut). A server that answers early cannot reorder the result. If no server answers, the call fails with the most specific error instead of returning an empty list, so an empty `symbols` next to a non-`answered` outcome means "that server could not say", not "no such symbol".

With one provider, an answer with no navigable symbols carries the same
`index_coverage` note as `get_references`. A result emptied only by
`kind_filter` or `limit` omits the note.

An empty answer can include `guidance` with a `reason` and a `next_action`.
The reason is `no_candidates` when the provider returned zero candidates and
`filtered_by_kind` when the kind filter removed every navigable candidate.
The provider selects candidates before mcpls applies the kind filter. Try a
more specific or qualified query, or open a likely file with
`get_document_outline`. The guidance appears on the result for a single
provider or on each applicable `servers` row for a multi-provider search.
Use the outline tool name advertised by `tools/list`, including any
configured prefix.
An answer containing only symbols without ranges omits `guidance`.
A result emptied only by the limit also omits it.

If TypeScript reports that it has no project for the search, call
`get_document_outline` with the absolute path of a source file in the
intended TypeScript project. Then retry the same search. When another provider
answers, the TypeScript provider has `outcome: "failed"` and its `guidance`
has reason `typescript_no_project`. When the search fails and selects this
error, MCP returns code `-32603` with `server`, `reason`, and `next_action`
in the error data.

## get_document_highlights

Lists the occurrences of the symbol at a position inside the same file, each marked `read`, `write` or `text`. It is the file-local subset of `get_references` and is faster.

```json
{ "file_path": "/work/app/src/billing.rs", "line": 42, "character": 9 }
```

## get_signature_help

Returns the signatures and parameter documentation for the call at a position, with the active signature and parameter. Position it inside the parentheses of a call.

```json
{ "file_path": "/work/app/src/billing.rs", "line": 57, "character": 31 }
```

## get_completions

Returns API-discovery completion candidates at a position. Add `trigger` (for example `.`, `:` or `->`) to mimic typing a trigger character.

```json
{ "file_path": "/work/app/src/billing.rs", "line": 57, "character": 18, "trigger": "." }
```

By default, return up to 20 ranked candidates without documentation. Set `limit`
to an integer from 1 through 100. Set `include_documentation: true` to show
documentation the provider included in the list. Null and invalid option
values are rejected.

```json
{ "file_path": "/work/app/src/billing.rs", "line": 57, "character": 18, "limit": 40, "include_documentation": true }
```

Each item has `label`, numeric `kind` (2 method, 3 function, 5 field, 6 variable,
7 class, 9 module), `detail`, `documentation`, and `truncated_fields`. Missing
kind, detail, and documentation are null. Disabled documentation is null.
Enabled empty documentation stays an empty string. Duplicate labels are
preserved. Results omit insertion text, snippets, and completion edits.

After existing display-prose redaction, labels, details, and documentation have
UTF-8 byte limits of 512, 2048, and 4096. Clipping keeps the longest Unicode-scalar
prefix without an ellipsis. `truncated_fields` lists clipped fields in that order.
A clipped label is partial and must not be used as an exact source replacement.
Labels retain their existing identifier-payload redaction semantics.

The final compact structured-result JSON is at most 65536 UTF-8 bytes, including
JSON escaping and all metadata. The result retains the longest ranked prefix
that fits. `omitted_count` counts provider candidates excluded by count or byte
limits. `truncated` is true exactly when candidates were omitted or retained
fields were clipped. Selecting documentation off does not itself mean truncation.
The legacy text content encodes the same result.

`provider_is_incomplete` preserves an explicit provider boolean. It is null for
bare arrays and null responses, including empty responses. Provider incompleteness
and local truncation are independent. A false provider signal does not establish
complete workspace or API coverage. `positions_degraded` retains its usual meaning.

These bounds apply to the returned structured result, not the original LSP
response, provider work, process memory, or the complete MCP envelope. Completion
requests retain their 10-second cap regardless of `request_timeout_seconds`.

Every provider response is ranked before count and byte limits, including responses with 100 or fewer items. Ranking uses the identifier immediately before the UTF-16 cursor: Unicode alphanumeric characters, underscore, and dollar. The last 256 characters are lowercased. `filterText` (else label) matches by prefix, subsequence, then nonmatch; each tier sorts by case-sensitive `sortText` (else label), with stable equal keys. An empty or unavailable prefix sorts all candidates by `sortText` or label. The default limit is 20; `limit` accepts 1 through 100. Documentation is disabled unless `include_documentation:true`. After redaction, labels, details, and documentation are clipped to 512, 2048, and 4096 UTF-8 bytes. The longest ranked prefix within 65536 compact JSON bytes is retained. `omitted_count`, `truncated`, and `truncated_fields` describe local omissions and clipping. `provider_is_incomplete` retains the provider boolean, or null for bare arrays and null responses. Insertion text, snippets, and edits are omitted. These bounds do not bound the original LSP response or provider work.

Set `include_completion_refs: true` to receive opaque `completion_ref` values
for selectable items. This option defaults to false and is independent of
`include_documentation`. Duplicate labels have distinct references.
The list includes reference bytes in its existing output budget and makes
zero resolve requests. A large provider item or degraded request position can
leave an item without a reference.

## resolve_completion

Retrieve deferred detail or documentation for one selected completion. Pass
the original absolute `file_path` from the list request and copy the candidate's
`completion_ref` unchanged. Use the same stdio or initialized HTTP session.
Both tool profiles expose this tool.

```json
{ "file_path": "/work/app/src/billing.ts", "completion_ref": "<copy from get_completions>" }
```

`resolved` returns `item` with `label`, `kind`, `detail`, `documentation`, and
`truncated_fields`. The same display redaction and field limits apply.
Markup documentation is returned as text. A valid selection sends one resolve
request to the original provider when it advertises resolve. Otherwise,
`unsupported` returns a null item and sends zero resolve requests. Provider
failures return MCP errors. The tool runs no completion search
and returns no insertion text, edits, commands, or provider data.

References can be evicted from the session's bounded memory. An expired or
unknown reference, provider restart, or detected change to the query
document produces a stale-reference error. To retry, list again with
`include_completion_refs: true` and select from the new results.

## get_inlay_hints

Returns inferred types and parameter names for a file range. The compact result
contains each hint's display label and its position in the queried file.

```json
{
  "file_path": "/work/app/src/billing.rs",
  "start_line": 40, "start_character": 1,
  "end_line": 60, "end_character": 1,
  "include_targets": true
}
```

Set `include_targets: true` to inspect ordered `label_parts` and receive an opaque
`hint_ref` for each selectable hint. The option defaults to false. Listing sends
zero resolve requests. A linked part can contain an inline `location` even if its
provider lacks resolve support. String labels have one unlinked part.

A part's `location` gives the canonical absolute `file_path` and 1-based UTF-16
`line` and `character` of the target start. Copy all three fields unchanged to
`get_symbol_context` and add `"sections": ["source"]`. Locations require an
existing regular file inside the selected workspace and an exact position. They
describe source observed during conversion and can become stale after edits.
A large item, degraded request position, or exhausted budget can leave a hint
without navigation fields.

## resolve_inlay_hint

Some providers defer label locations. Copy one listed hint's `hint_ref` and pass
the original absolute `file_path` in the same stdio or initialized HTTP session.
Both tool profiles expose list and resolve.

```json
{ "file_path": "/work/app/src/billing.rs", "hint_ref": "<copy from get_inlay_hints>" }
```

A valid selection sends one request to the original provider if it advertises
resolve support. `resolved` returns the hint's display fields and its resolved
`label_parts`. Parts can still lack locations. `unsupported` returns
`"hint": null` and sends zero resolve requests. A provider failure returns an MCP
error. The tools return display text and navigation information. They apply
zero edits and execute zero commands.

References have bounded lifetimes. List again with `include_targets: true` if
a reference becomes invalid after a provider restart, a detected edit to the
queried file, a session change, or eviction from memory.

## What's Next

Continue with [Diagnostics and Formatting](diagnostics.md) to see what the compiler reports.

## get_document_outline

Returns a compact, flat page of navigation entries. Use `get_document_symbols` when you need complete ranges and children.

Pass an absolute `file_path` for one file. Optional arguments include `query`, `kind_filter`,
`offset`, `limit`, and `include_targets`. Positive offsets require the continuation
fields below.
`query` matches a case-sensitive substring of each symbol's own name, up to 1,000 bytes.
`kind_filter` accepts the existing symbol kind names or numeric LSP kinds.
`offset` defaults to 0 after filtering. `limit` defaults to 100 and accepts 1 through 200.

```json
{ "file_path": "/work/app/src/models.rs", "query": "User", "offset": 0, "limit": 100 }
```

```json
{
  "symbols": [{ "name_path": ["models", "User"], "kind": 23, "position": { "line": 10, "character": 8 } }],
  "fidelity": "hierarchical",
  "truncated": false,
  "next_offset": null
}
```

### Choose filters from the question

For a Neovim-style Lua module, request provider-reported functions:

```json
{"file_path":"/work/editor/lua/navigation.lua","kind_filter":"function","limit":20}
```

For a ConTree-style handler lookup, combine a known own-name fragment with the
provider-reported method kind:

```json
{"file_path":"/work/service/handlers.py","query":"handle_","kind_filter":"method","limit":10}
```

Use `query` alone when the name matters but the kind is unknown. Use a kind filter
alone when listing that kind, and combine them when both conditions matter.
`function` (12) and `method` (6) are distinct LSP kinds; match the provider's
classification. One `kind_filter` cannot express their union. Omit it or query
each kind separately when both are required. An ancestor named `Handler` does
not make its child `run` match `query:"Handler"`; case must also match.
A filtered empty result does not prove the symbol is absent.

When a first-page query with two or more nonempty dot-separated segments finds
no matches, the result includes `next_action`. For example, after a miss for
`Parser.parse`, try `query: "parse"` and choose the matching `name_path`. If you
know the qualified name, call `get_symbol_context` with the same `file_path` and
`symbol_name: "Parser.parse"`. The hint uses the tool name from your catalog,
including any configured prefix. If the qualified name exceeds the
256-byte `symbol_name` limit after trimming, use the leaf query and `name_path`.

Hierarchical responses use depth-first server order, preserve ancestor names, and navigate to the symbol's selection start.
Flat responses retain server order and the supplied container name as one path segment.
Their `fidelity` is `flat`, and their range-start navigation positions are approximate.
Duplicate names remain separate entries. Positions use 1-based lines and UTF-16 characters.
When `positions_degraded` is present, follow the [position warning](overview.md#reading-results).

When `truncated` is true and you need more matches, pass the returned `next_offset`
as `offset`. Use the same file and filters and copy the returned `source_revision`
unchanged. Include `runtime_generation` when returned by the dispatcher. On a
single-workspace connection, the source revision is the only required token.
Each truncated page supplies the fields for the next request.

Missing or mismatching continuation fields return `stale_continuation`. Restart at
offset zero and omit the old `source_revision` and `runtime_generation`. Existing
clients must restart pagination and copy the new field for every positive offset.
The source revision identifies observed file bytes. The language server can update
its analysis independently, and a concurrent edit can affect an in-flight page.
The limit bounds returned entries. The language server can return more entries to mcpls.

### Read first pages for known files

Pass `file_paths` for 1–32 absolute paths in one approved workspace. The batch shares
`query`, `kind_filter`, `include_targets`, and the per-file `limit`. Omit `offset`
or set it to zero. Omit `file_path`, `source_revision`, and `runtime_generation`.
Each path can use up to 4,096 UTF-8 bytes. The compact JSON encoding of all path
strings can use up to 16,384 bytes.

For example, find test names in 12 Python files with one call, then use a
case-sensitive `Test` query for the Go file in a second call:

```json
{
  "file_paths": [
    "/work/contree/tests/test_api.py",
    "/work/contree/tests/test_client.py",
    "/work/contree/tests/test_config.py",
    "/work/contree/tests/test_exec.py",
    "/work/contree/tests/test_files.py",
    "/work/contree/tests/test_images.py",
    "/work/contree/tests/test_network.py",
    "/work/contree/tests/test_resources.py",
    "/work/contree/tests/test_sessions.py",
    "/work/contree/tests/test_storage.py",
    "/work/contree/tests/test_tasks.py",
    "/work/contree/tests/test_workspace.py"
  ],
  "query": "test",
  "limit": 20
}
```

```json
{"file_path":"/work/contree/internal/worker/worker_test.go","query":"Test","limit":20}
```

`results` contains one item per input occurrence in input order. Each item includes
its `input_index`, original `file_path`, and `status`. An `ok` item contains its
`outline`, which can be empty. An `error` item contains `code`, `message`, and
`retryable`. Missing files and unsupported languages can fail individually.
mcpls authorizes all paths before starting any providers and rejects the whole
batch on workspace conflicts or invalidation. At most four file reads run concurrently.

The compact batch result uses up to 128 KiB. mcpls allocates complete symbols in
rounds across files and preserves each file's order. Top-level `truncated` means
at least one successful outline has more symbols. To continue that item, use
`file_path` with its original filters and copy the values from its `outline`:

```json
{
  "file_path": "/work/contree/tests/test_api.py",
  "query": "test",
  "limit": 20,
  "offset": 14,
  "source_revision": "<returned source_revision>",
  "runtime_generation": "<returned runtime_generation>"
}
```

In this example, the item's `next_offset` was 14. Include `runtime_generation` when
returned. If `next_offset` is zero, retry that file individually from offset zero.
Batching reduces MCP calls. Each file read still uses a document-symbol request.

## Portable symbol targets

Copy an emitted `symbol_target` unchanged into the supported read-only consumers.
See [portable target inputs, producers, limits, and errors](symbol-context.md#copy-a-portable-target).
