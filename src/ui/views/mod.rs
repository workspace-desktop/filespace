//! Item representations over the same tab state (design doc 6.3). All views share selection
//! and cursor semantics implemented in this module (click modes, Ctrl/Shift, rubber band,
//! keyboard movement, drag source/drop targets, inline rename).

pub mod details;
pub mod grid;
pub mod list;
pub mod tree;
