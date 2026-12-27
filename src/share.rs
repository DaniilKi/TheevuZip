//! Stretches that an earlier chunk has already: found by content-defined pieces, taken only after the bytes have been
//! read back and compared, written as references, and copied back when unpacking. The idea (content-defined chunking
//! with a rolling hash, as in rsync, LBFS and many backup and long-range tools) is old.
//!
//! Everything here is integer arithmetic on one thread, so it does not depend on the machine or the thread count.
use furl_linux::base::hash::hash_leaf;

use super::R;

/// Pieces end where a rolling hash of the last 64 bytes says so: about AVERAGE bytes long, within a quarter and four
/// times of that. A file end ends a piece too, so small files are pieces of their own.
const BITS: u32 = 12;
const AVERAGE: usize = 1 << BITS;
const LEAST: usize = 64;
/// A shorter stretch costs more to say than it saves.
pub const WORTH: u64 = 128;
/// Slots of 16 bytes: 256 MB. Enough for the pieces of some 50 GB; when full, later pieces are not remembered.
const SLOTS: usize = 1 << 24;
const PROBES: usize = 32;
const STEP: usize = 64 << 10;

/// Bytes [at, at+len) of a chunk are the same as [from, from+len) of the stream, before the chunk.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ref {
    pub at: u64,
    pub len: u64,
    pub from: u64,
}

/// Reads bytes of the stream that are behind us.
pub trait Source {
    fn read(&mut self, from: u64, to: &mut [u8]) -> R<()>;
}

/// For every piece remembered: hash, and position << 24 | length.
pub struct Index {
    slots: Vec<[u64; 2]>,
    gear: [u64; 256],
}

impl Index {
    pub fn new() -> Self {
        Self { slots: vec![[0; 2]; SLOTS], ..Self::cutter() }
    }

    /// Only for `cut`: remembers nothing.
    pub fn cutter() -> Self {
        let mut gear = [0u64; 256];
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for g in &mut gear {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *g = x;
        }
        Self { slots: Vec::new(), gear }
    }

    fn pieces(&self, data: &[u8], begin: usize, end: usize, out: &mut Vec<(usize, usize, u64)>) {
        let mask = ((1u64 << BITS) - 1) << (64 - BITS);
        let mut at = begin;
        while at < end {
            let mut n = (AVERAGE / 4).min(end - at);
            let mut h = 0u64;
            for &c in &data[at + n.saturating_sub(64)..at + n] {
                h = (h << 1).wrapping_add(self.gear[usize::from(c)]);
            }
            while at + n < end && n < AVERAGE * 4 {
                h = (h << 1).wrapping_add(self.gear[usize::from(data[at + n])]);
                n += 1;
                if h & mask == 0 {
                    break;
                }
            }
            if n >= LEAST {
                out.push((at, n, hash_leaf(&data[at..at + n], 0x5348_4152)));
            }
            at += n;
        }
    }

    fn slot(hash: u64) -> usize {
        (hash >> 20) as usize & (SLOTS - 1)
    }
    fn get(&self, hash: u64) -> Option<(u64, u64)> {
        for i in 0..PROBES {
            let [h, v] = self.slots[(Self::slot(hash) + i) & (SLOTS - 1)];
            if v == 0 {
                return None;
            }
            if h == hash {
                return Some((v >> 24, v & 0xff_ffff));
            }
        }
        None
    }
    fn put(&mut self, hash: u64, from: u64, len: u64) {
        if from >= 1 << 40 {
            return;
        }
        for i in 0..PROBES {
            let s = &mut self.slots[(Self::slot(hash) + i) & (SLOTS - 1)];
            if s[1] == 0 {
                *s = [hash, from << 24 | len];
                return;
            }
            if s[0] == hash {
                return; // the first one stays
            }
        }
    }

    /// The pieces (place, length, hash) of the files of a chunk, cut on several threads. A very long file is cut every
    /// SEGMENT bytes besides, so that the threads have something to share.
    pub fn cut(&self, chunk: &[u8], files: &[(usize, usize)], threads: usize) -> Vec<(usize, usize, u64)> {
        const SEGMENT: usize = 8 << 20;
        let mut jobs: Vec<Vec<(usize, usize)>> = vec![Vec::new()];
        let mut size = 0;
        for &(mut a, b) in files {
            while a < b {
                let to = b.min(a + SEGMENT);
                if size >= SEGMENT {
                    jobs.push(Vec::new());
                    size = 0;
                }
                if let Some(job) = jobs.last_mut() {
                    job.push((a, to));
                }
                size += to - a;
                a = to;
            }
        }
        let found = super::stored::each(threads, jobs, |job| {
            let mut out = Vec::new();
            for (a, b) in job {
                self.pieces(chunk, a, b, &mut out);
            }
            out
        });
        found.concat()
    }

    /// The stretches of `chunk`, which begins at `start` of the stream and holds the files in `files` (begin, end), that
    /// earlier chunks have. Then remembers the chunk's pieces.
    pub fn refs(&mut self, chunk: &[u8], start: u64, pieces: &[(usize, usize, u64)], source: &mut dyn Source) -> R<Vec<Ref>> {
        let mut refs: Vec<Ref> = Vec::new();
        let mut taken = 0usize; // the chunk is covered or given up up to here
        let mut old = vec![0u8; STEP];
        for &(at, n, hash) in pieces {
            if at < taken {
                continue;
            }
            let Some((from, len)) = self.get(hash) else { continue };
            if len != n as u64 || from + len > start {
                continue;
            }
            // never trusted by hash: the bytes themselves are compared
            source.read(from, &mut old[..n])?;
            if old[..n] != chunk[at..at + n] {
                continue;
            }
            let (mut at_low, mut from_low, mut high) = (at, from, at + n);
            // further back
            loop {
                let k = STEP.min(at_low - taken).min(from_low as usize);
                if k == 0 {
                    break;
                }
                source.read(from_low - k as u64, &mut old[..k])?;
                let same = old[..k].iter().rev().zip(chunk[at_low - k..at_low].iter().rev()).take_while(|x| x.0 == x.1);
                let same = same.count();
                at_low -= same;
                from_low -= same as u64;
                if same < k {
                    break;
                }
            }
            // and on
            loop {
                let from_high = from_low + (high - at_low) as u64;
                let k = STEP.min(chunk.len() - high).min((start - from_high) as usize);
                if k == 0 {
                    break;
                }
                source.read(from_high, &mut old[..k])?;
                let same = old[..k].iter().zip(&chunk[high..high + k]).take_while(|x| x.0 == x.1).count();
                high += same;
                if same < k {
                    break;
                }
            }
            if (high - at_low) as u64 >= WORTH {
                refs.push(Ref { at: at_low as u64, len: (high - at_low) as u64, from: from_low });
                taken = high;
            }
        }
        for &(at, n, hash) in pieces {
            self.put(hash, start + at as u64, n as u64);
        }
        Ok(refs)
    }
}

/// What is left of the chunk.
pub fn residual(chunk: &[u8], spans: &[(u64, u64)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(chunk.len() - spans.iter().map(|r| r.1 as usize).sum::<usize>());
    let mut done = 0;
    for &(at, len) in spans {
        out.extend_from_slice(&chunk[done..at as usize]);
        done = (at + len) as usize;
    }
    out.extend_from_slice(&chunk[done..]);
    out
}

/// The chunk from what is left of it and the stretches taken out, which must lie in order inside it, apart from one
/// another, and which `fill(i, bytes)` puts back.
pub fn rebuild(rest: &[u8], spans: &[(u64, u64)], size: usize, mut fill: impl FnMut(usize, &mut [u8]) -> R<()>) -> R<Vec<u8>> {
    let mut out = vec![0; size];
    let (mut done, mut used) = (0, 0);
    for (i, &(at, len)) in spans.iter().enumerate() {
        let (a, b) = (at as usize, (at + len) as usize);
        out[done..a].copy_from_slice(&rest[used..used + a - done]);
        used += a - done;
        fill(i, &mut out[a..b])?;
        done = b;
    }
    out[done..].copy_from_slice(&rest[used..]);
    Ok(out)
}

pub fn put_number(out: &mut Vec<u8>, mut n: u64) {
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
}
pub fn number(data: &mut &[u8]) -> Option<u64> {
    let mut n = 0u64;
    for shift in (0..64).step_by(7) {
        let (&b, rest) = data.split_first()?;
        *data = rest;
        n |= u64::from(b & 127) << shift;
        if b < 128 {
            return Some(n);
        }
    }
    None
}

/// Columns: gaps, lengths, then how each source lies to the one before (copies often go on where the last one ended).
pub fn write_refs(refs: &[Ref]) -> Vec<u8> {
    let mut out = Vec::new();
    put_number(&mut out, refs.len() as u64);
    let mut end = 0;
    for r in refs {
        put_number(&mut out, r.at - end);
        end = r.at + r.len;
    }
    for r in refs {
        put_number(&mut out, r.len);
    }
    let mut next = 0u64;
    for r in refs {
        let d = r.from.wrapping_sub(next) as i64;
        put_number(&mut out, ((d << 1) ^ (d >> 63)) as u64);
        next = r.from + r.len;
    }
    out
}

/// Nothing unless the references lie in order inside a chunk of `size` bytes and every source lies before `start`.
pub fn read_refs(mut data: &[u8], size: u64, start: u64) -> Option<Vec<Ref>> {
    let count = number(&mut data)?;
    if count > size / WORTH || count > data.len() as u64 {
        return None;
    }
    let mut refs = vec![Ref { at: 0, len: 0, from: 0 }; count as usize];
    for r in &mut refs {
        r.at = number(&mut data)?; // the gap, for now
    }
    let mut end = 0u64;
    for r in &mut refs {
        r.len = number(&mut data)?;
        r.at = r.at.checked_add(end)?;
        end = r.at.checked_add(r.len)?;
        if r.len == 0 || end > size {
            return None;
        }
    }
    let mut next = 0u64;
    for r in &mut refs {
        let z = number(&mut data)?;
        r.from = next.wrapping_add(((z >> 1) as i64 ^ -((z & 1) as i64)) as u64);
        next = r.from.checked_add(r.len)?;
        if next > start {
            return None;
        }
    }
    data.is_empty().then_some(refs)
}
