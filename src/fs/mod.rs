//! Filesystem layer: no egui widgets here, only services and pure functions.

pub mod archive;
pub mod arrangements;
pub mod canvas;
pub mod clipboard;
mod devices;
pub mod dirload;
pub mod launch;
pub mod media_edit;
pub mod mounts;
pub mod ops;
mod ops_ident;
pub mod preview;
pub mod scripts;
pub mod search;
pub mod templates;
pub mod thumbnailer;
pub mod trash;

pub mod recent;

pub mod vcs;

pub mod playlist;
pub mod web;

pub mod starred;

pub mod blend;

pub mod mesh;

pub mod font;

pub mod tracker;

pub mod midi;
mod sf2;
