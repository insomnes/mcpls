//! Shaping of the tool schemas advertised by `tools/list`.
//!
//! Each tool's `inputSchema` and `outputSchema` must be self-contained, so the
//! schema generator inlines every referenced definition into every tool, and
//! it derives `description` text from rustdoc, including `# Examples` code.
//! [`shape_tool_schemas`] runs once on the assembled router and shortens that
//! text: rustdoc sections and code fences are cut, a description keeps its
//! first paragraph up to a byte cap (whole sentences, or nothing), and a
//! definition that several tools carry keeps only a one-line form. It changes `description` annotations only, so
//! property names and validation constraints are preserved. Explicit compatibility
//! shaping also repeats shared object fields in the affected union branches.
//! Completion, reference, hierarchy and edit tools omit output descriptions to keep source outcomes
//! and previews within the tool-size budget; tool descriptions explain the fields.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rmcp::model::{JsonObject, Tool};
use schemars::Schema;
use schemars::transform::{RecursiveTransform, Transform};
use serde_json::Value;

const SCHEMA_DESCRIPTION_CAP: DescriptionCap = DescriptionCap::truncating(100);

/// A definition several tools carry keeps its own one-line description at most
/// this long, whole or not at all.
const SHARED_DEFINITION_DESCRIPTION_CAP: DescriptionCap = DescriptionCap::dropping(80);

/// Descriptions nested inside a shared definition (fields, variants) are
/// repeated in every tool, so only short ones survive, whole.
const SHARED_NESTED_DESCRIPTION_CAP: DescriptionCap = DescriptionCap::dropping(24);

const DEFINITIONS_KEY: &str = "$defs";

/// Spellings whose trailing full stop does not end a sentence.
const ABBREVIATIONS: [&str; 5] = ["e.g.", "i.e.", "etc.", "vs.", "cf."];

/// What happens to a first paragraph longer than the cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Overflow {
    /// Keep the longest run of whole sentences within the cap, else nothing.
    Truncate,
    /// Remove the description; a cut one-liner would mislead more than none.
    Drop,
}

/// Byte ceiling for one schema description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DescriptionCap {
    bytes: usize,
    overflow: Overflow,
}

impl DescriptionCap {
    const fn truncating(bytes: usize) -> Self {
        Self {
            bytes,
            overflow: Overflow::Truncate,
        }
    }

    const fn dropping(bytes: usize) -> Self {
        Self {
            bytes,
            overflow: Overflow::Drop,
        }
    }

    /// The first paragraph of `text` without rustdoc sections, cut to the cap
    /// after the last whole sentence that fits; `None` when nothing fits, for
    /// a cap that drops, or when there is no text.
    fn shorten(self, text: &str) -> Option<String> {
        let paragraph = first_paragraph(without_rustdoc_sections(text));
        if paragraph.len() <= self.bytes {
            return (!paragraph.is_empty()).then(|| paragraph.to_owned());
        }
        match self.overflow {
            Overflow::Drop => None,
            Overflow::Truncate => {
                whole_sentences(paragraph, self.bytes).map(std::borrow::ToOwned::to_owned)
            }
        }
    }
}

/// Whether `text` ends a sentence: a `.`, `!` or `?` (optionally closed by
/// `)`) that is no abbreviation, with every backtick span and parenthesis
/// closed.
///
/// A description whose only sentence within the cap ends in an abbreviation
/// is therefore removed rather than cut mid-sentence; the golden-surface tests
/// catch it, so such a first sentence is rewritten at its source.
fn ends_sentence(text: &str) -> bool {
    let text = text.trim_end();
    let stop = text.strip_suffix(')').unwrap_or(text);
    stop.ends_with(['.', '!', '?'])
        && !ABBREVIATIONS.iter().any(|abbreviation| {
            stop.strip_suffix(abbreviation)
                .is_some_and(|rest| !rest.ends_with(char::is_alphanumeric))
        })
        && text.matches('`').count().is_multiple_of(2)
        && text.matches('(').count() == text.matches(')').count()
}

/// The longest prefix of `paragraph` within `cap` bytes that ends a sentence
/// followed by whitespace.
fn whole_sentences(paragraph: &str, cap: usize) -> Option<&str> {
    let window = &paragraph[..paragraph.floor_char_boundary(cap)];
    window
        .rmatch_indices(['.', '!', '?'])
        .map(|(index, mark)| index.saturating_add(mark.len()))
        .map(|end| end.saturating_add(usize::from(window[end..].starts_with(')'))))
        .find(|end| {
            paragraph[*end..].starts_with(char::is_whitespace) && ends_sentence(&paragraph[..*end])
        })
        .map(|end| &paragraph[..end])
}

/// `text` up to the first line that opens a rustdoc section (`# Examples`,
/// `# Errors`, ...) or a code fence.
pub(super) fn without_rustdoc_sections(text: &str) -> &str {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with('#') || line.starts_with("```") {
            return text[..offset].trim_end();
        }
        offset = offset.saturating_add(line.len());
    }
    text.trim_end()
}

fn first_paragraph(text: &str) -> &str {
    text.split("\n\n").next().unwrap_or(text).trim()
}

/// Replaces every string `description` with its shortened form, dropping it
/// when nothing is left.
struct ShortenDescriptions(DescriptionCap);

impl Transform for ShortenDescriptions {
    fn transform(&mut self, schema: &mut Schema) {
        let Some(object) = schema.as_object_mut() else {
            return;
        };
        let Some(Value::String(description)) = object.get("description") else {
            return;
        };
        match self.0.shorten(description) {
            Some(shortened) => object.insert("description".to_owned(), Value::String(shortened)),
            None => object.remove("description"),
        };
    }
}

/// Remove format annotations for unsigned integers while keeping their bounds.
struct OmitUnsignedFormat;

impl Transform for OmitUnsignedFormat {
    fn transform(&mut self, schema: &mut Schema) {
        if let Some(object) = schema.as_object_mut()
            && matches!(
                object.get("format").and_then(Value::as_str),
                Some("uint" | "uint32" | "uint64")
            )
        {
            object.remove("format");
        }
    }
}

/// Definition name to the number of tools whose input or output schema
/// carries it.
struct DefinitionUsage(BTreeMap<String, usize>);

impl DefinitionUsage {
    fn count(tools: &[&mut Tool]) -> Self {
        let mut usage = BTreeMap::new();
        for tool in tools {
            let names: BTreeSet<&String> = schemas_of(tool)
                .filter_map(|schema| schema.get(DEFINITIONS_KEY)?.as_object())
                .flat_map(|definitions| definitions.keys())
                .collect();
            for name in names {
                let tools = usage.entry(name.clone()).or_insert(0_usize);
                *tools = tools.saturating_add(1);
            }
        }
        Self(usage)
    }

    fn is_shared(&self, name: &str) -> bool {
        self.0.get(name).is_some_and(|tools| *tools >= 2)
    }
}

fn schemas_of(tool: &Tool) -> impl Iterator<Item = &JsonObject> {
    std::iter::once(&*tool.input_schema).chain(tool.output_schema.as_deref())
}

/// Shortens the descriptions in the input and output schemas of every tool.
///
/// Counts first which definitions several tools carry, then shapes each
/// schema: definitions shared by two or more tools get the one-line cap, the
/// rest of the schema the regular cap.
pub(super) fn shape_tool_schemas<'a>(tools: impl IntoIterator<Item = &'a mut Tool>) {
    let mut tools: Vec<&mut Tool> = tools.into_iter().collect();
    let usage = DefinitionUsage::count(&tools);
    for tool in &mut tools {
        let input = Arc::make_mut(&mut tool.input_schema);
        shape_schema(input, &usage);
        if location_tool(tool.name.as_ref()) {
            let mut value = Value::Object(std::mem::take(input));
            compact_known_string_enums(
                &mut value,
                &["/$defs/LocationContext", "/$defs/ReferenceMode"],
            );
            if let Value::Object(shaped) = value {
                *input = shaped;
            }
        }
        if matches!(
            tool.name.as_ref(),
            "get_symbol_context"
                | "get_references"
                | "get_incoming_calls"
                | "get_outgoing_calls"
                | "get_supertypes"
                | "get_subtypes"
                | "get_completions"
                | "resolve_completion"
                | "resolve_inlay_hint"
                | "workspace_symbol_search"
                | "get_definition"
                | "go_to_implementation"
                | "go_to_type_definition"
                | "go_to_declaration"
        ) {
            // The tool description explains addressing and completion options.
            // Retain the structural schema.
            let conventions = tool.input_schema.get("properties").cloned();
            let mut schema = Schema::from(std::mem::take(Arc::make_mut(&mut tool.input_schema)));
            RecursiveTransform(ShortenDescriptions(DescriptionCap::dropping(0)))
                .transform(&mut schema);
            if let Value::Object(mut shaped) = Value::from(schema) {
                // Preserve coordinate conventions and the query's byte-based limit.
                let fields: &[&str] = match tool.name.as_ref() {
                    "get_incoming_calls" | "get_outgoing_calls" => {
                        &["file_path", "line", "character", "item", "symbol_target"]
                    }
                    "get_definition"
                    | "go_to_implementation"
                    | "go_to_type_definition"
                    | "go_to_declaration" => &["file_path", "line", "character"],
                    "workspace_symbol_search" => &["query"],
                    _ => &[],
                };
                for field in fields {
                    if let Some(description) = conventions
                        .as_ref()
                        .and_then(|p| p.get(*field))
                        .and_then(|p| p.get("description"))
                        .cloned()
                        && let Some(Value::Object(property)) =
                            shaped.get_mut("properties").and_then(|p| p.get_mut(*field))
                    {
                        property.insert("description".into(), description);
                    }
                }
                *Arc::make_mut(&mut tool.input_schema) = shaped;
            }
        }

        shape_output_schema(tool, &usage);
        shape_client_contract(tool);
    }
}

fn location_tool(name: &str) -> bool {
    matches!(
        name,
        "get_references"
            | "get_definition"
            | "go_to_implementation"
            | "go_to_type_definition"
            | "go_to_declaration"
    )
}

/// Remove non-standard unsigned format annotations from large output schemas.
fn omits_unsigned_format(name: &str) -> bool {
    location_tool(name)
        || matches!(
            name,
            "get_incoming_calls"
                | "get_outgoing_calls"
                | "rename_symbol"
                | "preview_file_move"
                | "get_code_actions"
        )
}

/// Compact output annotations while retaining the workspace containment warning.
fn shape_output_schema(tool: &mut Tool, usage: &DefinitionUsage) {
    if let Some(output) = tool.output_schema.as_mut() {
        shape_schema(Arc::make_mut(output), usage);
        if matches!(
            tool.name.as_ref(),
            "get_symbol_context"
                | "get_hover"
                | "workspace_symbol_search"
                | "get_document_symbols"
                | "get_document_outline"
                | "get_document_highlights"
                | "get_definition"
                | "go_to_implementation"
                | "go_to_type_definition"
                | "go_to_declaration"
                | "get_references"
                | "get_incoming_calls"
                | "get_outgoing_calls"
                | "get_supertypes"
                | "get_subtypes"
                | "rename_symbol"
                | "preview_file_move"
                | "format_document"
                | "format_range"
                | "get_code_actions"
                | "get_completions"
                | "resolve_completion"
                | "get_signature_help"
                | "resolve_inlay_hint"
                | "get_inlay_hints"
                | "get_cached_diagnostics"
                | "get_diagnostics"
        ) {
            // Bounded results add metadata whose descriptions repeat the tool guidance.
            // Keep its structural contract; field meanings are in the tool description.
            let containment = output
                .get("$defs")
                .and_then(|defs| defs.pointer("/Location/properties/out_of_workspace/description"))
                .cloned();
            let mut schema = Schema::from(std::mem::take(Arc::make_mut(output)));
            RecursiveTransform(ShortenDescriptions(DescriptionCap::dropping(0)))
                .transform(&mut schema);
            if omits_unsigned_format(tool.name.as_ref()) {
                RecursiveTransform(OmitUnsignedFormat).transform(&mut schema);
            }
            if let Value::Object(mut shaped) = Value::from(schema) {
                if tool.name == "workspace_symbol_search"
                    && let Some(description) = containment
                    && let Some(property) = shaped
                        .get_mut("$defs")
                        .and_then(|defs| defs.pointer_mut("/Location/properties/out_of_workspace"))
                        .and_then(Value::as_object_mut)
                {
                    property.insert("description".into(), description);
                }
                *Arc::make_mut(output) = shaped;
            }
        }
    }
}

/// Keep each affected union alternative self-contained for clients that render
/// composition branches without their sibling object fields. These are the
/// concrete flattened DTOs in the public tool contract, not a general rewrite.
fn shape_client_contract(tool: &mut Tool) {
    if tool.name == "get_diagnostics" {
        let input = Arc::make_mut(&mut tool.input_schema);
        let properties = input.get("properties").cloned();
        distribute_object_fields(input);
        if let Some(properties) = properties {
            input.insert("properties".into(), properties);
        }
    }
    let Some(output) = tool.output_schema.as_mut() else {
        return;
    };
    let output = Arc::make_mut(output);
    if matches!(tool.name.as_ref(), "get_tool_support" | "restart_server") {
        // Tool descriptions explain these bounded result fields. Keep the
        // restart coalescing fact, which is specific to the individual entry.
        let coalesced = output
            .get("$defs")
            .and_then(|v| v.pointer("/ServerRestartEntry/oneOf/0/properties/coalesced/description"))
            .cloned();
        let refusal = output
            .get("$defs")
            .and_then(|v| v.pointer("/RestartFailure/oneOf/0/description"))
            .cloned();
        let mut schema = Schema::from(std::mem::take(output));
        RecursiveTransform(ShortenDescriptions(DescriptionCap::dropping(0))).transform(&mut schema);
        if let Value::Object(shaped) = Value::from(schema) {
            *output = shaped;
        }
        for (description, pointer) in [
            (
                coalesced,
                "/ServerRestartEntry/oneOf/0/properties/coalesced",
            ),
            (refusal, "/RestartFailure/oneOf/0"),
        ] {
            if let Some(description) = description
                && let Some(object) = output
                    .get_mut("$defs")
                    .and_then(|definitions| definitions.pointer_mut(pointer))
                    .and_then(Value::as_object_mut)
            {
                object.insert("description".into(), description);
            }
        }
    }

    let path: &[&str] = match tool.name.as_ref() {
        "get_incoming_calls" | "get_outgoing_calls" => &["$defs", "Indexed"],
        "get_tool_support" => &["$defs", "RouteShape"],
        "workspace_symbol_search" => &["$defs", "ServerOutcome"],
        "restart_server" => &["$defs", "ServerRestartEntry"],
        "rename_symbol" | "get_references" => &[],
        "get_diagnostics" => &["anyOf", "1", "properties", "results", "items"],
        _ if location_tool(tool.name.as_ref()) => &[],
        _ => return,
    };
    let mut value = Value::Object(std::mem::take(output));
    let pointer = path.iter().fold(String::new(), |mut path, part| {
        path.push('/');
        path.push_str(part);
        path
    });
    if let Some(object) = value.pointer_mut(&pointer).and_then(Value::as_object_mut) {
        distribute_object_fields(object);
    }
    if matches!(
        tool.name.as_ref(),
        "get_incoming_calls" | "get_outgoing_calls"
    ) {
        shape_call_contract(&mut value);
    }
    repair_finite_client_leaves(&mut value, tool.name.as_ref());
    if let Value::Object(shaped) = value {
        *output = shaped;
    }
}

fn shape_call_contract(value: &mut Value) {
    // Inline only the preparation branch's finite leaves. Expanding every
    // reference would duplicate unrelated call results and exceed the budget.
    let definitions = value.get("$defs").cloned().unwrap_or_default();
    if let Some(preparation) = value.pointer_mut("/$defs/Indexed/anyOf/1") {
        for name in ["PreparationStatus", "PositionDegradation", "HierarchyItem"] {
            if let Some(definition) = definitions.get(name) {
                inline_leaf_reference(preparation, &format!("#/$defs/{name}"), definition);
            }
        }
        if let Some(selection) =
            preparation.pointer_mut("/properties/items/items/properties/selectionRange")
            && let (Some(range), Some(position)) =
                (definitions.get("Range"), definitions.get("Position2D"))
        {
            *selection = range.clone();
            inline_leaf_reference(selection, "#/$defs/Position2D", position);
        }
    }
    // Inline single-use leaves to fit both standalone and dispatcher catalogs.
    for name in [
        "CallsStatus",
        "SymbolTargetEnvelope",
        "SymbolTargetUnavailable",
    ] {
        if let Some(definition) = definitions.get(name) {
            inline_leaf_reference(value, &format!("#/$defs/{name}"), definition);
        }
    }
    if let Some(definitions) = value.get_mut("$defs").and_then(Value::as_object_mut) {
        for name in [
            "PreparationStatus",
            "CallsStatus",
            "SymbolTargetEnvelope",
            "SymbolTargetUnavailable",
        ] {
            definitions.remove(name);
        }
    }
}

/// Repair only the finite leaves demonstrated to lose types in client readback.
fn repair_finite_client_leaves(value: &mut Value, tool: &str) {
    if location_tool(tool) {
        repair_location_source_union(value, tool);
    }
    if tool == "get_references" {
        repair_reference_client_leaves(value);
        return;
    }
    let enum_paths: &[&str] = if tool == "get_diagnostics" {
        for (name, owner) in [
            (
                "DiagnosticSeverity",
                "/$defs/ContextualDiagnostic/properties/severity",
            ),
            (
                "EnrichmentSummary",
                "/$defs/DiagnosticsReport/properties/enrichment",
            ),
            (
                "DiagnosticsOrigin",
                "/$defs/DiagnosticsReport/properties/origin",
            ),
            (
                "PositionDegradation",
                "/$defs/DiagnosticsReport/properties/positions_degraded",
            ),
        ] {
            let definition = value.pointer(&format!("/$defs/{name}")).cloned();
            if let Some(definition) = definition
                && let Some(property) = value.pointer_mut(owner)
                && property.as_object().is_some_and(|object| object.len() == 1)
                && property.get("$ref").and_then(Value::as_str)
                    == Some(format!("#/$defs/{name}").as_str())
            {
                *property = definition;
                if let Some(definitions) = value.get_mut("$defs").and_then(Value::as_object_mut) {
                    definitions.remove(name);
                }
            }
        }
        for (branch, forbidden) in [(0, "error"), (1, "report")] {
            if let Some(properties) = value
                .pointer_mut(&format!(
                    "/anyOf/1/properties/results/items/oneOf/{branch}/properties"
                ))
                .and_then(Value::as_object_mut)
            {
                // The retained `not: {required: ...}` constraint forbids this
                // property; listing it would add an impossible union member.
                properties.remove(forbidden);
            }
        }
        &[
            "/$defs/ContextualDiagnostic/properties/severity",
            "/$defs/DiagnosticsAvailability",
            "/$defs/DiagnosticsReport/properties/origin",
            "/$defs/DiagnosticsReport/properties/positions_degraded",
            "/$defs/NotComputedReason",
            "/$defs/SymbolFidelity",
            "/$defs/UnavailableReason",
        ]
    } else if tool == "workspace_symbol_search" {
        &["/$defs/WorkspaceSymbolGuidanceReason"]
    } else if matches!(tool, "get_incoming_calls" | "get_outgoing_calls") {
        let position = value.pointer("/$defs/Position2D").cloned();
        let source = value.pointer("/$defs/PositionSource").cloned();
        let resolved = value.pointer("/$defs/ResolvedSymbol").cloned();
        if let Some(position) = position
            && let Some(source) = source
            && let Some(mut resolved) = resolved
        {
            if let Some(start) = value.pointer_mut("/$defs/Range/properties/start") {
                *start = position.clone();
            }
            if let Some(field) = resolved.pointer_mut("/properties/position") {
                *field = position;
            }
            if let Some(field) = resolved.pointer_mut("/properties/position_source") {
                *field = source;
            }
            if let Some(field) =
                value.pointer_mut("/$defs/Indexed/anyOf/1/properties/resolved_symbol/anyOf/0")
            {
                *field = resolved;
            }
        }
        &[
            "/$defs/Indexed/anyOf/1/properties/positions_degraded/anyOf/0",
            "/$defs/Indexed/anyOf/1/properties/resolved_symbol/anyOf/0/properties/position_source",
            "/$defs/Indexed/anyOf/1/properties/status",
            "/$defs/PositionDegradation",
            "/$defs/PositionSource",
            "/$defs/PreparationStatus",
        ]
    } else {
        return;
    };
    compact_known_string_enums(value, enum_paths);
}

/// Keep the two source shapes and the legacy null option in one union.
fn repair_location_source_union(value: &mut Value, tool: &str) {
    // Keep each source alternative at the same depth as the legacy null
    // branch. The inner union has no constraints beyond its alternatives.
    let item = if tool == "get_references" {
        "ReferenceLocation"
    } else {
        "NavigationObservation"
    };
    if let Some(branches) = value
        .pointer_mut(&format!("/$defs/{item}/properties/source/anyOf"))
        .and_then(Value::as_array_mut)
        && let Some(first) = branches.first_mut().and_then(Value::as_object_mut)
        && first.len() == 1
        && let Some(Value::Array(alternatives)) = first.remove("anyOf")
    {
        branches.splice(..1, alternatives);
    }
    compact_known_string_enums(
        value,
        &[
            "/$defs/SourceOrigin",
            "/$defs/SourceUnavailableReason",
            "/$defs/SourceSkipReason",
            "/$defs/NotComputedReason",
            "/$defs/SymbolFidelity",
            "/$defs/UnavailableReason",
        ],
    );
}

fn repair_reference_client_leaves(value: &mut Value) {
    compact_known_string_enums(
        value,
        &["/$defs/PositionDegradation", "/$defs/PositionSource"],
    );
    if let Some(position) = value.pointer("/$defs/Position2D").cloned()
        && let Some(field) = value.pointer_mut("/$defs/ResolvedSymbol/properties/position")
    {
        *field = position;
    }
    // Inline finite scalar leaves and resolved positions for client rendering.
    // Share the excerpt object between source and broader_context.
    for name in [
        "SourceOrigin",
        "SourceUnavailableReason",
        "PositionDegradation",
        "PositionSource",
        "ResolvedSymbol",
    ] {
        if let Some(definition) = value.pointer(&format!("/$defs/{name}")).cloned() {
            inline_leaf_reference(value, &format!("#/$defs/{name}"), &definition);
            if let Some(definitions) = value.get_mut("$defs").and_then(Value::as_object_mut) {
                definitions.remove(name);
            }
        }
    }
}

fn compact_known_string_enums(value: &mut Value, enum_paths: &[&str]) {
    for path in enum_paths {
        let Some(object) = value.pointer_mut(path).and_then(Value::as_object_mut) else {
            continue;
        };
        let Some(branches) = object.get("oneOf").and_then(Value::as_array) else {
            continue;
        };
        // Distinct string constants make oneOf and enum equivalent. Do not
        // rewrite annotated or constrained branches, or a different root type.
        if branches.is_empty() || object.get("type").is_some_and(|kind| kind != "string") {
            continue;
        }
        let literals: Option<Vec<Value>> = branches
            .iter()
            .map(|branch| {
                let branch = branch.as_object()?;
                if branch.len() != 2 || branch.get("type")?.as_str()? != "string" {
                    return None;
                }
                Some(Value::String(branch.get("const")?.as_str()?.to_owned()))
            })
            .collect();
        let Some(literals) = literals else { continue };
        let unique: BTreeSet<&str> = literals.iter().filter_map(Value::as_str).collect();
        if unique.len() != literals.len() {
            continue;
        }
        object.remove("oneOf");
        object.insert("type".into(), Value::String("string".into()));
        object.insert("enum".into(), Value::Array(literals));
    }
}

fn distribute_object_fields(object: &mut JsonObject) {
    let key = if object.contains_key("oneOf") {
        "oneOf"
    } else {
        "anyOf"
    };
    let Some(Value::Array(mut branches)) = object.remove(key) else {
        return;
    };
    let properties = object
        .remove("properties")
        .and_then(|p| p.as_object().cloned())
        .unwrap_or_default();
    let required = object
        .remove("required")
        .and_then(|r| r.as_array().cloned())
        .unwrap_or_default();
    for branch in &mut branches {
        let Some(branch) = branch.as_object_mut() else {
            continue;
        };
        branch.insert("type".into(), Value::String("object".into()));
        if let Some(additional) = object.get("additionalProperties") {
            branch.insert("additionalProperties".into(), additional.clone());
        }
        let Some(fields) = branch
            .entry("properties")
            .or_insert_with(|| Value::Object(JsonObject::new()))
            .as_object_mut()
        else {
            continue;
        };
        for (name, schema) in &properties {
            // status already has a narrower const in diagnostic outcome branches.
            fields.entry(name.clone()).or_insert_with(|| schema.clone());
        }
        if !required.is_empty() {
            let Some(fields) = branch
                .entry("required")
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
            else {
                continue;
            };
            for field in &required {
                if !fields.contains(field) {
                    fields.push(field.clone());
                }
            }
        }
    }
    object.insert(key.into(), Value::Array(branches));
}

fn inline_leaf_reference(value: &mut Value, reference: &str, definition: &Value) {
    match value {
        Value::Object(object) => {
            if object.get("$ref").and_then(Value::as_str) == Some(reference) {
                object.remove("$ref");
                if let Some(fields) = definition.as_object() {
                    for (key, field) in fields {
                        object.entry(key.clone()).or_insert_with(|| field.clone());
                    }
                }
            } else {
                for child in object.values_mut() {
                    inline_leaf_reference(child, reference, definition);
                }
            }
        }
        Value::Array(items) => {
            for child in items {
                inline_leaf_reference(child, reference, definition);
            }
        }
        _ => {}
    }
}

fn shape_schema(object: &mut JsonObject, usage: &DefinitionUsage) {
    let definitions = object.remove(DEFINITIONS_KEY);
    let mut root = Schema::from(std::mem::take(object));
    RecursiveTransform(ShortenDescriptions(SCHEMA_DESCRIPTION_CAP)).transform(&mut root);
    if let Value::Object(shaped) = Value::from(root) {
        *object = shaped;
    }
    let Some(Value::Object(definitions)) = definitions else {
        return;
    };
    let shaped = definitions
        .into_iter()
        .map(|(name, definition)| {
            let Ok(mut schema) = Schema::try_from(definition.clone()) else {
                // Not a schema object: keep it as the generator wrote it.
                return (name, definition);
            };
            if usage.is_shared(&name) {
                shape_shared_definition(&mut schema);
            } else {
                RecursiveTransform(ShortenDescriptions(SCHEMA_DESCRIPTION_CAP))
                    .transform(&mut schema);
            }
            (name, Value::from(schema))
        })
        .collect();
    object.insert(DEFINITIONS_KEY.to_owned(), Value::Object(shaped));
}

fn shape_shared_definition(definition: &mut Schema) {
    let own = definition
        .as_object()
        .and_then(|object| object.get("description")?.as_str())
        .and_then(|text| SHARED_DEFINITION_DESCRIPTION_CAP.shorten(text));
    RecursiveTransform(ShortenDescriptions(SHARED_NESTED_DESCRIPTION_CAP)).transform(definition);
    if let Some(object) = definition.as_object_mut() {
        match own {
            Some(text) => object.insert("description".to_owned(), Value::String(text)),
            None => object.remove("description"),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rustdoc_sections_and_fences_are_cut() {
        let text = "Summary line.\n\nMore.\n\n# Examples\n\n```\nlet a = 1;\n```\n";
        assert_eq!(without_rustdoc_sections(text), "Summary line.\n\nMore.");
        assert_eq!(without_rustdoc_sections("a\n```\ncode\n```"), "a");
        assert_eq!(without_rustdoc_sections("plain"), "plain");
    }

    #[test]
    fn test_shorten_keeps_first_paragraph() {
        let cap = DescriptionCap::truncating(100);
        assert_eq!(
            cap.shorten("First.\n\nSecond paragraph.").unwrap(),
            "First."
        );
        assert_eq!(cap.shorten("Short").unwrap(), "Short");
        assert_eq!(cap.shorten(""), None);
    }

    #[test]
    fn test_shorten_cuts_at_a_sentence_end_within_the_cap() {
        let cap = DescriptionCap::truncating(40);
        let text = "One sentence here. Another sentence that runs well past the cap.";
        assert_eq!(cap.shorten(text).unwrap(), "One sentence here.");
    }

    #[test]
    fn test_shorten_keeps_the_longest_run_of_whole_sentences() {
        let cap = DescriptionCap::truncating(30);
        let text = "One. Two. Three is a long one. Four.";
        assert_eq!(cap.shorten(text).unwrap(), "One. Two. Three is a long one.");
    }

    #[test]
    fn test_shorten_drops_a_paragraph_without_a_sentence_end_within_the_cap() {
        let cap = DescriptionCap::truncating(12);
        assert_eq!(cap.shorten("alpha beta gamma delta"), None);
        assert_eq!(
            DescriptionCap::truncating(20).shorten("A long first sentence that overflows. Next."),
            None
        );
    }

    #[test]
    fn test_shorten_never_cuts_after_an_abbreviation() {
        let cap = DescriptionCap::truncating(40);
        assert_eq!(
            cap.shorten("A name (function, class, etc.) or a number that runs long."),
            None
        );
        assert_eq!(
            cap.shorten("Outside every root (e.g. the stdlib) and more text."),
            None
        );
        assert_eq!(
            cap.shorten("Takes a kind, vs. a name. Second sentence is long.")
                .unwrap(),
            "Takes a kind, vs. a name."
        );
    }

    #[test]
    fn test_ends_sentence_requires_closed_spans_and_a_real_stop() {
        assert!(ends_sentence("A whole sentence."));
        assert!(ends_sentence("A sentence (with an aside.)"));
        assert!(ends_sentence("Says `x`!"));
        assert!(!ends_sentence("Ends with a comma,"));
        assert!(!ends_sentence("Ends with a colon:"));
        assert!(!ends_sentence("Open `span."));
        assert!(!ends_sentence("Open (paren."));
        assert!(!ends_sentence("Lists kinds (function, class, etc.)"));
        assert!(!ends_sentence("Outside a root (e.g."));
        assert!(ends_sentence("Ends here, i.e. whole."));
    }

    #[test]
    fn test_shorten_never_splits_a_multibyte_character() {
        let cap = DescriptionCap::truncating(5);
        assert_eq!(cap.shorten("ééééé ééééé"), None);
        assert_eq!(cap.shorten("éé. ééééé").unwrap(), "éé.");
    }

    #[test]
    fn test_shorten_is_idempotent() {
        let cap = DescriptionCap::truncating(30);
        let once = cap
            .shorten("A fairly long description. With a second sentence in it.")
            .unwrap();
        assert_eq!(cap.shorten(&once).unwrap(), once);
    }

    #[test]
    fn test_property_named_description_is_not_treated_as_text() {
        let mut schema = Schema::try_from(serde_json::json!({
            "properties": {"description": {"type": "string", "description": "x\n\nignored"}}
        }))
        .unwrap();
        RecursiveTransform(ShortenDescriptions(SCHEMA_DESCRIPTION_CAP)).transform(&mut schema);
        assert_eq!(
            Value::from(schema),
            serde_json::json!({
                "properties": {"description": {"type": "string", "description": "x"}}
            })
        );
    }

    #[test]
    fn test_shared_definitions_keep_a_short_description_whole_or_drop_it() {
        let short = "A short summary.";
        let long = "A definition summary that is longer than the shared one-line cap allows it to be, so it goes.";
        let definition = |own: &str| {
            serde_json::json!({
                "type": "object",
                "description": own,
                "properties": {"a": {"type": "string", "description": "A nested field description that is long."}}
            })
        };
        let tool = |name: &str, defs: Value| {
            let mut object = JsonObject::new();
            object.insert("$defs".into(), defs);
            Tool::new(name.to_owned(), "d", Arc::new(object))
        };
        let mut tools = [
            tool(
                "a",
                serde_json::json!({"Short": definition(short), "Long": definition(long), "Own": definition(long)}),
            ),
            tool(
                "b",
                serde_json::json!({"Short": definition(short), "Long": definition(long)}),
            ),
        ];
        shape_tool_schemas(tools.iter_mut());

        let defs = &tools[0].input_schema["$defs"];
        assert_eq!(defs["Short"]["description"], short);
        assert!(defs["Long"].get("description").is_none());
        assert!(
            defs["Short"]["properties"]["a"]
                .get("description")
                .is_none()
        );
        assert!(defs["Own"]["description"].as_str().unwrap().len() <= SCHEMA_DESCRIPTION_CAP.bytes);
        assert!(defs["Own"]["properties"]["a"].get("description").is_some());
    }

    use super::super::server::McplsServer;
    use crate::mcp::TOOLS_LIST_TOTAL_BUDGET_BYTES;

    /// Largest serialized single `Tool` (compact bytes).
    const TOOL_BUDGET_BYTES: usize = 9_000;
    /// Sum of all schema `description` bytes.
    const SCHEMA_DESCRIPTION_BUDGET_BYTES: usize = 35_000;

    fn compact_len(value: &impl serde::Serialize) -> usize {
        serde_json::to_vec(value).unwrap().len()
    }

    fn for_each_description(value: &Value, path: &str, visit: &mut impl FnMut(&str, &str)) {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    let child_path = format!("{path}/{key}");
                    match (key.as_str(), child) {
                        ("description", Value::String(text)) => visit(&child_path, text),
                        _ => for_each_description(child, &child_path, visit),
                    }
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    for_each_description(item, &format!("{path}/{index}"), visit);
                }
            }
            _ => {}
        }
    }

    fn schema_description_bytes(tools: &[Tool]) -> usize {
        let mut total = 0;
        for tool in tools {
            for schema in schemas_of(tool) {
                for_each_description(&Value::Object(schema.clone()), "", &mut |_, text| {
                    total += text.len();
                });
            }
        }
        total
    }

    /// Prints the per-tool and total sizes; run with
    /// `cargo test -p mcpls-core --lib measure_tools_list -- --ignored --nocapture`.
    #[test]
    #[ignore = "run manually to measure the tools/list payload"]
    fn measure_tools_list() {
        for (label, tools) in [
            ("unshaped", McplsServer::unshaped_tool_router().list_all()),
            ("shaped", McplsServer::build_tool_router(None).list_all()),
        ] {
            let mut rows: Vec<(String, usize)> = tools
                .iter()
                .map(|tool| (tool.name.to_string(), compact_len(tool)))
                .collect();
            rows.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
            println!("== {label}: total {} B", compact_len(&tools));
            println!(
                "   schema descriptions {} B",
                schema_description_bytes(&tools)
            );
            for (name, bytes) in rows.iter().take(6) {
                println!("   {name}: {bytes} B");
            }
        }
    }

    fn shaped_tools() -> Vec<Tool> {
        McplsServer::build_tool_router(None).list_all()
    }

    #[test]
    fn test_tools_list_stays_within_the_size_budget() {
        let tools = shaped_tools();
        let total = compact_len(&tools);
        let mut over: Vec<String> = tools
            .iter()
            .filter(|tool| compact_len(tool) > TOOL_BUDGET_BYTES)
            .map(|tool| {
                format!(
                    "{}: {} B (permitted {TOOL_BUDGET_BYTES} B)",
                    tool.name,
                    compact_len(tool)
                )
            })
            .collect();
        if total > TOOLS_LIST_TOTAL_BUDGET_BYTES {
            over.push(format!(
                "total: {total} B (permitted {TOOLS_LIST_TOTAL_BUDGET_BYTES} B)"
            ));
        }
        let descriptions = schema_description_bytes(&tools);
        if descriptions > SCHEMA_DESCRIPTION_BUDGET_BYTES {
            over.push(format!(
                "schema descriptions: {descriptions} B (permitted {SCHEMA_DESCRIPTION_BUDGET_BYTES} B)"
            ));
        }
        assert!(
            over.is_empty(),
            "tools/list budget exceeded:\n{}",
            over.join("\n")
        );
    }

    #[test]
    fn test_no_schema_description_embeds_rustdoc() {
        for tool in shaped_tools() {
            for schema in schemas_of(&tool) {
                for_each_description(&Value::Object(schema.clone()), "", &mut |path, text| {
                    let kept = without_rustdoc_sections(text);
                    assert_eq!(
                        kept.len(),
                        text.trim_end().len(),
                        "{}{path}: rustdoc section or code fence in {text:?}",
                        tool.name
                    );
                });
            }
        }
    }

    fn collect_refs(value: &Value, refs: &mut Vec<String>, ids: &mut usize) {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    match (key.as_str(), child) {
                        ("$ref", Value::String(target)) => refs.push(target.clone()),
                        ("$id", Value::String(_)) => *ids += 1,
                        _ => collect_refs(child, refs, ids),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| collect_refs(item, refs, ids)),
            _ => {}
        }
    }

    #[test]
    fn test_every_ref_resolves_inside_its_own_schema_document() {
        for tool in shaped_tools() {
            for schema in schemas_of(&tool) {
                let (mut refs, mut ids) = (Vec::new(), 0);
                collect_refs(&Value::Object(schema.clone()), &mut refs, &mut ids);
                assert_eq!(ids, 0, "{}: `$id` in a tool schema", tool.name);
                let definitions = schema.get(DEFINITIONS_KEY).and_then(Value::as_object);
                for target in refs {
                    let name = target.strip_prefix("#/$defs/").unwrap_or_else(|| {
                        panic!(
                            "{}: `$ref` {target} is not a same-document `$defs` pointer",
                            tool.name
                        )
                    });
                    assert!(
                        definitions.is_some_and(|defs| defs.contains_key(name)),
                        "{}: `$ref` {target} does not resolve",
                        tool.name
                    );
                }
            }
        }
    }

    /// Appends the JSON path of every object schema under `value` that is not
    /// closed (`additionalProperties: false`) when `want_closed`, or that is
    /// closed when not.
    fn object_schemas_with_openness(
        value: &Value,
        path: &str,
        want_closed: bool,
        found: &mut Vec<String>,
    ) {
        let Value::Object(map) = value else {
            if let Value::Array(items) = value {
                for (index, item) in items.iter().enumerate() {
                    object_schemas_with_openness(
                        item,
                        &format!("{path}/{index}"),
                        want_closed,
                        found,
                    );
                }
            }
            return;
        };
        let is_object_schema =
            map.contains_key("properties") || map.get("type").is_some_and(|t| t == "object");
        let closed = map.get("additionalProperties") == Some(&Value::Bool(false));
        if is_object_schema && closed != want_closed {
            found.push(path.to_owned());
        }
        for (key, child) in map {
            let child_path = format!("{path}/{key}");
            match (key.as_str(), child) {
                ("properties" | DEFINITIONS_KEY, Value::Object(schemas)) => {
                    for (name, schema) in schemas {
                        object_schemas_with_openness(
                            schema,
                            &format!("{child_path}/{name}"),
                            want_closed,
                            found,
                        );
                    }
                }
                _ => object_schemas_with_openness(child, &child_path, want_closed, found),
            }
        }
    }

    #[test]
    fn test_every_input_schema_object_is_closed_to_unknown_arguments() {
        let mut violations = Vec::new();
        for tool in shaped_tools() {
            let mut found = Vec::new();
            object_schemas_with_openness(
                &Value::Object((*tool.input_schema).clone()),
                "",
                true,
                &mut found,
            );
            violations.extend(
                found
                    .into_iter()
                    .map(|path| format!("{}: {path}", tool.name)),
            );
        }
        assert!(
            violations.is_empty(),
            "input schema objects without additionalProperties: false:\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn test_no_output_schema_is_closed() {
        let mut violations = Vec::new();
        let mut target_records = 0;
        for tool in shaped_tools() {
            let Some(output) = tool.output_schema.as_deref() else {
                continue;
            };
            // Delta's reusable input records and exact outcome variants remain closed.
            // Its output root follows the catalog's additive evolution convention.
            if tool.name == "diagnostics_delta" {
                assert_ne!(
                    output.get("additionalProperties"),
                    Some(&Value::Bool(false))
                );
                continue;
            }
            let mut found = Vec::new();
            object_schemas_with_openness(&Value::Object(output.clone()), "", false, &mut found);
            let target_path = match tool.name.as_ref() {
                "get_definition"
                | "get_document_outline"
                | "workspace_symbol_search"
                | "get_references" => Some("/$defs/SymbolTargetEnvelope"),
                "get_incoming_calls" => Some("/$defs/IncomingCall/properties/symbol_target"),
                "get_outgoing_calls" => Some("/$defs/OutgoingCall/properties/symbol_target"),
                "get_symbol_context" => Some("/properties/symbol_target"),
                _ => None,
            };
            if let Some(path) = target_path {
                let schema = Value::Object(output.clone());
                let target = schema
                    .pointer(path)
                    .expect("producer declares its reusable target");
                assert_eq!(target["type"], "object");
                assert_eq!(target["additionalProperties"], false);
                let properties = target["properties"].as_object().unwrap();
                assert_eq!(
                    properties
                        .keys()
                        .map(String::as_str)
                        .collect::<BTreeSet<_>>(),
                    BTreeSet::from(["file_path", "symbol_ref"])
                );
                for field in ["file_path", "symbol_ref"] {
                    assert_eq!(properties[field]["type"], "string");
                }
                let required = target["required"].as_array().unwrap();
                assert_eq!(required.len(), 2);
                assert_eq!(
                    required
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<BTreeSet<_>>(),
                    BTreeSet::from(["file_path", "symbol_ref"])
                );
                assert!(found.iter().any(|closed| closed == path));
                found.retain(|closed| closed != path);
                target_records += 1;
            }
            violations.extend(
                found
                    .into_iter()
                    .map(|path| format!("{}: {path}", tool.name)),
            );
        }
        assert_eq!(target_records, 7);
        assert!(
            violations.is_empty(),
            "output schema objects closed to additional properties:\n{}",
            violations.join("\n")
        );
    }

    /// The schema with every string `description` and `title` removed: what
    /// the shaping must leave untouched.
    fn without_annotations(value: &Value) -> Value {
        match value {
            Value::Object(map) => Value::Object(
                map.iter()
                    .filter(|(key, child)| {
                        !(matches!(key.as_str(), "description" | "title") && child.is_string())
                    })
                    .map(|(key, child)| (key.clone(), without_annotations(child)))
                    .collect(),
            ),
            Value::Array(items) => Value::Array(items.iter().map(without_annotations).collect()),
            other => other.clone(),
        }
    }

    /// Public discovery must expose complete alternatives without weakening
    /// the diagnostics selector or outcome constraints.
    #[test]
    fn test_discovered_diagnostics_alternatives_expose_named_fields() {
        let tools = shaped_tools();
        let tool = tools.iter().find(|t| t.name == "get_diagnostics").unwrap();
        let input = serde_json::to_value(&tool.input_schema).unwrap();
        for branch in input["oneOf"].as_array().unwrap() {
            for field in ["file_path", "file_paths", "context"] {
                assert!(branch["properties"].get(field).is_some(), "{field}");
            }
        }
        let output = serde_json::to_value(&tool.output_schema).unwrap();
        for branch in output["anyOf"][1]["properties"]["results"]["items"]["oneOf"]
            .as_array()
            .unwrap()
        {
            let outcome = branch["properties"]["status"]["const"].as_str().unwrap();
            let (present, forbidden) = if outcome == "ok" {
                ("report", "error")
            } else {
                ("error", "report")
            };
            assert!(branch["properties"].get(present).is_some());
            assert!(branch["properties"].get(forbidden).is_none());
            for field in [
                "input_index",
                "file_path",
                "status",
                "truncated",
                "omitted_diagnostics",
            ] {
                assert!(branch["properties"].get(field).is_some(), "{field}");
            }
        }
    }

    #[test]
    fn test_references_publish_finite_source_and_position_contract() {
        let tools = shaped_tools();
        let tool = tools
            .iter()
            .find(|tool| tool.name == "get_references")
            .unwrap();
        let output = serde_json::to_value(tool.output_schema.as_ref().unwrap()).unwrap();
        let defs = &output["$defs"];
        let fields = &defs["ReferenceLocation"]["properties"];
        let source = fields["source"]["anyOf"].as_array().unwrap();
        assert!(source.iter().any(|branch| branch["type"] == "null"));
        assert!(
            source
                .iter()
                .any(|branch| branch["$ref"] == "#/$defs/ReferenceSource")
        );
        assert!(
            source
                .iter()
                .any(|branch| branch["$ref"] == "#/$defs/SourceOutcome")
        );
        assert_eq!(fields["broader_context"]["$ref"], "#/$defs/ReferenceSource");
        let alternatives = defs["ReferenceSource"]["oneOf"].as_array().unwrap();
        assert_eq!(alternatives.len(), 2);
        let text = alternatives
            .iter()
            .find(|branch| branch["properties"]["status"]["const"] == "text")
            .unwrap();
        let unavailable = alternatives
            .iter()
            .find(|branch| branch["properties"]["status"]["const"] == "unavailable")
            .unwrap();
        assert_eq!(text["type"], "object");
        assert_eq!(text["properties"]["text"]["type"], "string");
        assert_eq!(text["properties"]["start_line"]["type"], "integer");
        assert_eq!(text["properties"]["shortened"]["type"], "boolean");
        assert_eq!(
            text["properties"]["origin"]["enum"],
            serde_json::json!(["tracked", "disk"])
        );
        assert_eq!(unavailable["type"], "object");
        assert_eq!(
            unavailable["properties"]["reason"]["enum"],
            serde_json::json!([
                "candidate_limit",
                "file_limit",
                "source_budget",
                "text_budget",
                "deadline",
                "access_denied",
                "read_failed",
                "file_too_large",
                "invalid_utf8",
                "line_unavailable"
            ])
        );
        for branch in alternatives {
            assert!(
                branch["required"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!("status"))
            );
        }
        let degraded = &output["properties"]["positions_degraded"]["anyOf"];
        assert_eq!(
            degraded[0]["enum"],
            serde_json::json!(["response", "request"])
        );
        assert_eq!(degraded[1]["type"], "null");
        let resolved = &output["properties"]["resolved_symbol"]["anyOf"];
        assert_eq!(resolved[1]["type"], "null");
        let fields = &resolved[0]["properties"];
        assert_eq!(resolved[0]["type"], "object");
        assert_eq!(fields["name"]["type"], "string");
        assert_eq!(fields["kind"]["type"], "integer");
        assert_eq!(
            fields["container"]["type"],
            serde_json::json!(["string", "null"])
        );
        for coordinate in ["line", "character"] {
            assert_eq!(
                fields["position"]["properties"][coordinate]["type"],
                "integer"
            );
        }
        assert_eq!(
            fields["position_source"]["enum"],
            serde_json::json!(["selection_range", "inferred"])
        );
        for name in ["name", "kind", "container", "position", "position_source"] {
            assert!(
                resolved[0]["required"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!(name))
            );
        }
    }

    #[test]
    fn test_workspace_symbol_outcomes_publish_required_producers_and_finite_statuses() {
        let tools = shaped_tools();
        let tool = tools
            .iter()
            .find(|tool| tool.name == "workspace_symbol_search")
            .unwrap();
        let output = serde_json::to_value(tool.output_schema.as_ref().unwrap()).unwrap();
        assert_eq!(output["$defs"]["ServerId"]["type"], "string");
        let guidance = &output["$defs"]["WorkspaceSymbolGuidanceReason"]["enum"];
        assert!(
            guidance
                .as_array()
                .unwrap()
                .contains(&Value::from("not_started"))
        );
        assert!(
            guidance
                .as_array()
                .unwrap()
                .contains(&Value::from("initializing"))
        );
        let outcomes = output["$defs"]["ServerOutcome"]["oneOf"]
            .as_array()
            .unwrap();
        let mut names = BTreeSet::new();
        for outcome in outcomes {
            assert_eq!(outcome["type"], "object");
            let required = outcome["required"].as_array().unwrap();
            for field in ["server", "outcome"] {
                assert!(required.contains(&Value::String(field.into())));
            }
            let properties = &outcome["properties"];
            assert_eq!(properties["server"]["$ref"], "#/$defs/ServerId");
            assert_eq!(properties["outcome"]["type"], "string");
            let name = properties["outcome"]["const"].as_str().unwrap();
            assert!(names.insert(name));
            if name == "answered" {
                assert!(required.contains(&Value::String("symbols".into())));
                assert_eq!(properties["symbols"]["type"], "integer");
                assert_eq!(properties["symbols"]["minimum"], 0);
                assert_eq!(properties["indexing_in_progress"]["type"], "boolean");
                assert_eq!(
                    properties["index_coverage"]["$ref"],
                    "#/$defs/IndexCoverage"
                );
            }
        }
        assert_eq!(
            names,
            BTreeSet::from([
                "answered",
                "not_started",
                "initializing",
                "unavailable",
                "timed_out",
                "failed",
                "capability_not_advertised"
            ])
        );
    }

    #[test]
    fn test_unaffected_schemas_change_only_description_annotations() {
        let unshaped = McplsServer::unshaped_tool_router().list_all();
        let shaped = shaped_tools();
        assert_eq!(unshaped.len(), shaped.len());
        for (before, after) in unshaped.iter().zip(&shaped) {
            assert_eq!(before.name, after.name);
            assert_eq!(before.description, after.description, "{}", before.name);
            if matches!(
                before.name.as_ref(),
                "get_diagnostics"
                    | "get_references"
                    | "get_incoming_calls"
                    | "get_outgoing_calls"
                    | "get_tool_support"
                    | "rename_symbol"
                    | "restart_server"
            ) {
                continue;
            }
            for (schema_index, (old, new)) in schemas_of(before).zip(schemas_of(after)).enumerate()
            {
                let mut old = without_annotations(&Value::Object(old.clone()));
                let mut new = without_annotations(&Value::Object(new.clone()));
                if location_tool(before.name.as_ref()) {
                    // Compare all other structure after the lossless reshaping
                    // of known enums and the nullable source union.
                    if schema_index == 0 {
                        compact_known_string_enums(
                            &mut old,
                            &["/$defs/LocationContext", "/$defs/ReferenceMode"],
                        );
                    } else {
                        repair_location_source_union(&mut old, before.name.as_ref());
                    }
                }
                if before.name == "workspace_symbol_search" && schema_index == 1 {
                    compact_known_string_enums(&mut old, &["/$defs/WorkspaceSymbolGuidanceReason"]);
                    // The public finite outcome contract is checked separately above.
                    for schema in [&mut old, &mut new] {
                        schema
                            .get_mut("$defs")
                            .unwrap()
                            .as_object_mut()
                            .unwrap()
                            .remove("ServerOutcome");
                    }
                }
                if schema_index == 1 && omits_unsigned_format(before.name.as_ref()) {
                    let mut compact = Schema::try_from(old).unwrap();
                    RecursiveTransform(OmitUnsignedFormat).transform(&mut compact);
                    old = compact.into();
                }
                assert_eq!(old, new, "{}: structure changed", before.name);
            }
            assert_eq!(
                before.output_schema.is_some(),
                after.output_schema.is_some(),
                "{}",
                before.name
            );
        }
    }

    #[test]
    fn test_every_published_description_is_a_whole_sentence() {
        let mut broken = Vec::new();
        for tool in shaped_tools() {
            for schema in schemas_of(&tool) {
                for_each_description(&Value::Object(schema.clone()), "", &mut |path, text| {
                    if !ends_sentence(text) {
                        broken.push(format!("{}{path}: {text:?}", tool.name));
                    }
                });
            }
        }
        assert!(
            broken.is_empty(),
            "descriptions that are not whole sentences:\n{}",
            broken.join("\n")
        );
    }

    /// Spec mcp/014 FR-010: shaping may drop a description only through a
    /// drop cap on a shared definition, never because a first sentence is too
    /// long for the truncating cap.
    #[test]
    fn test_the_truncating_cap_removes_no_description() {
        let unshaped = McplsServer::unshaped_tool_router().list_all();
        let shaped = shaped_tools();
        let refs: Vec<&Tool> = unshaped.iter().collect();
        let usage = {
            let mut tools: Vec<Tool> = refs.iter().map(|tool| (*tool).clone()).collect();
            DefinitionUsage::count(&tools.iter_mut().collect::<Vec<_>>())
        };
        let mut lost = Vec::new();
        for (before, after) in unshaped.iter().zip(&shaped) {
            for (schema_index, (old, new)) in schemas_of(before).zip(schemas_of(after)).enumerate()
            {
                // These rich output schemas use explicit dropping, not truncation.
                if matches!(
                    before.name.as_ref(),
                    "get_supertypes"
                        | "get_incoming_calls"
                        | "get_outgoing_calls"
                        | "get_subtypes"
                        | "get_completions"
                        | "resolve_completion"
                        | "resolve_inlay_hint"
                        | "get_definition"
                        | "go_to_implementation"
                        | "go_to_type_definition"
                        | "go_to_declaration"
                ) || schema_index == 0
                    && matches!(
                        before.name.as_ref(),
                        "get_symbol_context" | "get_references" | "workspace_symbol_search"
                    )
                    || schema_index == 1
                        && matches!(
                            before.name.as_ref(),
                            "get_document_symbols"
                                | "get_hover"
                                | "workspace_symbol_search"
                                | "get_document_outline"
                                | "get_document_highlights"
                                | "get_definition"
                                | "go_to_implementation"
                                | "go_to_type_definition"
                                | "go_to_declaration"
                                | "get_references"
                                | "get_incoming_calls"
                                | "get_outgoing_calls"
                                | "rename_symbol"
                                | "preview_file_move"
                                | "format_document"
                                | "format_range"
                                | "get_code_actions"
                                | "get_signature_help"
                                | "get_inlay_hints"
                                | "get_diagnostics"
                                | "get_cached_diagnostics"
                                | "get_tool_support"
                                | "restart_server"
                        )
                {
                    continue;
                }
                let mut kept = BTreeSet::new();
                for_each_description(&Value::Object(new.clone()), "", &mut |path, _| {
                    kept.insert(path.to_owned());
                });
                for_each_description(&Value::Object(old.clone()), "", &mut |path, text| {
                    let in_shared = path
                        .strip_prefix("/$defs/")
                        .and_then(|rest| rest.split('/').next())
                        .is_some_and(|name| usage.is_shared(name));
                    let has_text = !first_paragraph(without_rustdoc_sections(text)).is_empty();
                    if has_text && !in_shared && !kept.contains(path) {
                        lost.push(format!("{}{path}", before.name));
                    }
                });
            }
        }
        assert!(
            lost.is_empty(),
            "descriptions removed by the truncating cap:\n{}",
            lost.join("\n")
        );
    }

    /// Facts a client needs that only the first sentence can publish (shaping
    /// keeps nothing after it): every description containing the marker must
    /// also contain the fact, and at least one must exist.
    #[test]
    fn test_published_descriptions_keep_their_key_facts() {
        const FACTS: [(&str, &str); 7] = [
            (
                "keep only symbols inside a container",
                "type, impl, class, module",
            ),
            ("Extra context:", "one request per file"),
            ("workspace root (stdlib", "not provably inside"),
            ("`character` offsets are inexact", "non-UTF-16"),
            ("capped below", "response"),
            ("Refused before", "keeps serving"),
            ("Another restart of this server", "none was repeated"),
        ];
        let tools = shaped_tools();
        let mut published = Vec::new();
        for tool in &tools {
            for schema in schemas_of(tool) {
                for_each_description(&Value::Object(schema.clone()), "", &mut |_, text| {
                    published.push(text.to_owned());
                });
            }
        }
        for (marker, fact) in FACTS {
            let carrying: Vec<&String> = published.iter().filter(|t| t.contains(marker)).collect();
            assert!(!carrying.is_empty(), "no description carries {marker:?}");
            for text in carrying {
                assert!(text.contains(fact), "{marker:?} lost {fact:?}: {text:?}");
            }
        }
        let workspace = tools
            .iter()
            .find(|tool| tool.name == "workspace_symbol_search")
            .unwrap();
        let input = serde_json::to_value(&workspace.input_schema).unwrap();
        let kinds = &input["properties"]["kind_filter"]["anyOf"][0]["anyOf"];
        assert_eq!(kinds[0]["type"], "string");
        let literals = kinds[0]["enum"].as_array().unwrap();
        for kind in ["function", "class"] {
            assert!(literals.contains(&Value::String(kind.into())));
        }
        assert_eq!(kinds[1]["type"], "string");
        assert_eq!(kinds[1]["pattern"], "^[0-9]+$");
        assert_eq!(input["properties"]["query"]["type"], "string");
        assert!(
            input["required"]
                .as_array()
                .unwrap()
                .contains(&Value::String("query".into()))
        );
        assert_eq!(input["properties"]["limit"]["default"], 100);
        assert_eq!(input["properties"]["include_targets"]["default"], false);
        // Compact cached output keeps these meanings in the public tool guidance.
        let cached = tools
            .iter()
            .find(|tool| tool.name == "get_cached_diagnostics")
            .unwrap();
        let cached_guidance = cached.description.as_deref().unwrap();
        for fact in [
            "without requesting new analysis",
            "published",
            "pending",
            "evicted",
            "do not establish cleanliness",
            "indexing_in_progress",
            "push_notifications_degraded",
            "positions_degraded",
        ] {
            assert!(
                cached_guidance.contains(fact),
                "cached diagnostics lost {fact}"
            );
        }
        let restart = tools
            .iter()
            .find(|tool| tool.name == "restart_server")
            .unwrap();
        let text = restart.description.as_deref().unwrap();
        assert!(
            text.contains("A refused restart leaves the old process running."),
            "{text}"
        );
    }
}
