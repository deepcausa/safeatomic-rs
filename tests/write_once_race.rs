//! `write_once` semantics: kernel-closed race, no truncation on refusal,
//! no implicit parent-directory creation.
//!
//! Cross-platform by design (`O_CREAT | O_EXCL` is std), so no `cfg` gate.

use std::error::Error as _;
use std::fs;
use std::sync::{Arc, Barrier};
use std::thread;

use safeatomic_rs::{write_once, Error};

/// Each round, two threads released by one barrier race `write_once` on
/// the same fresh path. Exactly one may win, and the file must hold the
/// winner's bytes — never a mix, never the loser's.
#[test]
fn concurrent_write_once_has_exactly_one_winner() {
    const ROUNDS: usize = 16;
    let tmp = tempfile::tempdir().expect("tempdir");

    for round in 0..ROUNDS {
        let path = Arc::new(tmp.path().join(format!("obj-{round}")));
        let barrier = Arc::new(Barrier::new(2));

        let mut handles = Vec::with_capacity(2);
        for writer in 0..2u8 {
            let path = Arc::clone(&path);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                let content = vec![b'A' + writer; 128];
                barrier.wait();
                let result = write_once(&path, &content);
                (result, content)
            }));
        }

        let h1 = handles.pop().expect("two writers spawned");
        let h0 = handles.pop().expect("two writers spawned");
        let (r0, c0) = h0.join().expect("writer 0 must not panic");
        let (r1, c1) = h1.join().expect("writer 1 must not panic");

        let won0 = r0.expect("writer 0: only AlreadyExists is tolerated as Ok(false)");
        let won1 = r1.expect("writer 1: only AlreadyExists is tolerated as Ok(false)");
        assert_ne!(
            won0, won1,
            "round {round}: exactly one writer must win, got won0={won0} won1={won1}"
        );

        let winner_content = if won0 { &c0 } else { &c1 };
        assert_eq!(
            fs::read(path.as_path()).expect("winner must leave a file"),
            winner_content.as_slice(),
            "round {round}: file content must be the winner's, untouched by the loser"
        );
    }
}

/// A missing parent directory is an error (CreateTmp phase, ENOENT under
/// the source) — and, unlike the 0.2 behavior, it must NOT `mkdir -p`
/// its way out: no directory may appear as a side effect.
#[test]
fn missing_parent_is_error_and_creates_no_directories() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let missing = tmp.path().join("no/such/dir/file.bin");

    let err = write_once(&missing, b"x").expect_err("missing parent must be an error");
    assert!(
        matches!(err, Error::CreateTmp { .. }),
        "missing parent must classify as CreateTmp, got {err:?}"
    );
    let io = err
        .source()
        .and_then(|e| e.downcast_ref::<std::io::Error>())
        .expect("io error source");
    assert_eq!(io.kind(), std::io::ErrorKind::NotFound);

    assert!(
        !tmp.path().join("no").exists(),
        "write_once must not create parent directories as a side effect"
    );
}

/// The refusal path must never truncate: an existing file with content
/// keeps its content byte-for-byte when a second `write_once` returns
/// `Ok(false)`.
#[test]
fn refusing_existing_file_never_truncates() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("keep.me");
    fs::write(&path, b"precious state\n").expect("seed file");

    assert!(!write_once(&path, b"clobber\n").expect("refusal is Ok(false)"));
    assert_eq!(
        fs::read(&path).expect("file must still exist"),
        b"precious state\n",
        "the loser must not even open the existing file"
    );
}
