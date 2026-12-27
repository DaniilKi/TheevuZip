//! Only what `earlier.rs` asks of Furl's crypto module: random bytes from the system.
#[cfg(not(windows))]
pub fn random(to: &mut [u8]) -> crate::base::Res {
    use std::io::Read;
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(to)).map_err(|_| crate::base::Fault::DiskFailed)
}

#[cfg(windows)]
pub fn random(to: &mut [u8]) -> crate::base::Res {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        /// RtlGenRandom
        #[link_name = "SystemFunction036"]
        fn fill(to: *mut u8, len: u32) -> u8;
    }
    let len = u32::try_from(to.len()).map_err(|_| crate::base::Fault::DiskFailed)?;
    // SAFETY: `to` has `len` bytes that may be written
    if unsafe { fill(to.as_mut_ptr(), len) } == 0 { Err(crate::base::Fault::DiskFailed) } else { Ok(()) }
}
