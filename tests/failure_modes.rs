//! Failure-mode and tmp-lifecycle suite.
//!
//! Covers:
//!
//! * the real `ENOSPC` path against the per-phase failure contract: a
//!   `/dev/shm` (tmpfs) subdirectory is filled until writes refuse,
//!   pinning the `Write` phase classification, destination preservation,
//!   and tmp cleanup. The fill-a-tmpfs technique is adapted from the
//!   disk-full test in the framed-log crate `datawal`.
//! * the stale-tmp suffix retry, the tmp-name collision regression, and
//!   the suffix-exhaustion bound.
//!
//! Linux-gated: the ENOSPC scenario relies on a controllable `/dev/shm`
//! tmpfs. On other targets this file compiles to nothing. Even on Linux
//! the ENOSPC test skips itself with a logged reason when `/dev/shm` is
//! missing or unwritable, so an absent run is distinguishable from a
//! silent skip.

#![cfg(target_os = "linux")]

use std::error::Error as _;
use std::fs;
use std::path::{Path, PathBuf};

use safeatomic_rs::{write_atomic, Error};

/// Owned `/dev/shm` working directory with best-effort cleanup — also on
/// panic, so a failed assertion cannot leave `/dev/shm` full and poison
/// later tests on the same host.
struct TmpfsGuard(PathBuf);

impl Drop for TmpfsGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Fresh subdirectory of `/dev/shm` owned by this test, or `None` to
/// skip (reason logged to stderr).
fn shm_test_dir(tag: &str) -> Option<TmpfsGuard> {
    let shm = Path::new("/dev/shm");
    if !shm.is_dir() {
        eprintln!("skip: /dev/shm not present on this host");
        return None;
    }
    let unique = format!(
        "safeatomic-rs-failure-modes-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
        tag
    );
    let probe = shm.join(unique);
    if let Err(e) = fs::create_dir_all(&probe) {
        eprintln!("skip: /dev/shm subdirectory not creatable: {e}");
        return None;
    }
    Some(TmpfsGuard(probe))
}

/// ENOSPC during the content write must classify as `Write`, keep the
/// destination's old bytes (the rename never ran), and remove the tmp
/// file this call created.
#[test]
fn enospc_classifies_as_write_preserves_destination_and_cleans_tmp() {
    let Some(scratch) = shm_test_dir("enospc") else {
        return;
    };
    let dir = &scratch.0;

    // Destination with old content, created before the fs is filled.
    let victim = dir.join("victim.bin");
    fs::write(&victim, b"OLD CONTENT").expect("pre-create destination on tmpfs");

    // Fill /dev/shm with 1 MiB files until the filesystem refuses.
    // The 16 GiB cap only guards a hypothetical host with an absurdly
    // large tmpfs: such a host skips the scenario with a logged
    // reason instead of failing. This mirrors datawal's proven
    // disk_full technique — GitHub runners ship an ~8 GiB /dev/shm
    // and reach real ENOSPC well inside the cap.
    let filler_dir = dir.join("filler");
    fs::create_dir_all(&filler_dir).expect("create filler dir");
    let chunk = vec![0xa5u8; 1 << 20];
    let mut written: usize = 0;
    loop {
        written += 1;
        if written > 16 * 1024 {
            eprintln!(
                "skip: wrote {} GiB of filler to /dev/shm without ENOSPC — \
                 this host's tmpfs is larger than the automatic scenario \
                 supports; run the same assertions against a dedicated \
                 small tmpfs mount instead",
                written / 1024
            );
            return;
        }
        let filler = filler_dir.join(format!("f{written:04}"));
        if fs::write(&filler, &chunk).is_err() {
            let _ = fs::remove_file(&filler);
            break;
        }
    }

    // Free ~3 MiB: enough slack to create one fresh inode (the tmp file
    // and its directory entry), nowhere near enough for the 8 MiB
    // payload below. The write must therefore fail in the Write phase,
    // not at create.
    for k in written.saturating_sub(3)..written {
        let _ = fs::remove_file(filler_dir.join(format!("f{k:04}")));
    }

    let payload = vec![0u8; 8 << 20];
    let err = write_atomic(&victim, &payload)
        .expect_err("write_atomic must fail with ENOSPC on a full tmpfs");

    assert!(
        matches!(err, Error::Write { .. }),
        "ENOSPC during the content write must classify as Write, got {err:?}"
    );
    let io = err
        .source()
        .and_then(|e| e.downcast_ref::<std::io::Error>())
        .expect("io error source");
    assert!(
        matches!(io.raw_os_error(), Some(28) | Some(122)),
        "source errno must be ENOSPC (28) or, on a quota-limited tmpfs, \
         EDQUOT (122); got kind {:?}",
        io.kind()
    );

    assert_eq!(
        fs::read(&victim).expect("destination must still exist"),
        b"OLD CONTENT",
        "destination preserved: the rename never ran"
    );

    // Best-effort cleanup worked: no .victim.bin.tmp* survived.
    for entry in fs::read_dir(dir).expect("read work dir") {
        let name = entry.expect("dir entry").file_name();
        let name = name.to_string_lossy();
        assert!(
            !name.starts_with(".victim.bin.tmp"),
            "tmp cleanup failed, orphan left behind: {name}"
        );
    }
}

/// A stale tmp from a crashed run never blocks a retry: the `O_EXCL`
/// create takes the numeric suffix and the stale original survives
/// untouched.
#[test]
fn stale_tmp_forces_suffix_retry() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("data.conf");

    write_atomic(&path, b"v1\n").expect("first write");
    let stale = tmp.path().join(".data.conf.tmp");
    fs::write(&stale, b"leftover\n").expect("plant stale tmp");

    write_atomic(&path, b"v2\n").expect("retry must succeed via .data.conf.tmp.1");
    assert_eq!(fs::read(&path).unwrap(), b"v2\n");
    assert_eq!(
        fs::read(&stale).unwrap(),
        b"leftover\n",
        "stale original left for the operator"
    );
}

/// Collision regression: the 0.2 tmp name was `path.with_extension("tmp")`,
/// so `a.conf` and `a.txt` mapped to the SAME tmp (`a.tmp`). The full-name
/// scheme gives same-stem files distinct tmp namespaces: with both stale
/// base tmps planted, both writes still succeed independently.
#[test]
fn same_stem_files_keep_distinct_tmp_names() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let a_conf = tmp.path().join("a.conf");
    let a_txt = tmp.path().join("a.txt");

    fs::write(tmp.path().join(".a.conf.tmp"), b"stale-conf\n").unwrap();
    fs::write(tmp.path().join(".a.txt.tmp"), b"stale-txt\n").unwrap();

    write_atomic(&a_conf, b"conf\n").expect("a.conf must not be blocked by a.txt's tmps");
    write_atomic(&a_txt, b"txt\n").expect("a.txt must not be blocked by a.conf's tmps");

    assert_eq!(fs::read(&a_conf).unwrap(), b"conf\n");
    assert_eq!(fs::read(&a_txt).unwrap(), b"txt\n");
    assert!(
        !tmp.path().join("a.tmp").exists(),
        "the old shared-extension tmp name must never be created"
    );
    assert_eq!(
        fs::read(tmp.path().join(".a.conf.tmp")).unwrap(),
        b"stale-conf\n"
    );
    assert_eq!(
        fs::read(tmp.path().join(".a.txt.tmp")).unwrap(),
        b"stale-txt\n"
    );
}

/// The retry budget is bounded: with the base name plus all 64 suffixes
/// taken, `write_atomic` fails with `CreateTmp` (`AlreadyExists`) rather
/// than looping forever or clobbering someone else's file.
#[test]
fn tmp_suffix_exhaustion_is_a_create_tmp_error() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("x.dat");

    fs::write(tmp.path().join(".x.dat.tmp"), b"taken\n").unwrap();
    for n in 1..=64 {
        fs::write(tmp.path().join(format!(".x.dat.tmp.{n}")), b"taken\n").unwrap();
    }

    let err = write_atomic(&path, b"no room\n")
        .expect_err("base name plus 64 suffixes must exhaust the retry budget");
    assert!(
        matches!(err, Error::CreateTmp { .. }),
        "exhaustion must classify as CreateTmp, got {err:?}"
    );
    let io = err
        .source()
        .and_then(|e| e.downcast_ref::<std::io::Error>())
        .expect("io error source");
    assert_eq!(io.kind(), std::io::ErrorKind::AlreadyExists);
    assert!(
        !path.exists(),
        "destination must not be created when no tmp name was available"
    );
}
