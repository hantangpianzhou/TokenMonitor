//! Credit balance parsing and aggregation, shared by both frontends.
//!
//! Like `core/update.rs`, this module is framework-agnostic: callers fetch the
//! raw JSON with their own HTTP client and hand the text to the pure parsers.

pub mod atomcode;
pub mod qwenwork;
pub mod teleagent;
pub mod trae;
pub mod workbuddy;
