//! A cheap context mixing kernel: a bit predictor in integers only, with no gathers.
//!
//! Interface: `new`, `begin` (the contexts of the next byte), `predict`, `update`, `reset`. It knows no coder.
//!
//! State:
//! * nine contexts, each with a table of slots of sixteen 16-bit words: a check value and the fifteen counters of a
//!   half byte's tree. A counter is 12 bits of probability and 4 bits of visit count; 0 is "never visited".
//! * three weight tables of 16 lanes. One set from each predicts by itself; a small final mixer adds the three logits.
//! * a correction table over (state of the expected byte, bits so far, top 4 bits of the previous byte) and the
//!   logit.
//!
//! Lanes: 0..9 the contexts' stretched probabilities, 14 the expected byte's next bit (-1, 0, +1 in Q8), 15 a bias.
//! Logits are Q8 in -2047..=2047, probabilities of a one are of 65536.
//!
//! The vector steps (`dot`, `train`, `step`) each have a scalar twin with the same result; `scalar_check` compares them.
//! On a target without AVX2 the twins are used.

/// Contexts.
pub const N: usize = 9;
const LIMIT: u16 = 15;
/// Learning rate of the weight sets: `LR + LR0 * 1024 / (bytes / 4 + 1024)`.
const LR: i32 = 500;
const LR0: i32 = 6000;
const WSHIFT: i32 = 12;
const FSHIFT: i32 = 13;
/// Slots per context: log2 of the block length, less this, kept in 10..=18.
const SHRINK: i32 = 2;

#[repr(C, align(32))]
#[derive(Clone, Copy)]
struct V([i16; 16]);

#[repr(C, align(64))]
#[derive(Clone, Copy)]
struct Line([u16; 32]);

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn madvise(addr: *mut u8, length: usize, advice: i32) -> i32;
}

/// The context tables in one piece, on huge pages where the system gives them.
struct Lines {
    ptr: *mut Line,
    n: usize,
}
impl Lines {
    fn layout(n: usize) -> std::alloc::Layout {
        std::alloc::Layout::from_size_align(n * size_of::<Line>(), 1 << 21).expect("table size")
    }
    fn new(n: usize) -> Lines {
        let l = Lines::layout(n);
        // SAFETY: the size is not zero; all of it is written before it is read
        unsafe {
            let raw = crate::base::heap::prepared(|| unsafe { std::alloc::alloc(l) });
            if raw.is_null() {
                crate::base::memory::no_memory();
            }
            #[cfg(target_os = "linux")]
            madvise(raw, l.size(), 14);
            // after the advice, so that the pages are huge ones from their first touch
            raw.write_bytes(0, l.size());
            Lines { ptr: raw.cast(), n }
        }
    }
    fn clear(&mut self) {
        // SAFETY: `n` lines were allocated
        unsafe { self.ptr.write_bytes(0, self.n) }
    }
}
impl Drop for Lines {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with the same layout
        unsafe { std::alloc::dealloc(self.ptr.cast(), Lines::layout(self.n)) }
    }
}

/// What a byte's prediction may depend on.
pub struct Byte {
    /// one key per context
    pub keys: [u64; N],
    /// the byte a match would give, 0..=255, or 256 for none
    pub expected: u32,
    /// selects the second weight set when no expected byte is in play
    pub previous: u8,
    /// selects the third weight set, below 132
    pub column: usize,
}

pub struct Kernel {
    squash: Box<[u16; 4096]>,
    stretch: Box<[i16; 4096]>,
    tables: Lines,
    bits: u32,
    first: Vec<V>,
    second: Vec<V>,
    third: Vec<V>,
    last: [[i32; 4]; 24],
    fine: Vec<u16>,
    // the byte
    keys: [u64; N],
    at: [(usize, u16); N],
    slot: [usize; N], // index of the slot's first word
    expected: u32,
    previous: u32,
    column: usize,
    c0: u32,
    node: usize,
    seen: u32,
    rate: i32,
    // the bit
    x: V,
    counters: V,
    sel: [usize; 3],
    logit: [i32; 3],
    fin: usize,
    mixed: i32,
    fine_at: usize,
    fine_part: i32,
}

// ---- the three vector steps and their scalar twins

#[inline(always)]
fn mulhrs(a: i16, b: i16) -> i16 {
    (((i32::from(a) * i32::from(b) >> 14) + 1) >> 1) as i16
}

/// Sum of the lane products, for three weight sets.
fn dot_scalar(x: &V, w: &[&V; 3]) -> [i32; 3] {
    w.map(|w| (0..16).fold(0i32, |s, i| s.wrapping_add(i32::from(x.0[i]) * i32::from(w.0[i]))))
}

/// `w += x * e / 32768`, rounded, saturating.
fn train_scalar(w: &mut V, x: &V, e: i16) {
    for i in 0..16 {
        w.0[i] = w.0[i].saturating_add(mulhrs(x.0[i], e));
    }
}

/// The sixteen counters after `bit`.
fn step_scalar(c: &mut V, bit: u32) {
    for v in &mut c.0 {
        let u = *v as u16;
        let n = u & 15;
        let old = if n == 0 { 16384 } else { ((u & !15) >> 1) as i16 };
        let rate = ((32768 * 10) / (i32::from(n) * 10 + 14)) as i16;
        let goal: i16 = if bit != 0 { 32767 } else { 0 };
        let new = old.wrapping_add(mulhrs(goal - old, rate)).clamp(16, 32751) as u16;
        *v = (((new << 1) & !15) | (n + 1).min(LIMIT)) as i16;
    }
}

#[cfg(target_feature = "avx2")]
mod vector {
    use super::{LIMIT, V};
    use core::arch::x86_64::*;

    #[inline(always)]
    unsafe fn load(v: &V) -> __m256i {
        _mm256_load_si256(v.0.as_ptr().cast())
    }

    #[inline(always)]
    pub unsafe fn dot(x: &V, w: &[&V; 3]) -> [i32; 3] {
        let x = load(x);
        let [a, b, c] = w.map(|w| _mm256_madd_epi16(x, load(w)));
        let abc = _mm256_hadd_epi32(_mm256_hadd_epi32(a, b), _mm256_hadd_epi32(c, c));
        let h = _mm_add_epi32(_mm256_castsi256_si128(abc), _mm256_extracti128_si256::<1>(abc));
        let mut out = [0i32; 4];
        _mm_storeu_si128(out.as_mut_ptr().cast(), h);
        [out[0], out[1], out[2]]
    }

    #[inline(always)]
    pub unsafe fn train(w: &mut V, x: &V, e: i16) {
        let d = _mm256_mulhrs_epi16(load(x), _mm256_set1_epi16(e));
        let sum = _mm256_adds_epi16(load(w), d);
        _mm256_store_si256(w.0.as_mut_ptr().cast(), sum);
    }

    /// 32768 / (count + 1.4), as two byte tables for `vpshufb`.
    const fn rates(shift: u32) -> [u8; 32] {
        let mut t = [0u8; 32];
        let mut i = 0;
        while i < 32 {
            t[i] = (((32768 * 10) / ((i % 16) as i32 * 10 + 14)) >> shift) as u8;
            i += 1;
        }
        t
    }

    #[inline(always)]
    pub unsafe fn step(c: &mut V, bit: u32) {
        static LO: [u8; 32] = rates(0);
        static HI: [u8; 32] = rates(8);
        let v = load(c);
        let fifteen = _mm256_set1_epi16(15);
        let n = _mm256_and_si256(v, fifteen);
        let rate = _mm256_or_si256(
            _mm256_shuffle_epi8(
                _mm256_loadu_si256(LO.as_ptr().cast()),
                _mm256_or_si256(n, _mm256_set1_epi16(0x8000u16 as i16)),
            ),
            _mm256_shuffle_epi8(
                _mm256_loadu_si256(HI.as_ptr().cast()),
                _mm256_or_si256(_mm256_slli_epi16(n, 8), _mm256_set1_epi16(0x0080)),
            ),
        );
        let unused = _mm256_cmpeq_epi16(n, _mm256_setzero_si256());
        let old = _mm256_blendv_epi8(
            _mm256_srli_epi16(_mm256_andnot_si256(fifteen, v), 1),
            _mm256_set1_epi16(16384),
            unused,
        );
        let goal = _mm256_set1_epi16(if bit != 0 { 32767 } else { 0 });
        let new = _mm256_add_epi16(old, _mm256_mulhrs_epi16(_mm256_sub_epi16(goal, old), rate));
        let new = _mm256_max_epi16(_mm256_min_epi16(new, _mm256_set1_epi16(32751)), _mm256_set1_epi16(16));
        let count = _mm256_min_epi16(_mm256_add_epi16(n, _mm256_set1_epi16(1)), _mm256_set1_epi16(LIMIT as i16));
        let out = _mm256_or_si256(_mm256_andnot_si256(fifteen, _mm256_slli_epi16(new, 1)), count);
        _mm256_store_si256(c.0.as_mut_ptr().cast(), out);
    }
}

#[cfg(not(target_feature = "avx2"))]
mod vector {
    use super::V;
    pub unsafe fn dot(x: &V, w: &[&V; 3]) -> [i32; 3] {
        super::dot_scalar(x, w)
    }
    pub unsafe fn train(w: &mut V, x: &V, e: i16) {
        super::train_scalar(w, x, e)
    }
    pub unsafe fn step(c: &mut V, bit: u32) {
        super::step_scalar(c, bit)
    }
}

/// Compares the vector steps with the scalar ones on `rounds` random vectors.
pub fn scalar_check(rounds: u32) {
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    for round in 0..rounds {
        let mut v = [V([0; 16]); 5];
        for a in &mut v {
            a.0.iter_mut().for_each(|x| *x = rnd() as i16);
        }
        let [mut x, a, b, c, w] = v;
        x.0.iter_mut().for_each(|v| *v = (*v % 2048).max(-2047));
        let e = (rnd() as i16).max(-32767);
        let (mut w1, mut w2) = (w, w);
        let (mut c1, mut c2) = (a, a);
        // SAFETY: plain vector arithmetic on aligned arrays
        unsafe {
            assert_eq!(vector::dot(&x, &[&a, &b, &c]), dot_scalar(&x, &[&a, &b, &c]), "dot, round {round}");
            vector::train(&mut w1, &x, e);
            vector::step(&mut c1, round & 1);
        }
        train_scalar(&mut w2, &x, e);
        step_scalar(&mut c2, round & 1);
        assert_eq!(w1.0, w2.0, "train, round {round}");
        assert_eq!(c1.0, c2.0, "step, round {round}");
    }
}

#[inline(always)]
fn lanes(a: [i16; 16]) -> V {
    #[cfg(target_feature = "avx2")]
    // SAFETY: AVX2 is on; V is a plain array of the same size
    unsafe {
        use core::arch::x86_64::*;
        let low = _mm_setr_epi16(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]);
        let high = _mm_setr_epi16(a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15]);
        core::mem::transmute::<__m256i, V>(_mm256_set_m128i(high, low))
    }
    #[cfg(not(target_feature = "avx2"))]
    V(a)
}

// ---- the kernel

impl Kernel {
    /// For a block of `n` bytes.
    pub fn new(n: usize) -> Box<Kernel> {
        // squash by repeated multiplication with e^(-1/256), stretch as its inverse: integers only
        const ONE: u128 = 1 << 62;
        let (mut term, mut e) = (ONE, ONE);
        for k in 1..20u128 {
            term /= 256 * k;
            if k & 1 == 1 {
                e -= term
            } else {
                e += term
            }
        }
        let mut squash: Box<[u16; 4096]> = unsafe { crate::base::heap::zeroed() };
        let mut x = ONE;
        for i in 0..=2048usize {
            let p = ((65536u128 * ONE / (ONE + x)) as u32).min(65535);
            if i < 2048 {
                squash[2048 + i] = p.min(65519) as u16;
            }
            squash[2048 - i] = (65536 - p).max(16) as u16;
            x = (x * e) >> 62;
        }
        let mut stretch: Box<[i16; 4096]> = unsafe { crate::base::heap::zeroed() };
        let mut x = 0usize;
        for i in 0..4096usize {
            while x < 4095 && usize::from(squash[x]) < i * 16 + 8 {
                x += 1;
            }
            stretch[i] = (x as i32 - 2048).clamp(-2047, 2047) as i16;
        }
        stretch[0] = 0; // only a counter never visited has these 12 bits: it says nothing
        let bits = ((usize::BITS - n.leading_zeros()) as i32 - SHRINK).clamp(10, 18) as u32;
        let zero = V([0; 16]);
        let mut k = Box::new(Kernel {
            squash,
            stretch,
            tables: Lines::new((N << bits) / 2),
            bits,
            first: crate::base::heap::filled(zero, 3 * 256),
            second: crate::base::heap::filled(zero, 3 * 256),
            third: crate::base::heap::filled(zero, 33 * 4),
            last: [[0; 4]; 24],
            fine: crate::base::heap::filled(0, 3 * 256 * 16 * 33),
            keys: [0; N],
            at: [(0, 0); N],
            slot: [0; N],
            expected: 256,
            previous: 0,
            column: 0,
            c0: 1,
            node: 1,
            seen: 0,
            rate: 0,
            x: zero,
            counters: zero,
            sel: [0; 3],
            logit: [0; 3],
            fin: 0,
            mixed: 0,
            fine_at: 0,
            fine_part: 0,
        });
        k.clear_weights();
        k
    }

    /// Back to the state of a new kernel.
    pub fn reset(&mut self) {
        self.tables.clear();
        self.clear_weights();
    }

    fn clear_weights(&mut self) {
        let w = V([(65536 / 16 / N as i32) as i16; 16]);
        self.first.fill(w);
        self.second.fill(w);
        self.third.fill(w);
        self.last = [[65536 / 3, 65536 / 3, 65536 / 3, 0]; 24];
        for (i, f) in self.fine.iter_mut().enumerate() {
            *f = self.squash[((i % 33) * 128).min(4095)];
        }
        self.seen = 0;
    }

    /// Prefetches the slots a byte with these keys will use. Changes nothing.
    #[inline(always)]
    pub fn ahead(&self, keys: &[u64; N], byte: u8) {
        // the second half byte's slots are hashed when three of its bits are known, the fourth picks the line
        let known = 8 | u64::from(byte >> 5);
        for k in 0..N {
            let key = keys[k].wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (k as u64) << 56;
            for (known, turn) in [(0, 0), (known, usize::from(byte >> 4 & 1) << 1)] {
                let (slot, _) = self.place(k, key, known);
                #[cfg(target_arch = "x86_64")]
                // SAFETY: the slot lies in the table
                unsafe {
                    core::arch::x86_64::_mm_prefetch::<{ core::arch::x86_64::_MM_HINT_T0 }>(
                        self.tables.ptr.cast::<u16>().add((slot ^ turn) * 16).cast(),
                    );
                }
            }
        }
    }

    /// Fetches the row of the correction table that the bits `c0` of this byte will read.
    #[inline(always)]
    fn fetch_row(&self, c0: u32) {
        let done = 31 - c0.leading_zeros();
        let state = if self.expected < 256 && (self.expected | 256) >> (8 - done) == c0 {
            1 + ((self.expected >> (7 - done)) & 1) as usize
        } else {
            0
        };
        let row = ((state * 256 + c0 as usize) + 768 * (self.previous >> 4) as usize) * 33;
        // SAFETY: a prefetch reads nothing and changes nothing
        #[cfg(target_arch = "x86_64")]
        unsafe {
            core::arch::x86_64::_mm_prefetch::<{ core::arch::x86_64::_MM_HINT_T0 }>(self.fine.as_ptr().wrapping_add(row).cast());
            core::arch::x86_64::_mm_prefetch::<{ core::arch::x86_64::_MM_HINT_T0 }>(self.fine.as_ptr().wrapping_add(row + 32).cast());
        }
    }

    /// Slot and check value of context `k` for one half byte.
    #[inline(always)]
    fn place(&self, k: usize, key: u64, known: u64) -> (usize, u16) {
        // the first multiplier carries the few known bits up, the shift brings them down into the slot number
        let h = (key ^ known.wrapping_mul(0xA24B_AED4_963E_E407)).wrapping_mul(0xD6E8_FEB8_6659_FD93);
        let h = h ^ h >> 32;
        ((k << self.bits) + (h as usize & ((1 << self.bits) - 1)), (h >> 40) as u16 | 1)
    }

    /// Starts a byte. After it: eight times `predict` and `update`.
    #[inline(always)]
    pub fn begin(&mut self, byte: &Byte) {
        for k in 0..N {
            self.keys[k] = byte.keys[k].wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (k as u64) << 56;
        }
        self.expected = byte.expected.min(256);
        self.previous = u32::from(byte.previous);
        self.column = byte.column.min(131);
        self.c0 = 1;
        self.node = 1;
        self.rate = LR + (LR0 << 10) / (self.seen as i32 / 4 + 1024);
        self.fetch_row(1);
        self.hash(0);
        self.find(0);
    }

    /// Slot and check value of every context for one half byte, prefetched. `known` is what is known of the byte.
    #[inline(always)]
    fn hash(&mut self, known: u64) {
        for k in 0..N {
            self.at[k] = self.place(k, self.keys[k], known);
            let slot = self.at[k].0;
            #[cfg(target_arch = "x86_64")]
            // SAFETY: the slot lies in the table
            unsafe {
                core::arch::x86_64::_mm_prefetch::<{ core::arch::x86_64::_MM_HINT_T0 }>(
                    self.tables.ptr.cast::<u16>().add(slot * 16).cast(),
                );
                if known != 0 {
                    core::arch::x86_64::_mm_prefetch::<{ core::arch::x86_64::_MM_HINT_T0 }>(self.tables.ptr.cast::<u16>().add((slot ^ 2) * 16).cast());
                }
            }
        }
    }

    /// Finds the counters of every context for the half byte hashed last; `last` is the bit not yet known then.
    #[inline(always)]
    fn find(&mut self, last: usize) {
        let table: *mut u16 = self.tables.ptr.cast();
        for k in 0..N {
            let (slot, check) = self.at[k];
            // the two continuations of three bits lie in neighbouring lines
            let (slot, check) = (slot ^ (last << 1), check ^ (last << 1) as u16);
            // SAFETY: slot and slot ^ 1 are below N << bits, and a slot is 16 words
            unsafe {
                // two slots share a line: the one holding the context, else the less visited one, cleared
                let mine = table.add(slot * 16);
                let other = table.add((slot ^ 1) * 16);
                let (here, there) = (*mine == check, *other == check);
                let swap = !here & (there | (*other.add(1) & 15 < *mine.add(1) & 15));
                let s = if swap { other } else { mine };
                if !(here | there) {
                    s.write_bytes(0, 16);
                    *s = check;
                }
                self.slot[k] = s.offset_from(table) as usize;
            }
        }
    }

    /// Probability that the next bit is a one, of 65536, in 24..=65511.
    #[inline(always)]
    pub fn predict(&mut self) -> u16 {
        let table: *const u16 = self.tables.ptr.cast();
        let (mut c, mut s) = (V([0; 16]), V([0; 16]));
        for k in 0..N {
            // SAFETY: a slot is 16 words and node is 1..=15
            let v = unsafe { *table.add(self.slot[k] + self.node) };
            c.0[k] = v as i16;
            s.0[k] = self.stretch[usize::from(v >> 4)];
        }
        let done = 31 - self.c0.leading_zeros(); // bits of this byte so far
        // is the expected byte still in play, and which bit does it say
        let state = if self.expected < 256 && (self.expected | 256) >> (8 - done) == self.c0 {
            1 + ((self.expected >> (7 - done)) & 1) as usize
        } else {
            0
        };
        s.0[14] = [0, -256, 256][state];
        s.0[15] = 256;
        // built in registers: a vector read straight after sixteen small writes waits for them
        self.counters = lanes(c.0);
        self.x = lanes(s.0);
        self.sel = [
            state * 256 + self.c0 as usize,
            state * 256 + if state == 0 { self.previous as usize } else { self.expected as usize },
            self.column,
        ];
        let w = [&self.first[self.sel[0]], &self.second[self.sel[1]], &self.third[self.sel[2]]];
        // SAFETY: plain vector arithmetic on aligned arrays
        let dots = unsafe { vector::dot(&self.x, &w) };
        self.fin = state * 8 + done as usize;
        let w = &self.last[self.fin];
        let mut total = i64::from(w[3]) * 256;
        for k in 0..3 {
            self.logit[k] = (dots[k] >> WSHIFT).clamp(-2047, 2047);
            total += i64::from(w[k]) * i64::from(self.logit[k]);
        }
        let at = (((total >> 16) as i32).clamp(-2047, 2047) + 2048) as usize;
        let p = i32::from(self.squash[at & 4095]);
        self.mixed = p;
        self.fine_at = ((state * 256 + self.c0 as usize) + 768 * (self.previous >> 4) as usize) * 33 + (at >> 7);
        self.fine_part = (at & 127) as i32;
        let (lo, hi) = (i32::from(self.fine[self.fine_at]), i32::from(self.fine[self.fine_at + 1]));
        let fine = (lo * (128 - self.fine_part) + hi * self.fine_part) >> 7;
        (((p + 3 * fine) >> 2).clamp(24, 65511)) as u16
    }

    /// Learns the bit that came and moves to the next one.
    #[inline(always)]
    pub fn update(&mut self, bit: u32) {
        let table: *mut u16 = self.tables.ptr.cast();
        // SAFETY: plain vector arithmetic; the writes go where `predict` read
        unsafe {
            vector::step(&mut self.counters, bit);
            for k in 0..N {
                *table.add(self.slot[k] + self.node) = self.counters.0[k] as u16;
            }
        }
        for k in 0..3 {
            let err = ((bit as i32) << 12) - (i32::from(self.squash[(self.logit[k] + 2048) as usize]) >> 4);
            let e = ((err * self.rate + 128) >> 8).clamp(-32767, 32767) as i16;
            let w = match k {
                0 => &mut self.first[self.sel[0]],
                1 => &mut self.second[self.sel[1]],
                _ => &mut self.third[self.sel[2]],
            };
            // SAFETY: plain vector arithmetic on aligned arrays
            unsafe { vector::train(w, &self.x, e) };
        }
        let err = ((bit as i32) << 12) - (self.mixed >> 4);
        let w = &mut self.last[self.fin];
        for k in 0..3 {
            w[k] = w[k].wrapping_add((self.logit[k] * err) >> FSHIFT);
        }
        w[3] = w[3].wrapping_add((256 * err) >> FSHIFT);
        let y = (bit as i32) * 65535;
        for (at, share) in [(self.fine_at, 128 - self.fine_part), (self.fine_at + 1, self.fine_part)] {
            let v = i32::from(self.fine[at]);
            self.fine[at] = (v + (((y - v) * share) >> 13)) as u16;
        }
        self.seen = self.seen.saturating_add(1);
        self.c0 = self.c0 * 2 + bit;
        self.node = self.node * 2 + bit as usize;
        if self.c0 < 256 {
            self.fetch_row(self.c0);
        }
        if self.node >= 16 {
            if self.c0 < 256 {
                self.node = 1;
                self.find(bit as usize);
            }
        } else if self.node >= 8 && self.c0 < 16 {
            // one bit early: the second half byte's slots start on their way
            self.hash(u64::from(self.c0));
        }
    }
}

// The packer knows every bit ahead, so it does a run of bytes stage by stage: the counters of all of them, then the
// weight sets, then the final mixer and the correction. Same probabilities as `predict` and `update`, which the
// unpacker uses; the stages only overlap better in the processor.

/// Bytes of one run.
pub const RUN: usize = 512;

/// The packer's working space for one run.
pub struct Run {
    pub bits: [[Staged; 8]; RUN],
    pub logits: [[[i16; 3]; 8]; RUN],
    pub p: [[u16; 8]; RUN],
}

impl Run {
    pub fn new() -> Box<Self> {
        let bit = Staged { x: V([0; 16]), sel: [0; 3], fin: 0, bit: 0, row: 0 };
        Box::new(Self { bits: [[bit; 8]; RUN], logits: [[[0; 3]; 8]; RUN], p: [[0; 8]; RUN] })
    }
}

/// What stage one leaves for the others, per bit.
#[derive(Clone, Copy)]
pub struct Staged {
    x: V,
    sel: [u16; 3],
    fin: u8,
    bit: u8,
    row: u32, // first entry of the correction row
}

impl Kernel {
    /// Inputs of the mixer for one byte, and the counters' learning.
    #[inline(always)]
    pub fn inputs(&mut self, byte: &Byte, value: u8, out: &mut [Staged; 8]) {
        for k in 0..N {
            self.keys[k] = byte.keys[k].wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (k as u64) << 56;
        }
        let expected = byte.expected.min(256);
        let previous = u32::from(byte.previous);
        let column = byte.column.min(131);
        let row_of_previous = 768 * (previous >> 4) as usize;
        self.c0 = 1;
        self.node = 1;
        self.hash(0);
        self.find(0);
        let table: *mut u16 = self.tables.ptr.cast();
        for (done, out) in out.iter_mut().enumerate() {
            let bit = u32::from(value >> (7 - done)) & 1;
            let (mut c, mut s) = (V([0; 16]), V([0; 16]));
            for k in 0..N {
                // SAFETY: a slot is 16 words and node is 1..=15
                let v = unsafe { *table.add(self.slot[k] + self.node) };
                c.0[k] = v as i16;
                s.0[k] = self.stretch[usize::from(v >> 4)];
            }
            let state = if expected < 256 && (expected | 256) >> (8 - done) == self.c0 {
                1 + ((expected >> (7 - done)) & 1) as usize
            } else {
                0
            };
            s.0[14] = [0, -256, 256][state];
            s.0[15] = 256;
            let mut counters = lanes(c.0);
            out.x = lanes(s.0);
            out.sel = [
                (state * 256 + self.c0 as usize) as u16,
                (state * 256 + if state == 0 { previous as usize } else { expected as usize }) as u16,
                column as u16,
            ];
            out.fin = (state * 8 + done) as u8;
            out.bit = bit as u8;
            out.row = (((state * 256 + self.c0 as usize) + row_of_previous) * 33) as u32;
            // SAFETY: plain vector arithmetic; the writes go where the reads were
            unsafe {
                vector::step(&mut counters, bit);
                for k in 0..N {
                    *table.add(self.slot[k] + self.node) = counters.0[k] as u16;
                }
            }
            self.c0 = self.c0 * 2 + bit;
            self.node = self.node * 2 + bit as usize;
            if self.node >= 16 {
                if self.c0 < 256 {
                    self.node = 1;
                    self.find(bit as usize);
                }
            } else if self.node >= 8 && self.c0 < 16 {
                self.hash(u64::from(self.c0));
            }
        }
    }

    /// The weight sets: their three logits for every bit of the run. `seen` counts the bits before it.
    #[inline(never)]
    pub fn sets(&mut self, run: &[Staged], logits: &mut [[i16; 3]]) {
        let mut rate = 0;
        for (i, (b, logit)) in run.iter().zip(logits.iter_mut()).enumerate() {
            if i % 8 == 0 {
                rate = LR + (LR0 << 10) / (self.seen as i32 / 4 + 1024);
                self.seen = self.seen.saturating_add(8);
            }
            let (s0, s1, s2) = (usize::from(b.sel[0]), usize::from(b.sel[1]), usize::from(b.sel[2]));
            let w = [&self.first[s0], &self.second[s1], &self.third[s2]];
            // SAFETY: plain vector arithmetic on aligned arrays
            let dots = unsafe { vector::dot(&b.x, &w) };
            for k in 0..3 {
                logit[k] = (dots[k] >> WSHIFT).clamp(-2047, 2047) as i16;
            }
            for k in 0..3 {
                let err = (i32::from(b.bit) << 12) - (i32::from(self.squash[(i32::from(logit[k]) + 2048) as usize]) >> 4);
                let e = ((err * rate + 128) >> 8).clamp(-32767, 32767) as i16;
                let w = match k {
                    0 => &mut self.first[s0],
                    1 => &mut self.second[s1],
                    _ => &mut self.third[s2],
                };
                // SAFETY: plain vector arithmetic on aligned arrays
                unsafe { vector::train(w, &b.x, e) };
            }
        }
    }

    /// Final mixer and correction: the probability of every bit.
    #[inline(never)]
    pub fn last_stages(&mut self, run: &[Staged], logits: &[[i16; 3]], p: &mut [u16]) {
        for ((b, logit), out) in run.iter().zip(logits).zip(p.iter_mut()) {
            let bit = i32::from(b.bit);
            let w = &mut self.last[usize::from(b.fin)];
            let mut total = i64::from(w[3]) * 256;
            for k in 0..3 {
                total += i64::from(w[k]) * i64::from(logit[k]);
            }
            let at = (((total >> 16) as i32).clamp(-2047, 2047) + 2048) as usize;
            let mixed = i32::from(self.squash[at & 4095]);
            let fine_at = b.row as usize + (at >> 7);
            let part = (at & 127) as i32;
            let (lo, hi) = (i32::from(self.fine[fine_at]), i32::from(self.fine[fine_at + 1]));
            let fine = (lo * (128 - part) + hi * part) >> 7;
            *out = (((mixed + 3 * fine) >> 2).clamp(24, 65511)) as u16;
            let err = (bit << 12) - (mixed >> 4);
            for k in 0..3 {
                w[k] = w[k].wrapping_add((i32::from(logit[k]) * err) >> FSHIFT);
            }
            w[3] = w[3].wrapping_add((256 * err) >> FSHIFT);
            let y = bit * 65535;
            for (at, share) in [(fine_at, 128 - part), (fine_at + 1, part)] {
                let v = i32::from(self.fine[at]);
                self.fine[at] = (v + (((y - v) * share) >> 13)) as u16;
            }
        }
    }
}
