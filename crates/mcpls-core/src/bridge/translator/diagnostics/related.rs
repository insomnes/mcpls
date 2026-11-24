//! Bounded navigation details from the retained provider diagnostics.

use std::collections::HashMap;

use lsp_types::{Diagnostic, Position as LspPosition};
use schemars::JsonSchema;
use serde::Serialize;

use super::Translator;
use crate::bridge::encoding::ServerColumn;
use crate::bridge::{MAX_POSITION_VALUE, Position, PositionEncoding, Utf16Column, WorkspacePath};
use crate::config::ServerId;
use crate::util::{json_len, lock_std};

const MAX_ENTRIES_PER_DOCUMENT: usize = 128;
const MAX_ENTRIES_PER_DIAGNOSTIC: usize = 32;
const MAX_SOURCE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_RELATED_BYTES_PER_DOCUMENT: usize = 131_072;
const MAX_RELATED_BYTES_PER_DIAGNOSTIC: usize = 8_192;
const RELATED_FIELD_BYTES: usize = r#","related":"#.len();

#[derive(JsonSchema, Serialize)]
#[schemars(inline)]
pub struct RelatedDiagnostics {
    items: Vec<RelatedDiagnostic>,
    omitted: usize,
}

#[derive(JsonSchema, Serialize)]
#[schemars(inline)]
struct RelatedDiagnostic {
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "RelatedLocation")]
    location: Option<RelatedLocation>,
}

#[derive(JsonSchema, Serialize)]
#[schemars(inline)]
struct RelatedLocation {
    file_path: String,
    #[schemars(range(min = 1, max = MAX_POSITION_VALUE))]
    line: u32,
    #[schemars(range(min = 1, max = MAX_POSITION_VALUE))]
    character: u32,
}

impl RelatedDiagnostics {
    /// Fits the field in the remaining JSON budget, retaining entries in order.
    pub(crate) fn fit(self, budget: usize) -> Option<(Self, usize)> {
        let mut fitted = Self {
            omitted: self.omitted.saturating_add(self.items.len()),
            items: Vec::new(),
        };
        // The initial omission count is the largest possible, so accounting
        // for its digits here never underestimates the final field size.
        let mut bytes = json_len(&fitted)?.saturating_add(RELATED_FIELD_BYTES);
        if bytes > budget {
            return None;
        }
        for item in self.items {
            let added = json_len(&item)?.saturating_add(usize::from(!fitted.items.is_empty()));
            if bytes.saturating_add(added) <= budget {
                bytes = bytes.saturating_add(added);
                fitted.items.push(item);
                fitted.omitted = fitted.omitted.saturating_sub(1);
            }
        }
        Some((fitted, bytes))
    }
}

impl Translator {
    pub(super) async fn related_diagnostics(
        &self,
        diagnostics: &[Diagnostic],
        owners: &[ServerId],
    ) -> Vec<Option<RelatedDiagnostics>> {
        let encodings = {
            let servers = lock_std(&self.servers);
            let mut encodings = HashMap::new();
            for owner in owners {
                encodings.entry(owner).or_insert_with(|| {
                    let server = servers.server(owner)?;
                    PositionEncoding::from_lsp(server.position_encoding().as_str())
                });
            }
            encodings
        };
        let mut output = Vec::new();
        let mut entries_left = MAX_ENTRIES_PER_DOCUMENT;
        let mut source_bytes = MAX_SOURCE_BYTES;
        let mut output_bytes = MAX_RELATED_BYTES_PER_DOCUMENT;
        for (index, diagnostic) in diagnostics.iter().enumerate() {
            let Some(entries) = &diagnostic.related_information else {
                output.push(None);
                continue;
            };
            let encoding = owners
                .get(index)
                .and_then(|owner| encodings.get(owner).copied().flatten());
            let budget = output_bytes.min(MAX_RELATED_BYTES_PER_DIAGNOSTIC);
            let inspected = entries
                .len()
                .min(entries_left)
                .min(MAX_ENTRIES_PER_DIAGNOSTIC);
            entries_left = entries_left.saturating_sub(inspected);
            let mut related = RelatedDiagnostics {
                items: Vec::new(),
                omitted: entries.len(),
            };
            for entry in entries.iter().take(inspected) {
                if entry.message.len() > budget {
                    continue;
                }
                let Some(path) = self.workspace_diagnostic_path(&entry.location.uri).await else {
                    continue;
                };
                let Some(file_path) = path.as_path().to_str() else {
                    continue;
                };
                let location = if let Some(encoding) = encoding {
                    self.related_position(
                        &path,
                        encoding,
                        entry.location.range.start,
                        &mut source_bytes,
                    )
                    .await
                    .map(|position| RelatedLocation {
                        file_path: file_path.to_owned(),
                        line: position.line().get(),
                        character: position.character().get(),
                    })
                } else {
                    None
                };
                related.items.push(RelatedDiagnostic {
                    message: entry.message.clone(),
                    location,
                });
                related.omitted = related.omitted.saturating_sub(1);
            }
            let Some((fitted, bytes)) = related.fit(budget) else {
                // Later fields still have to fit in the same document budget.
                output.push(None);
                continue;
            };
            output_bytes = output_bytes.saturating_sub(bytes);
            output.push(Some(fitted));
        }
        output
    }

    async fn related_position(
        &self,
        path: &WorkspacePath,
        encoding: PositionEncoding,
        start: LspPosition,
        source_bytes: &mut u64,
    ) -> Option<Position> {
        let line = start.line.checked_add(1)?;
        if *source_bytes == 0 || line > MAX_POSITION_VALUE {
            return None;
        }
        let read = self
            .document_tracker
            .read_line_contained(&self.workspace_roots, path, start.line, *source_bytes)
            .await;
        *source_bytes = source_bytes.saturating_sub(read.bytes_read);
        let text = read.text?;
        let column = ServerColumn::new(start.character, encoding);
        let byte = column.byte_offset_in(&text).ok()?;
        // The generic conversion can round up a split UTF-16 surrogate.
        if ServerColumn::at_byte(&text, byte, encoding).ok()? != column {
            return None;
        }
        let utf16 = Utf16Column::at_byte(&text, byte).ok()?.get();
        Position::from_client(line, utf16.checked_add(1)?).ok()
    }
}
