//! Store service-owned worktrees and reclaim copies left by a stopped process.

use std::fs::{self, File};
#[cfg(feature = "transport-http")]
use std::fs::{OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::bridge::paths_equal_exact;

const OWNER_LOCK: &str = "owner.lock";
const RECEIPT: &str = "registration.json";
#[cfg(feature = "transport-http")]
const PROCESS_PREFIX: &str = "process-";
const SNAPSHOT_PREFIX: &str = "snapshot-";

pub(super) struct Store {
    owner: File,
    process: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Registration {
    common: PathBuf,
}

pub(super) fn spool_root() -> Option<PathBuf> {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .map(|base| base.join("mcpls").join("snapshots"))
        .filter(|base| base.is_absolute())
}

impl Store {
    #[cfg(feature = "transport-http")]
    pub(super) fn new(base: &Path) -> io::Result<Self> {
        fs::create_dir_all(base.parent().ok_or_else(invalid_receipt)?)?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        match builder.create(base) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        assert_private_dir(base)?;
        let base = fs::canonicalize(base)?;

        // Serialize publication and discovery of process directories. Each live
        // process then holds its own lock while it works in its directory.
        let startup = lock_file(&base.join("startup.lock"))?;
        startup.lock()?;
        for entry in fs::read_dir(&base)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(PROCESS_PREFIX)
                && entry.file_type()?.is_dir()
                && let Err(error) = reclaim(&entry.path())
            {
                tracing::warn!(%error, "Could not reclaim stale snapshot worktrees");
            }
        }
        let mut process_dir = tempfile::Builder::new();
        process_dir.prefix(PROCESS_PREFIX);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            process_dir.permissions(fs::Permissions::from_mode(0o700));
        }
        let process = process_dir.tempdir_in(base)?;
        let owner = lock_file(&process.path().join(OWNER_LOCK))?;
        owner.lock()?;
        Ok(Self {
            owner,
            process: process.keep(),
        })
    }

    pub(super) fn base(&self) -> Option<&Path> {
        self.process.parent()
    }

    pub(super) fn checkout(&self) -> PathBuf {
        let name = format!("{SNAPSHOT_PREFIX}{}", crate::dispatcher::opaque());
        self.process.join(&name).join(name)
    }

    pub(super) fn record(checkout: &Path, common: &Path) -> io::Result<()> {
        let slot = checkout.parent().ok_or_else(invalid_receipt)?;
        // Do not let a repository redirect Git's administrative writes to an
        // external directory or use an existing worktree's registration.
        let worktrees = common.join("worktrees");
        reject_unexpected_directory(&worktrees)?;
        let registration = worktrees.join(checkout.file_name().ok_or_else(invalid_receipt)?);
        match fs::symlink_metadata(registration) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => return Err(invalid_receipt()),
        }
        fs::create_dir(slot)?;
        fs::write(
            slot.join(RECEIPT),
            serde_json::to_vec(&Registration {
                common: common.to_path_buf(),
            })?,
        )
    }

    pub(super) fn remove(checkout: &Path) -> io::Result<()> {
        let slot = checkout.parent().ok_or_else(invalid_receipt)?;
        let receipt = receipt_path(slot);
        match fs::symlink_metadata(&receipt) {
            Ok(metadata) if metadata.is_file() => {
                let receipt: Registration = serde_json::from_slice(&fs::read(receipt)?)?;
                if let Some(registration) = owned_registration(&receipt.common, checkout, true)? {
                    fs::remove_dir_all(registration)?;
                }
                match fs::remove_dir_all(checkout) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    result => result?,
                }
                fs::remove_file(receipt_path(slot))?;
                remove_empty_dir(slot)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => remove_empty_dir(slot),
            Ok(_) => Err(invalid_receipt()),
            Err(error) => Err(error),
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = remove_empty_owner(&self.process);
        let _ = self.owner.unlock();
    }
}

#[cfg(feature = "transport-http")]
fn lock_file(path: &Path) -> io::Result<File> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_file()) {
        return Err(invalid_receipt());
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

#[cfg(feature = "transport-http")]
fn assert_private_dir(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(invalid_receipt());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if metadata.mode() & 0o077 != 0 || metadata.uid() != nix::unistd::geteuid().as_raw() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "snapshot storage must be a private directory owned by the service user",
            ));
        }
    }
    Ok(())
}

#[cfg(feature = "transport-http")]
fn reclaim(process: &Path) -> io::Result<()> {
    assert_private_dir(process)?;
    let path = process.join(OWNER_LOCK);
    if !fs::symlink_metadata(&path)?.is_file() {
        return Err(invalid_receipt());
    }
    let owner = lock_file(&path)?;
    match owner.try_lock() {
        Err(TryLockError::WouldBlock) => return Ok(()),
        Err(TryLockError::Error(error)) => return Err(error),
        Ok(()) => {}
    }
    for entry in fs::read_dir(process)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == OWNER_LOCK {
            continue;
        }
        if entry.file_type()?.is_dir()
            && name.to_string_lossy().starts_with(SNAPSHOT_PREFIX)
            && let Err(error) = Store::remove(&entry.path().join(name))
        {
            tracing::warn!(%error, "Could not reclaim stale snapshot worktree");
        }
    }
    remove_empty_owner(process)
}

fn receipt_path(slot: &Path) -> PathBuf {
    slot.join(RECEIPT)
}

fn remove_empty_owner(process: &Path) -> io::Result<()> {
    // Leave unrelated files and directories, including a neighboring user
    // worktree, exactly where they were. Retain the owner marker with them.
    if fs::read_dir(process)?
        .into_iter()
        .all(|entry| entry.is_ok_and(|entry| entry.file_name() == OWNER_LOCK))
    {
        fs::remove_file(process.join(OWNER_LOCK))?;
        remove_empty_dir(process)?;
    }
    Ok(())
}

fn remove_empty_dir(path: &Path) -> io::Result<()> {
    match fs::remove_dir(path) {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        result => result,
    }
}

fn invalid_receipt() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid snapshot ownership metadata",
    )
}

fn reject_unexpected_directory(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(metadata) if metadata.is_dir() && fs::canonicalize(path)? == path => Ok(()),
        Ok(_) => Err(invalid_receipt()),
        Err(error) => Err(error),
    }
}

pub(super) fn owned_registration(
    common: &Path,
    checkout: &Path,
    allow_partial: bool,
) -> io::Result<Option<PathBuf>> {
    if !common.is_absolute() {
        return Err(invalid_receipt());
    }
    let name = checkout.file_name().ok_or_else(invalid_receipt)?;
    let registration = common.join("worktrees").join(name);
    reject_unexpected_directory(checkout)?;
    reject_unexpected_directory(&registration)?;
    if !registration.exists() {
        return Ok(None);
    }
    // A crash before the worktree .git file was written can leave the
    // lock and the reverse pointer as the only durable ownership evidence.
    let lock = registration.join("locked");
    let reason = metadata_line(&lock)?;
    let owned_lock = reason
        .as_deref()
        .is_some_and(|reason| name == reason || allow_partial && reason == "initializing");
    let git_file = checkout.join(".git");
    if !owned_lock
        || !points_to(&registration.join("gitdir"), "", &git_file)?
        || (!allow_partial || git_file.exists())
            && !points_to(&git_file, "gitdir: ", &registration)?
    {
        return Err(invalid_receipt());
    }
    Ok(Some(registration))
}

fn points_to(file: &Path, prefix: &str, path: &Path) -> io::Result<bool> {
    Ok(metadata_line(file)?
        .as_deref()
        .and_then(|line| line.strip_prefix(prefix))
        .is_some_and(|value| paths_equal_exact(Path::new(value), path)))
}

fn metadata_line(file: &Path) -> io::Result<Option<String>> {
    let metadata = fs::symlink_metadata(file)?;
    if !metadata.is_file() || metadata.len() > 65_536 {
        return Ok(None);
    }
    let mut value = fs::read_to_string(file)?;
    if !value.ends_with('\n') {
        return Ok(None);
    }
    value.pop();
    Ok(Some(value))
}
