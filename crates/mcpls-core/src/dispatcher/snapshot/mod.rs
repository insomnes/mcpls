//! Session ownership and lifetime for detached Git worktrees.

mod git;
mod storage;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use tokio_util::sync::CancellationToken;

use super::{DispatchError, Dispatcher, Identity, ObjectId, Result, Selection, profile};
use crate::bridge::strip_root_exact;
use crate::util::lock_std;

#[derive(Default)]
pub(super) struct Snapshots {
    store: OnceLock<storage::Store>,
    records: Mutex<Vec<Record>>,
}

struct Record {
    snapshot: Arc<Snapshot>,
    pending: usize,
    holders: HashMap<String, Arc<CancellationToken>>,
}

#[derive(Clone, PartialEq, Eq)]
struct Key {
    common: PathBuf,
    common_object: ObjectId,
    commit: String,
    relative_root: PathBuf,
    scope: PathBuf,
    source_execution_root: Option<PathBuf>,
    profile: PathBuf,
    digest: String,
    automatic: bool,
}

pub(super) struct Snapshot {
    checkout: PathBuf,
    root: PathBuf,
    key: Key,
    created: Completion,
    closing: CancellationToken,
    closed: Completion,
}

impl Snapshot {
    pub(super) fn checkout(&self) -> &Path {
        &self.checkout
    }

    pub(super) fn source_execution_root(&self) -> Option<&Path> {
        self.key.source_execution_root.as_deref()
    }

    pub(super) fn is_closing(&self) -> bool {
        self.closing.is_cancelled()
    }
}

/// A session keeps its holds until it closes them or drops this owner.
pub struct Owner {
    dispatcher: Weak<Dispatcher>,
    id: String,
}

impl Owner {
    pub(crate) fn new(dispatcher: &Arc<Dispatcher>) -> Self {
        Self {
            dispatcher: Arc::downgrade(dispatcher),
            id: super::opaque(),
        }
    }

    pub(super) fn hold_token(&self, root: &Path) -> Option<Arc<CancellationToken>> {
        let dispatcher = self.dispatcher.upgrade()?;
        lock_std(&dispatcher.snapshots.records)
            .iter()
            .find(|record| record.snapshot.root == root)?
            .holders
            .get(&self.id)
            .cloned()
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        if let Some(dispatcher) = self.dispatcher.upgrade() {
            for record in &mut *lock_std(&dispatcher.snapshots.records) {
                record.release(&self.id);
            }
        }
    }
}

impl Record {
    fn release(&mut self, owner: &str) {
        if let Some(hold) = self.holders.remove(owner) {
            hold.cancel();
            self.close_if_unowned();
        }
    }

    fn close_if_unowned(&self) {
        if self.pending == 0 && self.holders.is_empty() {
            self.snapshot.closing.cancel();
        }
    }
}

struct Reservation {
    dispatcher: Arc<Dispatcher>,
    snapshot: Arc<Snapshot>,
}

impl Reservation {
    fn finish(&self, owner: &Owner) -> Result<()> {
        let mut records = lock_std(&self.dispatcher.snapshots.records);
        let record = records
            .iter_mut()
            .find(|record| Arc::ptr_eq(&record.snapshot, &self.snapshot))
            .filter(|record| !record.snapshot.is_closing())
            .ok_or_else(unavailable)?;
        record.holders.entry(owner.id.clone()).or_default();
        drop(records);
        Ok(())
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(record) = lock_std(&self.dispatcher.snapshots.records)
            .iter_mut()
            .find(|record| Arc::ptr_eq(&record.snapshot, &self.snapshot))
        {
            record.pending = record.pending.saturating_sub(1);
            record.close_if_unowned();
        }
    }
}

impl Snapshots {
    pub(super) fn owns_path(&self, path: &Path) -> bool {
        if self
            .store
            .get()
            .and_then(storage::Store::base)
            .is_some_and(|base| strip_root_exact(path, base).is_some())
        {
            return true;
        }
        let Some(base) = storage::spool_root() else {
            return false;
        };
        strip_root_exact(path, &base).is_some()
            || std::fs::canonicalize(&base)
                .is_ok_and(|base| strip_root_exact(path, &base).is_some())
    }

    fn held_at(&self, owner: Option<&Owner>, path: &Path) -> Result<Arc<Snapshot>> {
        let owner = owner.ok_or_else(|| DispatchError::not_approved(path))?;
        lock_std(&self.records)
            .iter()
            .find(|record| {
                strip_root_exact(path, &record.snapshot.root).is_some()
                    && record.holders.contains_key(&owner.id)
            })
            .map(|record| record.snapshot.clone())
            .ok_or_else(|| DispatchError::not_approved(path))
    }

    pub(super) fn visible(selection: &Selection, owner: Option<&Owner>) -> bool {
        selection.snapshot.is_none()
            || owner.is_some_and(|owner| owner.hold_token(selection.root()).is_some())
    }
}

impl Dispatcher {
    #[cfg(feature = "transport-http")]
    pub(crate) async fn prepare_snapshot_storage(&self) {
        if self.snapshots.store.get().is_none()
            && let Some(base) = storage::spool_root()
        {
            self.prepare_snapshot_storage_at(base).await;
        }
    }

    #[cfg(feature = "transport-http")]
    pub(crate) async fn prepare_snapshot_storage_at(&self, base: PathBuf) {
        let result = tokio::task::spawn_blocking(move || storage::Store::new(&base)).await;
        match result {
            Ok(Ok(store)) => {
                let _ = self.snapshots.store.set(store);
            }
            Ok(Err(error)) => tracing::warn!(%error, "Could not prepare snapshot storage"),
            Err(error) => tracing::warn!(%error, "Snapshot storage startup task failed"),
        }
    }

    pub(crate) async fn open_snapshot(
        self: &Arc<Self>,
        owner: &Owner,
        path: PathBuf,
        commit: String,
    ) -> Result<(PathBuf, String)> {
        if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid_commit());
        }
        let commit = commit.to_ascii_lowercase();
        // Apply the ordinary approval and profile policy before allocating storage.
        let source = self.inspect_selection(&path, true, true).await?;
        let common = source.identity.common.clone().ok_or_else(|| {
            DispatchError::new(
                "snapshot_requires_git",
                "snapshot source must be an approved Git checkout",
            )
        })?;
        let (key, project) = source_key(path, source, common, commit.clone()).await?;
        if project != key.relative_root {
            let common = key.common.clone();
            let commit = commit.clone();
            let project = project.clone();
            let present =
                crate::on_blocking_pool(move || git::has_directory(&common, &commit, &project))
                    .await
                    .map_err(|_| unavailable())?
                    .map_err(|error| snapshot_io(&error))?;
            if !present {
                return Err(project_missing());
            }
        }
        let reservation = self.reserve_snapshot(&key).await?;
        let result = reservation.snapshot.created.read().await;
        if result.is_ok() {
            reservation.finish(owner)?;
        }
        let snapshot = reservation.snapshot.clone();
        drop(reservation);
        match result {
            Ok(()) => {
                let path = if project == key.relative_root {
                    snapshot.root.clone()
                } else {
                    snapshot.checkout.join(project)
                };
                Ok((path, commit))
            }
            Err(error) => {
                let _ = snapshot.closed.read().await;
                Err(error)
            }
        }
    }

    async fn reserve_snapshot(self: &Arc<Self>, key: &Key) -> Result<Reservation> {
        loop {
            let (snapshot, reserved) = {
                let mut records = lock_std(&self.snapshots.records);
                if self.stop.is_cancelled() {
                    return Err(unavailable());
                }
                if let Some(record) = records
                    .iter_mut()
                    .find(|record| &record.snapshot.key == key)
                {
                    let reserved = !record.snapshot.is_closing();
                    if reserved {
                        record.pending = record.pending.saturating_add(1);
                    }
                    (record.snapshot.clone(), reserved)
                } else {
                    if records.len() >= self.config.max_open_snapshots.get() {
                        return Err(DispatchError::new(
                            "snapshot_capacity",
                            "snapshot limit reached; use close_snapshot to release a snapshot",
                        ));
                    }
                    let checkout = self
                        .snapshots
                        .store
                        .get()
                        .ok_or_else(unavailable)?
                        .checkout();
                    let root = if key.relative_root.as_os_str().is_empty() {
                        checkout.clone()
                    } else {
                        checkout.join(&key.relative_root)
                    };
                    let snapshot = Arc::new(Snapshot {
                        root,
                        checkout,
                        key: key.clone(),
                        created: Completion::default(),
                        closing: CancellationToken::new(),
                        closed: Completion::default(),
                    });
                    records.push(Record {
                        snapshot: snapshot.clone(),
                        pending: 1,
                        holders: HashMap::new(),
                    });
                    drop(records);
                    self.run_snapshot(snapshot.clone());
                    (snapshot, true)
                }
            };
            if reserved {
                return Ok(Reservation {
                    dispatcher: self.clone(),
                    snapshot,
                });
            }
            snapshot.closed.read().await?;
        }
    }

    fn run_snapshot(self: &Arc<Self>, snapshot: Arc<Snapshot>) {
        let dispatcher = self.clone();
        tokio::spawn(async move {
            let copy = snapshot.clone();
            let work = dispatcher.clone();
            let result = tokio::task::spawn_blocking(move || work.create_snapshot(&copy))
                .await
                .unwrap_or_else(|_| Err(unavailable()));
            let failed = result.is_err();
            snapshot.created.set(result);
            if failed {
                snapshot.closing.cancel();
            }
            snapshot.closing.cancelled().await;
            dispatcher.drain_snapshot(&snapshot.root).await;
            let checkout = snapshot.checkout.clone();
            let cleanup = tokio::task::spawn_blocking(move || storage::Store::remove(&checkout))
                .await
                .unwrap_or_else(|error| Err(std::io::Error::other(error)));
            if cleanup.is_ok() {
                lock_std(&dispatcher.snapshots.records)
                    .retain(|record| !Arc::ptr_eq(&record.snapshot, &snapshot));
            }
            snapshot.closed.set(cleanup.map_err(|error| {
                tracing::warn!(%error, "Could not remove snapshot worktree");
                DispatchError::new(
                    "snapshot_cleanup_failed",
                    "could not remove the Git snapshot worktree",
                )
            }));
        });
    }

    fn create_snapshot(&self, snapshot: &Snapshot) -> Result<()> {
        let key = &snapshot.key;
        if ObjectId::read(&key.common)? != key.common_object {
            return Err(DispatchError::not_approved(&key.common));
        }
        if !git::has_commit(&key.common, &key.commit).map_err(|error| snapshot_io(&error))? {
            return Err(invalid_commit());
        }
        if !git::has_directory(&key.common, &key.commit, &key.relative_root)
            .map_err(|error| snapshot_io(&error))?
        {
            return Err(project_missing());
        }
        if snapshot.is_closing() {
            return Err(unavailable());
        }
        storage::Store::record(&snapshot.checkout, &key.common)
            .map_err(|error| snapshot_io(&error))?;
        git::materialize(
            &key.common,
            &snapshot.checkout,
            &key.commit,
            &snapshot.closing,
        )
        .map_err(|error| snapshot_io(&error))?;
        project_root(snapshot)?;
        // Resolve configured roots and launch settings against the historical tree.
        let (_, digest) =
            self.read_snapshot_profile(&key.profile, &snapshot.root, key.automatic)?;
        if digest != key.digest {
            return Err(DispatchError::profile(&key.profile));
        }
        Ok(())
    }

    pub(crate) async fn close_snapshot(&self, owner: &Owner, path: &Path) -> Result<()> {
        if !path.is_absolute() {
            return Err(DispatchError::invalid(path));
        }
        let closed = {
            let mut records = lock_std(&self.snapshots.records);
            records
                .iter_mut()
                .find(|record| strip_root_exact(path, &record.snapshot.root).is_some())
                .and_then(|record| {
                    record.release(&owner.id);
                    record
                        .snapshot
                        .is_closing()
                        .then(|| record.snapshot.clone())
                })
        };
        if let Some(snapshot) = closed {
            snapshot.closed.read().await?;
        }
        Ok(())
    }

    pub(super) async fn stop_snapshots(&self) {
        let completions: Vec<_> = lock_std(&self.snapshots.records)
            .iter_mut()
            .map(|record| {
                for (_, hold) in record.holders.drain() {
                    hold.cancel();
                }
                record.snapshot.closing.cancel();
                record.snapshot.clone()
            })
            .collect();
        for snapshot in completions {
            let _ = snapshot.closed.read().await;
        }
    }

    pub(super) async fn select_snapshot(
        self: &Arc<Self>,
        path: &Path,
        directory: bool,
        owner: Option<&Owner>,
    ) -> Result<Selection> {
        let snapshot = self.snapshots.held_at(owner, path)?;
        let selection = self.inspect_snapshot(snapshot, path, directory).await?;
        crate::usage::observe_selection(selection.root());
        Ok(selection)
    }

    pub(super) async fn inspect_snapshot(
        self: &Arc<Self>,
        snapshot: Arc<Snapshot>,
        path: &Path,
        directory: bool,
    ) -> Result<Selection> {
        let dispatcher = self.clone();
        let path = path.to_path_buf();
        crate::on_blocking_pool(move || dispatcher.discover_snapshot(snapshot, &path, directory))
            .await
            .map_err(|_| unavailable())?
    }

    fn discover_snapshot(
        &self,
        snapshot: Arc<Snapshot>,
        path: &Path,
        directory: bool,
    ) -> Result<Selection> {
        let key = &snapshot.key;
        let canonical = std::fs::canonicalize(path).map_err(|_| DispatchError::invalid(path))?;
        if !canonical.starts_with(&snapshot.root)
            || directory && !canonical.is_dir()
            || ObjectId::read(&key.common)? != key.common_object
        {
            return Err(DispatchError::not_approved(path));
        }
        project_root(&snapshot)?;
        let (_, git) = super::discovery::inspect(&snapshot.checkout, true)?;
        let git = git
            .filter(|git| git.common.as_ref() == Some(&key.common))
            .ok_or_else(unavailable)?;
        let mut objects = git.objects;
        objects.push(ObjectId::read(&snapshot.root)?);
        let (config, digest) =
            self.read_snapshot_profile(&key.profile, &snapshot.root, key.automatic)?;
        if digest != key.digest {
            return Err(DispatchError::profile(&key.profile));
        }
        Ok(Selection {
            identity: Identity {
                root: snapshot.root.clone(),
                common: git.common,
                git_dir: git.git_dir,
                objects,
            },
            scope: key.scope.clone(),
            profile: key.profile.clone(),
            config,
            digest,
            temporary: key.automatic,
            snapshot: Some(snapshot),
        })
    }

    fn read_snapshot_profile(
        &self,
        path: &Path,
        root: &Path,
        automatic: bool,
    ) -> Result<(crate::config::ServerConfig, String)> {
        profile::read(
            path,
            root,
            &self.daemon,
            automatic,
            &self.automatic_parent_roots(),
        )
    }
}

async fn source_key(
    path: PathBuf,
    source: Selection,
    common: PathBuf,
    commit: String,
) -> Result<(Key, PathBuf)> {
    let (canonical, repo, common_object) = crate::on_blocking_pool(move || {
        let (canonical, git) = super::discovery::inspect(&path, true)?;
        let git = git
            .filter(|git| git.common.as_ref() == Some(&common))
            .ok_or_else(|| DispatchError::not_approved(&path))?;
        let common_object = ObjectId::read(&common)?;
        Ok((canonical, git.root, common_object))
    })
    .await
    .map_err(|_| unavailable())??;
    if source.identity.objects.iter().rev().nth(1) != Some(&common_object) {
        return Err(DispatchError::not_approved(source.root()));
    }
    let relative_root = source
        .root()
        .strip_prefix(&repo)
        .map_err(|_| DispatchError::not_approved(source.root()))?
        .to_path_buf();
    let project = if source.temporary {
        relative_root.clone()
    } else {
        canonical
            .strip_prefix(repo)
            .map_err(|_| DispatchError::not_approved(&canonical))?
            .to_path_buf()
    };
    let source_execution_root = (!source.temporary
        && matches!(
            source.config.workspace_trust,
            crate::config::WorkspaceTrust::Untrusted(_)
        ))
    .then(|| source.root().to_path_buf());
    Ok((
        Key {
            common: source.identity.common.ok_or_else(unavailable)?,
            common_object,
            commit,
            relative_root,
            scope: source.scope,
            source_execution_root,
            profile: source.profile,
            digest: source.digest,
            automatic: source.temporary,
        },
        project,
    ))
}

fn project_root(snapshot: &Snapshot) -> Result<()> {
    if !std::fs::canonicalize(&snapshot.root)
        .is_ok_and(|path| path == snapshot.root && path.is_dir())
    {
        return Err(project_missing());
    }
    Ok(())
}

fn project_missing() -> DispatchError {
    DispatchError::new(
        "snapshot_project_missing",
        "the approved project directory does not exist in this commit",
    )
}

fn unavailable() -> DispatchError {
    DispatchError::new(
        "snapshot_unavailable",
        "Git snapshot storage is unavailable",
    )
}

fn invalid_commit() -> DispatchError {
    DispatchError::new(
        "snapshot_invalid_commit",
        "git_commit must be a full object ID of a local Git commit",
    )
}

fn snapshot_io(error: &std::io::Error) -> DispatchError {
    tracing::warn!(%error, "Could not materialize Git snapshot");
    DispatchError::new(
        "snapshot_creation_failed",
        "could not materialize the local Git snapshot",
    )
}

#[derive(Default)]
struct Completion {
    result: OnceLock<Result<()>>,
    complete: CancellationToken,
}

impl Completion {
    fn set(&self, result: Result<()>) {
        let _ = self.result.set(result);
        self.complete.cancel();
    }

    async fn read(&self) -> Result<()> {
        self.complete.cancelled().await;
        self.result
            .get()
            .cloned()
            .unwrap_or_else(|| Err(unavailable()))
    }
}
