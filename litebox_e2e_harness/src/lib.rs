// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! # LiteBox end-to-end test harness
//!
//! `litebox_e2e_harness` is a pure-Rust shim + platform + runner combined into a single crate.
//! It is intended to drive end-to-end tests of the [`litebox`] core, including under
//! [Miri](https://github.com/rust-lang/miri).
//!
//! Unlike production platforms and shims (e.g., [`litebox_platform_linux_userland`] and
//! [`litebox_shim_linux`]) — which move register-bank style execution contexts (e.g.,
//! `pt_regs`) across the shim/platform boundary and rely on platform-specific assembly to
//! resume guest code — this harness represents the execution context as ordinary Rust types
//! and "runs the guest" by invoking a `Box<dyn FnOnce>` on a Rust [`std::thread`]. This keeps
//! the entire end-to-end code path inside pure (mostly safe) Rust, which Miri can interpret.
//!
//! The current scaffolding is intentionally minimal: it implements only the platform traits
//! required to construct a [`litebox::LiteBox`] instance and spawn a thread that runs a guest
//! body. Additional surface area (file system, syscall plumbing, time, etc.) is expected to
//! be added incrementally.

pub mod context;
pub mod platform;
pub mod runner;
pub mod shim;

pub use context::{ExecutionContext, GuestAction, GuestApi};
pub use platform::HarnessPlatform;
pub use runner::HarnessRunner;
pub use shim::{HarnessInitThread, HarnessShim};
