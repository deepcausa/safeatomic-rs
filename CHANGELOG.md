# Changelog

All notable changes to the `safeatomic-rs` crate are documented in
this file. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)
and the crate follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.3.0] — 2026-12-12

Breaking release: the typed-error switch, the `write_once` fix, and
the tmp lifecycle change all alter public behavior. Tracked in issues
#6–#9.

### Changed

- **Breaking:** all eight public functions return a typed
  `Error`/`Result` — a phase enum (`CreateTmp` / `Write` / `FsyncTmp`
  / `Rename` / `FsyncDir` / `Stat`) with the original `io::Error`
  preserved as `source` — instead of `anyhow::Result`. `anyhow`
  leaves the public API (#7). Downstream `anyhow` users are
  unaffected: the typed error converts via `?`.
- **Breaking:** `write_once` implements its documented contract for
  real — `O_CREAT|O_EXCL` direct write, `Ok(false)` on
  `AlreadyExists`, no implicit parent mkdir (compose with
  `write_once_with_parents`), honestly documented as **not
  crash-atomic** (#6). The previous implementation was a
  `path.exists()` + `File::create` TOCTOU race that could return
  `Ok(true)` from two concurrent writers.
- **Breaking:** tmp lifecycle (#8) — the tmp is named
  `.{full_file_name}.tmp` in the destination's directory (the old
  `with_extension("tmp")` scheme collided `a.conf` with `a.txt` on the
  same `a.tmp`); `O_EXCL` is uniform across all three `write_atomic`
  variants (a stale tmp is never silently truncated); collisions
  retry with a numeric suffix up to 64; a best-effort cleanup removes
  the tmp on write/fsync/rename failure, so orphans survive only hard
  crashes and never block a retry.
- Contract documentation (#9): durability order (tmp → fsync → rename
  → parent dir fsync, always), per-phase failure table including
  ENOSPC, `write_atomic_preserving` scope (permission bits only), and
  the same-directory tmp requirement — plus the supported-targets
  declaration (Linux, macOS) and runnable doctests on all eight
  public functions.

## [0.2.0] — 2026-09-22

### Added

- `write_atomic_with_mode(path, content, mode)` — exact-mode atomic
  write, umask-immune: the tmp is opened `O_CREAT | O_EXCL` at the
  requested mode and `fchmod`ed through the same fd before any bytes
  are written; a stale tmp is never reused.
- `write_atomic_preserving(path, content)` — atomic write that reuses
  the existing destination's permission bits for the replacement.
- File-mode semantics documented (README § "File modes") and pinned by
  `tests/write_modes.rs`: umask behavior, mode preservation on
  rewrite, stale-tmp handling.

## [0.1.0] — 2026-05-19

### Added

- Initial release: `write_atomic`, `write_once`,
  `write_once_with_parents`, `write_append_fsync`, `rename_atomic`,
  `fsync_dir`.
- Durability order for `write_atomic`: same-dir tmp → fsync → rename →
  parent-dir fsync. No `fsync=false` shortcuts, no silent cross-device
  fallback.
- Dual-licensed MIT OR Apache-2.0; MSRV Rust 1.75; CI with stable +
  MSRV matrix and a tag-gated `cargo publish` release job.

[Unreleased]: https://github.com/deepcausa/safeatomic-rs/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/deepcausa/safeatomic-rs/releases/tag/v0.3.0
[0.2.0]: https://github.com/deepcausa/safeatomic-rs/releases/tag/v0.2.0
[0.1.0]: https://github.com/deepcausa/safeatomic-rs/releases/tag/v0.1.0
