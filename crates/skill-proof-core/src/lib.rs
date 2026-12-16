//! Rust engine for Skill Proof.
//!
//! The Python package on `main` is the behavioral oracle; every module ported
//! here is checked against it by a differential test before its Python
//! counterpart is deleted (see `scripts/parity/`).

pub mod contract;
pub mod pycompat;
pub mod security;
