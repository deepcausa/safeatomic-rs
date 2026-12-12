//! `safeatomic-rs` — atomic POSIX filesystem primitives.
//!
//! Rust sibling of the Python `safeatomic` package. Provides the small set
//! of low-level operations needed to safely write configs, manifests,
//! checkpoints, segments, and similar files on a local POSIX/Linux
//! filesystem.
//!
//! ## Scope
//!
//! - Same-directory temp file, fsync, rename, fsync parent directory.
//! - Write-once semantics (refuse to overwrite).
//! - Raw append + fsync.
//! - Atomic rename.
//! - Directory fsync.
//!
//! ## Non-scope
//!
//! - **Not** a write-ahead log. No record framing, no checksums, no recovery
//!   protocol. [`write_append_fsync`] is a primitive: it appends bytes and
//!   fsyncs. It does not give you durable record boundaries or crash recovery
//!   semantics. For that, use a framed log layer such as `datawal-core`.
//! - **Not** a database. No keys, indices, or transactions.
//! - **Not** a file-locking library. Advisory locks may land in a follow-up
//!   crate; today this crate is lock-free.
//! - **Not** a network/object store. Local POSIX assumptions only.
//!
//! ## Dependencies
//!
//! `std` + `anyhow`. No async runtime. No domain crates.
//!
//! ## Functions
//!
//! - [`write_atomic`]            tmp + fsync + rename + fsync parent dir
//! - [`write_atomic_with_mode`]  as `write_atomic` but the file gets an exact
//!   mode, immune to the umask (unix)
//! - [`write_atomic_preserving`] as `write_atomic` but reuses the existing
//!   destination's mode when there is one (unix)
//! - [`write_once`]              same as `write_atomic` but only if absent
//! - [`write_append_fsync`]      `OpenOptions` create+append + fsync (raw)
//! - [`rename_atomic`]           rename + fsync parent dir
//! - [`fsync_dir`]               fsync a directory inode
//! - [`write_once_with_parents`] `mkdir -p` then [`write_once`]
//!
//! ## File modes
//!
//! [`write_atomic`] creates the tmp file with `File::create` semantics, so a
//! freshly created file gets mode `0o666 & !umask`, and the rename carries
//! that mode onto the destination — **even when the destination already
//! exists**. Overwriting a `0600` secret with the default umask therefore
//! silently makes it world-readable. Use [`write_atomic_with_mode`] to pick
//! the exact mode, or [`write_atomic_preserving`] to keep the destination's
//! current mode.

#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::Write;
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

/// Write content atomically: write to `.tmp`, fsync, rename, fsync parent dir.
///
/// Content-wise this is a drop-in replacement for `fs::write` — except that
/// it also survives crashes. **File modes are a different story:** the
/// destination always ends up with the mode of the freshly created tmp file
/// (`0o666 & !umask`), not the mode of the file it replaced. Atomically
/// overwriting a `0600` key or token file with a typical umask (022)
/// silently turns it into a world-readable `0644`.
///
/// If that is not what you want, use [`write_atomic_with_mode`] (exact mode,
/// umask-immune) or [`write_atomic_preserving`] (keep the destination's
/// current mode).
pub fn write_atomic(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    write_atomic_impl(path, content, None)
}

/// Write content atomically with an exact file mode (unix).
///
/// The tmp file is opened with `O_CREAT | O_EXCL` at the requested mode and
/// then `fchmod`ed through the same fd **before any bytes are written**, so:
///
/// - the umask cannot shave bits off the requested mode (plain `open(2)`
///   modes are always `mode & !umask`);
/// - a stale tmp file left over from a crashed run is **never** reused
///   (`O_EXCL` fails loudly instead of truncating it and silently inheriting
///   its old mode);
/// - the tmp file is never momentarily more permissive than requested.
///
/// `mode` is passed to `open(2)`/`fchmod(2)` as given (only the low
/// permission bits are meaningful there; a bogus `mode` fails loudly).
/// Prefer explicit literals such as `0o600` for keys/tokens/secrets and
/// `0o644` for public configs and manifests.
///
/// Note: like [`write_atomic`], this replaces the destination atomically, so
/// an existing destination's mode is overridden — here, by the mode you
/// requested on purpose.
#[cfg(unix)]
pub fn write_atomic_with_mode(path: &Path, content: &[u8], mode: u32) -> anyhow::Result<()> {
    write_atomic_impl(path, content, Some(mode))
}

/// Write content atomically, keeping the destination's current file mode
/// (unix).
///
/// If `path` exists, its permission bits are read first and the replacement
/// is written with exactly those bits — the "replace does not touch perms"
/// expectation that [`write_atomic`] does not meet. If `path` does not
/// exist, this behaves like [`write_atomic`] (fresh file at `0o666 & !umask`).
///
/// The mode is captured in a separate stat before the swap: a concurrent
/// chmod landing in between is not observed, and a missing destination that
/// appears mid-flight is still created with umask defaults. This is a
/// single-call primitive, not a transaction. The mode is read through
/// `metadata` (symlinks followed), while the rename replaces whatever sits at
/// `path`.
#[cfg(unix)]
pub fn write_atomic_preserving(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    let mode = match fs::metadata(path) {
        Ok(md) => Some(md.permissions().mode() & 0o7777),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    write_atomic_impl(path, content, mode)
}

/// Shared write core: same-dir tmp -> fsync -> rename -> fsync parent dir.
///
/// `mode: Some(m)` selects the umask-immune `O_CREAT | O_EXCL` + `fchmod`
/// tmp open; `None` keeps the historical `File::create` semantics.
fn write_atomic_impl(path: &Path, content: &[u8], mode: Option<u32>) -> anyhow::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = open_tmp(&tmp, mode)?;
    f.write_all(content)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent() {
        fsync_dir(parent)?;
    }
    Ok(())
}

#[cfg(unix)]
fn open_tmp(tmp: &Path, mode: Option<u32>) -> anyhow::Result<File> {
    match mode {
        // Historical `fs::write`-like semantics: mode is `0o666 & !umask`
        // and a pre-existing (possibly stale) tmp file is truncated.
        None => Ok(File::create(tmp)?),
        Some(mode) => {
            // O_EXCL so a stale tmp can never be silently reused (its old
            // mode would leak onto the destination); `.mode()` alone is
            // still reduced by the umask, hence the fchmod through the fd.
            let f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(tmp)?;
            f.set_permissions(Permissions::from_mode(mode))?;
            Ok(f)
        }
    }
}

#[cfg(not(unix))]
fn open_tmp(tmp: &Path, mode: Option<u32>) -> anyhow::Result<File> {
    debug_assert!(
        mode.is_none(),
        "mode-aware variants are unix-only; this path is unreachable there"
    );
    Ok(File::create(tmp)?)
}

/// Write content atomically ONLY if file does not exist (write-once).
///
/// Returns `Ok(true)` if written, `Ok(false)` if file already exists.
pub fn write_once(path: &Path, content: &[u8]) -> anyhow::Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    write_atomic(path, content)?;
    Ok(true)
}

/// Append content and fsync.
///
/// This is a **primitive**: it appends bytes and calls `sync_all`. It does
/// **not** provide record framing, checksums, recovery, or transactional
/// semantics. For framed append-only logs use a higher-level layer such as
/// `datawal-core`.
pub fn write_append_fsync(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    f.write_all(content)?;
    f.sync_all()?;
    Ok(())
}

/// Atomic rename: rename then fsync the destination parent directory.
pub fn rename_atomic(from: &Path, to: &Path) -> anyhow::Result<()> {
    fs::rename(from, to)?;
    if let Some(parent) = to.parent() {
        fsync_dir(parent)?;
    }
    Ok(())
}

/// fsync a directory inode (POSIX).
pub fn fsync_dir(dir: &Path) -> anyhow::Result<()> {
    let f = File::open(dir)?;
    #[cfg(unix)]
    f.sync_all()?;
    #[cfg(not(unix))]
    let _ = f;
    Ok(())
}

/// Create parent directories if needed, then [`write_once`].
pub fn write_once_with_parents(path: &Path, content: &[u8]) -> anyhow::Result<bool> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    write_once(path, content)
}
