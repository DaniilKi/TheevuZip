//! Linux port: the processors this program may use. One group stands for all of them, without pinning.
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug)]
pub struct CacheGroup {
    pub group: u16,
    pub mask: u64,
    pub threads: u32,
    pub bytes: usize,
}

pub fn processor_count() -> u32 {
    std::thread::available_parallelism().map_or(1, |n| n.get() as u32)
}

pub fn cache_groups() -> &'static [CacheGroup] {
    static GROUPS: OnceLock<Vec<CacheGroup>> = OnceLock::new();
    GROUPS.get_or_init(|| {
        let threads = processor_count();
        let mask = if threads >= 64 { u64::MAX } else { (1 << threads) - 1 };
        vec![CacheGroup { group: 0, mask, threads, bytes: 32 << 20 }]
    })
}

pub fn cache_here() -> usize {
    0
}

pub struct StayNear;
impl StayNear {
    pub fn to(_: &CacheGroup) -> Self {
        StayNear
    }
}
impl Drop for StayNear {
    fn drop(&mut self) {}
}
