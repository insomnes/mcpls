//! Preflight shared by the ordered, per-file batch tools.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{McpError, McplsServer};
use crate::dispatcher::{DispatchError, Lease, Selection};

pub(super) fn workspace_invalidated() -> McpError {
    McpError::new(
        rmcp::model::ErrorCode(-32056),
        "workspace invalidated while batch was pending",
        Some(json!({"code":"workspace_invalidated","retryable":true})),
    )
}

fn invalid(message: &str) -> McpError {
    McpError::invalid_params(message.to_owned(), None)
}

pub(super) fn file_paths(value: &Value) -> Result<Vec<String>, McpError> {
    let array = value
        .as_array()
        .ok_or_else(|| invalid("file_paths must be an array"))?;
    if !(1..=32).contains(&array.len()) {
        return Err(invalid("file_paths must contain 1 through 32 paths"));
    }
    let mut bytes = 0_usize;
    let mut paths = Vec::with_capacity(array.len());
    for value in array {
        let path = value
            .as_str()
            .ok_or_else(|| invalid("file_paths must contain strings"))?;
        if path.is_empty() || path.len() > 4096 || !Path::new(path).is_absolute() {
            return Err(invalid(
                "batch paths must be absolute, nonempty and at most 4096 UTF-8 bytes",
            ));
        }
        bytes = bytes.saturating_add(value.to_string().len());
        paths.push(path.to_owned());
    }
    if bytes > 16_384 {
        return Err(invalid("encoded batch paths exceed 16384 bytes"));
    }
    Ok(paths)
}

// Missing files are item failures, but their existing ancestors still need approval.
// Never bypass an existing symlink (including a dangling one) or an I/O failure.
async fn selection_path(path: &Path) -> Result<PathBuf, McpError> {
    let mut current = path.to_path_buf();
    loop {
        match tokio::fs::symlink_metadata(&current).await {
            Ok(_) => return Ok(current),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !current.pop() {
                    return Err(DispatchError::invalid(path).wire());
                }
            }
            Err(_) => return Err(DispatchError::invalid(path).wire()),
        }
    }
}

impl McplsServer {
    pub(super) async fn acquire_batch_workspace(
        &self,
        paths: &[String],
    ) -> Result<(Option<Lease>, Vec<PathBuf>), McpError> {
        let (selected, read_paths) = self.select_batch_workspace(paths).await?;
        let lease = if let (Some(dispatcher), Some(selection)) = (&self.dispatcher, selected) {
            Some(
                dispatcher
                    .acquire(selection, self.snapshot_owner.as_ref())
                    .await
                    .map_err(DispatchError::wire)?,
            )
        } else {
            None
        };
        Ok((lease, read_paths))
    }

    async fn select_batch_workspace(
        &self,
        paths: &[String],
    ) -> Result<(Option<Selection>, Vec<PathBuf>), McpError> {
        let mut selected = None;
        let mut read_paths = Vec::with_capacity(paths.len());
        let mut workspace_indices = BTreeMap::<PathBuf, Vec<usize>>::new();
        // Selection is deliberately separate from demand: even the last path
        // must be approved before the first file read.
        for (index, path) in paths.iter().enumerate() {
            // Match single-file dispatch: demand and reads use the approved
            // canonical spelling, while the response preserves the input.
            let read_path = tokio::fs::canonicalize(path)
                .await
                .unwrap_or_else(|_| PathBuf::from(path));
            let original = Path::new(path);
            // Check snapshot containment from the original spelling so a
            // symlink cannot turn a snapshot item into an ordinary source.
            let select_path = if self
                .dispatcher
                .as_ref()
                .is_some_and(|dispatcher| dispatcher.is_snapshot_path(original))
            {
                original
            } else {
                &read_path
            };
            let existing = selection_path(select_path).await?;
            read_paths.push(read_path);
            if let Some(dispatcher) = &self.dispatcher {
                let selection = dispatcher
                    .select_for(existing, false, self.snapshot_owner.as_ref())
                    .await
                    .map_err(DispatchError::wire)?;
                workspace_indices
                    .entry(selection.root().to_path_buf())
                    .or_default()
                    .push(index);
                selected = Some(selection);
            } else {
                let client = super::parse_client_path(existing)?;
                self.context
                    .workspace_roots
                    .validate(&client)
                    .await
                    .map_err(|error| self.render_error(error))?;
            }
        }
        if workspace_indices.len() > 1 {
            let mut workspaces = Vec::with_capacity(workspace_indices.len());
            for (root, input_indices) in workspace_indices {
                let workspace_root = root
                    .to_str()
                    .ok_or_else(|| DispatchError::invalid(&root).wire())?;
                workspaces.push(
                    json!({"workspace_root": workspace_root, "input_indices": input_indices}),
                );
            }
            return Err(McpError::invalid_params(
                "batch paths select different workspaces",
                Some(json!({"code": "batch_workspace_conflict", "workspaces": workspaces})),
            ));
        }
        Ok((selected, read_paths))
    }
}
