# safeatomic-rs

[![Crates.io](https://img.shields.io/crates/v/safeatomic-rs.svg)](https://crates.io/crates/safeatomic-rs)
[![Docs.rs](https://docs.rs/safeatomic-rs/badge.svg)](https://docs.rs/safeatomic-rs)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

Atomic POSIX filesystem primitives for Rust. Sibling of the Python
[`safeatomic`](https://pypi.org/project/safeatomic/) package.

**MSRV:** Rust 1.75.0

`safeatomic-rs` is a small, focused crate: it provides the low-level
operations needed to write configs, manifests, checkpoints, segments, and
similar files **safely** on a local POSIX/Linux filesystem.

## What it does

```rust
use safeatomic_rs::{
    write_atomic, write_atomic_with_mode, write_atomic_preserving,
    write_once, write_once_with_parents,
    write_append_fsync, rename_atomic, fsync_dir,
};
```

- `write_atomic(path, bytes)` — same-dir tmp + fsync + rename + fsync parent
- `write_atomic_with_mode(path, bytes, mode)` — as above, with an exact
  file mode, immune to the umask (unix)
- `write_atomic_preserving(path, bytes)` — as `write_atomic`, but keeps the
  existing destination's mode (unix)
- `write_once(path, bytes) -> bool` — refuses to overwrite
- `write_once_with_parents(path, bytes) -> bool` — `mkdir -p` + `write_once`
- `write_append_fsync(path, bytes)` — raw append + fsync (**primitive**)
- `rename_atomic(src, dst)` — rename + fsync parent
- `fsync_dir(path)` — fsync a directory inode

Every failure surfaces as a typed phase error (`CreateTmp` / `Write` /
`FsyncTmp` / `Rename` / `FsyncDir` / `Stat`) with the original
`io::Error` preserved as `source` — see the crate docs for the full
failure contract, the durability order, and the per-phase on-disk
guarantees.

## File modes

`write_atomic` is drop-in-compatible with `fs::write` for **content**, but
not for **modes**: it creates the tmp file with `File::create` semantics, so
the file (and after the rename, the destination) gets mode `0o666 & !umask`.
Two consequences worth knowing:

- Overwriting an existing `0600` file atomically **replaces its mode** —
  with the usual umask `022`, a secret file silently becomes world-readable
  `0644`.
- The umask can also make the file *tighter* than intended on a restrictive
  umask, and a stale tmp file from a crashed run can leak its old mode.

For anything that is not plainly public, reach for one of the two mode-aware
variants (unix):

- `write_atomic_with_mode(path, bytes, mode)` — the tmp file is created
  `O_CREAT | O_EXCL` at the requested mode and `fchmod`ed through the same
  fd before writing. The umask cannot shave bits off the request, and a
  stale tmp is never reused (`O_EXCL` fails loudly). Use `0o600` for keys,
  tokens, and secrets; `0o644` for configs and manifests you intend to be
  readable.
- `write_atomic_preserving(path, bytes)` — stats the destination first and,
  if it exists, reuses its current mode for the replacement. This is the
  "replace doesn't touch my permissions" expectation. If the destination is
  missing, it behaves like `write_atomic`.

Rule of thumb: `write_atomic` for ordinary files you just created,
`write_atomic_with_mode` when the mode is a security property, and
`write_atomic_preserving` when you are editing a file whose mode someone
else owns.

## What it is not

- **Not a write-ahead log.** `write_append_fsync` is a primitive. It does
  not provide record framing, checksums, or recovery semantics. For framed
  append-only logs see [`datawal`](https://github.com/deepcausa/datawal).
- **Not a database.** No keys, no indices, no transactions.
- **Not a file-locking library.** Advisory locks may land in a follow-up
  crate; this one is lock-free today.
- **Not portable to non-POSIX targets.** Linux/macOS/BSD assumptions.

## Related projects

- [`safeatomic`](https://github.com/deepcausa/safeatomic) — Python package
  for plain-file persistence with explicit guarantees, runtime diagnostics,
  checksums, cooperative locks, and small TLA+ protocol models.
- [`datawal`](https://github.com/deepcausa/datawal) — Rust record store that
  uses filesystem primitives in the same spirit: framed append-only records,
  recovery, a bytes-based KV projection, tombstones, compaction, and clean
  export.

`safeatomic-rs` is the Rust sibling of `safeatomic`, not a binding and not
an API mirror. It provides low-level filesystem primitives that can be used
by higher-level crates such as `datawal`.

## Status

`v0.1.0` — useful, stable in surface, intentionally minimal. The eight
primitives above are unlikely to change shape; new primitives may be added
later.

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](https://github.com/deepcausa/safeatomic-rs/blob/main/LICENSE-APACHE) or
  <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT License ([LICENSE-MIT](https://github.com/deepcausa/safeatomic-rs/blob/main/LICENSE-MIT) or
  <http://opensource.org/licenses/MIT>)

at your option.

SPDX-License-Identifier: `MIT OR Apache-2.0`

### Contribution

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.
