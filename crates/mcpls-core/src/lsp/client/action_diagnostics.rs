//! Recent push diagnostics for code actions on one LSP connection.
//!
//! The public diagnostics route can select a different connection. Keep its
//! cache and subscriptions independent of the context sent back to this provider.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use lsp_types::{Diagnostic, Uri};

use super::super::{BoundedPublish, LostPublish};
use crate::bridge::{DiagnosticsKey, WorkspaceRoots, uri_to_path};
use crate::util::lock_std;

const MAX_ENTRIES: usize = 32;
const MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Default)]
pub(super) struct ActionDiagnostics(Mutex<Option<Retained>>);

#[derive(Debug)]
struct Retained {
    roots: WorkspaceRoots,
    entries: VecDeque<Entry>,
    bytes: usize,
}

#[derive(Debug)]
struct Entry {
    source: DiagnosticsKey,
    document: DiagnosticsKey,
    version: Option<i32>,
    diagnostics: Arc<[Diagnostic]>,
    bytes: usize,
}

fn document_key(uri: &Uri) -> Option<DiagnosticsKey> {
    let path = uri_to_path(uri)?;
    crate::bridge::try_path_to_uri(&path).map(|uri| DiagnosticsKey::of(&uri))
}

impl ActionDiagnostics {
    pub(super) fn enable(&self, roots: WorkspaceRoots) {
        *lock_std(&self.0) = Some(Retained {
            roots,
            entries: VecDeque::new(),
            bytes: 0,
        });
    }

    pub(super) fn observe(&self, publish: &BoundedPublish) {
        let mut retained = lock_std(&self.0);
        let Some(state) = retained.as_mut() else {
            return;
        };
        let uri = publish.file_uri();
        if !state.roots.admits_uri(uri) {
            return;
        }
        let Some(document) = document_key(uri) else {
            return;
        };
        let source = DiagnosticsKey::of(uri);
        state.remove(|entry| entry.source == source);
        let diagnostics = publish.diagnostics();
        if diagnostics.as_slice().is_empty() {
            return;
        }
        let bytes = diagnostics
            .buffered_bytes()
            .saturating_add(uri.as_ref().len());
        if bytes > MAX_BYTES {
            return;
        }
        while state.entries.len() >= MAX_ENTRIES || state.bytes.saturating_add(bytes) > MAX_BYTES {
            if let Some(oldest) = state.entries.pop_front() {
                state.bytes = state.bytes.saturating_sub(oldest.bytes);
            }
        }
        state.entries.push_back(Entry {
            source,
            document,
            version: publish.version(),
            diagnostics: Arc::from(diagnostics.as_slice()),
            bytes,
        });
        state.bytes = state.bytes.saturating_add(bytes);
        drop(retained);
    }

    pub(super) fn lose(&self, loss: &LostPublish) {
        if let Some(state) = lock_std(&self.0).as_mut() {
            match loss {
                LostPublish::File(uri) => {
                    let source = DiagnosticsKey::of(uri.uri());
                    state.remove(|entry| entry.source == source);
                }
                LostPublish::Unidentified => {
                    state.bytes = 0;
                    state.entries.clear();
                }
            }
        }
    }

    pub(super) fn forget_if_closed(&self, method: &str, params: Option<&serde_json::Value>) {
        if method != "textDocument/didClose" {
            return;
        }
        let Some(uri) = params
            .and_then(|params| params.pointer("/textDocument/uri"))
            .and_then(serde_json::Value::as_str)
        else {
            return;
        };
        let uri = Uri::from(uri);
        if let Some(document) = document_key(&uri)
            && let Some(state) = lock_std(&self.0).as_mut()
        {
            state.remove(|entry| entry.document == document);
        }
    }

    pub(super) fn for_document(&self, uri: &Uri, version: Option<i32>) -> Vec<Arc<[Diagnostic]>> {
        let Some(document) = document_key(uri) else {
            return Vec::new();
        };
        lock_std(&self.0).as_ref().map_or_else(Vec::new, |state| {
            state
                .entries
                .iter()
                .rev()
                .filter(|entry| {
                    entry.document == document
                        && (entry.version.is_none() || entry.version == version)
                })
                .map(|entry| Arc::clone(&entry.diagnostics))
                .collect()
        })
    }
}

impl Retained {
    fn remove(&mut self, drops: impl Fn(&Entry) -> bool) {
        self.entries.retain(|entry| {
            if drops(entry) {
                self.bytes = self.bytes.saturating_sub(entry.bytes);
                false
            } else {
                true
            }
        });
    }
}
