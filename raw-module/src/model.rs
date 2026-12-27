//! The samples of a band of rows, coded by prediction and contexts. The same walk in both directions.

/// A probability of a one in 16 bits, learning fast at first.
#[derive(Clone, Copy)]
struct Bit {
    p: u16,
    n: u8,
}
const NEW: Bit = Bit { p: 32768, n: 0 };
impl Bit {
    #[inline]
    fn learn(&mut self, one: bool) {
        const RATE: [i32; 8] = [1, 2, 2, 3, 3, 4, 4, 5];
        let r = if self.n < 8 { RATE[self.n as usize] } else if self.n < 64 { 5 } else { 6 };
        self.n = self.n.saturating_add(1).min(64);
        let p = i32::from(self.p);
        self.p = (if one { p + ((65535 - p) >> r) } else { p - (p >> r) }).clamp(32, 65503) as u16;
    }
}

/// Binary range coder with carry, both ways.
struct Coder<'a, const READING: bool> {
    low: u64,
    range: u32,
    cache: u8,
    pending: u64,
    out: Vec<u8>,
    code: u32,
    input: &'a [u8],
    at: usize,
}
impl<'a, const READING: bool> Coder<'a, READING> {
    fn new(input: &'a [u8]) -> Self {
        let mut c = Coder { low: 0, range: u32::MAX, cache: 0, pending: 1, out: Vec::new(), code: 0, input, at: 0 };
        if READING {
            for _ in 0..5 {
                c.code = c.code << 8 | u32::from(c.byte());
            }
        }
        c
    }
    #[inline]
    fn byte(&mut self) -> u8 {
        let b = self.input.get(self.at).copied().unwrap_or(0);
        self.at += 1;
        b
    }
    fn shift(&mut self) {
        if (self.low as u32) < 0xff00_0000 || self.low >> 32 != 0 {
            let carry = (self.low >> 32) as u8;
            let mut b = self.cache;
            while self.pending != 0 {
                self.out.push(b.wrapping_add(carry));
                b = 0xff;
                self.pending -= 1;
            }
            self.cache = (self.low >> 24) as u8;
        }
        self.pending += 1;
        self.low = (self.low & 0x00ff_ffff) << 8;
    }
    /// Writes `one`, or finds it out when reading.
    #[inline]
    fn split(&mut self, bound: u32, one: bool) -> bool {
        let one = if READING { self.code < bound } else { one };
        if one {
            self.range = bound;
        } else {
            if READING {
                self.code = self.code.wrapping_sub(bound);
            } else {
                self.low += u64::from(bound);
            }
            self.range -= bound;
        }
        while self.range < 1 << 24 {
            self.range <<= 8;
            if READING {
                self.code = self.code << 8 | u32::from(self.byte());
            } else {
                self.shift();
            }
        }
        one
    }
    #[inline]
    fn bit(&mut self, p: &mut Bit, one: bool) -> bool {
        let one = self.split((self.range >> 16) * u32::from(p.p), one);
        p.learn(one);
        one
    }
    /// `k` bits as they are.
    #[inline]
    fn raw(&mut self, v: u32, k: u32) -> u32 {
        let mut got = 0;
        for i in (0..k).rev() {
            let one = self.split(self.range >> 1, v >> i & 1 != 0);
            got = got << 1 | u32::from(one);
        }
        got
    }
    fn end(mut self) -> Vec<u8> {
        for _ in 0..5 {
            self.shift();
        }
        self.out
    }
}

const N: usize = 12;
const ACT: usize = 40;

/// Four times the logarithm to base 2, roughly.
#[inline]
fn level(x: u32) -> usize {
    let v = x.max(4);
    let top = 31 - v.leading_zeros();
    ((top - 2) * 4 + (v >> (top - 2) & 3)) as usize
}

/// A row of the band with what lies above it: cells outside are `None`.
struct Model {
    weights: [[i32; N]; 4],
    unary: Vec<Bit>,
    mant: Vec<Bit>,
    sign: [Bit; 4 * 9],
    /// The two low bits, for pictures that are coded with them apart: by place and by those of the same colour before.
    low: [Bit; 4 * 4 * 3],
}

/// Codes the w * h samples of `img`, or finds them out.
/// `LOW`: the two low bits are coded first, and then how many steps of four from the guess. Some cameras scale the colours
/// after reading the sensor: a colour then has some of the four low values far more often than others, or only one.
fn walk<const READING: bool, const LOW: bool>(c: &mut Coder<READING>, img: &mut [u16], w: usize, h: usize) {
    let mut m = Model {
        weights: [[0; N]; 4],
        unary: vec![NEW; 4 * ACT * 20],
        mant: vec![NEW; ACT * 20 * 4],
        sign: [NEW; 4 * 9],
        low: [NEW; 4 * 4 * 3],
    };
    // how far off the guess was, for this row and the two above it
    let mut errs = [vec![0u32; w], vec![0u32; w], vec![0u32; w]];
    for y in 0..h {
        errs.rotate_right(1);
        errs[0].fill(0);
        for x in 0..w {
            let at = y * w + x;
            let px = |i: usize| i32::from(img[i]);
            let stand_in = if x >= 2 { px(at - 2) } else if y >= 2 { px(at - 2 * w) } else { 0 };
            let get = |dx: isize, dy: isize| -> i32 {
                let (xx, yy) = (x as isize + dx, y as isize + dy);
                if xx >= 0 && yy >= 0 && (xx as usize) < w { px(yy as usize * w + xx as usize) } else { stand_in }
            };
            let (ww, n, nw, ne) = (get(-2, 0), get(0, -2), get(-2, -2), get(2, -2));
            let base = (ww + n) >> 1;
            let inputs = [ww, n, nw, ne, get(-4, 0), get(0, -4), get(-1, 0), get(0, -1), get(-1, -1), get(1, -1), ww + n - nw, ww + ne - n]
                .map(|v| v - base);
            let k = (y & 1) * 2 + (x & 1);
            // the guess, in sixteenths
            let dot: i64 = m.weights[k].iter().zip(&inputs).map(|(&a, &b)| i64::from(a) * i64::from(b)).sum();
            let fine = i64::from(base) * 16 + (dot >> 12).clamp(-(1 << 21), 1 << 21);
            let guess = ((fine + 8) >> 4) as i32;
            let err = |dx: isize, dy: usize| {
                let xx = x as isize + dx;
                if dy <= y && xx >= 0 && (xx as usize) < w { errs[dy][xx as usize] } else { 0 }
            };
            let around = 2 * err(-2, 0) + 2 * err(0, 2) + err(-1, 0) + err(0, 1) + err(-2, 2) + err(2, 2) + err(-1, 1) + err(1, 1);
            let uneven = (ww - nw).unsigned_abs() + (n - nw).unsigned_abs() + (ne - n).unsigned_abs();
            // 3 * log2(1 + around / 10 + uneven / 24)
            let act = (3 * level(120 + around * 12 + uneven * 5).saturating_sub(level(120)) / 4).min(ACT - 1);
            // the number: how many bits it has, one decision each, then those bits, then its sign
            // with the low bits apart: their value, and the guess and the difference in steps of four
            let mut low = 0;
            if LOW {
                let cell = (k * 4 + (ww & 3) as usize) * 3;
                let v = img[at];
                let high = c.bit(&mut m.low[cell], v & 2 != 0);
                let odd = c.bit(&mut m.low[cell + 1 + usize::from(high)], v & 1 != 0);
                low = i32::from(high) * 2 + i32::from(odd);
            }
            let from = if LOW { (guess - low + 2) >> 2 } else { guess };
            let e = if READING { 0 } else { (i32::from(img[at]) >> if LOW { 2 } else { 0 }) - from };
            let size_of = e.unsigned_abs();
            let size = (32 - size_of.leading_zeros()).min(17);
            let mut class = 0;
            while class < 17 && c.bit(&mut m.unary[k * ACT * 20 + act * 20 + class], (class as u32) < size) {
                class += 1;
            }
            let mut m2 = 0u32;
            if class > 0 {
                m2 = 1;
                if class > 1 {
                    let below = class as u32 - 1;
                    let first = c.bit(&mut m.mant[(act * 20 + class) * 4], size_of >> (below - 1) & 1 != 0);
                    m2 = m2 << 1 | u32::from(first);
                    if below > 1 {
                        let cell = (act * 20 + class) * 4 + 1 + usize::from(first);
                        let second = c.bit(&mut m.mant[cell], size_of >> (below - 2) & 1 != 0);
                        m2 = m2 << 1 | u32::from(second);
                        m2 = m2 << (below - 2) | c.raw(size_of, below - 2);
                    }
                }
            }
            let mut got = m2 as i32;
            if m2 != 0 {
                let s = |v: i32| usize::from(v > 0) + 2 * usize::from(v < 0);
                if c.bit(&mut m.sign[k * 9 + 3 * s(ww - nw) + s(n - nw)], e < 0) {
                    got = -got;
                }
            }
            let value = if !READING {
                i32::from(img[at])
            } else if LOW {
                from.wrapping_add(got).clamp(0, 0x3fff) * 4 + low
            } else {
                guess.wrapping_add(got).clamp(0, 0xffff)
            };
            img[at] = value as u16;
            errs[0][x] = (value - guess).unsigned_abs();
            // learn
            let norm = 64 + inputs.iter().map(|&v| i64::from(v) * i64::from(v)).sum::<i64>();
            let off = i64::from(value) * 16 - fine;
            for (a, &b) in m.weights[k].iter_mut().zip(&inputs) {
                *a = (i64::from(*a) + off * i64::from(b) * 16 / norm).clamp(-(1 << 20), 1 << 20) as i32;
            }
        }
    }
}

/// Whether the picture is coded with the low bits apart: in one of the four places of the colour pattern, one value of
/// the two low bits is held by 45% of the samples or more. Judged on every eighth pair of rows.
pub fn low_apart(img: &[u16], w: usize, h: usize) -> bool {
    let mut n = [[0u64; 4]; 4];
    for y in (0..h).filter(|y| y % 16 < 2) {
        for (x, &v) in img[y * w..(y + 1) * w].iter().enumerate() {
            n[(y & 1) * 2 + (x & 1)][usize::from(v & 3)] += 1;
        }
    }
    n.iter().any(|p| p.iter().any(|&c| c * 100 >= p.iter().sum::<u64>().max(1) * 45))
}

pub fn encode(band: &[u16], w: usize, rows: usize, low: bool) -> Vec<u8> {
    // the walk writes back what it reads
    let mut img = band.to_vec();
    let mut c = Coder::<false>::new(&[]);
    if low {
        walk::<false, true>(&mut c, &mut img, w, rows);
    } else {
        walk::<false, false>(&mut c, &mut img, w, rows);
    }
    c.end()
}

pub fn decode(band: &mut [u16], w: usize, rows: usize, code: &[u8], low: bool) {
    let mut c = Coder::<true>::new(code);
    if low {
        walk::<true, true>(&mut c, band, w, rows);
    } else {
        walk::<true, false>(&mut c, band, w, rows);
    }
}
