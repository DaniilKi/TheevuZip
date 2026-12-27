//! Linux port: Furl catches Windows' in-page errors here. All data is held in memory, so there is nothing to catch.
pub struct DiskFailed;

/// Calls f().
pub fn with_disk<R>(f: impl FnOnce() -> R) -> Result<R, DiskFailed> {
    Ok(f())
}
