//! Added for measurements (transform-front): switches single parts of the codecs off. All off by default.
use core::sync::atomic::{AtomicU32, Ordering};

pub const WORDS: u32 = 1;
pub const SPLIT: u32 = 2;
pub const SAMPLES: u32 = 4;
pub const CONTEXTS: u32 = 8;
pub const MATCHER: u32 = 16;

static OFF: AtomicU32 = AtomicU32::new(0);
pub fn set(bits: u32) {
    OFF.store(bits, Ordering::SeqCst);
}
#[inline]
pub fn off(bit: u32) -> bool {
    OFF.load(Ordering::Relaxed) & bit != 0
}
