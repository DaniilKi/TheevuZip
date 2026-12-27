//! Linux port: only what `earlier.rs` asks of Furl's crypto module.
use std::io::Read;

pub fn random(to: &mut [u8]) -> crate::base::Res {
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(to)).map_err(|_| crate::base::Fault::DiskFailed)
}
