//! Camera raw photos (CR2, NEF, DNG): the losslessly coded samples are coded again by the raw-module;
//! headers and previews stay in the chunk's ordinary content. The module compares itself with a byte code only, so a
//! file that holds the samples of one already taken is not given to it: it is kept as the same stretch, or as its
//! differences from that stretch. Across chunks the sharing of the tool sees copies first.
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use furl_linux::base::heap;
use furl_linux::base::pool::Pool;

use super::near;
use super::pics::{LEAST, MOST, Pic, What};
use super::share::Ref;

pub static ON: AtomicBool = AtomicBool::new(true);
/// One raw photo at a time is coded or decoded: it needs a few hundred MiB.
static TURN: Mutex<()> = Mutex::new(());
/// Bytes by which the samples of a photo are recognised in another file.
const PROBE: usize = 64;

pub fn is_frame(f: &[u8]) -> bool {
    f.starts_with(b"RAW1") || f.starts_with(b"RAW2")
}

/// Where `file` holds the stretch `base` (or its beginning), judged by a few bytes of it.
fn place(file: &[u8], base: &[u8]) -> Option<usize> {
    [1000, base.len() / 4].into_iter().filter(|&at| at + PROBE <= base.len()).find_map(|at| {
        let probe = &base[at..at + PROBE];
        file.windows(PROBE).position(|w| w[0] == probe[0] && w == probe)?.checked_sub(at)
    })
}

/// Most memory the coder may ask for one photo, by `raw_module::need`, which reads numbers of the file only; a photo
/// that needs more goes the ordinary way. Nothing about the machine decides that.
pub static BUDGET: AtomicUsize = AtomicUsize::new(2 << 30);
pub const NO_MEMORY: &str = "memory ran out; no archive was written. Pack again with --no-raw or a smaller --raw-memory MIB, \
                             or with more memory free";
/// Set for good once the heap has refused anything. A coder that gets a refusal may give up quietly, and the bytes
/// would then depend on the machine: such a run must end with an error.
static SHORT: AtomicBool = AtomicBool::new(false);

/// Keeps what the library's heap knows. To be called before every `Pool::new`, which clears it there.
pub fn ran_short() -> bool {
    // (refusals: `short` is forgotten by every new pool, and says nothing of a refusal that was dealt with)
    if heap::short() || heap::refusals() != 0 {
        SHORT.store(true, Ordering::Relaxed);
    }
    SHORT.load(Ordering::Relaxed)
}

/// The raw stretches of the files at `files`, in place order; depends on the arguments only, or is an error.
pub fn find(chunk: &[u8], files: &[(usize, usize)], refs: &[Ref], pool: &Pool) -> Result<Vec<Pic>, String> {
    let mut pics: Vec<Pic> = Vec::new();
    let mut taken: Vec<usize> = Vec::new(); // the pictures that others may be like
    if !ON.load(Ordering::Relaxed) {
        return Ok(pics);
    }
    let free = |from: usize, to: usize| {
        let i = refs.partition_point(|r| r.at + r.len <= from as u64);
        refs.get(i).is_none_or(|r| r.at >= to as u64)
    };
    for &(a, b) in files {
        let file = &chunk[a..b];
        if file.len() < 1 << 16 || !(file.starts_with(b"II*\0") || file.starts_with(b"MM\0*")) {
            continue;
        }
        // mostly in earlier chunks already: left to the sharing
        let shared: u64 = refs.iter().map(|r| (r.at + r.len).min(b as u64).saturating_sub(r.at.max(a as u64))).sum();
        if 2 * shared >= file.len() as u64 {
            continue;
        }
        // the stretches of photos already taken that this file holds too
        let mut like: Vec<Pic> = Vec::new();
        for &k in &taken {
            let base = &chunk[pics[k].at as usize..(pics[k].at + pics[k].len) as usize];
            let Some(from) = place(file, base) else { continue };
            let Some(part) = file.get(from..(from + base.len()).min(file.len())) else { continue };
            let (at, end) = (a + from, a + from + part.len());
            let clash = like.iter().any(|p| (p.at as usize) < end && at < (p.at + p.len) as usize);
            if part.len() < LEAST || !free(at, end) || clash {
                continue;
            }
            let what = if part == base {
                What::Same(k)
            } else if let Some(delta) = near::delta(base, part, base.len() / 8) {
                What::Near(k, delta)
            } else {
                continue;
            };
            like.push(Pic { at: at as u64, len: part.len() as u64, what });
        }
        if !like.is_empty() {
            like.sort_by_key(|p| p.at);
            pics.append(&mut like);
            continue;
        }
        let Some(need) = raw_module::need(file) else { continue };
        if need > BUDGET.load(Ordering::Relaxed) {
            continue;
        }
        let _turn = TURN.lock();
        // the coder asks for most of its memory without a way out, so this is asked first
        Vec::<u8>::new().try_reserve_exact(need).map_err(|_| NO_MEMORY)?;
        let mut raw = raw_module::pack_threads(file, pool.size());
        // nothing may come of it because a thread could not be started: once more on this one
        if raw.is_none() && !ran_short() && pool.size() > 1 {
            raw = raw_module::pack_threads(file, 1);
        }
        if ran_short() {
            return Err(NO_MEMORY.into());
        }
        let Some(raw) = raw else { continue };
        let total: usize = raw.spans.iter().map(|s| s.1).sum();
        let mut end = a;
        let fits = raw.spans.iter().all(|&(at, len)| {
            let ok = (LEAST..=MOST).contains(&len) && a + at >= end && at + len <= file.len() && free(a + at, a + at + len);
            end = a + at + len;
            ok
        });
        if !fits || raw.spans.is_empty() || raw.frame.len() >= total {
            continue;
        }
        let first = pics.len();
        let mut frame = Some(raw.frame);
        for &(at, len) in &raw.spans {
            let what = match frame.take() {
                Some(f) if raw.spans.len() == 1 => What::Frame(f),
                Some(f) => What::Many(f),
                None => What::Part(first),
            };
            taken.push(pics.len());
            pics.push(Pic { at: (a + at) as u64, len: len as u64, what });
        }
    }
    Ok(pics)
}

/// The stretches of `len` bytes in all, joined, that a frame stands for.
pub fn unpack(frame: &[u8], len: usize, pool: &Pool) -> Result<Vec<u8>, &'static str> {
    let _turn = TURN.lock();
    // samples, two bytes each, and the output: an error, not an abort, where that cannot be had
    Vec::<u8>::new()
        .try_reserve_exact(3 * len + (64 << 20))
        .map_err(|_| "not enough memory to unpack a raw photo")?;
    raw_module::unpack_threads(frame, len, pool.size()).ok().filter(|x| x.len() == len).ok_or("a picture is damaged")
}
