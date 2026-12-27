//! Furl's codecs on Linux. Based on Furl 47bb28d by its authors, MIT licence, see LICENSE and THIRD-PARTY-NOTICES.md.
#[cfg(not(windows))]
extern crate winshim as windows_sys;
mod api;
pub mod archive;
pub mod base;
pub mod codec;
pub mod codecs;
pub mod cut;
pub mod shape;
pub mod sqlite;
mod without;

pub use api::*;
