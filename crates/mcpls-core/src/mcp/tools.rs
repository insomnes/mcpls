//! MCP tool parameter definitions.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::bridge::{
    CodeActionKindFilter, CompletionTrigger, FoldingKindFilter, HierarchyItem, InvalidTextField,
    KindFilterField, KindFilterInput, LocationContext, LogLevel, MAX_RESTART_SERVER_IDS,
    MAX_SERVER_ID_BYTES, NewName, Position, Position2D, Range, RestartTarget, ResultContext,
    ServerIds, ServerIdsError, SymbolKindFilter, SymbolName, SymbolQuery, SymbolTarget, TabSize,
    TextField,
};
use crate::error::Error;

/// Schema description of the opt-in `context` input shared by every tool that
/// can attach enclosing symbols.
const CONTEXT_DESCRIPTION: &str = "Extra context: `none` (default) or `enclosing_symbol` (innermost symbol, one request per file).\n\nAttaches the name path, kind and range of the innermost containing symbol. Costs one documentSymbol request per distinct file, capped per call.";

/// `context` description of the five location tools, which also accept `symbol_source`.
const LOCATION_CONTEXT_DESCRIPTION: &str = "Extra context: `none` (default), `enclosing_symbol` (one request per file) or `symbol_source`.\n\nAttaches the name path, kind and range of the innermost containing symbol; `symbol_source` adds its bounded text as `source`. Costs one documentSymbol request per distinct file, capped per call.";

/// Declares a wire struct whose first fields are a file path and a 1-based
/// position, followed by the tool's own fields.
///
/// Wire structs deny unknown fields, which rules out `#[serde(flatten)]`, so
/// each tool spells out the shared fields through these macros instead.
macro_rules! position_wire {
    ($(#[$meta:meta])* $name:ident { $($extra:tt)* }) => {
        #[derive(Debug, Clone, Deserialize, JsonSchema)]
        #[serde(deny_unknown_fields)]
        $(#[$meta])*
        struct $name {
            #[schemars(description = "Absolute path to the file.")]
            file_path: PathBuf,
            #[schemars(description = "Line number (1-based).")]
            line: u32,
            #[schemars(description = "Character/column number (1-based).")]
            character: u32,
            $($extra)*
        }
    };
}

/// Declares a wire struct whose first fields are a file path and a 1-based
/// range, followed by the tool's own fields.
macro_rules! range_wire {
    ($(#[$meta:meta])* $name:ident { $($extra:tt)* }) => {
        #[derive(Debug, Clone, Deserialize, JsonSchema)]
        #[serde(deny_unknown_fields)]
        $(#[$meta])*
        struct $name {
            #[schemars(description = "Absolute path to the file.")]
            file_path: PathBuf,
            #[schemars(description = "Start line (1-based).")]
            start_line: u32,
            #[schemars(description = "Start character (1-based).")]
            start_character: u32,
            #[schemars(description = "End line (1-based).")]
            end_line: u32,
            #[schemars(description = "End character (1-based).")]
            end_character: u32,
            $($extra)*
        }

        impl $name {
            const fn range(&self) -> RangeParams {
                RangeParams {
                    start_line: self.start_line,
                    start_character: self.start_character,
                    end_line: self.end_line,
                    end_character: self.end_character,
                }
            }
        }
    };
}

/// Declares a wire struct whose first fields address a symbol in a file, by
/// position or by name, followed by the tool's own fields.
macro_rules! target_wire {
    ($(#[$meta:meta])* $name:ident { $($extra:tt)* }) => {
        target_wire!(@wire $(#[$meta])* $name take_target { $($extra)* });
    };
    (@wire $(#[$meta:meta])* $name:ident $method:ident { $($extra:tt)* }) => {
        #[derive(Debug, Clone, Deserialize, JsonSchema)]
        #[serde(deny_unknown_fields)]
        $(#[$meta])*
        struct $name {
            #[schemars(description = "Absolute path to the file.")]
            file_path: PathBuf,
            #[schemars(
                description = "Line number (1-based). Give with `character`, instead of `symbol_name`."
            )]
            #[serde(default)]
            line: Option<u32>,
            #[schemars(
                description = "Character/column number (1-based). Give with `line`, instead of `symbol_name`."
            )]
            #[serde(default)]
            character: Option<u32>,
            #[schemars(
                description = "Name of a symbol defined in this file, instead of `line`/`character`. May be qualified (`Type::method`, `Type.method`). If it matches several symbols the call fails and lists them."
            )]
            #[serde(default)]
            symbol_name: Option<String>,
            #[schemars(
                description = "With `symbol_name`: keep only symbols of this kind, by name (function, method, class, struct, ...) or numeric LSP SymbolKind value."
            )]
            #[serde(default)]
            symbol_kind: Option<KindFilterInput<SymbolKindFilter>>,
            #[schemars(
                description = "With `symbol_name`: keep only symbols inside a container (type, impl, class, module) of this name.\n\nOnly symbols directly inside the container match."
            )]
            #[serde(default)]
            container: Option<String>,
            $($extra)*
        }

        impl $name {
            /// Moves the addressing fields out into the target, leaving them
            /// empty; the tool's own fields stay in place.
            fn $method(&mut self) -> Result<SymbolTargetParams, TargetAddressError> {
                SymbolTargetParams::from_parts(
                    std::mem::take(&mut self.file_path),
                    PositionFields {
                        line: self.line,
                        character: self.character,
                    },
                    self.symbol_name.take(),
                    self.symbol_kind.take(),
                    self.container.take(),
                )
            }
        }
    };
}

/// Add reference addressing without changing legacy edit and hierarchy wires.
macro_rules! reusable_target_wire {
    ($(#[$meta:meta])* $name:ident { $($extra:tt)* }) => {
        #[derive(Debug, Clone, Deserialize, JsonSchema)]
        #[serde(deny_unknown_fields)]
        $(#[$meta])*
        struct $name {
            /// Copy an emitted target unchanged; omit all legacy addressing fields.
            symbol_target: Option<crate::bridge::SymbolTargetEnvelope>,
            /// Absolute path, with a legacy selector.
            file_path: Option<PathBuf>,
            /// Line number (1-based), with character.
            line: Option<u32>,
            /// UTF-16 column (1-based), with line.
            character: Option<u32>,
            /// Symbol name, instead of a position or reference.
            symbol_name: Option<String>,
            /// Optional kind qualifier for `symbol_name`.
            symbol_kind: Option<KindFilterInput<SymbolKindFilter>>,
            /// Optional immediate container for `symbol_name`.
            container: Option<String>,
            /// Existing opaque reference, with `file_path`.
            symbol_ref: Option<String>,
            $($extra)*
        }
        impl $name {
            fn take_target(&mut self) -> Result<SymbolTargetParams, TargetAddressError> {
                if let Some(envelope) = self.symbol_target.take() {
                    if self.file_path.is_some() || self.symbol_ref.is_some() || self.line.is_some()
                        || self.character.is_some() || self.symbol_name.is_some()
                        || self.symbol_kind.is_some() || self.container.is_some() {
                        return Err(TargetAddressError::ReferenceOptions(
                            "symbol_target cannot be combined with legacy addressing fields"
                        ));
                    }
                    return SymbolTargetParams::from_envelope(envelope);
                }
                let file_path = self.file_path.take().ok_or(TargetAddressError::ReferenceOptions(
                    "give symbol_target or file_path with a legacy target"
                ))?;
                if let Some(reference) = self.symbol_ref.take() {
                    if self.line.is_some() || self.character.is_some() || self.symbol_name.is_some()
                        || self.symbol_kind.is_some() || self.container.is_some() {
                        return Err(TargetAddressError::ReferenceOptions(
                            "symbol_ref cannot be combined with position, name, or qualifiers"
                        ));
                    }
                    return Ok(SymbolTargetParams { file_path, target: SymbolTargetInput::Reference(reference) });
                }
                SymbolTargetParams::from_parts(file_path, PositionFields {
                    line: self.line, character: self.character,
                }, self.symbol_name.take(), self.symbol_kind.take(), self.container.take())
            }
        }
    };
}

/// Why the addressing fields of a tool call do not name exactly one symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TargetAddressError {
    /// Invalid reference selection options.
    #[error("{0}")]
    ReferenceOptions(&'static str),
    /// `symbol_kind` or `container` was given without `symbol_name`.
    #[error("`symbol_kind` and `container` apply only with `symbol_name`")]
    QualifierWithoutName,
    /// Both a position and a `symbol_name` were given.
    #[error("give either `line` and `character`, or `symbol_name`, not both")]
    BothForms,
    /// Neither a position nor a `symbol_name` was given.
    #[error("give `line` and `character`, or `symbol_name`")]
    NoForm,
    /// Only one of `line` and `character` was given.
    #[error("`line` and `character` must be given together and not with `symbol_name`")]
    HalfPosition,
    /// The symbol name or container is blank or too long.
    #[error(transparent)]
    Name(#[from] InvalidTextField),
}

/// The `line` and `character` fields of a call as the client wrote them,
/// either of which may be absent.
#[derive(Debug, Clone, Copy)]
struct PositionFields {
    line: Option<u32>,
    character: Option<u32>,
}

/// A complete, still unchecked 1-based position.
#[derive(Debug, Clone, Copy)]
struct WirePosition {
    line: u32,
    character: u32,
}

impl PositionFields {
    /// The position when both fields are given, `None` when neither is.
    const fn complete(self) -> Result<Option<WirePosition>, TargetAddressError> {
        match (self.line, self.character) {
            (Some(line), Some(character)) => Ok(Some(WirePosition { line, character })),
            (None, None) => Ok(None),
            _ => Err(TargetAddressError::HalfPosition),
        }
    }
}

/// Shared position parameters (file path plus 1-based line/character) used by
/// every tool that operates at a single point in a file.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PositionParams {
    /// Absolute path to the file.
    #[schemars(description = "Absolute path to the file.")]
    pub file_path: PathBuf,
    /// Line number (1-based).
    #[schemars(description = "Line number (1-based).")]
    pub line: u32,
    /// Character/column number (1-based).
    #[schemars(description = "Character/column number (1-based).")]
    pub character: u32,
}

/// Shared range parameters (1-based start/end line and character) used by
/// every tool that operates over a range in a file.
#[derive(Debug, Clone)]
pub struct RangeParams {
    /// Start line (1-based).
    pub start_line: u32,
    /// Start character (1-based).
    pub start_character: u32,
    /// End line (1-based).
    pub end_line: u32,
    /// End character (1-based).
    pub end_character: u32,
}

reusable_target_wire! {
    /// Wire form of [`SymbolTargetParams`]: a file plus either a position or a
    /// symbol name.
    #[schemars(
        description = "A file plus the symbol to act on: give either `line` and `character`, or `symbol_name`."
    )]
    SymbolTargetWire {}
}

/// A file and the symbol in it a tool acts on, addressed by position or by
/// name. Exactly one addressing form is representable: a request with both,
/// neither, half a position, or qualifiers without a name fails to
/// deserialize and is reported as invalid parameters.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(try_from = "SymbolTargetWire")]
#[schemars(with = "SymbolTargetWire")]
pub struct SymbolTargetParams {
    /// Absolute path to the file.
    pub file_path: PathBuf,
    /// The symbol to act on, as the client wrote it.
    pub target: SymbolTargetInput,
}

/// A symbol addressed by position or by name, before the position is checked.
///
/// The position and the kind filter stay raw so a bad value is rejected as
/// invalid parameters (JSON-RPC `-32602`) by [`Self::into_target`] in the tool
/// method, not as a deserialization failure, which MCP reports as a
/// tool-result error.
#[derive(Debug, Clone)]
pub enum SymbolTargetInput {
    /// Opaque observed target reference.
    Reference(String),
    /// A 1-based position, unchecked.
    Position {
        /// Line number (1-based).
        line: u32,
        /// Character offset (1-based).
        character: u32,
    },
    /// A symbol name with optional qualifiers.
    Name {
        /// The symbol's name, optionally qualified.
        name: SymbolName,
        /// Keep only symbols of this kind, unchecked.
        kind: Option<KindFilterInput<SymbolKindFilter>>,
        /// Keep only symbols directly inside a container of this name.
        container: Option<SymbolName>,
    },
}

impl SymbolTargetInput {
    /// Checks the position or the kind filter and yields the typed target.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidPositionInput`] for a position below 1 or above
    /// [`MAX_POSITION_VALUE`](crate::bridge::MAX_POSITION_VALUE), and
    /// [`Error::InvalidKindFilter`] for a `symbol_kind` that names no kind.
    pub fn into_target(self) -> Result<SymbolTarget, Error> {
        match self {
            Self::Reference(reference) => Ok(SymbolTarget::Reference(reference)),
            Self::Position { line, character } => Ok(SymbolTarget::Position(
                Position::from_client(line, character)?,
            )),
            Self::Name {
                name,
                kind,
                container,
            } => Ok(SymbolTarget::Name(SymbolQuery {
                name,
                kind: kind
                    .map(|kind| kind.into_known(KindFilterField::SymbolKind))
                    .transpose()?
                    .map(SymbolKindFilter::kind),
                container,
            })),
        }
    }
}

impl SymbolTargetParams {
    fn from_envelope(
        envelope: crate::bridge::SymbolTargetEnvelope,
    ) -> Result<Self, TargetAddressError> {
        if !envelope.file_path.is_absolute() {
            return Err(TargetAddressError::ReferenceOptions(
                "symbol_target.file_path must be absolute",
            ));
        }
        Ok(Self {
            file_path: envelope.file_path,
            target: SymbolTargetInput::Reference(envelope.symbol_ref),
        })
    }

    /// Builds the target from the addressing fields of a tool call.
    ///
    /// # Errors
    ///
    /// A [`TargetAddressError`] when the fields do not address exactly one
    /// symbol, or when a symbol name or container is blank or too long.
    fn from_parts(
        file_path: PathBuf,
        position: PositionFields,
        symbol_name: Option<String>,
        symbol_kind: Option<KindFilterInput<SymbolKindFilter>>,
        container: Option<String>,
    ) -> Result<Self, TargetAddressError> {
        let target = match (position.complete()?, symbol_name) {
            (Some(WirePosition { line, character }), None) => {
                if symbol_kind.is_some() || container.is_some() {
                    return Err(TargetAddressError::QualifierWithoutName);
                }
                SymbolTargetInput::Position { line, character }
            }
            (None, Some(name)) => SymbolTargetInput::Name {
                name: SymbolName::new(name).map_err(InvalidTextField::of(TextField::SymbolName))?,
                kind: symbol_kind,
                container: container
                    .map(|container| {
                        SymbolName::new(container)
                            .map_err(InvalidTextField::of(TextField::Container))
                    })
                    .transpose()?,
            },
            (Some(_), Some(_)) => return Err(TargetAddressError::BothForms),
            (None, None) => return Err(TargetAddressError::NoForm),
        };
        Ok(Self { file_path, target })
    }
}

impl TryFrom<SymbolTargetWire> for SymbolTargetParams {
    type Error = TargetAddressError;

    fn try_from(mut wire: SymbolTargetWire) -> Result<Self, Self::Error> {
        wire.take_target()
    }
}

impl From<PositionParams> for SymbolTargetParams {
    fn from(position: PositionParams) -> Self {
        Self {
            file_path: position.file_path,
            target: SymbolTargetInput::Position {
                line: position.line,
                character: position.character,
            },
        }
    }
}

reusable_target_wire! {
    /// Wire form of [`ReferencesParams`].
    #[schemars(description = "Parameters for finding all references to a symbol.")]
    ReferencesWire {
        #[schemars(description = "locations (default) or files grouped by exact provider URI; limit bounds groups in files mode.")]
        #[serde(default)]
        mode: crate::bridge::ReferenceMode,
        #[schemars(description = "Maximum returned locations or file groups, 1 through 10000; default 10.", range(min = 1, max = 10000))]
        #[serde(default = "reference_limit")]
        limit: usize,
        #[schemars(description = "Absolute file or directory path. Lexical component matching, no glob or symlink resolution.")]
        #[serde(default)]
        path_filter: Option<PathBuf>,
        #[schemars(description = "Attach bounded source excerpts or explicit unavailable reasons; default false.")]
        #[serde(default)]
        include_source: bool,
        #[schemars(description = "Attach the location excerpt as broader_context; default false.")]
        #[serde(default)]
        broader_context: bool,
        #[schemars(description = "Attach portable targets to retained locations; default false. Files mode is unchanged.")]
        #[serde(default)]
        include_targets: bool,
        #[schemars(description = "Whether to include the declaration in the results.")]
        #[serde(default)]
        include_declaration: bool,
        #[schemars(description = LOCATION_CONTEXT_DESCRIPTION)]
        #[serde(default)]
        context: LocationContext,
    }
}

const fn reference_limit() -> usize {
    10
}

/// Parameters for the `get_references` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(try_from = "ReferencesWire")]
#[schemars(with = "ReferencesWire")]
pub struct ReferencesParams {
    /// Attach portable targets to retained locations; default false.
    pub include_targets: bool,
    /// The symbol to find references to.
    pub target: SymbolTargetParams,
    /// Selection and source options.
    pub options: crate::bridge::ReferenceOptions,
    /// Whether to include the declaration in the results.
    pub include_declaration: bool,
    /// Optional extra context for each returned item.
    pub context: LocationContext,
}

impl TryFrom<ReferencesWire> for ReferencesParams {
    type Error = TargetAddressError;

    fn try_from(mut wire: ReferencesWire) -> Result<Self, Self::Error> {
        if !(1..=10000).contains(&wire.limit) {
            return Err(TargetAddressError::ReferenceOptions(
                "limit must be between 1 and 10000",
            ));
        }
        if let Some(path) = &wire.path_filter {
            crate::bridge::ClientPath::try_from(path.clone()).map_err(|_| {
                TargetAddressError::ReferenceOptions(
                    "path_filter must be an absolute path without NUL bytes",
                )
            })?;
        }
        Ok(Self {
            options: crate::bridge::ReferenceOptions {
                mode: wire.mode,
                limit: wire.limit,
                path_filter: wire.path_filter.clone(),
                include_source: wire.include_source,
                broader_context: wire.broader_context,
            },
            target: wire.take_target()?,
            include_declaration: wire.include_declaration,
            include_targets: wire.include_targets,
            context: wire.context,
        })
    }
}

reusable_target_wire! {
    /// Wire form of [`DefinitionParams`].
    #[schemars(description = "Parameters for navigating from a symbol to related locations.")]
    DefinitionWire {
        #[schemars(description = LOCATION_CONTEXT_DESCRIPTION)]
        #[serde(default)]
        context: LocationContext,
        #[serde(default)]
        include_targets: bool,
        #[schemars(description = "Attach bounded source observations; default false.")]
        #[serde(default)]
        include_source: bool,
        #[schemars(description = "Attach the location excerpt as broader_context; default false.")]
        #[serde(default)]
        broader_context: bool,
    }
}

/// Definition navigation with optional portable targets on retained locations.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(try_from = "DefinitionWire")]
#[schemars(with = "DefinitionWire")]
pub struct DefinitionParams {
    /// Legacy navigation target and options.
    pub navigation: NavigationParams,
    /// Attach portable targets; default false.
    pub include_targets: bool,
}

#[cfg(test)]
impl From<PositionParams> for DefinitionParams {
    fn from(position: PositionParams) -> Self {
        Self {
            navigation: position.into(),
            include_targets: false,
        }
    }
}

impl TryFrom<DefinitionWire> for DefinitionParams {
    type Error = TargetAddressError;
    fn try_from(mut wire: DefinitionWire) -> Result<Self, Self::Error> {
        Ok(Self {
            navigation: NavigationParams {
                target: wire.take_target()?,
                context: wire.context,
                include_source: wire.include_source,
                broader_context: wire.broader_context,
            },
            include_targets: wire.include_targets,
        })
    }
}

target_wire! {
    /// Wire form of [`NavigationParams`].
    #[schemars(description = "Parameters for navigating from a symbol to related locations.")]
    NavigationWire {
        #[schemars(description = LOCATION_CONTEXT_DESCRIPTION)]
        #[serde(default)]
        context: LocationContext,
        #[schemars(description = "Attach bounded source observations; default false.")]
        #[serde(default)]
        include_source: bool,
        #[schemars(description = "Attach the location excerpt as broader_context; default false.")]
        #[serde(default)]
        broader_context: bool,
    }
}

/// Parameters for the `get_definition`, `go_to_implementation` and
/// `go_to_type_definition` tools.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(try_from = "NavigationWire")]
#[schemars(with = "NavigationWire")]
pub struct NavigationParams {
    /// The symbol to navigate from.
    pub target: SymbolTargetParams,
    /// Optional extra context for each returned item.
    pub context: LocationContext,
    /// Attach bounded source observations; default false.
    pub include_source: bool,
    /// Attach the location excerpt as `broader_context`; default false.
    pub broader_context: bool,
}

impl TryFrom<NavigationWire> for NavigationParams {
    type Error = TargetAddressError;

    fn try_from(mut wire: NavigationWire) -> Result<Self, Self::Error> {
        Ok(Self {
            target: wire.take_target()?,
            context: wire.context,
            include_source: wire.include_source,
            broader_context: wire.broader_context,
        })
    }
}

#[cfg(test)]
impl From<PositionParams> for NavigationParams {
    fn from(position: PositionParams) -> Self {
        Self {
            target: position.into(),
            context: LocationContext::None,
            include_source: false,
            broader_context: false,
        }
    }
}

position_wire! {
    /// Wire form of [`DeclarationParams`].
    #[schemars(description = "Parameters for navigating from a position to its declaration.")]
    DeclarationWire {
        #[schemars(description = LOCATION_CONTEXT_DESCRIPTION)]
        #[serde(default)]
        context: LocationContext,
        #[schemars(description = "Attach bounded source observations; default false.")]
        #[serde(default)]
        include_source: bool,
        #[schemars(description = "Attach the location excerpt as broader_context; default false.")]
        #[serde(default)]
        broader_context: bool,
    }
}

/// Parameters for the `go_to_declaration` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(from = "DeclarationWire")]
#[schemars(with = "DeclarationWire")]
pub struct DeclarationParams {
    /// The position to navigate from.
    pub position: PositionParams,
    /// Optional extra context for each returned item.
    pub context: LocationContext,
    /// Attach bounded source observations; default false.
    pub include_source: bool,
    /// Attach the location excerpt as `broader_context`; default false.
    pub broader_context: bool,
}

impl From<DeclarationWire> for DeclarationParams {
    fn from(wire: DeclarationWire) -> Self {
        Self {
            position: PositionParams {
                file_path: wire.file_path,
                line: wire.line,
                character: wire.character,
            },
            context: wire.context,
            include_source: wire.include_source,
            broader_context: wire.broader_context,
        }
    }
}

#[cfg(test)]
impl From<PositionParams> for DeclarationParams {
    fn from(position: PositionParams) -> Self {
        Self {
            position,
            context: LocationContext::None,
            include_source: false,
            broader_context: false,
        }
    }
}

/// Parameters for the `get_diagnostics` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(description = "Parameters for getting diagnostics (errors, warnings) for a file.")]
pub struct DiagnosticsParams {
    /// Absolute path to the file.
    #[schemars(description = "Absolute path to the file.")]
    pub file_path: PathBuf,
    /// Include related diagnostic messages and usable navigation locations.
    #[schemars(description = "Related diagnostic details.")]
    #[serde(default)]
    pub include_related: bool,
    /// Optional extra context for each returned item.
    #[schemars(description = CONTEXT_DESCRIPTION)]
    #[serde(default)]
    pub context: ResultContext,
}

target_wire! {
    /// Wire form of [`RenameParams`].
    #[schemars(description = "Parameters for renaming a symbol across the workspace.")]
    RenameWire {
        #[schemars(description = "Include exact normalized raw edits as well as bounded previews (default: false).")]
        #[serde(default)]
        full: bool,
        #[schemars(description = "New name for the symbol (non-blank, at most 1000 bytes).")]
        #[schemars(with = "String")]
        new_name: NewName,
    }
}

/// Parameters for the `rename_symbol` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(try_from = "RenameWire")]
#[schemars(with = "RenameWire")]
pub struct RenameParams {
    /// Include exact normalized raw edits alongside bounded previews (default: false).
    #[serde(default)]
    pub full: bool,
    /// The symbol to rename.
    pub target: SymbolTargetParams,
    /// New name for the symbol.
    pub new_name: NewName,
}

impl TryFrom<RenameWire> for RenameParams {
    type Error = TargetAddressError;

    fn try_from(mut wire: RenameWire) -> Result<Self, Self::Error> {
        Ok(Self {
            full: wire.full,
            target: wire.take_target()?,
            new_name: wire.new_name,
        })
    }
}

/// Parameters for the `preview_file_move` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreviewFileMoveParams {
    /// Absolute path to the existing source file.
    pub file_path: PathBuf,
    /// Absolute path to the absent destination in an existing directory.
    pub new_file_path: PathBuf,
    /// Include exact normalized raw edits alongside bounded previews (default: false).
    #[serde(default)]
    pub full: bool,
}

position_wire! {
    /// Wire form of [`CompletionsParams`].
    #[schemars(description = "Parameters for getting code completion suggestions.")]
    CompletionsWire {
        #[schemars(
            description = "Optional trigger character (e.g., '.', ':', '->'), 1 to 8 bytes."
        )]
        #[schemars(with = "Option<String>")]
        trigger: Option<CompletionTrigger>,
        #[schemars(description = "Maximum provider candidates, 1 through 100; default 20.", range(min = 1, max = 100))]
        #[serde(default = "completion_limit")]
        limit: usize,
        #[schemars(description = "Include bounded documentation; default false.")]
        #[serde(default)]
        include_documentation: bool,
        #[schemars(description = "Include references for selecting one item in this session; default false.")]
        #[serde(default)]
        include_completion_refs: bool,
    }
}

/// Parameters for the `get_completions` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(try_from = "CompletionsWire")]
#[schemars(with = "CompletionsWire")]
pub struct CompletionsParams {
    /// Position in the file to operate on.
    pub position: PositionParams,
    /// Optional trigger character (e.g., '.', ':', '->').
    pub trigger: Option<CompletionTrigger>,
    /// Maximum provider candidates, from 1 through 100; default 20.
    pub limit: usize,
    /// Include documentation only when true; default false.
    pub include_documentation: bool,
    /// Include completion references only when true; default false.
    pub include_completion_refs: bool,
}

const fn completion_limit() -> usize {
    20
}

impl TryFrom<CompletionsWire> for CompletionsParams {
    type Error = &'static str;

    fn try_from(wire: CompletionsWire) -> Result<Self, Self::Error> {
        if !(1..=100).contains(&wire.limit) {
            return Err("limit must be between 1 and 100");
        }
        Ok(Self {
            position: PositionParams {
                file_path: wire.file_path,
                line: wire.line,
                character: wire.character,
            },
            trigger: wire.trigger,
            limit: wire.limit,
            include_documentation: wire.include_documentation,
            include_completion_refs: wire.include_completion_refs,
        })
    }
}

/// Parameters for the `resolve_completion` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolveCompletionParams {
    /// Original absolute path from the completion query.
    pub file_path: PathBuf,
    /// Reference returned with the selected completion item.
    #[schemars(length(min = 1, max = 256))]
    pub completion_ref: String,
}

/// Parameters for the `get_folding_ranges` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(description = "Parameters for getting the foldable regions of a file.")]
pub struct FoldingRangesParams {
    /// Absolute path to the file.
    #[schemars(description = "Absolute path to the file.")]
    pub file_path: PathBuf,
    /// Which regions to return.
    #[schemars(
        description = "`all` (default), `comment`, `imports` or `region`; regions without a kind match only `all`."
    )]
    #[schemars(with = "FoldingKindFilter", transform = without_default)]
    #[serde(default)]
    pub kind: KindFilterInput<FoldingKindFilter>,
}

/// Parameters for the `get_document_symbols` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(description = "Parameters for getting all symbols in a document.")]
pub struct DocumentSymbolsParams {
    /// Absolute path to the file.
    #[schemars(description = "Absolute path to the file.")]
    pub file_path: PathBuf,
}

/// Parameters for compact document navigation.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DocumentOutlineParams {
    /// Attach portable targets to retained entries; default false.
    #[serde(default)]
    pub include_targets: bool,
    /// Absolute file path.
    pub file_path: PathBuf,
    /// Case-sensitive substring of the symbol's own name; at most 1,000 bytes.
    pub query: Option<String>,
    /// Symbol kind name or numeric LSP kind.
    pub kind_filter: Option<KindFilterInput<SymbolKindFilter>>,
    /// Offset after filtering.
    #[serde(default)]
    pub offset: usize,
    /// Required when offset > 0.
    #[serde(default)]
    #[schemars(with = "String")]
    pub source_revision: Option<String>,
    /// Page size, 1 through 200 (default 100).
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1, max = 200))]
    pub limit: u32,
}

/// Parameters for the `format_document` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(description = "Parameters for formatting a document.")]
pub struct FormatDocumentParams {
    /// Include exact normalized raw edits alongside bounded previews (default: false).
    #[serde(default)]
    pub full: bool,
    /// Absolute path to the file.
    #[schemars(description = "Absolute path to the file.")]
    pub file_path: PathBuf,
    /// Tab size for formatting (1 to 32, default: 4).
    #[schemars(description = "Tab size for formatting (1 to 32, default: 4).")]
    #[serde(default)]
    pub tab_size: TabSize,
    /// Whether to use spaces instead of tabs (default: true).
    #[schemars(description = "Whether to use spaces instead of tabs (default: true).")]
    #[serde(default = "default_insert_spaces")]
    pub insert_spaces: bool,
}

const fn default_insert_spaces() -> bool {
    true
}

/// Parameters for `get_workspace_diagnostics`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDiagnosticsParams {
    /// Absolute path to an existing authorized directory.
    pub directory_path: Option<PathBuf>,
    /// Configured server name, or its language ID when unnamed.
    #[schemars(with = "String")]
    pub server: crate::config::ServerId,
}

/// Parameters for the `workspace_symbol_search` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(description = "Parameters for searching symbols across the workspace.")]
pub struct WorkspaceSymbolParams {
    /// Attach portable targets to retained entries; default false.
    #[serde(default)]
    pub include_targets: bool,
    /// Search query for symbol names (partial matching, at most 1000 bytes).
    pub query: String,
    /// Optional filter by symbol kind: a name (function, class, variable,
    /// etc.) or the numeric LSP `SymbolKind` value from a result's `kind`
    /// field. A name is validated against the known kinds; a numeric value
    /// is accepted as-is with no validation (it may name a server-specific
    /// custom kind), so a value that matches no symbol returns an empty
    /// result rather than an error.
    #[schemars(
        description = "Optional symbol kind filter: a name (function, class) or the numeric LSP `SymbolKind`.\n\nThe number is the `kind` of a result's symbol. \
                        A name is validated against the known kinds; a numeric value is accepted \
                        as-is with no validation, so one that matches no symbol returns an empty \
                        result rather than an error."
    )]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind_filter: Option<KindFilterInput<SymbolKindFilter>>,
    /// Maximum results to return (default: 100).
    #[schemars(description = "Maximum results to return (default: 100).")]
    #[serde(default = "default_max_results")]
    pub limit: u32,
}

const fn default_max_results() -> u32 {
    100
}

range_wire! {
    /// Wire form of [`CodeActionsParams`].
    #[schemars(
        description = "Parameters for getting available code actions (quick fixes, refactorings) for a range."
    )]
    CodeActionsWire {
        #[schemars(description = "Include exact normalized raw edits as well as bounded previews (default: false).")]
        #[serde(default)]
        full: bool,
        #[schemars(
            description = "Optional filter by action kind, in any case; sent to the server in its canonical spelling."
        )]
        kind_filter: Option<KindFilterInput<CodeActionKindFilter>>,
    }
}

/// Parameters for the `get_code_actions` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(from = "CodeActionsWire")]
#[schemars(with = "CodeActionsWire")]
pub struct CodeActionsParams {
    /// Include exact normalized raw edits alongside bounded previews (default: false).
    #[serde(default)]
    pub full: bool,
    /// Absolute path to the file.
    pub file_path: PathBuf,
    /// Range in the file to operate on.
    pub range: RangeParams,
    /// Optional filter by action kind (quickfix, refactor, source, etc.).
    pub kind_filter: Option<KindFilterInput<CodeActionKindFilter>>,
}

impl From<CodeActionsWire> for CodeActionsParams {
    fn from(wire: CodeActionsWire) -> Self {
        let range = wire.range();
        Self {
            full: wire.full,
            file_path: wire.file_path,
            range,
            kind_filter: wire.kind_filter,
        }
    }
}

/// Drops the `default` annotation, which the advertised schema of an input
/// that echoes a result field does not carry.
fn without_default(schema: &mut schemars::Schema) {
    schema.remove("default");
}

/// Input form of [`Position2D`]: the same schema under the same name, closed
/// to unknown fields. The output type stays open for compatible additions.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(
    rename = "Position2D",
    description = "Position in a document (1-based for MCP)."
)]
struct Position2DInput {
    /// Line number (1-based).
    line: std::num::NonZeroU32,
    /// Character offset (1-based).
    character: std::num::NonZeroU32,
}

/// Input form of [`Range`]: the same schema under the same name, closed to
/// unknown fields.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(
    rename = "Range",
    description = "Range in a document (1-based for MCP)."
)]
struct RangeInput {
    /// Start position.
    start: Position2DInput,
    /// End position.
    end: Position2DInput,
}

/// Input form of [`HierarchyItem`]: the same schema under the same name,
/// closed to unknown fields except `data`, which is opaque by contract.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(
    rename = "HierarchyItem",
    description = "A call or type hierarchy item."
)]
struct HierarchyItemInput {
    /// Name of the symbol.
    name: String,
    /// LSP numeric symbol kind (e.g. 12 for Function, 5 for Class).
    kind: u32,
    /// More detail for this item.
    detail: Option<String>,
    /// URI of the document.
    uri: String,
    /// Range of the symbol.
    range: RangeInput,
    /// Selection range (identifier location).
    #[serde(rename = "selectionRange")]
    selection_range: RangeInput,
    /// Opaque data to pass back unchanged.
    data: Option<serde_json::Value>,
    /// Whether this item is not provably inside any configured workspace
    /// root. Ignored on input.
    #[serde(default)]
    #[schemars(transform = without_default)]
    out_of_workspace: bool,
}

impl From<Position2DInput> for Position2D {
    fn from(position: Position2DInput) -> Self {
        Self::from_mcp(position.line, position.character)
    }
}

impl From<RangeInput> for Range {
    fn from(range: RangeInput) -> Self {
        Self {
            start: range.start.into(),
            end: range.end.into(),
        }
    }
}

impl From<HierarchyItemInput> for HierarchyItem {
    fn from(item: HierarchyItemInput) -> Self {
        Self {
            name: item.name,
            kind: item.kind,
            detail: item.detail,
            uri: item.uri.into(),
            range: item.range.into(),
            selection_range: item.selection_range.into(),
            data: item.data,
            out_of_workspace: item.out_of_workspace,
        }
    }
}

/// Wire form of [`CallHierarchyCallsParams`].
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CallHierarchyCallsWire {
    /// Portable target instead of item or legacy addressing.
    symbol_target: Option<crate::bridge::SymbolTargetEnvelope>,
    /// Reuse an item unchanged, instead of a file target.
    item: Option<HierarchyItemInput>,
    /// Absolute path, instead of `item`.
    file_path: Option<PathBuf>,
    /// Line number (1-based), with `character`.
    line: Option<u32>,
    /// UTF-16 column (1-based), with `line`.
    character: Option<u32>,
    /// Symbol name, instead of a position.
    symbol_name: Option<String>,
    /// Optional symbol kind, with `symbol_name`.
    symbol_kind: Option<KindFilterInput<SymbolKindFilter>>,
    /// Optional immediate container, with `symbol_name`.
    container: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FilteredCallHierarchyCallsWire {
    call_path_filter: Option<crate::bridge::CallPathFilter>,
    /// Attach portable targets to retained calls.
    #[serde(default)]
    include_targets: bool,
    symbol_target: Option<crate::bridge::SymbolTargetEnvelope>,
    item: Option<HierarchyItemInput>,
    file_path: Option<PathBuf>,
    line: Option<u32>,
    character: Option<u32>,
    symbol_name: Option<String>,
    symbol_kind: Option<KindFilterInput<SymbolKindFilter>>,
    container: Option<String>,
}

/// Call selectors with a request-local peer source-path filter.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(try_from = "FilteredCallHierarchyCallsWire")]
#[schemars(with = "FilteredCallHierarchyCallsWire")]
pub struct FilteredCallHierarchyCallsParams {
    /// Existing hierarchy selector.
    pub target: CallHierarchyCallsParams,
    /// Optional lexical filter; empty filters are inactive.
    pub call_path_filter: Option<crate::bridge::CallPathFilter>,
    /// Attach portable targets to retained calls.
    pub include_targets: bool,
}

impl From<CallHierarchyCallsParams> for FilteredCallHierarchyCallsParams {
    fn from(target: CallHierarchyCallsParams) -> Self {
        Self {
            target,
            call_path_filter: None,
            include_targets: false,
        }
    }
}
impl TryFrom<FilteredCallHierarchyCallsWire> for FilteredCallHierarchyCallsParams {
    type Error = String;
    fn try_from(w: FilteredCallHierarchyCallsWire) -> Result<Self, Self::Error> {
        Ok(Self {
            call_path_filter: w.call_path_filter,
            include_targets: w.include_targets,
            target: CallHierarchyCallsWire {
                symbol_target: w.symbol_target,
                item: w.item,
                file_path: w.file_path,
                line: w.line,
                character: w.character,
                symbol_name: w.symbol_name,
                symbol_kind: w.symbol_kind,
                container: w.container,
            }
            .try_into()?,
        })
    }
}

/// One bounded breadth-first caller or callee traversal.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(try_from = "CallGraphWire")]
#[schemars(with = "CallGraphWire")]
pub struct CallGraphParams {
    /// Optional lexical peer source-path filter.
    pub call_path_filter: Option<crate::bridge::CallPathFilter>,
    /// Existing hierarchy addressing, validated before traversal.
    pub target: CallHierarchyCallsParams,
    /// Follow callers or callees.
    pub direction: crate::bridge::CallGraphDirection,
    /// Maximum hop count.
    pub depth: usize,
    /// Maximum retained nodes, including the root.
    pub max_nodes: usize,
}

/// Closed graph input with the existing hierarchy selectors.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CallGraphWire {
    call_path_filter: Option<crate::bridge::CallPathFilter>,
    direction: crate::bridge::CallGraphDirection,
    #[serde(default = "graph_default_depth")]
    #[schemars(range(min = 1, max = 8))]
    depth: usize,
    #[serde(default = "graph_default_nodes")]
    #[schemars(range(min = 1, max = 256))]
    max_nodes: usize,
    symbol_target: Option<crate::bridge::SymbolTargetEnvelope>,
    item: Option<HierarchyItemInput>,
    file_path: Option<PathBuf>,
    line: Option<u32>,
    character: Option<u32>,
    symbol_name: Option<String>,
    symbol_kind: Option<KindFilterInput<SymbolKindFilter>>,
    container: Option<String>,
}

const fn graph_default_depth() -> usize {
    2
}
const fn graph_default_nodes() -> usize {
    30
}

impl TryFrom<CallGraphWire> for CallGraphParams {
    type Error = String;
    fn try_from(w: CallGraphWire) -> Result<Self, Self::Error> {
        if !(1..=8).contains(&w.depth) || !(1..=256).contains(&w.max_nodes) {
            return Err("depth must be 1..8 and max_nodes must be 1..256".into());
        }
        let target = CallHierarchyCallsWire {
            symbol_target: w.symbol_target,
            item: w.item,
            file_path: w.file_path,
            line: w.line,
            character: w.character,
            symbol_name: w.symbol_name,
            symbol_kind: w.symbol_kind,
            container: w.container,
        }
        .try_into()?;
        Ok(Self {
            target,
            direction: w.direction,
            call_path_filter: w.call_path_filter,
            depth: w.depth,
            max_nodes: w.max_nodes,
        })
    }
}

/// Parameters for the `get_incoming_calls` and `get_outgoing_calls` tools.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(try_from = "CallHierarchyCallsWire")]
#[schemars(with = "CallHierarchyCallsWire")]
pub enum CallHierarchyCallsParams {
    /// Traverse an unchanged item from a hierarchy result.
    Item {
        /// The reusable hierarchy item.
        item: HierarchyItem,
    },
    /// Resolve and prepare a file target before traversal.
    Target(SymbolTargetParams),
}

impl TryFrom<CallHierarchyCallsWire> for CallHierarchyCallsParams {
    type Error = String;

    fn try_from(wire: CallHierarchyCallsWire) -> Result<Self, Self::Error> {
        if let Some(item) = wire.item {
            if wire.symbol_target.is_some()
                || wire.file_path.is_some()
                || wire.line.is_some()
                || wire.character.is_some()
                || wire.symbol_name.is_some()
                || wire.symbol_kind.is_some()
                || wire.container.is_some()
            {
                return Err("give either `item` or a file target, not both".to_owned());
            }
            return Ok(Self::Item { item: item.into() });
        }
        if let Some(envelope) = wire.symbol_target {
            if wire.file_path.is_some()
                || wire.line.is_some()
                || wire.character.is_some()
                || wire.symbol_name.is_some()
                || wire.symbol_kind.is_some()
                || wire.container.is_some()
            {
                return Err(
                    "symbol_target cannot be combined with legacy addressing fields".into(),
                );
            }
            return SymbolTargetParams::from_envelope(envelope)
                .map(Self::Target)
                .map_err(|error| error.to_string());
        }
        let file_path = wire
            .file_path
            .ok_or("give `item` or an absolute `file_path` with a target")?;
        SymbolTargetParams::from_parts(
            file_path,
            PositionFields {
                line: wire.line,
                character: wire.character,
            },
            wire.symbol_name,
            wire.symbol_kind,
            wire.container,
        )
        .map(Self::Target)
        .map_err(|error| error.to_string())
    }
}

/// Parameters for direct type queries or unchanged item traversal.
pub type TypeHierarchyWalkParams = CallHierarchyCallsParams;

range_wire! {
    /// Wire form of [`FormatRangeParams`].
    #[schemars(description = "Parameters for formatting a range of a document.")]
    FormatRangeWire {
        #[schemars(description = "Include exact normalized raw edits as well as bounded previews (default: false).")]
        #[serde(default)]
        full: bool,
        #[schemars(description = "Tab size for formatting (1 to 32, default: 4).")]
        #[serde(default)]
        tab_size: TabSize,
        #[schemars(description = "Whether to use spaces instead of tabs (default: true).")]
        #[serde(default = "default_insert_spaces")]
        insert_spaces: bool,
    }
}

/// Parameters for the `format_range` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(from = "FormatRangeWire")]
#[schemars(with = "FormatRangeWire")]
pub struct FormatRangeParams {
    /// Include exact normalized raw edits alongside bounded previews (default: false).
    #[serde(default)]
    pub full: bool,
    /// Absolute path to the file.
    pub file_path: PathBuf,
    /// Range in the file to format.
    pub range: RangeParams,
    /// Tab size for formatting (1 to 32, default: 4).
    pub tab_size: TabSize,
    /// Whether to use spaces instead of tabs (default: true).
    pub insert_spaces: bool,
}

impl From<FormatRangeWire> for FormatRangeParams {
    fn from(wire: FormatRangeWire) -> Self {
        let range = wire.range();
        Self {
            full: wire.full,
            file_path: wire.file_path,
            range,
            tab_size: wire.tab_size,
            insert_spaces: wire.insert_spaces,
        }
    }
}

/// Parameters for the `get_cached_diagnostics` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(
    description = "Parameters for getting cached diagnostics from LSP server notifications."
)]
pub struct CachedDiagnosticsParams {
    /// Absolute path to the file.
    #[schemars(description = "Absolute path to the file.")]
    pub file_path: PathBuf,
}

/// Parameters for the `get_server_logs` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(description = "Parameters for getting recent LSP server log messages.")]
pub struct ServerLogsParams {
    /// Maximum number of log entries to return (default: 50).
    #[schemars(description = "Maximum number of log entries to return (default: 50).")]
    #[serde(default = "default_log_limit")]
    pub limit: usize,
    /// Minimum log level to include: error, warning, info, log, debug.
    #[schemars(description = "Minimum log level to include: error, warning, info, log, debug.")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_level: Option<LogLevel>,
}

const fn default_log_limit() -> usize {
    50
}

/// Parameters for the `get_server_messages` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(
    description = "Parameters for getting recent LSP server messages (showMessage notifications)."
)]
pub struct ServerMessagesParams {
    /// Maximum number of messages to return (default: 20).
    #[schemars(description = "Maximum number of messages to return (default: 20).")]
    #[serde(default = "default_message_limit")]
    pub limit: usize,
}

const fn default_message_limit() -> usize {
    20
}

/// Parameters for the `get_tool_support` tool.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(description = "Parameters for reporting tool support.")]
pub struct ToolSupportParams {
    /// Select the language for language-scoped coverage.
    #[schemars(
        description = "Absolute file path. Limits language-scoped coverage to its language."
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_path: Option<PathBuf>,
}

/// Wire form of [`RestartServerParams`]: exactly one of the two fields selects
/// the servers.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(
    description = "Parameters for restarting LSP servers. Give exactly one of `servers` or `all`."
)]
struct RestartServerWire {
    /// Ids of the servers to restart.
    #[schemars(
        description = "Ids of the servers to restart; an unknown id is rejected with the list of configured ids. Non-empty."
    )]
    #[schemars(length(max = MAX_RESTART_SERVER_IDS), inner(length(max = MAX_SERVER_ID_BYTES)))]
    #[serde(default)]
    servers: Option<Vec<String>>,
    /// Restart every configured server.
    #[schemars(description = "Set to true to restart every configured server.")]
    #[serde(default)]
    all: bool,
}

/// Parameters for the `restart_server` tool, parsed into a [`RestartTarget`]
/// at deserialization so a bare call, an empty list, or both selectors are
/// rejected as invalid parameters.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(try_from = "RestartServerWire")]
#[schemars(with = "RestartServerWire")]
pub struct RestartServerParams {
    /// Which servers to restart.
    pub target: RestartTarget,
}

/// Why the selectors of a `restart_server` call do not name a set of servers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RestartTargetError {
    /// Both `servers` and `all` were given.
    #[error("give either `servers` or `all`, not both")]
    BothSelectors,
    /// Neither `servers` nor `all: true` was given.
    #[error("give `servers` (a non-empty list of server ids) or `all: true`")]
    NoSelector,
    /// The `servers` list is empty, too long or holds a bad id.
    #[error(transparent)]
    Servers(#[from] ServerIdsError),
}

impl TryFrom<RestartServerWire> for RestartServerParams {
    type Error = RestartTargetError;

    fn try_from(wire: RestartServerWire) -> Result<Self, Self::Error> {
        let target = match (wire.servers, wire.all) {
            (Some(_), true) => return Err(RestartTargetError::BothSelectors),
            (None, false) => return Err(RestartTargetError::NoSelector),
            (None, true) => RestartTarget::All,
            (Some(ids), false) => RestartTarget::Servers(ServerIds::parse(ids)?),
        };
        Ok(Self { target })
    }
}

range_wire! {
    /// Wire form of [`InlayHintsParams`].
    #[schemars(description = "Parameters for getting inlay hints in a range.")]
    InlayHintsWire {
        /// Include ordered label parts and ephemeral selection references. Defaults to false.
        #[serde(default)]
        include_targets: bool,
    }
}

/// Parameters for the `get_inlay_hints` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(from = "InlayHintsWire")]
#[schemars(with = "InlayHintsWire")]
pub struct InlayHintsParams {
    /// Absolute path to the file.
    pub file_path: PathBuf,
    /// Range in the file to operate on.
    pub range: RangeParams,
    /// Include label parts and selection references.
    pub include_targets: bool,
}

impl From<InlayHintsWire> for InlayHintsParams {
    fn from(wire: InlayHintsWire) -> Self {
        let range = wire.range();
        Self {
            file_path: wire.file_path,
            range,
            include_targets: wire.include_targets,
        }
    }
}

/// Parameters for the `resolve_inlay_hint` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolveInlayHintParams {
    /// Original absolute path from the inlay hints query.
    pub file_path: PathBuf,
    /// Reference returned with the selected hint.
    #[schemars(length(min = 1, max = 256))]
    pub hint_ref: String,
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::path::Path;

    use super::*;
    use crate::bridge::{MAX_NEW_NAME_LENGTH, MAX_TRIGGER_CHARACTER_BYTES};

    /// Outline pagination uses integer defaults and rejects invalid JSON number shapes.
    #[test]
    fn outline_params_defaults_and_numeric_validation() {
        let params: DocumentOutlineParams =
            serde_json::from_value(serde_json::json!({"file_path": "/workspace/main.rs"})).unwrap();
        assert_eq!(params.offset, 0);
        assert_eq!(params.limit, 100);
        assert!(params.query.is_none());
        assert!(params.kind_filter.is_none());
        for field in ["offset", "limit"] {
            for value in [
                serde_json::json!(-1),
                serde_json::json!(1.5),
                serde_json::json!("1"),
            ] {
                let mut input = serde_json::json!({"file_path": "/workspace/main.rs"});
                input[field] = value;
                assert!(serde_json::from_value::<DocumentOutlineParams>(input).is_err());
            }
        }
    }

    #[test]
    fn restart_params_accept_servers_or_all() {
        let one: RestartServerParams =
            serde_json::from_value(serde_json::json!({"servers": ["rust", "rust", "py"]})).unwrap();
        let RestartTarget::Servers(ids) = one.target else {
            panic!("expected a server list");
        };
        assert_eq!(ids.as_slice().len(), 2);

        let all: RestartServerParams =
            serde_json::from_value(serde_json::json!({"all": true})).unwrap();
        assert_eq!(all.target, RestartTarget::All);
    }

    #[test]
    fn restart_params_reject_ambiguous_or_empty_selectors() {
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"all": false}),
            serde_json::json!({"servers": []}),
            serde_json::json!({"servers": [" "]}),
            serde_json::json!({"servers": ["rust"], "all": true}),
            serde_json::json!({"servers": (0..=MAX_RESTART_SERVER_IDS).map(|i| format!("s{i}")).collect::<Vec<_>>()}),
            serde_json::json!({"servers": ["x".repeat(MAX_SERVER_ID_BYTES + 1)]}),
        ] {
            assert!(
                serde_json::from_value::<RestartServerParams>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn restart_params_schema_exposes_wire_fields() {
        let schema = schemars::schema_for!(RestartServerParams);
        let properties = schema
            .as_object()
            .unwrap()
            .get("properties")
            .unwrap()
            .as_object()
            .unwrap();
        assert!(properties.contains_key("servers"));
        assert!(properties.contains_key("all"));
        assert!(!properties.contains_key("target"));
        let servers = &properties["servers"];
        assert_eq!(servers["maxItems"], MAX_RESTART_SERVER_IDS);
        assert_eq!(servers["items"]["maxLength"], MAX_SERVER_ID_BYTES);
    }

    /// A flat JSON object (what an MCP client actually sends) must deserialize
    /// into the nested Rust shape.
    #[test]
    fn flat_json_deserializes_into_flattened_params() {
        let json = serde_json::json!({"file_path": "/a.rs", "line": 1, "character": 2});
        let references: ReferencesParams = serde_json::from_value(json).unwrap();
        assert_eq!(references.target.file_path.as_path(), Path::new("/a.rs"));
        assert_matches!(
            references.target.target,
            SymbolTargetInput::Position {
                line: 1,
                character: 2
            }
        );
        assert!(!references.include_declaration);
        assert_eq!(references.options.limit, 10);
        assert!(!references.options.include_source);

        let json = serde_json::json!({
            "file_path": "/a.rs",
            "symbol_name": "parse",
            "symbol_kind": "function",
            "container": "Config",
            "include_declaration": true,
        });
        let references: ReferencesParams = serde_json::from_value(json).unwrap();
        assert!(references.include_declaration);
        let SymbolTarget::Name(query) = references.target.target.into_target().unwrap() else {
            panic!("expected a name target");
        };
        assert_eq!(query.name.as_str(), "parse");
        assert_eq!(query.kind, Some(lsp_types::SymbolKind::Function));
        assert_eq!(query.container.unwrap().as_str(), "Config");
    }

    #[test]
    fn reference_mode_is_opt_in_and_rejects_null_or_unknown_values() {
        let parse = |mode| {
            serde_json::from_value::<ReferencesParams>(serde_json::json!({
                "file_path": "/a.rs", "line": 1, "character": 1, "mode": mode
            }))
        };
        assert_matches!(
            parse("files").unwrap().options.mode,
            crate::bridge::ReferenceMode::Files
        );
        assert_matches!(
            parse("locations").unwrap().options.mode,
            crate::bridge::ReferenceMode::Locations
        );
        assert!(parse("unknown").is_err());
        let null = serde_json::json!({"file_path":"/a.rs","line":1,"character":1,"mode":null});
        assert!(serde_json::from_value::<ReferencesParams>(null).is_err());
    }

    #[test]
    fn symbol_target_accepts_exactly_one_addressing_form() {
        let parse = |json: serde_json::Value| serde_json::from_value::<SymbolTargetParams>(json);
        assert!(
            parse(serde_json::json!({"file_path": "/a.rs", "line": 1, "character": 1})).is_ok()
        );
        assert!(parse(serde_json::json!({"file_path": "/a.rs", "symbol_name": "f"})).is_ok());
        for bad in [
            serde_json::json!({"file_path": "/a.rs"}),
            serde_json::json!({"file_path": "/a.rs", "line": 1}),
            serde_json::json!({"file_path": "/a.rs", "character": 1}),
            serde_json::json!({"file_path": "/a.rs", "line": 1, "character": 1, "symbol_name": "f"}),
            serde_json::json!({"file_path": "/a.rs", "line": 1, "symbol_name": "f"}),
            serde_json::json!({"file_path": "/a.rs", "line": 1, "character": 1, "container": "T"}),
            serde_json::json!({"file_path": "/a.rs", "symbol_name": " "}),
            serde_json::json!({"file_path": "/a.rs", "symbol_name": "f", "container": ""}),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn restart_selector_errors_are_typed() {
        let parse = |json: serde_json::Value| {
            serde_json::from_value::<RestartServerParams>(json)
                .unwrap_err()
                .to_string()
        };
        assert!(parse(serde_json::json!({"servers": ["a"], "all": true})).contains("not both"));
        assert!(parse(serde_json::json!({})).contains("or `all: true`"));
        assert!(parse(serde_json::json!({"servers": []})).contains("must not be empty"));
    }

    #[test]
    fn symbol_target_errors_name_the_violated_rule() {
        let error = |json: serde_json::Value| {
            serde_json::from_value::<SymbolTargetParams>(json)
                .unwrap_err()
                .to_string()
        };
        assert!(error(serde_json::json!({"file_path": "/a.rs"})).contains("give `line`"));
        assert!(
            error(serde_json::json!({"file_path": "/a.rs", "line": 1}))
                .contains("must be given together")
        );
        assert!(
            error(serde_json::json!({"file_path": "/a.rs", "symbol_name": " "}))
                .contains("`symbol_name` cannot be empty")
        );
    }

    #[test]
    fn rename_rejects_a_blank_or_oversized_new_name_while_parsing() {
        let parse = |new_name: &str| {
            serde_json::from_value::<RenameParams>(serde_json::json!({
                "file_path": "/a.rs", "line": 1, "character": 1, "new_name": new_name,
            }))
        };
        assert!(parse("renamed").is_ok());
        assert!(parse(&"a".repeat(MAX_NEW_NAME_LENGTH)).is_ok());
        assert!(parse("").is_err());
        assert!(parse("  ").is_err());
        assert!(parse(&"a".repeat(MAX_NEW_NAME_LENGTH + 1)).is_err());
    }

    #[test]
    fn completions_reject_an_empty_or_oversized_trigger_while_parsing() {
        let parse = |trigger: &str| {
            serde_json::from_value::<CompletionsParams>(serde_json::json!({
                "file_path": "/a.rs", "line": 1, "character": 1, "trigger": trigger,
            }))
        };
        assert!(parse(".").is_ok());
        assert!(parse("->").is_ok());
        assert!(parse(&"a".repeat(MAX_TRIGGER_CHARACTER_BYTES)).is_ok());
        assert!(parse(&"a".repeat(MAX_TRIGGER_CHARACTER_BYTES + 1)).is_err());
        assert!(parse(" ").is_ok());
        let empty = parse("").unwrap_err().to_string();
        assert!(empty.contains("`trigger` cannot be empty"), "{empty}");
    }

    #[test]
    fn symbol_kind_accepts_names_and_numeric_values() {
        let kind = |value: &str| {
            let json =
                serde_json::json!({"file_path": "/a.rs", "symbol_name": "f", "symbol_kind": value});
            let params: SymbolTargetParams = serde_json::from_value(json).unwrap();
            let SymbolTarget::Name(query) = params.target.into_target().unwrap() else {
                panic!("expected a name target");
            };
            query.kind
        };
        assert_eq!(kind("Method"), Some(lsp_types::SymbolKind::Method));
        assert_eq!(kind("6"), Some(lsp_types::SymbolKind::Method));
        assert_eq!(kind("METHOD"), Some(lsp_types::SymbolKind::Method));
    }

    #[test]
    fn format_range_params_are_flat_and_default_options() {
        let json = serde_json::json!({
            "file_path": "/a.rs",
            "start_line": 1,
            "start_character": 1,
            "end_line": 2,
            "end_character": 3,
        });
        let params: FormatRangeParams = serde_json::from_value(json).unwrap();
        assert_eq!(params.range.end_line, 2);
        assert_eq!(params.tab_size, TabSize::default());
        assert!(params.insert_spaces);
    }

    #[test]
    fn format_params_reject_tab_sizes_outside_the_bounds() {
        let params = |tab_size: u32| {
            serde_json::from_value::<FormatDocumentParams>(
                serde_json::json!({ "file_path": "/a.rs", "tab_size": tab_size }),
            )
        };
        assert_eq!(
            params(crate::bridge::MAX_TAB_SIZE).unwrap().tab_size.get(),
            crate::bridge::MAX_TAB_SIZE
        );
        assert_eq!(params(1).unwrap().tab_size.get(), 1);
        for rejected in [0, crate::bridge::MAX_TAB_SIZE + 1, u32::MAX] {
            let error = params(rejected).unwrap_err().to_string();
            assert!(
                error.contains("tab_size must be between 1 and 32"),
                "{error}"
            );
        }
    }

    #[test]
    fn format_range_params_reject_tab_sizes_outside_the_bounds() {
        let params = |tab_size: u32| {
            serde_json::from_value::<FormatRangeParams>(serde_json::json!({
                "file_path": "/a.rs",
                "start_line": 1,
                "start_character": 1,
                "end_line": 2,
                "end_character": 3,
                "tab_size": tab_size,
            }))
        };
        assert_eq!(params(32).unwrap().tab_size.get(), 32);
        for rejected in [0, 33] {
            let error = params(rejected).unwrap_err().to_string();
            assert!(
                error.contains("tab_size must be between 1 and 32"),
                "{error}"
            );
        }
    }

    #[test]
    fn folding_range_params_default_to_all_kinds_and_reject_unknown_ones() {
        let params = |kind: Option<&str>| {
            let mut json = serde_json::json!({ "file_path": "/a.rs" });
            if let Some(kind) = kind {
                json["kind"] = kind.into();
            }
            serde_json::from_value::<FoldingRangesParams>(json)
        };
        let known = |kind: Option<&str>| {
            params(kind)
                .unwrap()
                .kind
                .into_known(KindFilterField::Kind)
                .unwrap()
        };
        assert_eq!(known(None), FoldingKindFilter::All);
        assert_eq!(known(Some("imports")), FoldingKindFilter::Imports);
        assert_eq!(known(Some("Imports")), FoldingKindFilter::Imports);
        let rejected = params(Some("unspecified"))
            .unwrap()
            .kind
            .into_known(KindFilterField::Kind)
            .unwrap_err();
        assert!(
            rejected.to_string().contains("Invalid kind: 'unspecified'"),
            "{rejected}"
        );
    }

    #[test]
    fn a_rejected_symbol_kind_is_invalid_params_not_a_deserialization_error() {
        let json = serde_json::json!({
            "file_path": "/a.rs",
            "symbol_name": "f",
            "symbol_kind": "nope",
        });
        let params: SymbolTargetParams = serde_json::from_value(json).unwrap();
        let error = params.target.into_target().unwrap_err();
        assert_matches!(&error, Error::InvalidKindFilter(invalid)
            if invalid.field == KindFilterField::SymbolKind
                && matches!(&invalid.rejection, crate::bridge::Rejection::Unknown(rejected) if rejected.as_str() == "nope"));
    }

    #[test]
    fn the_workspace_query_schema_states_the_byte_bound() {
        let schema = serde_json::to_value(schemars::schema_for!(WorkspaceSymbolParams)).unwrap();
        let description = schema["properties"]["query"]["description"]
            .as_str()
            .unwrap();
        assert!(
            description.contains(&format!(
                "{} bytes",
                crate::bridge::MAX_WORKSPACE_QUERY_BYTES
            )),
            "{description}"
        );
    }

    #[test]
    fn type_hierarchy_walk_params_require_a_typed_item() {
        let untyped = serde_json::json!({"item": {"invalid": "structure"}});
        assert!(serde_json::from_value::<TypeHierarchyWalkParams>(untyped).is_err());

        let schema = schemars::schema_for!(TypeHierarchyWalkParams);
        let item = &schema.as_object().unwrap()["properties"]["item"];
        assert!(
            item["anyOf"]
                .as_array()
                .unwrap()
                .iter()
                .any(|schema| schema.get("$ref").is_some())
        );
    }

    /// The generated JSON schema must expose `PositionParams`/`RangeParams`
    /// fields as top-level properties, not nested under `position`/`range` --
    /// otherwise MCP clients would see a schema that no longer matches the
    /// flat wire format.
    #[test]
    fn generated_schema_exposes_flattened_fields_at_top_level() {
        let schema = schemars::schema_for!(ReferencesParams);
        let properties = schema
            .as_object()
            .unwrap()
            .get("properties")
            .unwrap()
            .as_object()
            .unwrap();
        assert!(properties.contains_key("file_path"));
        assert!(properties.contains_key("line"));
        assert!(properties.contains_key("character"));
        assert!(properties.contains_key("symbol_name"));
        assert!(properties.contains_key("symbol_kind"));
        assert!(properties.contains_key("container"));
        assert!(properties.contains_key("include_declaration"));
        assert_eq!(properties["limit"]["default"], 10);
        assert_eq!(properties["include_source"]["default"], false);
        assert!(!properties.contains_key("target"));

        let schema = schemars::schema_for!(InlayHintsParams);
        let properties = schema
            .as_object()
            .unwrap()
            .get("properties")
            .unwrap()
            .as_object()
            .unwrap();
        assert!(properties.contains_key("file_path"));
        assert!(properties.contains_key("start_line"));
        assert!(properties.contains_key("start_character"));
        assert!(properties.contains_key("end_line"));
        assert!(properties.contains_key("end_character"));
        assert!(!properties.contains_key("range"));
    }

    /// mcp/016 FR-010: `null` is absent for an `Option` parameter and a type
    /// error for a defaulted non-`Option` one, whose schema is non-nullable.
    #[test]
    fn null_is_absent_for_option_fields_and_rejected_for_defaulted_ones() {
        use serde::de::DeserializeOwned;
        use serde_json::{Value, json};

        fn accepts<P: DeserializeOwned>(base: &Value, field: &str) -> bool {
            let mut args = base.clone();
            args[field] = Value::Null;
            serde_json::from_value::<P>(args).is_ok()
        }

        let range = json!({
            "file_path": "/a.rs", "start_line": 1, "start_character": 1,
            "end_line": 2, "end_character": 3,
        });
        let named = json!({"file_path": "/a.rs", "symbol_name": "f"});
        let file = json!({"file_path": "/a.rs"});
        let position = json!({"file_path": "/a.rs", "line": 1, "character": 1});

        for field in ["line", "character", "symbol_kind", "container"] {
            assert!(accepts::<ReferencesParams>(&named, field), "{field}");
        }
        assert!(accepts::<ReferencesParams>(&position, "symbol_name"));
        assert!(accepts::<CompletionsParams>(&position, "trigger"));
        assert!(accepts::<CodeActionsParams>(&range, "kind_filter"));
        assert!(accepts::<WorkspaceSymbolParams>(
            &json!({"query": "q"}),
            "kind_filter"
        ));
        assert!(accepts::<ServerLogsParams>(&json!({}), "min_level"));
        assert!(accepts::<ToolSupportParams>(&json!({}), "file_path"));
        assert!(accepts::<RestartServerParams>(
            &json!({"all": true}),
            "servers"
        ));

        assert!(!accepts::<ReferencesParams>(&named, "include_declaration"));
        assert!(!accepts::<ReferencesParams>(&named, "context"));
        assert!(!accepts::<NavigationParams>(&named, "context"));
        assert!(!accepts::<DeclarationParams>(&position, "context"));
        assert!(!accepts::<DiagnosticsParams>(&file, "context"));
        assert!(!accepts::<FormatDocumentParams>(&file, "tab_size"));
        assert!(!accepts::<FormatDocumentParams>(&file, "insert_spaces"));
        assert!(!accepts::<FormatRangeParams>(&range, "tab_size"));
        assert!(!accepts::<FormatRangeParams>(&range, "insert_spaces"));
        assert!(!accepts::<FoldingRangesParams>(&file, "kind"));
        assert!(!accepts::<WorkspaceSymbolParams>(
            &json!({"query": "q"}),
            "limit"
        ));
        assert!(!accepts::<ServerLogsParams>(&json!({}), "limit"));
        assert!(!accepts::<ServerMessagesParams>(&json!({}), "limit"));
        assert!(!accepts::<RestartServerParams>(
            &json!({"servers": ["a"]}),
            "all"
        ));
    }

    /// `HierarchyItemInput` mirrors `HierarchyItem` by hand: a full output
    /// item must come back unchanged when a client passes it to a walking tool.
    #[test]
    fn hierarchy_item_input_round_trips_a_full_output_item() {
        let at = |line, character| Position2D::at(line, character);
        let item = HierarchyItem {
            name: "Base".into(),
            kind: 5,
            detail: Some("trait".into()),
            uri: "file:///a.rs".into(),
            range: Range {
                start: at(1, 2),
                end: at(3, 4),
            },
            selection_range: Range {
                start: at(1, 6),
                end: at(1, 10),
            },
            data: Some(serde_json::json!({"opaque": [1, "x"]})),
            out_of_workspace: true,
        };
        let wire = serde_json::to_value(&item).unwrap();
        let input: HierarchyItemInput = serde_json::from_value(wire.clone()).unwrap();
        let back = serde_json::to_value(HierarchyItem::from(input)).unwrap();
        assert_eq!(back, wire);
    }
}

reusable_target_wire! {
    /// Wire form of a symbol context request.
    SymbolContextWire {
        /// Filter `outgoing_calls` only.
        call_path_filter: Option<crate::bridge::CallPathFilter>,
        #[serde(default)]
        resolve: ContextResolve,
        #[serde(default = "default_context_sections")]
        #[schemars(extend("minItems" = 1, "uniqueItems" = true, "items" = {"type":"string", "enum":["source","hover","outgoing_calls","diagnostics","inlay_hints","highlights"]}))]
        sections: Vec<String>,
    }
}

fn default_context_sections() -> Vec<String> {
    vec!["source".into(), "hover".into()]
}

/// Context selection policy.
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ContextResolve {
    /// Collect context at the supplied point.
    #[default]
    Direct,
    /// Follow one reliable definition in the same workspace.
    Definition,
}

/// One target and independently requested context sections.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(try_from = "SymbolContextWire")]
#[schemars(with = "SymbolContextWire")]
pub struct SymbolContextParams {
    /// Filter `outgoing_calls` only.
    pub call_path_filter: Option<crate::bridge::CallPathFilter>,
    /// Context selection policy.
    pub resolve: ContextResolve,
    /// Validated addressing form.
    pub target: SymbolTargetParams,
    /// Unique requested sections.
    pub sections: Vec<String>,
}

impl TryFrom<SymbolContextWire> for SymbolContextParams {
    type Error = String;
    fn try_from(mut wire: SymbolContextWire) -> Result<Self, Self::Error> {
        let allowed = [
            "source",
            "hover",
            "outgoing_calls",
            "diagnostics",
            "inlay_hints",
            "highlights",
        ];
        if wire.sections.is_empty()
            || wire.sections.iter().enumerate().any(|(i, section)| {
                !allowed.contains(&section.as_str())
                    || wire
                        .sections
                        .iter()
                        .take(i)
                        .any(|previous| previous == section)
            })
        {
            return Err("sections must be nonempty, unique, and supported".into());
        }
        let target = wire.take_target().map_err(|error| error.to_string())?;
        Ok(Self {
            target,
            sections: wire.sections,
            call_path_filter: wire.call_path_filter,
            resolve: wire.resolve,
        })
    }
}
