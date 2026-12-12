//! File-mode semantics of the write_atomic family.
//!
//! Unix-only by nature (modes, umask, fchmod). The process-global umask is
//! mutated in-test, so every test that asserts an umask-dependent mode
//! holds `UMASK_LOCK`, which serializes those tests against each other.
//! Tests that assert umask-*immune* behavior (fchmod'd modes) do not need
//! the lock.
//!
//! `umask(2)` is declared directly as an `extern "C"` symbol instead of
//! pulling in the `libc` crate: the dependency tree stays std-only and the
//! lib crate's `#![forbid(unsafe_code)]` is untouched (this is a separate
//! integration-test crate). `mode_t` is `u16` on macOS/BSD, `u32` on Linux.

#![cfg(unix)]

use std::error::Error as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};

use safeatomic_rs::{write_atomic, write_atomic_preserving, write_atomic_with_mode};

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
extern "C" {
    fn umask(mask: u16) -> u16;
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
extern "C" {
    fn umask(mask: u32) -> u32;
}

/// Platform-correct `umask(2)` call. Safe by contract: umask never fails.
fn raw_umask(mask: u32) -> u32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    let old = unsafe { umask(mask as u16) as u32 };
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    let old = unsafe { umask(mask) };
    old & 0o7777
}

static UMASK_LOCK: Mutex<()> = Mutex::new(());

/// Sets the process umask and restores the previous one on drop.
/// Holds `UMASK_LOCK` for its lifetime so umask-sensitive tests do not
/// race each other. Poisoning is ignored: the guard always restores.
struct UmaskGuard {
    _serial: MutexGuard<'static, ()>,
    old: u32,
}

impl UmaskGuard {
    fn set(mask: u32) -> Self {
        let serial = UMASK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = raw_umask(mask);
        Self {
            _serial: serial,
            old,
        }
    }
}

impl Drop for UmaskGuard {
    fn drop(&mut self) {
        raw_umask(self.old);
    }
}

// ---------------------------------------------------------------- scratch

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// Unique temp dir, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "safeatomic-rs-modes-{}-{}-{}",
            std::process::id(),
            n,
            tag
        ));
        fs::create_dir_all(&dir).expect("can create scratch dir");
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path)
        .expect("file exists")
        .permissions()
        .mode()
        & 0o7777
}

// ------------------------------------------------------------------ tests

/// The core promise: a requested mode survives ANY umask. Under `umask
/// 0o077` (which would shave every group/other bit off an `open(2)` mode),
/// `write_atomic_with_mode` must still land exactly on the requested bits —
/// 0644 included, i.e. the fchmod re-grants what the umask removed.
#[test]
fn with_mode_honors_exact_mode_under_restrictive_umask() {
    let s = Scratch::new("restrictive");
    let _umask = UmaskGuard::set(0o077);

    let key = s.path("secret.key");
    write_atomic_with_mode(&key, b"private\n", 0o600).unwrap();
    assert_eq!(mode_of(&key), 0o600);
    assert_eq!(fs::read(&key).unwrap(), b"private\n");

    let conf = s.path("public.conf");
    write_atomic_with_mode(&conf, b"shared\n", 0o644).unwrap();
    assert_eq!(mode_of(&conf), 0o644);
    assert_eq!(fs::read(&conf).unwrap(), b"shared\n");
}

/// Symmetric case: under `umask 0o000` the requested mode must not be
/// widened either — the mode is what was asked for, nothing else.
#[test]
fn with_mode_is_exact_under_permissive_umask() {
    let s = Scratch::new("permissive");
    let _umask = UmaskGuard::set(0o000);

    let key = s.path("secret.key");
    write_atomic_with_mode(&key, b"private\n", 0o600).unwrap();
    assert_eq!(mode_of(&key), 0o600);

    let grp = s.path("group.conf");
    write_atomic_with_mode(&grp, b"team\n", 0o640).unwrap();
    assert_eq!(mode_of(&grp), 0o640);
}

/// Pinned as documented: plain `write_atomic` follows the umask
/// (`0o666 & !umask`), the `fs::write`-compatible default.
#[test]
fn plain_write_atomic_mode_follows_umask_as_documented() {
    let s = Scratch::new("plain-umask");

    {
        let _umask = UmaskGuard::set(0o077);
        let f = s.path("restrictive.bin");
        write_atomic(&f, b"x\n").unwrap();
        assert_eq!(mode_of(&f), 0o600);
    }
    {
        let _umask = UmaskGuard::set(0o022);
        let f = s.path("default.bin");
        write_atomic(&f, b"x\n").unwrap();
        assert_eq!(mode_of(&f), 0o644);
    }
}

/// The netfurca #503 footgun, pinned as documented: plain `write_atomic`
/// overwriting a 0600 destination replaces its mode with `0o666 & !umask`
/// — under a 022 umask the secret becomes world-readable. Use
/// `write_atomic_preserving` / `write_atomic_with_mode` to avoid this.
#[test]
fn plain_write_atomic_replaces_destination_mode_as_documented() {
    let s = Scratch::new("clobber");
    let _umask = UmaskGuard::set(0o022);

    let token = s.path("token");
    write_atomic_with_mode(&token, b"v1\n", 0o600).unwrap();
    assert_eq!(mode_of(&token), 0o600);

    write_atomic(&token, b"v2\n").unwrap();
    assert_eq!(mode_of(&token), 0o644, "documented clobber: mode != 0600");
    assert_eq!(fs::read(&token).unwrap(), b"v2\n");
}

/// `write_atomic_preserving` keeps the destination's mode across an
/// overwrite — the "replace does not touch perms" expectation. Mode
/// changes are picked up dynamically, not hardcoded.
///
/// No umask lock needed: both the 0600 creation (with_mode) and the
/// preserving swap go through fchmod, so the result is umask-immune by
/// construction.
#[test]
fn preserving_keeps_existing_destination_mode() {
    let s = Scratch::new("preserve");

    let key = s.path("id_ed25519");
    write_atomic_with_mode(&key, b"old\n", 0o600).unwrap();

    write_atomic_preserving(&key, b"new\n").unwrap();
    assert_eq!(mode_of(&key), 0o600, "0600 must survive the swap");
    assert_eq!(fs::read(&key).unwrap(), b"new\n");

    fs::set_permissions(&key, fs::Permissions::from_mode(0o640)).unwrap();
    write_atomic_preserving(&key, b"newer\n").unwrap();
    assert_eq!(mode_of(&key), 0o640, "current mode, not a fixed one");
    assert_eq!(fs::read(&key).unwrap(), b"newer\n");
}

/// When the destination is missing, preserving behaves like plain
/// `write_atomic`: fresh file at `0o666 & !umask`.
#[test]
fn preserving_missing_destination_behaves_like_plain() {
    let s = Scratch::new("preserve-missing");
    let _umask = UmaskGuard::set(0o022);

    let fresh = s.path("fresh.conf");
    write_atomic_preserving(&fresh, b"hi\n").unwrap();
    assert_eq!(mode_of(&fresh), 0o644);
    assert_eq!(fs::read(&fresh).unwrap(), b"hi\n");
}

/// Stale-tmp-proofness: a tmp file left over from a crashed run is NOT
/// silently truncated and reused (that would leak the stale tmp's mode).
/// `with_mode` fails loudly and leaves the destination untouched.
#[test]
fn with_mode_refuses_to_reuse_stale_tmp() {
    let s = Scratch::new("stale");

    let token = s.path("token");
    write_atomic_with_mode(&token, b"v1\n", 0o600).unwrap();

    fs::write(token.with_extension("tmp"), b"leftover\n").unwrap();

    let err = write_atomic_with_mode(&token, b"v2\n", 0o644)
        .expect_err("stale tmp must fail the O_EXCL create");
    assert!(
        matches!(err, safeatomic_rs::Error::CreateTmp { .. }),
        "stale tmp must classify as CreateTmp, got {err:?}"
    );
    let io = err
        .source()
        .and_then(|e| e.downcast_ref::<std::io::Error>())
        .expect("io error source");
    assert_eq!(io.kind(), std::io::ErrorKind::AlreadyExists);

    assert_eq!(fs::read(&token).unwrap(), b"v1\n", "destination untouched");
    assert_eq!(mode_of(&token), 0o600);
    assert!(
        token.with_extension("tmp").exists(),
        "stale tmp is left for the operator, not destroyed"
    );
}

/// Regression pin for the shared-core refactor: plain behavior (content,
/// overwrite, write_once) is unchanged.
#[test]
fn write_atomic_roundtrip_and_write_once_unchanged() {
    let s = Scratch::new("roundtrip");

    let f = s.path("data.bin");
    write_atomic(&f, b"first\n").unwrap();
    write_atomic(&f, b"second\n").unwrap();
    assert_eq!(fs::read(&f).unwrap(), b"second\n");

    let once = s.path("once.bin");
    assert!(safeatomic_rs::write_once(&once, b"a\n").unwrap());
    assert!(!safeatomic_rs::write_once(&once, b"b\n").unwrap());
    assert_eq!(fs::read(&once).unwrap(), b"a\n");
}
