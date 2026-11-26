//! Materialize raw Git blobs in a registered, detached worktree.

use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, BufReader, Read as _};
use std::path::{Component, Path};
use std::process::{Command, Output, Stdio};

use tokio_util::sync::CancellationToken;

fn command(git_dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("--git-dir")
        .arg(dunce::simplified(git_dir))
        .args(["-c", "core.fsmonitor=false"])
        .args([
            "-c",
            "core.sparseCheckout=false",
            "-c",
            "core.splitIndex=false",
        ])
        .args(["-c", "worktree.useRelativePaths=false", "-c", "gc.auto=0"])
        .args(["-c", "maintenance.auto=false"]);
    cmd.arg("-c")
        .arg(format!("core.hooksPath={}", null_device()));
    // Managed checkout paths can exceed MAX_PATH even for a short source root.
    #[cfg(windows)]
    cmd.args(["-c", "core.longpaths=true"]);
    cmd
}

const fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

fn checked(output: Output) -> io::Result<Vec<u8>> {
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(io::Error::other(format!(
            "Git exited with {}",
            output.status
        )))
    }
}

pub(super) fn has_commit(common: &Path, sha: &str) -> io::Result<bool> {
    let format = checked(
        command(common)
            .args(["rev-parse", "--show-object-format"])
            .output()?,
    )?;
    let length = match format.as_slice() {
        b"sha1\n" => 40,
        b"sha256\n" => 64,
        _ => return Err(io::Error::other("unknown repository object format")),
    };
    if sha.len() != length {
        return Ok(false);
    }
    let object = command(common).args(["cat-file", "-t", sha]).output()?;
    Ok(object.status.success() && object.stdout == b"commit\n")
}

pub(super) fn has_directory(common: &Path, commit: &str, relative: &Path) -> io::Result<bool> {
    if relative.as_os_str().is_empty() {
        return Ok(true);
    }
    let mut tree = OsString::from(commit);
    tree.push(":");
    #[cfg(windows)]
    tree.push(relative.to_string_lossy().replace('\\', "/"));
    #[cfg(not(windows))]
    tree.push(relative);
    let object = command(common)
        .args(["cat-file", "-t"])
        .arg(tree)
        .output()?;
    Ok(object.status.success() && object.stdout == b"tree\n")
}

pub(super) fn materialize(
    common: &Path,
    checkout: &Path,
    sha: &str,
    cancelled: &CancellationToken,
) -> io::Result<()> {
    check_cancelled(cancelled)?;
    checked(
        command(common)
            .args([
                "worktree",
                "add",
                "--no-checkout",
                "--detach",
                "--lock",
                "--reason",
            ])
            .arg(checkout.file_name().ok_or_else(invalid_tree)?)
            .arg("--")
            .arg(dunce::simplified(checkout))
            .arg(sha)
            .output()?,
    )?;
    check_cancelled(cancelled)?;

    // Populate the linked checkout's own index without invoking checkout.
    let git_dir =
        super::storage::owned_registration(common, checkout, false)?.ok_or_else(invalid_tree)?;
    checked(
        command(&git_dir)
            .arg("--work-tree")
            .arg(dunce::simplified(checkout))
            .args(["read-tree", sha])
            .output()?,
    )?;

    let entries = checked(
        command(common)
            .args(["ls-tree", "--full-tree", "-r", "-z", sha])
            .output()?,
    )?;
    let mut child = command(common)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let result = {
        let mut requests = child.stdin.take().ok_or_else(invalid_tree)?;
        let mut responses = BufReader::new(child.stdout.take().ok_or_else(invalid_tree)?);
        write_entries(checkout, &entries, &mut requests, &mut responses, cancelled)
    };
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result?;
    if !status.success() {
        return Err(io::Error::other("Git blob reader exited unsuccessfully"));
    }
    Ok(())
}

fn invalid_tree() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Git tree entry")
}

fn check_cancelled(cancelled: &CancellationToken) -> io::Result<()> {
    if cancelled.is_cancelled() {
        Err(io::Error::other("snapshot creation cancelled"))
    } else {
        Ok(())
    }
}

fn git_name(bytes: &[u8]) -> io::Result<&OsStr> {
    if bytes.contains(&0) {
        return Err(invalid_tree());
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        Ok(OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        Ok(OsStr::new(
            std::str::from_utf8(bytes).map_err(|_| invalid_tree())?,
        ))
    }
}

fn tree_path(name: &[u8]) -> io::Result<&Path> {
    #[cfg(windows)]
    if name.contains(&b'\\') {
        return Err(invalid_tree());
    }
    let path = Path::new(git_name(name)?);
    if name.is_empty()
        || name.split(|b| *b == b'/').any(|component| {
            component.is_empty()
                || component == b"."
                || component == b".."
                || component.eq_ignore_ascii_case(b".git")
        })
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(invalid_tree());
    }
    Ok(path)
}

fn write_entries(
    checkout: &Path,
    entries: &[u8],
    requests: &mut impl io::Write,
    responses: &mut impl io::BufRead,
    cancelled: &CancellationToken,
) -> io::Result<()> {
    let mut links = Vec::new();
    let mut header = String::new();
    let Some(entries) = entries
        .strip_suffix(&[0])
        .or_else(|| entries.is_empty().then_some(entries))
    else {
        return Err(invalid_tree());
    };
    for entry in entries.split(|b| *b == 0).filter(|entry| !entry.is_empty()) {
        check_cancelled(cancelled)?;
        let mut fields = entry.splitn(2, |byte| *byte == b'\t');
        let (Some(metadata), Some(name)) = (fields.next(), fields.next()) else {
            return Err(invalid_tree());
        };
        let metadata = std::str::from_utf8(metadata).map_err(|_| invalid_tree())?;
        let mut fields = metadata.split(' ');
        let (Some(mode), Some(kind), Some(oid), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(invalid_tree());
        };
        let path = checkout.join(tree_path(name)?);
        if mode == "160000" && kind == "commit" {
            fs::create_dir_all(path)?;
            continue;
        }
        if kind != "blob" || !matches!(mode, "100644" | "100755" | "120000") {
            return Err(invalid_tree());
        }
        writeln!(requests, "{oid}")?;
        header.clear();
        responses.read_line(&mut header)?;
        let size = header
            .trim_end_matches('\n')
            .strip_prefix(oid)
            .and_then(|fields| fields.strip_prefix(" blob "))
            .and_then(|size| size.parse::<u64>().ok())
            .ok_or_else(invalid_tree)?;
        let parent = path.parent().ok_or_else(invalid_tree)?;
        fs::create_dir_all(parent)?;
        if mode == "120000" {
            // The OS limits link lengths. Bound allocation before reading the blob.
            if size > 65_536 {
                return Err(invalid_tree());
            }
            let mut target = Vec::new();
            responses.take(size).read_to_end(&mut target)?;
            links.push((path, git_name(&target)?.to_os_string()));
        } else {
            let mut options = OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(if mode == "100755" { 0o755 } else { 0o644 });
            }
            let mut file = options.open(path)?;
            if io::copy(&mut responses.take(size), &mut file)? != size {
                return Err(invalid_tree());
            }
        }
        let mut newline = [0];
        responses.read_exact(&mut newline)?;
        if newline != *b"\n" {
            return Err(invalid_tree());
        }
    }
    // Regular files and directories are all in place before any symlink exists.
    for (path, target) in links {
        check_cancelled(cancelled)?;
        create_link(&target, &path)?;
    }
    Ok(())
}

#[cfg(unix)]
fn create_link(target: &OsStr, path: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, path)
}

#[cfg(windows)]
fn create_link(target: &OsStr, path: &Path) -> io::Result<()> {
    if path
        .parent()
        .ok_or_else(invalid_tree)?
        .join(target)
        .is_dir()
    {
        std::os::windows::fs::symlink_dir(target, path)
    } else {
        std::os::windows::fs::symlink_file(target, path)
    }
}
