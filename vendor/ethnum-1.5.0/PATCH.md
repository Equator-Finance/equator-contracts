# Vendored patch: ethnum 1.5.0

`soroban-env-common` v20.3.0 pins `ethnum = "=1.5.0"` exactly, and that release's
`error::tfie()` does `unsafe { mem::transmute(()) }` to construct a
`std::num::TryFromIntError`, assuming it's a zero-sized type. That assumption
no longer holds on current stable Rust, which fails the build with:

```
error[E0512]: cannot transmute between types of different sizes, or dependently-sized types
  --> ethnum-1.5.0/src/error.rs:16:14
   |
16 |     unsafe { mem::transmute(()) }
   |              ^^^^^^^^^^^^^^^^^^
   = note: source type: `()` (0 bits)
   = note: target type: `TryFromIntError` (8 bits)
```

Upstream fixed this in ethnum 1.5.1 by replacing the transmute with a safe
construction (`u8::try_from(-1i8).unwrap_err()`), but `soroban-env-common`'s
exact `=1.5.0` requirement means `cargo update` can't pick up that fix, and
`[patch.crates-io]` still has to satisfy the original version requirement —
so a patch to 1.5.1+ is rejected as "not used in the crate graph".

This directory is the unmodified ethnum 1.5.0 source (downloaded from
crates.io) with only `src/error.rs::tfie()` changed to the same safe
construction upstream later shipped, keeping `version = "1.5.0"` in
`Cargo.toml` so it still satisfies the `=1.5.0` requirement. See the root
`Cargo.toml`'s `[patch.crates-io]` entry.

Drop this vendor directory once `soroban-sdk` bumps past a version that pulls
in a fixed `ethnum`.
