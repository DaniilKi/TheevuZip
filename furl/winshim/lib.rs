//! Stands in for `windows-sys` so that Furl's files compile unchanged on Linux. Only what they use.
#![allow(non_snake_case, non_camel_case_types, clippy::missing_safety_doc, unsafe_op_in_unsafe_fn)]
use core::ffi::c_void;

unsafe extern "C" {
    fn mmap(a: *mut c_void, n: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
    fn mprotect(a: *mut c_void, n: usize, prot: i32) -> i32;
    fn munmap(a: *mut c_void, n: usize) -> i32;
    fn clock_gettime(clock: i32, ts: *mut [i64; 2]) -> i32;
}

#[macro_export]
macro_rules! w {
    ($s:literal) => {
        core::ptr::null::<u16>()
    };
}
#[macro_export]
macro_rules! s {
    ($s:literal) => {
        core::ptr::null::<u8>()
    };
}

pub mod Win32 {
    pub mod Foundation {
        pub type HANDLE = *mut core::ffi::c_void;
    }
    pub mod System {
        pub mod LibraryLoader {
            pub unsafe fn GetModuleHandleW(_: *const u16) -> *mut core::ffi::c_void {
                core::ptr::null_mut()
            }
            /// None: Furl then allocates with VirtualAlloc.
            pub unsafe fn GetProcAddress(
                _: *mut core::ffi::c_void,
                _: *const u8,
            ) -> Option<unsafe extern "system" fn() -> isize> {
                None
            }
        }
        pub mod Memory {
            pub use crate::memory::*;
        }
        pub mod SystemInformation {
            #[repr(C)]
            #[derive(Default)]
            pub struct MEMORYSTATUSEX {
                pub dwLength: u32,
                pub ullAvailPhys: u64,
            }
            pub unsafe fn GlobalMemoryStatusEx(s: *mut MEMORYSTATUSEX) -> i32 {
                let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
                let kb = text.lines().find_map(|l| l.strip_prefix("MemAvailable:"));
                let kb: Option<u64> = kb.and_then(|x| x.trim().trim_end_matches(" kB").parse().ok());
                (*s).ullAvailPhys = kb.unwrap_or(0) * 1024;
                i32::from(kb.is_some())
            }
        }
        pub mod Threading {
            pub use crate::wait::*;
            pub unsafe fn GetCurrentThread() -> *mut core::ffi::c_void {
                core::ptr::null_mut()
            }
        }
        pub mod WindowsProgramming {
            /// Nanoseconds of processor time, where Windows counts cycles.
            pub unsafe fn QueryThreadCycleTime(_: *mut core::ffi::c_void, n: *mut u64) -> i32 {
                let mut t = [0i64; 2];
                crate::clock_gettime(3, &mut t);
                *n = t[0] as u64 * 1_000_000_000 + t[1] as u64;
                1
            }
        }
    }
}

mod memory {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub const MEM_COMMIT: u32 = 0x1000;
    pub const MEM_RESERVE: u32 = 0x2000;
    pub const MEM_RELEASE: u32 = 0x8000;
    pub const MEM_PRESERVE_PLACEHOLDER: u32 = 2;
    pub const MEM_REPLACE_PLACEHOLDER: u32 = 0x4000;
    pub const MEM_RESERVE_PLACEHOLDER: u32 = 0x40000;
    pub const PAGE_NOACCESS: u32 = 1;
    pub const PAGE_READWRITE: u32 = 4;

    // Sizes of the reservations, for VirtualFree. Furl's global allocator calls VirtualAlloc, so this table must not
    // allocate: a fixed array of (address, size).
    const SLOTS: usize = 8192;
    static AT: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
    static SIZE: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];

    pub unsafe fn VirtualAlloc(at: *const c_void, n: usize, way: u32, protect: u32) -> *mut c_void {
        let prot = if protect == PAGE_NOACCESS { 0 } else { 3 };
        if at.is_null() {
            // private, anonymous, no reserve
            let p = mmap(core::ptr::null_mut(), n, prot, 0x4022, -1, 0);
            if p as isize == -1 {
                return core::ptr::null_mut();
            }
            // large pieces in huge pages where the system gives them: a tenth of the page faults
            if n >= 2 << 20 {
                unsafe extern "C" {
                    fn madvise(addr: *mut c_void, length: usize, advice: i32) -> i32;
                }
                madvise(p, n, 14);
            }
            for i in 0..SLOTS {
                if AT[i].compare_exchange(0, p as usize, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                    SIZE[i].store(n, Ordering::SeqCst);
                    return p;
                }
            }
            munmap(p, n);
            core::ptr::null_mut()
        } else {
            debug_assert!(way & MEM_COMMIT != 0);
            let p = at.cast_mut();
            if mprotect(p, n, prot) == 0 { p } else { core::ptr::null_mut() }
        }
    }
    pub unsafe fn VirtualFree(at: *mut c_void, _: usize, _: u32) -> i32 {
        for i in 0..SLOTS {
            if AT[i].load(Ordering::SeqCst) == at as usize {
                let n = SIZE[i].load(Ordering::SeqCst);
                AT[i].store(0, Ordering::SeqCst);
                return i32::from(munmap(at, n) == 0);
            }
        }
        0
    }
}

mod wait {
    use super::*;
    use std::sync::{Condvar, Mutex};

    pub const INFINITE: u32 = u32::MAX;
    const BUCKETS: usize = 64;
    static SPOTS: [(Mutex<()>, Condvar); BUCKETS] = [const { (Mutex::new(()), Condvar::new()) }; BUCKETS];
    fn spot(a: *const c_void) -> &'static (Mutex<()>, Condvar) {
        &SPOTS[(a as usize >> 3) % BUCKETS]
    }

    /// Returns when woken (perhaps for no reason) or at once if the value differs; callers check again.
    pub unsafe fn WaitOnAddress(a: *const c_void, compare: *const c_void, size: usize, _: u32) -> i32 {
        use core::sync::atomic::*;
        let (lock, wake) = spot(a);
        let held = lock.lock().unwrap_or_else(|e| e.into_inner());
        let same = match size {
            4 => (*a.cast::<AtomicU32>()).load(Ordering::SeqCst) == compare.cast::<u32>().read(),
            8 => (*a.cast::<AtomicU64>()).load(Ordering::SeqCst) == compare.cast::<u64>().read(),
            _ => std::process::abort(),
        };
        if same {
            drop(wake.wait(held));
        }
        1
    }
    pub unsafe fn WakeByAddressAll(a: *const c_void) {
        let (lock, wake) = spot(a);
        drop(lock.lock().unwrap_or_else(|e| e.into_inner()));
        wake.notify_all();
    }
}
