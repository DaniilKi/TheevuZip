//! Linux port: the few items of Furl's `api.rs` that the engine's inner parts use.
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Errc {
    Cancelled,
    #[default]
    Io,
    Corrupt,
    OutOfMemory,
}

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Error {
    pub code: Errc,
    pub detail: String,
    pub path: PathBuf,
    pub os_code: u32,
}
pub type Result<T = ()> = std::result::Result<T, Error>;
impl From<Errc> for Error {
    fn from(code: Errc) -> Self {
        Self { code, ..Default::default() }
    }
}

#[derive(Clone, Default, Debug)]
pub struct StopToken(Arc<AtomicBool>);
impl StopToken {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn stop(&self) {
        self.0.store(true, Ordering::Release);
    }
    pub fn stopped(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    pub(crate) fn flag(&self) -> *const AtomicBool {
        Arc::as_ptr(&self.0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub enum Level {
    Store,
    Fast,
    #[default]
    Balanced,
    /// The thorough way without mixed literals: much smaller than `Balanced` and many times faster to unpack than `Maximum`.
    Strong,
    Maximum,
}
impl Level {
    pub const ALL: [Level; 5] = [Level::Store, Level::Fast, Level::Balanced, Level::Strong, Level::Maximum];
}
impl Error {
    pub fn new(code: Errc, detail: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self { code, detail: detail.into(), path: path.into(), os_code: 0 }
    }
}
