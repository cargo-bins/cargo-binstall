# Code style

Preferences the maintainer has asked for in reviews:

- Plain data over wrapper types: public fields or tuples instead of a struct
  that only has accessors.
- Free functions plus a trait: every trait impl backed by a public free fn for
  callers who don't want the trait. One impl where auto-deref covers the rest
  (e.g. `Path`, not also `PathBuf`).
- Platform details in `mod sys`, all variants side by side. Each `unsafe` FFI
  call wrapped in a small safe fn inside `mod ffi`.
- All code for one format in one module behind one trait impl; inner types
  expose simpler plain methods. Parsers in their own module.
- Async all the way: no `block_on` or blocking threads for work that can be
  async.
- Reuse in-repo helpers and existing dependencies instead of hand-rolling
  (e.g. `normalize-path`). Prefer a maintained crate over custom C or parsing
  code.
- Minimal visibility; encode invariants in types (`NonZero*`).
- No one-line helper fns; no intermediate buffers without need.
- Small diffs: don't re-indent or reorder moved code, no drive-by refactors.
- Modern Rust is fine (let-else, let chains, edition 2024); check the crate's
  `rust-version` before using newer std APIs.
- Tests may call `unsafe { env::set_var }`: nextest runs each test in its own
  process.
