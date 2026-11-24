//! List inlay hints and follow the original provider's label locations.

use std::collections::HashMap;
use std::path::PathBuf;

use lsp_types::{InlayHintProvider, Request};
use serde::Deserialize;
use serde_json::Value;

use super::Translator;
use super::assist::SelectionOrigin;
use super::dto::{
    InlayHintEntry, InlayHintLabelPart, InlayHintLocation, InlayHintsResult, PositionDegradation,
    PositionRange, lsp_kind_to_u32,
};
use super::encoding_ctx::EncodingCtx;
use super::navigation::ItemBudget;
use super::routing::DisclosedCapability;
use crate::bridge::{ClientPath, Indexed, PositionEncoding, WorkspacePath};
use crate::dispatcher::CallTargetWorkspace;
use crate::error::Result;
use crate::util::json_len;

pub const MAX_RETAINED_INLAY_HINTS: usize = 128;
const MAX_ITEM_BYTES: usize = 32 * 1024;
const MAX_PARTS_PER_HINT: usize = 256;
const MAX_PARTS_PER_RESPONSE: usize = 2048;
const MAX_LABEL_BYTES_PER_RESPONSE: usize = 512 * 1024;
const MAX_SOURCE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_WORKSPACE_CHECKS_PER_RESPONSE: usize = 32;

// The wire representation retains provider extensions and explicit nulls for
// resolve. Projection decodes locations separately so a malformed location
// cannot erase its label part or fail the entire list.
struct RawInlayHintRequest;

impl Request for RawInlayHintRequest {
    const METHOD: lsp_types::LspRequestMethod<'static> = lsp_types::InlayHintRequest::METHOD;
    const MESSAGE_DIRECTION: lsp_types::MessageDirection =
        lsp_types::InlayHintRequest::MESSAGE_DIRECTION;
    type Params = lsp_types::InlayHintParams;
    type Result = Option<Vec<Value>>;
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HintDisplay {
    position: lsp_types::Position,
    label: HintLabel,
    kind: Option<lsp_types::InlayHintKind>,
    padding_left: Option<bool>,
    padding_right: Option<bool>,
    tooltip: Option<lsp_types::Tooltip>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum HintLabel {
    String(String),
    Parts(Vec<WireLabelPart>),
}

#[derive(Deserialize)]
struct WireLabelPart {
    value: String,
    location: Option<Value>,
}

impl HintDisplay {
    async fn project(&self, ctx: &EncodingCtx, uri: &lsp_types::Uri) -> InlayHintEntry {
        let label = match &self.label {
            HintLabel::String(value) => value.clone(),
            HintLabel::Parts(parts) => parts.iter().map(|part| part.value.as_str()).collect(),
        };
        InlayHintEntry {
            position: ctx.to_mcp(uri, self.position).await,
            label,
            kind: self.kind.map(lsp_kind_to_u32),
            padding_left: self.padding_left,
            padding_right: self.padding_right,
            tooltip: self.tooltip.as_ref().map(|tooltip| match tooltip {
                lsp_types::Tooltip::String(value) => value.clone(),
                lsp_types::Tooltip::MarkupContent(markup) => markup.value.clone(),
            }),
            label_parts: None,
            hint_ref: None,
        }
    }
}

struct LabelBudget<'a> {
    parts: usize,
    label_bytes: usize,
    source_bytes: u64,
    workspace: Option<&'a CallTargetWorkspace>,
    workspace_checks: HashMap<PathBuf, bool>,
}

impl<'a> LabelBudget<'a> {
    fn new(workspace: Option<&'a CallTargetWorkspace>) -> Self {
        Self {
            parts: MAX_PARTS_PER_RESPONSE,
            label_bytes: MAX_LABEL_BYTES_PER_RESPONSE,
            source_bytes: MAX_SOURCE_BYTES,
            workspace,
            workspace_checks: HashMap::new(),
        }
    }

    async fn admits(&mut self, path: &WorkspacePath) -> bool {
        let Some(workspace) = self.workspace else {
            return true;
        };
        let path = path.as_path();
        if let Some(&admitted) = self.workspace_checks.get(path) {
            return admitted;
        }
        if self.workspace_checks.len() >= MAX_WORKSPACE_CHECKS_PER_RESPONSE {
            return false;
        }
        let admitted = workspace.admits(path).await;
        self.workspace_checks.insert(path.to_path_buf(), admitted);
        admitted
    }
}

pub struct InlayHintSelections {
    pub(crate) origin: SelectionOrigin,
    pub(crate) items: Vec<(usize, Box<[u8]>)>,
}

pub enum InlayHintResolution {
    Stale,
    Unsupported,
    Resolved(InlayHintEntry),
}

impl Translator {
    /// Handle an inlay hints request without retaining selections.
    ///
    /// # Errors
    ///
    /// Returns an error if the document cannot be opened, the provider lacks
    /// inlay hint support, or its list request fails.
    pub async fn handle_inlay_hints(
        &self,
        file_path: ClientPath,
        range: PositionRange,
    ) -> Result<Indexed<InlayHintsResult>> {
        let (result, _) = self.list_inlay_hints(file_path, range, false, None).await?;
        Ok(result)
    }

    pub(crate) async fn list_inlay_hints(
        &self,
        file_path: ClientPath,
        range: PositionRange,
        include_targets: bool,
        workspace: Option<&CallTargetWorkspace>,
    ) -> Result<(Indexed<InlayHintsResult>, Option<InlayHintSelections>)> {
        let doc = self
            .prepare_disclosed_document(
                &file_path,
                DisclosedCapability::InlayHints,
                &[range.start(), range.end()],
            )
            .await?;
        let origin = include_targets.then(|| doc.selection_origin()).flatten();
        let (ctx, params) = self
            .ranged_params(doc.server_id(), doc.uri(), range, ())
            .await;
        let indexed = doc.request::<RawInlayHintRequest>(params).await?;

        let mut budget = ItemBudget::new();
        let mut labels = LabelBudget::new(workspace);
        let mut selections = Vec::new();
        let items = budget.admit(indexed.result.unwrap_or_default());
        let mut hints = Vec::with_capacity(items.len());
        let enrich =
            include_targets && ctx.positions_degraded() != Some(PositionDegradation::Request);
        for (index, raw) in items.into_iter().enumerate() {
            let wire = HintDisplay::deserialize(&raw)?;
            let mut hint = wire.project(&ctx, doc.uri()).await;
            if enrich {
                hint.label_parts = self
                    .project_inlay_label(wire.label, ctx.encoding, &mut labels)
                    .await;
                if origin.is_some()
                    && selections.len() < MAX_RETAINED_INLAY_HINTS
                    && json_len(&raw).is_some_and(|bytes| bytes <= MAX_ITEM_BYTES)
                {
                    selections.push((index, serde_json::to_vec(&raw)?.into_boxed_slice()));
                }
            }
            hints.push(hint);
        }
        let selections = origin
            .filter(|origin| self.selection_document_is_current(origin))
            .map(|origin| InlayHintSelections {
                origin,
                items: selections,
            });
        Ok((
            Indexed::new(
                InlayHintsResult {
                    hints,
                    truncated: budget.truncated(),
                    positions_degraded: ctx.positions_degraded(),
                },
                indexed.indexing,
            ),
            selections,
        ))
    }

    pub(crate) async fn handle_resolve_inlay_hint(
        &self,
        path: &WorkspacePath,
        origin: &SelectionOrigin,
        item: &[u8],
        workspace: Option<&CallTargetWorkspace>,
    ) -> Result<InlayHintResolution> {
        let Some((client, supported)) = self.selection_connection(origin, supports_resolve) else {
            return Ok(InlayHintResolution::Stale);
        };
        let Some(_document) = self.pin_selected_document(path, origin, &client).await? else {
            return Ok(InlayHintResolution::Stale);
        };
        if self
            .selection_connection(origin, supports_resolve)
            .is_none()
        {
            return Ok(InlayHintResolution::Stale);
        }
        if !supported {
            return Ok(InlayHintResolution::Unsupported);
        }

        let raw: Value = serde_json::from_slice(item)?;
        let selected = HintDisplay::deserialize(&raw)?;
        let uri = crate::bridge::path_to_uri(path.as_path())?;
        let ctx = self.encoding_ctx(&origin.server);
        let mut hint = selected.project(&ctx, &uri).await;
        let resolved: HintDisplay = client
            .request(
                lsp_types::InlayHintResolveRequest::METHOD.as_str(),
                raw,
                client.request_timeout(),
            )
            .await?;
        hint.label_parts = self
            .project_inlay_label(
                resolved.label,
                ctx.encoding,
                &mut LabelBudget::new(workspace),
            )
            .await;
        if self
            .selection_connection(origin, supports_resolve)
            .is_none()
        {
            return Ok(InlayHintResolution::Stale);
        }
        Ok(InlayHintResolution::Resolved(hint))
    }

    async fn project_inlay_label(
        &self,
        label: HintLabel,
        encoding: PositionEncoding,
        budget: &mut LabelBudget<'_>,
    ) -> Option<Vec<InlayHintLabelPart>> {
        let parts = match label {
            HintLabel::String(value) => vec![WireLabelPart {
                value,
                location: None,
            }],
            HintLabel::Parts(parts) => parts,
        };
        if parts.len() > budget.parts.min(MAX_PARTS_PER_HINT) {
            return None;
        }
        let bytes = parts
            .iter()
            .fold(0usize, |bytes, part| bytes.saturating_add(part.value.len()));
        if bytes > budget.label_bytes.min(MAX_ITEM_BYTES) {
            return None;
        }
        budget.parts = budget.parts.saturating_sub(parts.len());
        budget.label_bytes = budget.label_bytes.saturating_sub(bytes);
        let mut projected = Vec::with_capacity(parts.len());
        for part in parts {
            let location = match part.location {
                Some(raw) if budget.source_bytes != 0 => {
                    self.inlay_location(&raw, encoding, budget).await
                }
                _ => None,
            };
            projected.push(InlayHintLabelPart {
                value: part.value,
                location,
            });
        }
        Some(projected)
    }

    async fn inlay_location(
        &self,
        raw: &Value,
        encoding: PositionEncoding,
        budget: &mut LabelBudget<'_>,
    ) -> Option<InlayHintLocation> {
        let uri = lsp_types::Uri::deserialize(raw.get("uri")?).ok()?;
        let start = lsp_types::Position::deserialize(raw.pointer("/range/start")?).ok()?;
        let path = self.workspace_location_path(&uri).await?;
        if !budget.admits(&path).await {
            return None;
        }
        let start = self
            .exact_source_position(&path, encoding, start, &mut budget.source_bytes)
            .await?;
        Some(InlayHintLocation {
            file_path: path.as_path().to_str()?.to_owned(),
            line: start.line().get(),
            character: start.character().get(),
        })
    }
}

fn supports_resolve(caps: &lsp_types::ServerCapabilities) -> bool {
    match &caps.inlay_hint_provider {
        Some(InlayHintProvider::InlayHintOptions(options)) => {
            options.resolve_provider == Some(true)
        }
        Some(InlayHintProvider::InlayHintRegistrationOptions(registration)) => {
            registration.inlay_hint_options.resolve_provider == Some(true)
        }
        _ => false,
    }
}
