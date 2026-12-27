//! The restore of a long token stream, a block of 64 bytes at a time. Same answer as `run_fast`, about 1.36
//! times as fast: capital signs are taken out of the list of tokens with one compare for the block, a token needs one
//! table entry, and the room in the output is checked once a block.
//!
//! What the encoder never writes (a capital or upper sign not followed by a word code) is not handled here: the answer
//! is then "not mine" and `run_fast` restores the whole stream as before.
//!
//! Why nothing leaves a buffer, for any token bytes and any dictionary that `parse` or `build` gives:
//!  * Entry index: `lead[c]` is (base, 0) with base < entries.len(), or (base, 255) with base = single + 256 * lead and
//!    lead < codes - 3 - single, so base + 255 < special <= entries.len(). Asserted for all c in `tables`.
//!  * Stores: a token writes a space and 16 bytes at most one byte later, the last at o + 16, and moves o by 17 at
//!    most. With room = limit - o: a block starts its unchecked tokens only if room >= MARGIN, so each of its at most
//!    64 tokens has room >= MARGIN - 63 * 17 > 17; otherwise every token is checked for room >= 17. So no store
//!    reaches limit, let alone limit + SLACK.
//!  * Loads: a block is taken only if 65 token bytes are left, so the byte after any of its starts exists.
use super::*;

const MARGIN: usize = 64 * 17 + 64;

/// Everything a token needs after its index.
#[repr(C, align(32))]
#[derive(Clone, Copy)]
struct Entry {
    word: [u8; 16],
    // byte 0: bit b set when a space goes in front after class b; byte 1: length; bit 16: the first byte is a lower
    // case letter; bit 17: not a word code; bit 20: a rare case; byte 3: class
    meta: u32,
    _pad: [u32; 3],
}
const NOT_WORD: u32 = 1 << 17;
const RARE: u32 = 1 << 20;

pub(super) struct Tables {
    entries: Vec<Entry>,
    lead: [u64; 256], // base, and in the high half the mask over the byte after
    low: [u8; 16],
    high: [u8; 16],
}

impl Dictionary {
    fn block_tables(&self) -> Box<Tables> {
        let r = self.restore_tables();
        let count = self.len.len();
        let entries: Vec<Entry> = r
            .meta
            .iter()
            .zip(&r.text)
            .enumerate()
            .map(|(i, (m, w))| {
                let what = if m.place == OTHER {
                    RARE
                } else {
                    // after nothing: never; after a literal: before a word code; after a word code: before either
                    [0b000, 0b100, 0b110][usize::from(m.class.min(2))]
                };
                let meta = what
                    | u32::from(m.len) << 8
                    | u32::from(m.low) << 16
                    | if i >= count { NOT_WORD } else { 0 }
                    | u32::from(m.class) << 24;
                Entry { word: w.0, meta, _pad: [0; 3] }
            })
            .collect();
        let lead: [u64; 256] = core::array::from_fn(|c| u64::from(r.base[c]) | u64::from(r.mask[c]) << 32);
        debug_assert!((0..256).all(|c| ((r.base[c] + r.mask[c]) as usize) < entries.len()));
        Box::new(Tables { entries, lead, low: r.low, high: r.high })
    }

    /// The body of a long token stream. Stops where `run_fast` stops and leaves `x` as it would. False, with `x` as it
    /// was: the stream holds something the encoder never writes.
    ///
    /// # Safety
    /// The dictionary is not empty, `x` points into a token slice and an output of at least 32 bytes.
    #[inline(never)]
    pub(super) unsafe fn run_blocks(&self, x: &mut Decoding<'_>) -> bool {
        let t = &**self.tables.get_or_init(|| self.block_tables());
        let entries = t.entries.as_ptr();
        let count = self.len.len();
        let rows_low = _mm256_broadcastsi128_si256(load(t.low.as_ptr()));
        let rows_high = _mm256_broadcastsi128_si256(load(t.high.as_ptr()));
        let bit =
            _mm256_broadcastsi128_si256(_mm_setr_epi8(1, 2, 4, 8, 16, 32, 64, -128, 1, 2, 4, 8, 16, 32, 64, -128));
        let nibble = _mm256_set1_epi8(15);
        let cap = _mm256_set1_epi8(self.codes[0] as i8);
        let tokens = x.p;
        let n = x.end.offset_from(x.p) as usize;
        let limit = x.limit;
        let mut o = x.o;
        // `all`: capitals for the next word; `odd`: a capital sign met something that is no word code
        let (mut before, mut all, mut odd, mut carry, mut cap_carry) = (0u32, false, 0u32, 0u64, 0u64);
        let mut at = 0;
        // Some(k): no room for another unchecked token; the careful loop goes on from byte k
        let mut stopped = None;
        'blocks: while at + 65 <= n {
            let q = tokens.add(at);
            let a: __m256i = load(q);
            let c: __m256i = load(q.add(32));
            let takes = |v: __m256i| {
                let l = _mm256_and_si256(v, nibble);
                let h = _mm256_and_si256(_mm256_srli_epi16::<4>(v), nibble);
                let row = _mm256_blendv_epi8(_mm256_shuffle_epi8(rows_low, l), _mm256_shuffle_epi8(rows_high, l), v);
                let miss =
                    _mm256_cmpeq_epi8(_mm256_and_si256(row, _mm256_shuffle_epi8(bit, h)), _mm256_setzero_si256());
                u64::from(!(_mm256_movemask_epi8(miss) as u32))
            };
            let leads = takes(a) | takes(c) << 32;
            let is_cap = u64::from(_mm256_movemask_epi8(_mm256_cmpeq_epi8(a, cap)) as u32)
                | u64::from(_mm256_movemask_epi8(_mm256_cmpeq_epi8(c, cap)) as u32) << 32;
            // where tokens begin in these 64 bytes: the way simdjson finds escaped characters
            const ODD: u64 = 0xaaaa_aaaa_aaaa_aaaa;
            let potential = leads & !carry;
            let code = ((potential << 1) | ODD).wrapping_sub(potential) ^ ODD;
            let starts = !(code ^ (leads | carry));
            carry = (code & leads) >> 63;
            // a capital sign writes nothing: it only marks the token after it
            let signs = starts & is_cap;
            let caps = signs << 1 | cap_carry;
            cap_carry = signs >> 63;
            let mut s = starts & !signs;
            macro_rules! room {
                ($checked:literal) => {
                    if $checked && unlikely((limit.offset_from(o) as usize) < 17) {
                        stopped = Some(at + s.trailing_zeros() as usize);
                        cap_carry = (caps >> s.trailing_zeros()) & 1;
                        break 'blocks;
                    }
                };
            }
            // the word after an upper sign
            macro_rules! capitals {
                ($checked:literal) => {{
                    room!($checked);
                    let here = s.trailing_zeros();
                    s &= s.wrapping_sub(1);
                    let p = q.add(here as usize);
                    let lead = *t.lead.get_unchecked(usize::from(*p));
                    let index = (lead as u32 + (u32::from(*p.add(1)) & (lead >> 32) as u32)) as usize;
                    if index >= count || (caps >> here) & 1 != 0 {
                        return false;
                    }
                    let e = entries.add(index);
                    let m = (*e).meta;
                    *o = b' ';
                    let to = o.add(((m >> before) & 1) as usize);
                    store(to, load::<__m128i>((*e).word.as_ptr()));
                    let len = ((m >> 8) & 255) as usize;
                    for j in 0..len {
                        if (*to.add(j)).is_ascii_lowercase() {
                            *to.add(j) -= 32;
                        }
                    }
                    all = false;
                    before = m >> 24;
                    o = to.add(len);
                }};
            }
            macro_rules! token {
                ($outer:lifetime, $checked:literal, $caps:literal) => {{
                    room!($checked);
                    let here = s.trailing_zeros();
                    s &= s.wrapping_sub(1);
                    let p = q.add(here as usize);
                    let lead = *t.lead.get_unchecked(usize::from(*p));
                    let index = (lead as u32 + (u32::from(*p.add(1)) & (lead >> 32) as u32)) as usize;
                    let e = entries.add(index).cast::<u8>();
                    let m = load::<u32>(e.add(16));
                    let first = if $caps { (caps >> here) as u32 & 1 } else { 0 };
                    if likely(m & RARE == 0) {
                        let up = _mm_cvtsi32_si128(((first & (m >> 16)) << 5) as i32);
                        let word = _mm_xor_si128(load(e), up);
                        *o = b' ';
                        let to = o.add(((m >> before) & 1) as usize);
                        store(to, word);
                        odd |= first & (m >> 17);
                        before = u32::from(*e.add(19));
                        o = to.add(usize::from(*e.add(17)));
                    } else {
                        if first != 0 {
                            return false;
                        }
                        match self.kind[usize::from(*p)] {
                            Kind::Upper => {
                                if s != 0 {
                                    capitals!($checked);
                                } else {
                                    all = true;
                                }
                                continue $outer; // the count of what is left has changed
                            }
                            Kind::Escape => {
                                let raw = *p.add(1);
                                let letter = is_letter(raw);
                                if letter && before == 2 {
                                    *o = b' ';
                                    o = o.add(1);
                                }
                                *o = raw;
                                o = o.add(1);
                                before = u32::from(letter);
                            }
                            _ => return false,
                        }
                    }
                }};
            }
            macro_rules! block {
                ($checked:literal, $caps:literal) => {
                    'quads: loop {
                        let mut quads = s.count_ones() / 4;
                        while quads != 0 {
                            token!('quads, $checked, $caps);
                            token!('quads, $checked, $caps);
                            token!('quads, $checked, $caps);
                            token!('quads, $checked, $caps);
                            quads -= 1;
                        }
                        while s != 0 {
                            token!('quads, $checked, $caps);
                        }
                        break;
                    }
                };
            }
            if likely(limit.offset_from(o) as usize >= MARGIN) {
                if unlikely(all) && s != 0 {
                    capitals!(false);
                }
                if caps == 0 {
                    block!(false, false);
                } else {
                    block!(false, true);
                }
            } else {
                if unlikely(all) && s != 0 {
                    capitals!(true);
                }
                block!(true, true);
            }
            at += 64;
        }
        if odd != 0 {
            return false;
        }
        // hand over to the careful loop: a byte taken by the last code, and a sign still waiting
        x.p = tokens.add(stopped.unwrap_or(at + carry as usize));
        x.o = o;
        x.prev = before;
        x.flag = if cap_carry != 0 { 1 } else { 2 * u32::from(all) };
        true
    }
}
