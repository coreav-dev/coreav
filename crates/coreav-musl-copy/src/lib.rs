//! `memcpy` and `memmove` for CoreAV's static Linux x86-64 release builds.
//!
//! musl copies with string instructions at every size, and starting one has a
//! fixed cost. This routine copies short and unaligned blocks with SSE2, which
//! every x86-64 CPU has, and keeps the string instructions for long aligned ones (`docs/design/release.md`, "Memory copies").
//!
//! The crate exports the two C symbols on `x86_64-unknown-linux-musl` and is
//! empty elsewhere. A program links them by naming the crate.
#![no_builtins]

#[cfg(all(
    target_arch = "x86_64",
    any(test, all(target_os = "linux", target_env = "musl"))
))]
#[allow(unsafe_code)]
mod copy;

#[cfg(all(
    target_arch = "x86_64",
    any(test, all(target_os = "linux", target_env = "musl"))
))]
#[allow(unsafe_code)]
mod symbols;

#[cfg(all(test, target_arch = "x86_64"))]
#[allow(unsafe_code)]
mod tests;
