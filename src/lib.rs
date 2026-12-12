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
//! ## Supported targets
//!
//! Linux and macOS. The unix code paths are generic POSIX, so other
//! Unix-likes are expected to work, but they are neither tested nor
//! supported. Non-Unix platforms get a reduced, best-effort build (no
//! mode-aware variants, directory fsync is a no-op) and no durability
//! promises beyond what the platform itself provides.
//!
//! ## Dependencies
//!
//! `std` only. No async runtime. No domain crates. (`anyhow` and
//! `tempfile` exist as dev-dependencies only, for examples and tests.)
//!
//! ## Functions
//!
//! - [`write_atomic`]            tmp + fsync + rename + fsync parent dir
//! - [`write_atomic_with_mode`]  as `write_atomic` but the file gets an exact
//!   mode, immune to the umask (unix)
//! - [`write_atomic_preserving`] as `write_atomic` but reuses the existing
//!   destination's mode when there is one (unix)
//! - [`write_once`]              `O_CREAT | O_EXCL` create-or-refuse (in
//!   place — not crash-atomic; see its docs)
//! - [`write_append_fsync`]      `OpenOptions` create+append + fsync (raw)
//! - [`rename_atomic`]           rename + fsync parent dir
//! - [`fsync_dir`]               fsync a directory inode
//! - [`write_once_with_parents`] `mkdir -p` then [`write_once`]
//!
//! ## The `write_atomic` contract
//!
//! ### Durability order
//!
//! Every `write_atomic*` variant performs, always, with no opt-out:
//!
//! 1. write the tmp file (unique name in the destination's own directory),
//! 2. `fsync` the tmp file,
//! 3. `rename` the tmp file onto the destination,
//! 4. `fsync` the destination's parent directory.
//!
//! After a successful `write_atomic*` call, callers never need to fsync
//! the directory themselves.
//!
//! ### What each phase failure leaves behind
//!
//! | Failing step | `Error` variant | Destination | Tmp file |
//! |---|---|---|---|
//! | tmp create (`write_atomic*` family) | [`Error::CreateTmp`] | untouched | — (nothing was created) |
//! | `stat` of the destination (`write_atomic_preserving`) | [`Error::Stat`] | untouched | — (stat runs first) |
//! | `write_all` — e.g. `ENOSPC` | [`Error::Write`] | untouched, old bytes intact | removed (best-effort) |
//! | tmp `fsync` | [`Error::FsyncTmp`] | untouched | removed (best-effort) |
//! | `rename` — e.g. `EXDEV` | [`Error::Rename`] | untouched | removed (best-effort) |
//! | parent-dir `fsync` | [`Error::FsyncDir`] | **replaced and visible** | already renamed away |
//!
//! The ENOSPC row is the load-bearing example: on a full filesystem the
//! content write fails, the destination keeps its old bytes (the rename
//! never ran), the half-written tmp file is removed, and the error arrives
//! classified — [`Error::Write`] with `source().raw_os_error() == Some(28)`
//! (`ENOSPC`) on Linux. Quota-limited tmpfs mounts report the same
//! out-of-space condition as `EDQUOT` (`Some(122)`) instead; both are
//! `Write`-phase failures with identical on-disk guarantees.
//!
//! Tmp removal on failure is **best-effort**: if `remove_file` itself
//! fails, that is silently tolerated, because the primary error must
//! always be what the caller sees. Orphan tmp files therefore originate
//! only from hard crashes — and never block a retry, because the suffix
//! retry routes around names that already exist.
//!
//! The one exception to "destination untouched on error": when the
//! parent-directory fsync fails, the rename has already succeeded — the
//! new content **is** visible at the destination, but the crash-durability
//! of the rename is **not** confirmed. The error is re-raised so the
//! caller can decide what that trade means for it.
//!
//! ### What `write_atomic_preserving` preserves
//!
//! Exactly the permission bits (`mode & 0o7777`). **Not** the owner or
//! group, **not** extended attributes, **not** the mtime. The mode is
//! read with `metadata`, which **follows symlinks**. A missing destination
//! is not an error: the call behaves like plain [`write_atomic`] (fresh
//! file at `0o666 & !umask`).
//!
//! ### Same-directory tmp is a contract
//!
//! The tmp file always lives in the destination's own directory, so
//! `rename(2)` never crosses a filesystem mount: `EXDEV` is avoided by
//! construction. If one is ever observed anyway (e.g. the mount table
//! changed mid-flight), it surfaces as [`Error::Rename`] with
//! `source().raw_os_error() == Some(18)` on Linux, macOS and the BSDs —
//! `std::io::ErrorKind::CrossesDevices` is deliberately not used, as it
//! is stable only since Rust 1.85, above this crate's 1.75 MSRV.
//!
//! See [`Error`] for the general classification contract: the variant
//! names the phase that failed; the errno classifies *why*, via
//! `source().raw_os_error()` or `source().kind()`.
//!
//! ## File modes
//!
//! [`write_atomic`] creates its tmp file with the default open mode, so a
//! freshly created file gets mode `0o666 & !umask`, and the rename carries
//! that mode onto the destination — **even when the destination already
//! exists**. Overwriting a `0600` secret with the default umask therefore
//! silently makes it world-readable. Use [`write_atomic_with_mode`] to pick
//! the exact mode, or [`write_atomic_preserving`] to keep the destination's
//! current mode.

#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::Write;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

/// Crate result alias: every public fallible function returns this.
pub type Result<T> = std::result::Result<T, Error>;

/// Typed crate error: the variant names the **phase that failed**, the
/// carried `io::Error` says **why**.
///
/// # Classification contract
///
/// - The variant is the phase — which documented step of the operation
///   failed. It is decided at the call site, never inferred from the
///   errno.
/// - The `source` is the raw [`std::io::Error`], preserved untouched.
///   Classify the cause through `source.raw_os_error()` (the errno on
///   unix) or `source.kind()`. For example a full filesystem under
///   [`Error::Write`] shows `source.raw_os_error() == Some(28)`
///   (`ENOSPC` on Linux).
/// - `EXDEV` (a rename crossing filesystems) surfaces as
///   [`Error::Rename`] with `source.raw_os_error() == Some(18)` on
///   Linux, macOS and the BSDs. `std::io::ErrorKind::CrossesDevices`
///   is deliberately **not** used: it is stable only since Rust 1.85,
///   above this crate's 1.75 MSRV.
///
/// # Path fields
///
/// `path` always names the caller's destination — including when
/// `write_once_with_parents` fails at its `mkdir -p` step (the errno then
/// explains that it was the parent directory that could not be created).
/// The exceptions are [`Error::Rename`], whose `from` is the internal
/// tmp file when the failure happens inside the `write_atomic*` family,
/// and [`Error::FsyncDir`], whose `dir` is the directory being fsynced.
#[derive(Debug)]
pub enum Error {
    /// Creating a file failed. Depending on the operation: the tmp file
    /// (`write_atomic*` family), the destination itself (`write_once`'s
    /// direct `O_CREAT | O_EXCL` create, or `write_append_fsync`'s
    /// create-or-open step), or the parent directory creation
    /// (`write_once_with_parents`; `path` still names the caller's
    /// destination).
    CreateTmp {
        path: PathBuf,
        source: std::io::Error,
    },
    /// `write_all` of the content failed (onto the tmp file in the
    /// `write_atomic*` family, onto the destination elsewhere).
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    /// `fsync` (`sync_all`) of the written file failed: the tmp file in
    /// the `write_atomic*` family, the destination elsewhere.
    FsyncTmp {
        path: PathBuf,
        source: std::io::Error,
    },
    /// `rename` failed. In the `write_atomic*` family, `from` is the
    /// tmp file; in [`rename_atomic`], `from` is the caller's source.
    Rename {
        from: PathBuf,
        to: PathBuf,
        source: std::io::Error,
    },
    /// `fsync` of a directory failed — in `write_atomic*` this is the
    /// only phase where the destination was **already replaced** when
    /// the error is raised (crash-durability of the rename is then not
    /// confirmed).
    FsyncDir {
        dir: PathBuf,
        source: std::io::Error,
    },
    /// `stat`/`metadata` of the destination failed
    /// (`write_atomic_preserving` reading the current mode).
    Stat {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::CreateTmp { path, source } => {
                write!(f, "create failed for {path:?}: {source}")
            }
            Error::Write { path, source } => {
                write!(f, "write failed for {path:?}: {source}")
            }
            Error::FsyncTmp { path, source } => {
                write!(f, "fsync of the written file failed for {path:?}: {source}")
            }
            Error::Rename { from, to, source } => {
                write!(f, "rename failed from {from:?} to {to:?}: {source}")
            }
            Error::FsyncDir { dir, source } => {
                write!(f, "directory fsync failed for {dir:?}: {source}")
            }
            Error::Stat { path, source } => {
                write!(f, "stat failed for {path:?}: {source}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::CreateTmp { source, .. }
            | Error::Write { source, .. }
            | Error::FsyncTmp { source, .. }
            | Error::Rename { source, .. }
            | Error::FsyncDir { source, .. }
            | Error::Stat { source, .. } => Some(source),
        }
    }
}

/// Write content atomically: write to a tmp file, fsync, rename, fsync
/// parent dir.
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
///
/// The tmp file is named `.{file name}.tmp` in the destination's own
/// directory and created with `O_CREAT | O_EXCL`: a stale tmp left by a
/// crashed run is never truncated or reused — the create transparently
/// retries with a numeric suffix (`.{file name}.tmp.1`, `.2`, … up to
/// `.64`; exhausting them is a `CreateTmp` error). On failure before the
/// rename the tmp file written by this call is removed best-effort, so a
/// retry is never blocked. See the crate-level contract.
///
/// Failure phases: [`Error::CreateTmp`], [`Error::Write`],
/// [`Error::FsyncTmp`], [`Error::Rename`], [`Error::FsyncDir`]. See
/// [`Error`] for the classification contract.
///
/// ```
/// # use tempfile::TempDir;
/// let dir = TempDir::new().unwrap();
/// let path = dir.path().join("app.conf");
/// safeatomic_rs::write_atomic(&path, b"key = value\n")?;
/// assert_eq!(std::fs::read(&path).unwrap(), b"key = value\n");
/// # Ok::<(), safeatomic_rs::Error>(())
/// ```
pub fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    write_atomic_impl(path, content, None)
}

/// Write content atomically with an exact file mode (unix).
///
/// The tmp file is opened with `O_CREAT | O_EXCL` at the requested mode and
/// then `fchmod`ed through the same fd **before any bytes are written**, so:
///
/// - the umask cannot shave bits off the requested mode (plain `open(2)`
///   modes are always `mode & !umask`);
/// - a stale tmp file left over from a crashed run is **never** reused or
///   truncated (its old mode would leak onto the destination): the `O_EXCL`
///   create routes around it via the numeric-suffix retry and leaves it
///   untouched for the operator;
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
///
/// Failure phases: as [`write_atomic`] ([`Error::CreateTmp`],
/// [`Error::Write`], [`Error::FsyncTmp`], [`Error::Rename`],
/// [`Error::FsyncDir`]).
///
/// ```
/// # #[cfg(unix)]
/// # fn main() -> Result<(), safeatomic_rs::Error> {
/// use std::os::unix::fs::PermissionsExt;
/// # use tempfile::TempDir;
///
/// let dir = TempDir::new().unwrap();
/// let key = dir.path().join("secret.key");
/// safeatomic_rs::write_atomic_with_mode(&key, b"tok\n", 0o600)?;
/// let mode = std::fs::metadata(&key).unwrap().permissions().mode() & 0o7777;
/// assert_eq!(mode, 0o600);
/// # Ok(())
/// # }
/// # #[cfg(not(unix))]
/// # fn main() {}
/// ```
#[cfg(unix)]
pub fn write_atomic_with_mode(path: &Path, content: &[u8], mode: u32) -> Result<()> {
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
///
/// Failure phases: as [`write_atomic`], plus [`Error::Stat`] when reading
/// the current mode fails (an absent destination is *not* an error — it
/// simply behaves like [`write_atomic`]).
///
/// ```
/// # #[cfg(unix)]
/// # fn main() -> Result<(), safeatomic_rs::Error> {
/// use std::os::unix::fs::PermissionsExt;
/// # use tempfile::TempDir;
///
/// let dir = TempDir::new().unwrap();
/// let key = dir.path().join("id_ed25519");
/// safeatomic_rs::write_atomic_with_mode(&key, b"old\n", 0o600)?;
/// safeatomic_rs::write_atomic_preserving(&key, b"new\n")?;
/// let mode = std::fs::metadata(&key).unwrap().permissions().mode() & 0o7777;
/// assert_eq!(mode, 0o600, "the 0600 survived the swap");
/// # Ok(())
/// # }
/// # #[cfg(not(unix))]
/// # fn main() {}
/// ```
#[cfg(unix)]
pub fn write_atomic_preserving(path: &Path, content: &[u8]) -> Result<()> {
    let mode = match fs::metadata(path) {
        Ok(md) => Some(md.permissions().mode() & 0o7777),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(source) => {
            return Err(Error::Stat {
                path: path.to_path_buf(),
                source,
            })
        }
    };
    write_atomic_impl(path, content, mode)
}

/// Shared write core: unique same-dir tmp (`O_CREAT | O_EXCL`,
/// suffix-retried) -> fsync tmp -> rename -> fsync parent dir.
///
/// `mode: Some(m)` selects the umask-immune `O_CREAT | O_EXCL` + `fchmod`
/// tmp open; `None` creates the tmp with the default open mode
/// (`0o666 & !umask`). Both go through `O_EXCL`: a stale tmp from a
/// crashed run is never truncated or reused — the attempt retries with a
/// numeric suffix instead.
///
/// Cleanup contract: on `Write`, `FsyncTmp` or `Rename` failure the tmp
/// file created by *this* call is removed best-effort; a cleanup failure
/// is silently tolerated so the **primary error is always what the
/// caller sees**. Orphan tmps therefore survive hard crashes only, and
/// never block a retry (the suffix retry routes around them). On
/// `FsyncDir` failure the tmp was already renamed away: the destination
/// is visible and the error is re-raised (see the crate-level contract).
fn write_atomic_impl(path: &Path, content: &[u8], mode: Option<u32>) -> Result<()> {
    let tmp_base = tmp_name(path).ok_or_else(|| Error::CreateTmp {
        path: path.to_path_buf(),
        source: std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path has no file name component to build a tmp name from",
        ),
    })?;
    let (tmp, mut f) = create_tmp(&tmp_base, mode).map_err(|source| Error::CreateTmp {
        path: path.to_path_buf(),
        source,
    })?;
    if let Err(source) = f.write_all(content) {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(Error::Write {
            path: path.to_path_buf(),
            source,
        });
    }
    if let Err(source) = f.sync_all() {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(Error::FsyncTmp {
            path: path.to_path_buf(),
            source,
        });
    }
    drop(f);
    if let Err(source) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(Error::Rename {
            from: tmp,
            to: path.to_path_buf(),
            source,
        });
    }
    if let Some(parent) = path.parent() {
        fsync_dir(parent)?;
    }
    Ok(())
}

/// Base tmp path for `path`: `.{full file name}.tmp` **in the same
/// directory** as the destination. The full file name is preserved (no
/// extension replacement), so `a.conf` and `a.txt` never share a tmp
/// name; same-directory placement makes `EXDEV` impossible by
/// construction. `None` when `path` has no file name component (e.g. `/`).
fn tmp_name(path: &Path) -> Option<PathBuf> {
    let mut name = OsString::from(".");
    name.push(path.file_name()?);
    name.push(".tmp");
    Some(path.parent()?.join(name))
}

/// Number of numeric-suffix retries when the base tmp name already
/// exists: `.name.tmp.1`, `.name.tmp.2`, … `.name.tmp.64`.
const MAX_TMP_ATTEMPTS: u32 = 64;

/// `O_CREAT | O_EXCL` create of the tmp file, retrying `base` with
/// numeric suffixes (`.1` … `.MAX_TMP_ATTEMPTS`) while the name is taken.
/// Returns the candidate actually created plus its handle. A stale base
/// tmp is never opened, truncated, or removed — it is routed around and
/// left for the operator. Non-`AlreadyExists` failures return immediately.
fn create_tmp(base: &Path, mode: Option<u32>) -> std::io::Result<(PathBuf, File)> {
    let mut exhausted_err = None;
    for attempt in 0..=MAX_TMP_ATTEMPTS {
        let candidate = if attempt == 0 {
            base.to_path_buf()
        } else {
            let mut suffixed = base.as_os_str().to_os_string();
            suffixed.push(format!(".{attempt}"));
            PathBuf::from(suffixed)
        };
        match open_tmp_exclusive(&candidate, mode) {
            Ok(f) => return Ok((candidate, f)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                exhausted_err = Some(err)
            }
            Err(err) => return Err(err),
        }
    }
    Err(exhausted_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::AlreadyExists, "all tmp names exhausted")
    }))
}

#[cfg(unix)]
fn open_tmp_exclusive(candidate: &Path, mode: Option<u32>) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    if let Some(mode) = mode {
        opts.mode(mode);
    }
    let f = opts.open(candidate)?;
    if let Some(mode) = mode {
        // `.mode()` alone is still reduced by the umask, hence the fchmod
        // through the same fd — before any bytes are written, so the tmp
        // file is never momentarily more permissive than requested.
        if let Err(err) = f.set_permissions(Permissions::from_mode(mode)) {
            drop(f);
            // The file was created by this call under O_EXCL, so removing
            // it here cannot touch a stale tmp.
            let _ = fs::remove_file(candidate);
            return Err(err);
        }
    }
    Ok(f)
}

#[cfg(not(unix))]
fn open_tmp_exclusive(candidate: &Path, mode: Option<u32>) -> std::io::Result<File> {
    debug_assert!(
        mode.is_none(),
        "mode-aware variants are unix-only; this path is unreachable there"
    );
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(candidate)
}

/// Create a file with `O_CREAT | O_EXCL` and write content — create or
/// refuse, never overwrite.
///
/// Returns `Ok(true)` if this call created the file and wrote the content,
/// `Ok(false)` if `path` already existed: an existing file is never opened,
/// truncated, or touched at all (the `O_CREAT | O_EXCL` create fails before
/// any `write(2)` happens). The race is closed by the kernel — concurrent
/// `write_once` calls have exactly one winner.
///
/// The content is fsynced (`sync_all` on the new fd) before returning.
/// The parent directory is **not** fsynced here.
///
/// **This is not crash-atomic.** The destination is written directly —
/// there is no tmp file and no rename — so a crash mid-write can leave a
/// **partial file** at `path`, and because the name then exists, later
/// `write_once` calls will report it as already-created. Callers that need
/// crash-atomic create-or-fail semantics must compose [`write_atomic`]
/// with their own marker semantics.
///
/// **No implicit parent-directory creation**: a missing parent is an
/// [`Error::CreateTmp`] error (the `io::Error` source carries `ENOENT`)
/// and creates no directories as a side effect. Use
/// [`write_once_with_parents`] for the `mkdir -p` behavior.
///
/// Failure phases: [`Error::CreateTmp`] (any create failure other than
/// `AlreadyExists`; `path` is the destination itself — there is no tmp
/// file here), [`Error::Write`], [`Error::FsyncTmp`].
///
/// ```
/// # use tempfile::TempDir;
/// let dir = TempDir::new().unwrap();
/// let path = dir.path().join("first-use.lock");
/// assert!(safeatomic_rs::write_once(&path, b"v1\n")?);
/// assert!(!safeatomic_rs::write_once(&path, b"v2\n")?);
/// assert_eq!(std::fs::read(&path).unwrap(), b"v1\n");
/// # Ok::<(), safeatomic_rs::Error>(())
/// ```
pub fn write_once(path: &Path, content: &[u8]) -> Result<bool> {
    let mut f = match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(f) => f,
        Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(source) => {
            return Err(Error::CreateTmp {
                path: path.to_path_buf(),
                source,
            })
        }
    };
    f.write_all(content).map_err(|source| Error::Write {
        path: path.to_path_buf(),
        source,
    })?;
    f.sync_all().map_err(|source| Error::FsyncTmp {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(true)
}

/// Append content and fsync.
///
/// This is a **primitive**: it appends bytes and calls `sync_all`. It does
/// **not** provide record framing, checksums, recovery, or transactional
/// semantics. For framed append-only logs use a higher-level layer such as
/// `datawal-core`.
///
/// Failure phases: [`Error::CreateTmp`] (create-or-open of the destination),
/// [`Error::Write`], [`Error::FsyncTmp`].
///
/// ```
/// # use tempfile::TempDir;
/// let dir = TempDir::new().unwrap();
/// let log = dir.path().join("events.log");
/// safeatomic_rs::write_append_fsync(&log, b"line 1\n")?;
/// safeatomic_rs::write_append_fsync(&log, b"line 2\n")?;
/// assert_eq!(std::fs::read(&log).unwrap(), b"line 1\nline 2\n");
/// # Ok::<(), safeatomic_rs::Error>(())
/// ```
pub fn write_append_fsync(path: &Path, content: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|source| Error::CreateTmp {
            path: path.to_path_buf(),
            source,
        })?;
    f.write_all(content).map_err(|source| Error::Write {
        path: path.to_path_buf(),
        source,
    })?;
    f.sync_all().map_err(|source| Error::FsyncTmp {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(())
}

/// Atomic rename: rename then fsync the destination parent directory.
///
/// Failure phases: [`Error::Rename`] (with the caller's `from`/`to`),
/// [`Error::FsyncDir`].
///
/// ```
/// # use tempfile::TempDir;
/// let dir = TempDir::new().unwrap();
/// let src = dir.path().join("draft");
/// let dst = dir.path().join("release");
/// std::fs::write(&src, b"final\n").unwrap();
/// safeatomic_rs::rename_atomic(&src, &dst)?;
/// assert!(!src.exists() && dst.exists());
/// assert_eq!(std::fs::read(&dst).unwrap(), b"final\n");
/// # Ok::<(), safeatomic_rs::Error>(())
/// ```
pub fn rename_atomic(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to).map_err(|source| Error::Rename {
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        source,
    })?;
    if let Some(parent) = to.parent() {
        fsync_dir(parent)?;
    }
    Ok(())
}

/// fsync a directory inode (POSIX).
///
/// Failure phase: [`Error::FsyncDir`] (open of the directory counts as part
/// of the same phase).
///
/// ```
/// # use tempfile::TempDir;
/// let dir = TempDir::new().unwrap();
/// safeatomic_rs::fsync_dir(dir.path())?;
/// # Ok::<(), safeatomic_rs::Error>(())
/// ```
pub fn fsync_dir(dir: &Path) -> Result<()> {
    let f = File::open(dir).map_err(|source| Error::FsyncDir {
        dir: dir.to_path_buf(),
        source,
    })?;
    #[cfg(unix)]
    f.sync_all().map_err(|source| Error::FsyncDir {
        dir: dir.to_path_buf(),
        source,
    })?;
    #[cfg(not(unix))]
    let _ = f;
    Ok(())
}

/// Create parent directories if needed, then [`write_once`].
///
/// Failure phases: [`Error::CreateTmp`] (the `mkdir -p` step; `path` names
/// the caller's destination), then whatever [`write_once`] can report.
///
/// ```
/// # use tempfile::TempDir;
/// let dir = TempDir::new().unwrap();
/// let deep = dir.path().join("nested/dir/state.bin");
/// assert!(safeatomic_rs::write_once_with_parents(&deep, b"deep\n")?);
/// assert!(!safeatomic_rs::write_once_with_parents(&deep, b"again\n")?);
/// assert_eq!(std::fs::read(&deep).unwrap(), b"deep\n");
/// # Ok::<(), safeatomic_rs::Error>(())
/// ```
pub fn write_once_with_parents(path: &Path, content: &[u8]) -> Result<bool> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| Error::CreateTmp {
            path: path.to_path_buf(),
            source,
        })?;
    }
    write_once(path, content)
}
