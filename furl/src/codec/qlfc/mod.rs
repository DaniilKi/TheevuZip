//! Entropy coder for Burrows-Wheeler output, of bsc's kind: ranks by last use and run lengths, each bit predicted by
//! mixing three adaptive estimates.
//!
//! BORROWED CODE. A Rust port of the adaptive coder ("QLFC adaptive", bsc -e2) of libbsc 3.4.1:
//! libbsc/coder/qlfc/qlfc.cpp, qlfc_model.{h,cpp}, coder/common/{predictor,rangecoder,tables}.h.
//! Copyright (c) 2009-2026 Ilya Grebnov <ilya.grebnov@gmail.com>. Licensed under the Apache License, Version 2.0;
//! the licence is in LICENSE-libbsc beside this file. https://github.com/IlyaGrebnov/libbsc
//! Changes: translated to Rust; one routine for both directions; the decoder checks every bound.
mod consts;

use consts::*;

/// (threshold, rate) for a zero and for a one.
type Pair = [(i32, i32); 2];
pub struct Group {
    byte: Pair,
    state: Pair,
    all: Pair,
    mixer: Pair,
    learn: [i32; 3],
}

static TABLES: &[u8; 57348] = include_bytes!("tables.bin");
const SQUASH: usize = 2 * 4097;
const RANK_STATE: usize = 4 * 4097;
const RUN_STATE: usize = RANK_STATE + 32768;

#[inline(always)]
fn table16(at: usize, i: usize) -> i32 {
    // both tables have 4097 entries, i is at most 4096
    i32::from(i16::from_le_bytes([TABLES[at + 2 * i], TABLES[at + 2 * i + 1]]))
}
#[inline(always)]
fn stretch(p: i16) -> i32 {
    table16(0, (i32::from(p).clamp(0, 4096)) as usize)
}
#[inline(always)]
fn squash(s: i32) -> i32 {
    table16(SQUASH, (s + 2048).clamp(0, 4096) as usize)
}

#[inline(always)]
fn update(p: &mut i16, bit: u32, (threshold, rate): (i32, i32)) {
    let v = i32::from(*p);
    *p = if bit == 0 {
        (v + (((4096 - threshold - v) * rate) >> 12)) as i16
    } else {
        (v - (((v - threshold) * rate) >> 12)) as i16
    };
}

#[derive(Clone, Copy)]
struct Mixer {
    weight: [i32; 3],
    map: [i16; 17],
}

/// The range coder, one way or the other.
trait Coder {
    /// Codes a bit that is 1 with probability p / 4096 and returns it. The decoder ignores `bit`.
    fn bit(&mut self, p: i32, bit: u32) -> u32;
    fn even(&mut self, bit: u32) -> u32 {
        self.bit(2048, bit)
    }
}

/// Codes one bit with the three counters and the mixer of its context.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn model<C: Coder>(c: &mut C, m: &mut Mixer, byte: &mut i16, state: &mut i16, all: &mut i16, g: &Group, bit: u32) -> u32 {
    let s = [stretch(*byte), stretch(*state), stretch(*all)];
    let dot = (s[0] as u32)
        .wrapping_mul(m.weight[0] as u32)
        .wrapping_add((s[1] as u32).wrapping_mul(m.weight[1] as u32))
        .wrapping_add((s[2] as u32).wrapping_mul(m.weight[2] as u32));
    let x = i32::from(((dot as i32) >> 17) as i16).clamp(-2047, 2047);
    let index = (((x + 2048) >> 8) & 15) as usize;
    let low = i32::from(m.map[index]);
    let mapped = low + (((i32::from(m.map[index + 1]) - low) * (x & 255)) >> 8);
    let p = (3 * squash(x) + mapped) >> 2;
    let bit = c.bit(p, bit);
    let which = bit as usize & 1;
    update(byte, bit, g.byte[which]);
    update(state, bit, g.state[which]);
    update(all, bit, g.all[which]);
    update(&mut m.map[index], bit, g.mixer[which]);
    update(&mut m.map[index + 1], bit, g.mixer[which]);
    let error = p - if bit == 0 { 4095 } else { 1 };
    for k in 0..3 {
        m.weight[k] = m.weight[k].wrapping_sub(g.learn[k].wrapping_mul(error).wrapping_mul(s[k]) >> 16);
    }
    bit
}

/// Counters for the three contexts of a choice with `N` bits: by the byte, by the recent past, by nothing.
struct Set<const N: usize> {
    byte: [[i16; N]; 256],
    state: [[i16; N]; 256],
    all: [i16; N],
}

struct Models {
    rank_first: Set<1>,
    rank_size: Set<8>,
    rank_rest: Set<256>,
    rank_escape: Set<256>,
    run_first: Set<1>,
    run_size: Set<32>,
    run_rest: [Set<32>; 32],
    mix_rank: [Mixer; 256],
    mix_rank_size: [[Mixer; 8]; 8],
    mix_rank_rest: [Mixer; 8],
    mix_escape: [Mixer; 256],
    mix_run: [Mixer; 256],
    mix_run_size: [[Mixer; 32]; 32],
    mix_run_rest: [Mixer; 32],
}

impl Models {
    fn reset(&mut self) {
        fn set<const N: usize>(s: &mut Set<N>) {
            s.byte.as_flattened_mut().fill(2048);
            s.state.as_flattened_mut().fill(2048);
            s.all.fill(2048);
        }
        set(&mut self.rank_first);
        set(&mut self.rank_size);
        set(&mut self.rank_rest);
        set(&mut self.rank_escape);
        set(&mut self.run_first);
        set(&mut self.run_size);
        self.run_rest.iter_mut().for_each(set);
        let mut fresh = Mixer { weight: [2048 << 5, 2048 << 5, 0], map: [0; 17] };
        for (p, to) in fresh.map.iter_mut().enumerate() {
            *to = squash((p as i32 - 8) * 256) as i16;
        }
        self.mix_rank.fill(fresh);
        self.mix_rank_size.as_flattened_mut().fill(fresh);
        self.mix_rank_rest.fill(fresh);
        self.mix_escape.fill(fresh);
        self.mix_run.fill(fresh);
        self.mix_run_size.as_flattened_mut().fill(fresh);
        self.mix_run_rest.fill(fresh);
    }
}

/// Scratch memory, reusable between calls.
#[derive(Default)]
pub struct Workspace {
    ranks: Vec<u8>,
    models: Option<Box<Models>>,
}
impl Workspace {
    fn parts(&mut self) -> (&mut Vec<u8>, &mut Models) {
        let models = self.models.get_or_insert_with(|| {
            // Models is nothing but integers, for which all zeros is a value
            unsafe { crate::base::heap::zeroed::<Models>() }
        });
        models.reset();
        (&mut self.ranks, models)
    }
}

/// Worst case size of `encode()` output for n input bytes.
pub const fn bound(n: usize) -> usize {
    n + 1024
}

struct Encoder<'a> {
    low: u64,
    range: u32,
    pending: u32,
    cache: u32,
    out: &'a mut [u8],
    at: usize,
}
impl Encoder<'_> {
    fn put(&mut self, word: u32) {
        if self.at + 2 <= self.out.len() {
            self.out[self.at..self.at + 2].copy_from_slice(&(word as u16).to_le_bytes());
        }
        self.at += 2;
    }
    #[inline(never)]
    fn shift(&mut self) {
        let (low, carry) = (self.low as u32, (self.low >> 32) as u32);
        if low < 0xffff_0000 || carry != 0 {
            self.put(self.cache.wrapping_add(carry));
            while self.pending != 0 {
                self.put(carry.wrapping_sub(1));
                self.pending -= 1;
            }
            self.cache = low >> 16;
        } else {
            self.pending += 1;
        }
        self.low = u64::from(low << 16);
    }
}
impl Coder for Encoder<'_> {
    #[inline(always)]
    fn bit(&mut self, p: i32, bit: u32) -> u32 {
        if self.range < 0x10000 {
            self.shift();
            self.range <<= 16;
        }
        let r = (self.range >> 12) * p as u32;
        if bit == 0 {
            self.range = r;
        } else {
            self.low += u64::from(r);
            self.range -= r;
        }
        bit
    }
}

struct Decoder<'a> {
    code: u32,
    range: u32,
    input: &'a [u8],
    at: usize,
}
impl Decoder<'_> {
    /// Zeros behind the end.
    #[inline(always)]
    fn word(&mut self) -> u32 {
        let w = self.input.get(self.at..self.at + 2).map_or(0, |w| u32::from(u16::from_le_bytes([w[0], w[1]])));
        self.at += 2;
        w
    }
}
impl Coder for Decoder<'_> {
    #[inline(always)]
    fn bit(&mut self, p: i32, _: u32) -> u32 {
        if self.range < 0x10000 {
            self.range <<= 16;
            self.code = (self.code << 16) | self.word();
        }
        let r = (self.range >> 12).wrapping_mul(p as u32);
        if self.code >= r {
            self.range = self.range.wrapping_sub(r);
            self.code -= r;
            1
        } else {
            self.range = r;
            0
        }
    }
}

/// What has happened lately; chooses the contexts.
struct History {
    rank0: usize,
    rank4: usize,
    run: usize,
    average: u32,
    /// Size class of the last rank and run of each byte.
    ranks: [u8; 256],
    runs: [u8; 256],
}
impl History {
    fn new() -> Self {
        Self { rank0: 0, rank4: 0, run: 0, average: 0, ranks: [0; 256], runs: [0; 256] }
    }
}

/// Codes the rank of the byte that follows the run of `byte`; 1 to 255. `top` is the size class of the largest one.
#[inline(always)]
fn code_rank<C: Coder>(c: &mut C, m: &mut Models, h: &mut History, byte: usize, top: u32, rank: u32) -> u32 {
    let history = usize::from(h.ranks[byte] & 7);
    let state = usize::from(TABLES[RANK_STATE + ((h.run << 11) | (h.rank4 << 3) | history)]);
    if h.average >= 32 {
        // ranks are mostly large here: bit by bit from the top
        let s = &mut m.rank_escape;
        let mut context = 1;
        for k in (0..=top).rev() {
            let at = context & 255;
            let bit = model(
                c,
                &mut m.mix_escape[at],
                &mut s.byte[byte][at],
                &mut s.state[state][at],
                &mut s.all[at],
                &RANK_P,
                (rank >> k) & 1,
            );
            context += context + bit as usize;
        }
        let rank = (context - (1 << (top + 1))) as u32;
        h.ranks[byte] = rank.max(1).ilog2() as u8;
        return rank;
    }
    let size = rank.max(1).ilog2();
    let s = &mut m.rank_first;
    let more = model(
        c,
        &mut m.mix_rank[byte],
        &mut s.byte[byte][0],
        &mut s.state[state][0],
        &mut s.all[0],
        &RANK_T,
        u32::from(rank != 1),
    );
    if more == 0 {
        h.ranks[byte] = 0;
        return 1;
    }
    // how many bits it has, in unary
    let s = &mut m.rank_size;
    let mut bits = 1;
    let mut row = history.max(1);
    while bits < top as usize {
        let k = (bits - 1) & 7;
        let bit = model(
            c,
            &mut m.mix_rank_size[row][bits & 7],
            &mut s.byte[byte][k],
            &mut s.state[state][k],
            &mut s.all[k],
            &RANK_E,
            u32::from(size as usize > bits),
        );
        if bit == 0 {
            break;
        }
        bits += 1;
        row = history.max(bits) & 7;
    }
    h.ranks[byte] = bits as u8;
    let s = &mut m.rank_rest;
    let start = 1usize << bits;
    let mut context = 1;
    for k in (0..bits).rev() {
        let at = (start + context) & 255;
        let bit = model(
            c,
            &mut m.mix_rank_rest[bits & 7],
            &mut s.byte[byte][at],
            &mut s.state[state][at],
            &mut s.all[at],
            &RANK_M,
            (rank >> k) & 1,
        );
        context += context + bit as usize;
    }
    context as u32
}

/// Codes the length of a run. None when the input is damaged.
#[inline(always)]
fn code_run<C: Coder>(c: &mut C, m: &mut Models, h: &mut History, byte: usize, rank: u32, run: u32) -> Option<u32> {
    let history = usize::from(h.runs[byte]);
    let state = usize::from(
        TABLES[RUN_STATE + ((h.rank0 << 10) | (h.run << 6) | ((rank as usize).min(7) << 3) | history.min(7))],
    );
    let size = run.max(1).ilog2() as usize;
    let s = &mut m.run_first;
    let more = model(
        c,
        &mut m.mix_run[byte],
        &mut s.byte[byte][0],
        &mut s.state[state][0],
        &mut s.all[0],
        &RUN_T,
        u32::from(run != 1),
    );
    if more == 0 {
        h.runs[byte] = (h.runs[byte] + 2) >> 2;
        return Some(1);
    }
    let s = &mut m.run_size;
    let mut bits = 1;
    let mut row = history.max(1);
    loop {
        let k = bits - 1;
        let bit = model(
            c,
            &mut m.mix_run_size[row & 31][bits],
            &mut s.byte[byte][k],
            &mut s.state[state][k],
            &mut s.all[k],
            &RUN_E,
            u32::from(size > bits),
        );
        if bit == 0 {
            break;
        }
        bits += 1;
        if bits > 25 {
            return None; // no block is that long
        }
        row = history.max(bits);
    }
    h.runs[byte] = ((usize::from(h.runs[byte]) + 3 * bits + 3) >> 2) as u8;
    let s = &mut m.run_rest[bits];
    let (mut context, mut value) = (1, 1u32);
    for k in (0..bits).rev() {
        let at = context & 31;
        let bit = model(
            c,
            &mut m.mix_run_rest[bits],
            &mut s.byte[byte][at],
            &mut s.state[state][at],
            &mut s.all[at],
            &RUN_M,
            (run >> k) & 1,
        );
        value += value + bit;
        context = if bits <= 5 { context + context + bit as usize } else { context + 1 };
    }
    Some(value)
}

#[inline(always)]
fn remember(h: &mut History, rank: u32, run: u32) {
    h.rank0 = ((h.rank0 << 1) | usize::from(rank == 0)) & 7;
    h.rank4 = ((h.rank4 << 2) | rank.min(3) as usize) & 0xff;
    h.run = ((h.run << 1) | usize::from(run < 3)) & 15;
}

/// The bytes of the alphabet in order of first appearance, each by the bits that are still open. A repeat of the one
/// before ends the list. Returns the size class of the largest rank.
fn code_alphabet<C: Coder>(c: &mut C, table: &mut [u8; 256]) -> u32 {
    let mut used = [false; 256];
    let mut last = 256;
    for rank in 0..256 {
        let wanted = u32::from(table[rank]);
        let mut found = 0usize;
        for k in (0..8).rev() {
            let (mut zero, mut one) = (false, false);
            for x in found << (k + 1)..(found + 1) << (k + 1) {
                if x == last || !used[x] {
                    if (x >> k) & 1 == 0 {
                        zero = true;
                    } else {
                        one = true;
                    }
                }
            }
            let bit = if zero && one { c.even((wanted >> k) & 1) } else { u32::from(one) };
            found += found + bit as usize;
        }
        table[rank] = found as u8;
        if found == last {
            return if rank > 1 { (rank as u32 - 1).ilog2() } else { 0 };
        }
        last = found;
        used[found] = true;
    }
    7
}

/// Ranks by last use, one for each run, from the back. Leaves in `table` the bytes in the order in which they first
/// appear. Returns where the ranks begin in `ranks`, which gets data.len() bytes.
fn rank_runs(data: &[u8], ranks: &mut [u8], table: &mut [u8; 256]) -> usize {
    let n = data.len();
    let mut seen = [false; 256];
    for (i, t) in table.iter_mut().enumerate() {
        *t = i as u8;
    }
    if data[n - 1] == 0 {
        table.swap(0, 1);
    }
    let (mut index, mut symbols, mut i) = (n, 0u8, n);
    while i > 0 {
        let byte = data[i - 1];
        i -= 1;
        while i > 0 && data[i - 1] == byte {
            i -= 1;
        }
        // move to the front; the byte is never at the front already, except perhaps at the very start
        let mut before = table[0];
        table[0] = byte;
        let mut rank = 1;
        loop {
            let here = table[rank];
            table[rank] = before;
            if here == byte || rank == 255 {
                break;
            }
            before = here;
            rank += 1;
        }
        if !seen[usize::from(byte)] {
            seen[usize::from(byte)] = true;
            rank = usize::from(symbols);
            symbols = symbols.wrapping_add(1);
        }
        index -= 1;
        ranks[index] = rank as u8;
    }
    ranks[n - 1] = 1;
    for rank in 1..256 {
        if !seen[usize::from(table[rank])] {
            table[rank] = table[rank - 1];
            break;
        }
    }
    index
}

fn run_length(data: &[u8]) -> usize {
    let byte = data[0];
    let pattern = u64::from(byte) * 0x0101_0101_0101_0101;
    let mut at = 1;
    while let Some(word) = data.get(at..at + 8) {
        let x = u64::from_le_bytes(word.try_into().unwrap()) ^ pattern;
        if x != 0 {
            return at + x.trailing_zeros() as usize / 8;
        }
        at += 8;
    }
    at + data[at..].iter().take_while(|b| **b == byte).count()
}

/// Codes data into out and returns the number of bytes used, or 0 when the result would not be smaller than the data
/// (store the data then). `out` has at least bound(data.len()) bytes.
pub fn encode(data: &[u8], out: &mut [u8], ws: &mut Workspace) -> usize {
    let n = data.len();
    if n == 0 {
        return 0;
    }
    let (ranks, m) = ws.parts();
    ranks.resize(n, 0);
    let mut table = [0u8; 256];
    let mut next = rank_runs(data, ranks, &mut table);
    let mut c = Encoder { low: 0, range: u32::MAX, pending: 0, cache: 0, out, at: 0 };
    for k in (0..32).rev() {
        c.even((n as u32 >> k) & 1);
    }
    let top = code_alphabet(&mut c, &mut table);
    let mut h = History::new();
    let mut at = 0;
    while next < n {
        if c.at + 2 * c.pending as usize >= n {
            return 0;
        }
        let byte = usize::from(data[at]);
        let run = run_length(&data[at..]);
        at += run;
        let rank = u32::from(ranks[next]);
        next += 1;
        let coded = code_rank(&mut c, m, &mut h, byte, top, rank);
        debug_assert_eq!(coded, rank);
        h.average = (h.average * 124 + rank * 4) >> 7;
        let rank = rank - 1;
        code_run(&mut c, m, &mut h, byte, rank, run as u32);
        remember(&mut h, rank, run as u32);
    }
    if c.range < 0x10000 {
        c.shift();
    }
    c.shift();
    c.shift();
    c.shift();
    if c.at >= n { 0 } else { c.at }
}

/// Fills all of `out` from `input`. False when the input is damaged.
pub fn decode(input: &[u8], out: &mut [u8], ws: &mut Workspace) -> bool {
    let n = out.len();
    if n == 0 {
        return input.is_empty();
    }
    let (_, m) = ws.parts();
    let mut c = Decoder { code: 0, range: u32::MAX, input, at: 0 };
    for _ in 0..3 {
        c.code = (c.code << 16) | c.word();
    }
    let mut length = 0u32;
    for _ in 0..32 {
        length = length << 1 | c.even(0);
    }
    if length as usize != n {
        return false;
    }
    let mut table = [0u8; 256];
    let top = code_alphabet(&mut c, &mut table);
    let mut h = History::new();
    let mut at = 0;
    while at < n {
        let byte = table[0];
        let rank = code_rank(&mut c, m, &mut h, usize::from(byte), top, 0);
        if rank == 0 || rank > 255 {
            return false;
        }
        table.copy_within(1..=rank as usize, 0);
        table[rank as usize] = byte;
        h.average = (h.average * 124 + rank * 4) >> 7;
        let rank = rank - 1;
        let Some(run) = code_run(&mut c, m, &mut h, usize::from(byte), rank, 0) else {
            return false;
        };
        let run_end = at + run as usize;
        if run_end > n {
            return false;
        }
        out[at..run_end].fill(byte);
        at = run_end;
        remember(&mut h, rank, run);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn there_and_back(data: &[u8], ws: &mut Workspace) {
        let mut out = vec![0; bound(data.len())];
        let size = encode(data, &mut out, ws);
        if size == 0 {
            return;
        }
        let mut back = vec![0; data.len()];
        assert!(decode(&out[..size], &mut back, ws), "{} bytes", data.len());
        assert_eq!(back, data);
    }

    #[test]
    fn round_trips() {
        let mut ws = Workspace::default();
        let mut x = 1u32;
        let mut random = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        for n in [1, 2, 3, 15, 16, 17, 100, 1000, 70000] {
            for alphabet in [1, 2, 3, 5, 40, 256] {
                for longest in [1, 3, 400] {
                    let mut data = Vec::new();
                    while data.len() < n {
                        let (byte, run) = ((random() % alphabet) as u8, 1 + random() % longest);
                        data.extend(std::iter::repeat_n(byte, run as usize));
                    }
                    data.truncate(n);
                    there_and_back(&data, &mut ws);
                }
            }
        }
        there_and_back(&vec![0; 100_000], &mut ws);
        there_and_back(&vec![7; 1 << 20], &mut ws);
    }

    #[test]
    fn hostile_input() {
        let mut ws = Workspace::default();
        let data: Vec<u8> = (0..5000u32).map(|i| (i * i / 700) as u8 % 23).collect();
        let mut out = vec![0; bound(data.len())];
        let size = encode(&data, &mut out, &mut ws);
        assert!(size > 0);
        let mut back = vec![0; data.len()];
        for i in 0..size {
            for flip in [1u8, 128, 255] {
                out[i] ^= flip;
                decode(&out[..size], &mut back, &mut ws);
                out[i] ^= flip;
            }
            decode(&out[..i], &mut back, &mut ws);
        }
        let mut x = 7u32;
        for _ in 0..2000 {
            let junk: Vec<u8> = (0..64)
                .map(|_| {
                    x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    (x >> 16) as u8
                })
                .collect();
            decode(&junk, &mut back, &mut ws);
        }
    }
}
