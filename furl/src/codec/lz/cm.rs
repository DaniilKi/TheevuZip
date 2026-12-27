//! The literals of the LZ lane on the cheap kernel (kernel.rs, beside this file): the contexts and the byte loop, then
//! the arithmetic coder of furl-heavy 952ca82, unchanged. Same calls as before: `Literals::new`, `byte`, `Encoder`,
//! `Decoder`.

#[path = "kernel.rs"]
pub mod kernel;
use kernel::{Byte, Kernel, N};

pub struct Literals {
    k: Box<Kernel>,
    run: Option<Box<kernel::Run>>, // the packer's
}

impl Literals {
    /// For a block of n bytes.
    pub fn new(n: usize) -> Self {
        Self { k: Kernel::new(n), run: None }
    }

    pub fn reset(&mut self) {
        self.k.reset();
    }

    /// What the contexts of the byte at `p` are.
    #[inline(always)]
    unsafe fn keys(p: *const u8, pos: usize, expected: u8, stride: usize) -> [u64; N] {
        let b = |k: usize| u64::from(*p.sub(k));
        let (b1, b2, b3) = (b(1), b(2), b(3));
        let e = u64::from(expected);
        let col = (pos % stride) as u64;
        let above = b(stride) | (stride as u64) << 8 | col << 16;
        let keys = [
            b1,
            b1 | b2 << 8,
            b1 | b2 << 8 | b3 << 16,
            b1 | b2 << 8 | b3 << 16 | b(4) << 24 | b(5) << 32 | b(6) << 40,
            e | b1 << 8 | b2 << 16,
            above,
            b(stride) | b(stride - 1 + usize::from(stride == 1)) << 8 | b1 << 16 | b(stride + 1) << 24,
            e,
            (b1 >> 5) | (b2 >> 5) << 3 | (b3 >> 5) << 6 | (b(4) >> 5) << 9 | (b(8) >> 4) << 12 | (pos as u64 & 3) << 16,
        ];
        keys
    }

    /// For the packer, which knows the byte at `p` while it codes the one before it: prefetches what it will need.
    #[inline(always)]
    pub unsafe fn ahead(&mut self, p: *const u8, pos: usize, expected: u8, stride: usize) {
        self.k.ahead(&Self::keys(p, pos, expected, stride), *p);
    }

    /// Codes `count` literals of the block at `base`; `literal(i)` is the place of one and the byte expected there. The
    /// same bytes as `byte` for one after another.
    ///
    /// # Safety
    /// As for `byte`, at every place.
    #[inline(never)]
    pub unsafe fn pack(&mut self, base: *const u8, count: usize, literal: impl Fn(usize) -> (usize, u8), stride: usize, coder: &mut impl Bit) {
        let run = self.run.get_or_insert_with(kernel::Run::new);
        let mut first = 0;
        while first < count {
            let n = kernel::RUN.min(count - first);
            for j in 0..n {
                // the table lines of a later literal start on their way now
                if first + j + 2 < count {
                    let (pos, expected) = literal(first + j + 2);
                    let p = base.add(pos);
                    self.k.ahead(&Self::keys(p, pos, expected, stride), *p);
                }
                let (pos, expected) = literal(first + j);
                let p = base.add(pos);
                let column = (stride * usize::from(stride > 1)).min(32) * 4 + (pos % stride & 3);
                let keys = Self::keys(p, pos, expected, stride);
                self.k.inputs(&Byte { keys, expected: u32::from(expected), previous: *p.sub(1), column }, *p, &mut run.bits[j]);
            }
            let bits = run.bits[..n].as_flattened();
            self.k.sets(bits, &mut run.logits.as_flattened_mut()[..n * 8]);
            self.k.last_stages(bits, &run.logits.as_flattened()[..n * 8], &mut run.p.as_flattened_mut()[..n * 8]);
            for j in 0..n {
                coder.byte_is(*base.add(literal(first + j).0));
                for (bit_no, &q) in run.p[j].iter().enumerate() {
                    coder.bit(u32::from(q), bit_no as u32);
                }
            }
            first += n;
        }
    }

    /// Codes or decodes the byte at `p`. `expected` is the byte at the last distance, `stride` that of the segment.
    ///
    /// # Safety
    /// 64 bytes before p can be read (zeros before the block).
    #[inline(never)]
    pub unsafe fn byte(&mut self, p: *const u8, pos: usize, expected: u8, stride: usize, coder: &mut impl Bit) -> u8 {
        let keys = Self::keys(p, pos, expected, stride);
        let col = (pos % stride) as u64;
        let b1 = u64::from(*p.sub(1));
        let column = (stride * usize::from(stride > 1)).min(32) * 4 + (col as usize & 3);
        self.k.begin(&Byte { keys, expected: u32::from(expected), previous: b1 as u8, column });
        let mut c = 1u32;
        for bit_no in 0..8 {
            let p = self.k.predict();
            let bit = coder.bit(u32::from(p), bit_no);
            self.k.update(bit);
            c = c * 2 + bit;
        }
        c as u8
    }
}

/// One side of the arithmetic coder. `q` is the probability of a one, of 65536; `bit_no` counts from the top bit.
pub trait Bit {
    fn bit(&mut self, q: u32, bit_no: u32) -> u32;
    /// Tells an encoder the byte whose bits come next; a decoder does not know it.
    fn byte_is(&mut self, _: u8) {}
}

pub struct Encoder {
    pub out: Vec<u8>,
    low: u32,
    high: u32,
    pub byte: u8,
}
impl Encoder {
    pub fn new() -> Self {
        Self { out: Vec::new(), low: 0, high: !0, byte: 0 }
    }
    pub fn finish(mut self) -> Vec<u8> {
        self.out.extend_from_slice(&self.low.to_be_bytes());
        self.out
    }
}
impl Bit for Encoder {
    #[inline(always)]
    fn byte_is(&mut self, byte: u8) {
        self.byte = byte;
    }
    #[inline(always)]
    fn bit(&mut self, q: u32, bit_no: u32) -> u32 {
        let y = u32::from(self.byte >> (7 - bit_no)) & 1;
        let mid = self.low + ((u64::from(self.high - self.low) * u64::from(q)) >> 16) as u32;
        if y != 0 {
            self.high = mid;
        } else {
            self.low = mid + 1;
        }
        while (self.low ^ self.high) & 0xff00_0000 == 0 {
            self.out.push((self.high >> 24) as u8);
            self.low <<= 8;
            self.high = self.high << 8 | 255;
        }
        y
    }
}

pub struct Decoder<'a> {
    input: &'a [u8],
    at: usize,
    low: u32,
    high: u32,
    x: u32,
}
impl<'a> Decoder<'a> {
    pub fn new(input: &'a [u8]) -> Self {
        let mut d = Self { input, at: 0, low: 0, high: !0, x: 0 };
        for _ in 0..4 {
            d.x = d.x << 8 | d.next();
        }
        d
    }
    fn next(&mut self) -> u32 {
        let v = self.input.get(self.at).copied().unwrap_or(0);
        self.at += 1;
        u32::from(v)
    }
}
impl Bit for Decoder<'_> {
    #[inline(always)]
    fn bit(&mut self, q: u32, _: u32) -> u32 {
        let mid = self.low + ((u64::from(self.high - self.low) * u64::from(q)) >> 16) as u32;
        let y = u32::from(self.x <= mid);
        if y != 0 {
            self.high = mid;
        } else {
            self.low = mid + 1;
        }
        while (self.low ^ self.high) & 0xff00_0000 == 0 {
            self.low <<= 8;
            self.high = self.high << 8 | 255;
            self.x = self.x << 8 | self.next();
        }
        y
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Takes down every probability.
    struct Record {
        byte: u8,
        q: Vec<(u32, u32)>,
    }
    impl Bit for Record {
        fn byte_is(&mut self, byte: u8) {
            self.byte = byte;
        }
        fn bit(&mut self, q: u32, bit_no: u32) -> u32 {
            let y = u32::from(self.byte >> (7 - bit_no)) & 1;
            self.q.push((q, y));
            y
        }
    }

    #[test]
    fn the_staged_packer_predicts_like_the_kernel() {
        let n = 40_000;
        let mut data = vec![0u8; 64 + n];
        let mut x = 0x1234_5678u32;
        for i in 64..64 + n {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            data[i] = if x >> 24 < 200 { data[i - 7] } else { (x >> 16) as u8 };
        }
        // SAFETY: 64 bytes lie before the block
        let base = unsafe { data.as_ptr().add(64) };
        for stride in [1, 4, 17] {
            let place = |i: usize| (i, unsafe { *base.add(i.saturating_sub(5)) });
            let (mut one, mut staged) = (Literals::new(n), Literals::new(n));
            let (mut a, mut b) = (Record { byte: 0, q: Vec::new() }, Record { byte: 0, q: Vec::new() });
            // two segments, the second with the state the first leaves
            for (from, count) in [(0, 1_300), (1_300, n - 1_300)] {
                // SAFETY: the places lie in the block
                unsafe {
                    for i in from..from + count {
                        let (pos, expected) = place(i);
                        a.byte = *base.add(pos);
                        one.byte(base.add(pos), pos, expected, stride, &mut a);
                    }
                    staged.pack(base, count, |i| place(from + i), stride, &mut b);
                }
            }
            assert_eq!(a.q.len(), 8 * n);
            assert!(a.q == b.q, "stride {stride}: first difference at bit {:?}", a.q.iter().zip(&b.q).position(|(x, y)| x != y));
        }
    }
}
