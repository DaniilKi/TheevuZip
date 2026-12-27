//! The quick codec: LZ77 with static entropy coding, for the fastest level.
//!
//! Blocks stand alone. A block is cut into segments of 256 KB. The matches of a segment are found first, then
//! everything is counted and coded with Huffman codes that hold for the segment. Codes for literals depend on the byte
//! before, which matters most where bytes stand for whole words.
mod decode;
mod encode;
mod lists;
#[cfg(feature = "testing")]
pub mod odd;
pub(super) mod search;

pub use decode::decode;
pub use encode::encode;

use crate::base::{Buffer, log2_floor};

pub const MAX_BLOCK: usize = 1 << 22;
pub(super) const SEGMENT: usize = 1 << 18;

/// Working memory of `encode()` and `decode()`. Keep it for the next block.
#[derive(Default)]
pub struct Workspace {
    pub long_table: bool, // a match table twice as large, for level -1
    pub longer_table: bool, // twice as large again, for blocks over 1 MiB
    pub longest_table: bool, // and again, where they are not text
    finder: Buffer<u32>, // where strings were last seen
    parts: Buffer<u8>,   // literals, tokens and so on of a segment
    pairs: Buffer<u16>,  // how often a byte follows another one
    tables: Buffer<u16>, // for decoding
}

/// Worst case size of `encode()` output for n input bytes.
pub const fn bound(n: usize) -> usize {
    n + n / 16 + 4096
}

// ---- sequences
//
// A segment is a list of sequences: some literals, then a copy of earlier data. One byte, the token, holds both lengths
// if they are short, and where the distance comes from: a new one or one of the last three.

pub(super) const NEW: u32 = 0;
pub(super) const LAST: u32 = 1;
pub(super) const SECOND: u32 = 2;

const MIN_MATCH: u8 = 3; // with a new distance
const MIN_REPEAT: u8 = 2; // with an old one

#[derive(Clone, Copy)]
#[repr(C)]
struct Token {
    literals: u8,
    length: u8,
    source: u8,
    more: u8, // 1: more literals, 2: longer; the rests are in lists of their own
}

/// Tokens by source: how many literals and lengths have a code of their own; the last of each means "more".
struct TokenGroup {
    first: u8,
    literals: u8,
    lengths: u8,
    shortest: u8,
}
static GROUPS: [TokenGroup; 4] = [
    TokenGroup { first: 0, literals: 8, lengths: 16, shortest: MIN_MATCH },
    TokenGroup { first: 128, literals: 8, lengths: 8, shortest: MIN_REPEAT },
    TokenGroup { first: 192, literals: 4, lengths: 8, shortest: MIN_REPEAT },
    TokenGroup { first: 224, literals: 4, lengths: 8, shortest: MIN_REPEAT },
];
static TOKENS: [Token; 256] = {
    let mut t = [Token { literals: 0, length: 0, source: 0, more: 0 }; 256];
    let mut s = 0;
    while s < 4 {
        let g = &GROUPS[s];
        let mut m = 0;
        while m < g.lengths {
            let mut l = 0;
            while l < g.literals {
                let more = (l + 1 == g.literals) as u8 | ((m + 1 == g.lengths) as u8) << 1;
                t[(g.first + m * g.literals + l) as usize] =
                    Token { literals: l, length: g.shortest + m, source: s as u8, more };
                l += 1;
            }
            m += 1;
        }
        s += 1;
    }
    t
};

/// Rests of lengths take one byte. This value means that three more follow with the real one.
const LONG_REST: u32 = 255;

/// Distances: the lowest two bits and the number of bits above them make a class, the bits below the top one follow as
/// they are. Distances in tables and programs are often multiples of four.
#[derive(Clone, Copy)]
#[repr(C)]
struct Distance {
    base: u32,
    bits: u32,
}
const DISTANCE_CLASSES: usize = 4 + 20 * 4;
#[inline(always)]
fn distance_class(d: u32) -> u32 {
    let high = d >> 2;
    if high != 0 { 4 + log2_floor(high) * 4 + (d & 3) } else { d }
}
static DISTANCES: [Distance; 256] = {
    let mut t = [Distance { base: 0, bits: 0 }; 256]; // base 0, an impossible distance, for classes that do not exist
    let mut c = 0;
    while c < DISTANCE_CLASSES {
        let k = c as u32;
        t[c] = if c < 4 {
            Distance { base: k, bits: 0 }
        } else {
            Distance { base: 4 << ((k - 4) / 4) | (k & 3), bits: (k - 4) / 4 }
        };
        c += 1;
    }
    t
};

#[cfg(test)]
mod damaged {
    use super::*;

    /// Cut and changed streams: a refusal or garbage, never a write past the output.
    #[test]
    fn never_writes_past_the_output() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        // short periods as well, so that copies overlap themselves at every distance
        let mut data = Vec::new();
        while data.len() < 300_000 {
            let period = 1 + rnd(40) as usize;
            let piece: Vec<u8> = (0..period).map(|_| b'a' + rnd(20) as u8).collect();
            for i in 0..rnd(200) as usize {
                data.push(piece[i % period]);
            }
            for _ in 0..rnd(8) {
                data.push(rnd(256) as u8);
            }
        }
        let n = data.len();
        data.resize(n + 64, 0);
        let mut coded = vec![0u8; bound(n) + 64];
        // SAFETY: room as asked for
        let size = unsafe { encode(data.as_ptr(), n, coded.as_mut_ptr(), &mut Workspace::default()) };
        assert!(size > 0 && size < n);
        coded.truncate(size + 64);
        let mut ws = Workspace::default();
        let mut run = |input: &[u8], size: usize, want: usize| {
            let mut out = vec![0xA5u8; want + 256];
            // SAFETY: the input has 64 bytes to spare and the output `want`
            let done = unsafe { decode(input.as_ptr(), size, out.as_mut_ptr(), want, &mut ws) };
            assert!(out[want..].iter().all(|&c| c == 0xA5), "wrote past the output");
            (done, out)
        };
        let (done, out) = run(&coded, size, n);
        assert!(done && out[..n] == data[..n]);
        for _ in 0..4_000 {
            let mut bad = coded.clone();
            let mut length = size;
            for _ in 0..1 + rnd(4) {
                let at = rnd(size as u64) as usize;
                bad[at] ^= 1 << rnd(8);
            }
            if rnd(4) == 0 {
                length = rnd(size as u64) as usize;
                bad[length..].fill(0);
            }
            let want = if rnd(4) == 0 { 1 + rnd(n as u64) as usize } else { n };
            run(&bad, length, want);
        }
    }
}
