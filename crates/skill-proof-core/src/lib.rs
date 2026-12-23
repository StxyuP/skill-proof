//! Rust engine for Skill Proof.
//!
//! The Python package on `main` is the behavioral oracle; every module ported
//! here is checked against it by a differential test before its Python
//! counterpart is deleted (see `scripts/parity/`).

pub mod candidates;
pub mod catalog;
pub mod compliance;
pub mod contract;
pub mod dialogue;
pub mod doctor;
pub mod engine;
pub mod models;
pub mod proof;
pub mod pycompat;
pub mod ranking;
pub mod reading;
pub mod security;
