//! Linux port: the parts of Furl's `archive` that choose lanes and blocks and restore them. `driver` takes the place of
//! the reader and writer of archive files; `crypto` is a stub.
pub mod classify;
pub mod crypto;
pub mod decode;
pub mod direct;
pub mod driver;
pub mod earlier;
pub mod encode;
pub mod group;
pub mod index;
pub mod lone;
pub mod lines;
pub mod opened;
pub mod pictures;
pub mod sheet;
pub mod pieces;
pub mod repeats;
pub mod thorough;
