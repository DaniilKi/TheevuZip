//! The cameras' own codes, both ways: lossless JPEG and Nikon's.

use crate::layout::{Jpeg, Kind, Plan, Table};

struct Bits<'a> {
    d: &'a [u8],
    at: usize,
    acc: u64,
    n: u32,
    stuffed: bool,
}
impl Bits<'_> {
    /// The next k <= 16 bits; zeros beyond the end.
    #[inline]
    fn peek(&mut self, k: u32) -> u32 {
        while self.n < k {
            let mut b = 0;
            if let Some(&next) = self.d.get(self.at) {
                b = next;
                if self.stuffed && b == 0xff {
                    if self.d.get(self.at + 1) == Some(&0) {
                        self.at += 2;
                    } else {
                        b = 0; // a marker: nothing more
                    }
                } else {
                    self.at += 1;
                }
            }
            self.acc = self.acc << 8 | u64::from(b);
            self.n += 8;
        }
        ((self.acc >> (self.n - k)) & ((1u64 << k) - 1)) as u32
    }
    #[inline]
    fn take(&mut self, k: u32) -> u32 {
        if k == 0 {
            return 0;
        }
        let v = self.peek(k);
        self.n -= k;
        v
    }
    #[inline]
    fn symbol(&mut self, t: &Table) -> Option<u32> {
        let (len, v) = t.read[self.peek(16) as usize];
        if len == 0 {
            return None;
        }
        self.n -= u32::from(len);
        Some(u32::from(v))
    }
}

struct Out {
    d: Vec<u8>,
    acc: u64,
    n: u32,
    stuffed: bool,
    most: usize,
}
impl Out {
    #[inline]
    fn put(&mut self, v: u32, k: u32) {
        self.acc = self.acc << k | u64::from(v & ((1u64 << k) - 1) as u32);
        self.n += k;
        while self.n >= 8 {
            self.n -= 8;
            let b = (self.acc >> self.n) as u8;
            self.d.push(b);
            if self.stuffed && b == 0xff {
                self.d.push(0);
            }
        }
    }
    /// The last byte is filled with ones (JPEG) or zeros.
    fn end(mut self) -> Vec<u8> {
        if self.n != 0 {
            let k = 8 - self.n;
            self.put(if self.stuffed { (1 << k) - 1 } else { 0 }, k);
        }
        self.d
    }
}

const NIKON_12: (&[u8], &[u8]) =
    (&[0, 1, 4, 2, 3, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0], &[5, 4, 6, 3, 7, 2, 8, 1, 9, 0, 10, 11, 12]);
const NIKON_14: (&[u8], &[u8]) =
    (&[0, 1, 4, 2, 2, 3, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0], &[7, 6, 8, 5, 9, 4, 10, 3, 11, 12, 2, 0, 1, 13, 14]);
fn nikon(tree: usize) -> Option<Table> {
    let (counts, values) = if tree == 5 { NIKON_14 } else { NIKON_12 };
    Table::new(counts, values)
}

/// The difference that `s` bits after the code say.
#[inline]
fn difference(b: &mut Bits, s: u32) -> i32 {
    match s {
        0 => 0,
        16 => 32768,
        _ => {
            let v = b.take(s) as i32;
            if v < 1 << (s - 1) { v - (1 << s) + 1 } else { v }
        }
    }
}

/// Sample k of a part: where it lies in the picture.
#[inline]
fn place(p: &Plan, index: usize, k: usize) -> Option<usize> {
    let Kind::Jpeg { slices: [n, first, last], tile_w, tile_h } = p.kind else { return None };
    if n > 0 {
        let s = (k / (first * p.h)).min(n);
        let (k, width) = (k - s * first * p.h, if s < n { first } else { last });
        return (k / width < p.h).then(|| k / width * p.w + s * first + k % width);
    }
    let across = p.w / tile_w;
    let (y, x) = ((index / across) * tile_h + k / tile_w, (index % across) * tile_w + k % tile_w);
    (y < p.h && x < p.w).then(|| y * p.w + x)
}

#[inline]
fn guess(j: &Jpeg, prev: &[i32], cur: &[i32], x: usize, y: usize) -> i32 {
    let nc = j.nc;
    if y == 0 {
        return if x < nc { 1 << (j.prec - j.pt - 1) } else { cur[x - nc] };
    }
    if x < nc {
        return prev[x];
    }
    let (a, up, c) = (cur[x - nc], prev[x], prev[x - nc]);
    match j.pred {
        1 => a,
        2 => up,
        3 => c,
        4 => a + up - c,
        5 => a + ((up - c) >> 1),
        6 => up + ((a - c) >> 1),
        _ => (a + up) >> 1,
    }
}

/// The samples of the picture, from the coded strips. `None` if they are not coded the way the header says.
pub fn samples(d: &[u8], p: &Plan) -> Option<Vec<u16>> {
    // a picture that the strips cannot hold is not given memory
    if p.w * p.h > 16 * p.span().1 + (1 << 16) {
        return None;
    }
    let mut img = Vec::new();
    img.try_reserve_exact(p.w * p.h).ok()?;
    img.resize(p.w * p.h, 0u16);
    match p.kind {
        Kind::Nikon { tree, vpred } => {
            let tab = nikon(tree)?;
            let part = p.parts.first()?;
            let mut b = Bits { d: &d[part.at..part.at + part.len], at: 0, acc: 0, n: 0, stuffed: false };
            let (mut vpred, mut hpred) = (vpred, [0i32; 2]);
            for y in 0..p.h {
                for x in 0..p.w {
                    let len = b.symbol(&tab)?;
                    let diff = difference(&mut b, len);
                    let v = if x < 2 {
                        let v = &mut vpred[(y & 1) * 2 + x];
                        *v = v.wrapping_add(diff);
                        *v
                    } else {
                        hpred[x & 1].wrapping_add(diff)
                    };
                    hpred[x & 1] = v;
                    img[y * p.w + x] = u16::try_from(v).ok()?;
                }
            }
        }
        Kind::Jpeg { .. } => {
            for (part, j) in p.parts.iter().zip(&p.heads) {
                let coded = d.get(part.at + j.start..part.at + part.len)?;
                // every sample takes a bit at least
                if j.fw * j.fh * j.nc > coded.len().checked_mul(8)? {
                    return None;
                }
                let mut b = Bits { d: coded, at: 0, acc: 0, n: 0, stuffed: true };
                let row = j.fw * j.nc;
                let tables = j.tables()?;
                let (mut prev, mut cur) = (vec![0i32; row], vec![0i32; row]);
                for y in 0..j.fh {
                    for x in 0..row {
                        let s = b.symbol(&tables[x % j.nc])?;
                        let diff = difference(&mut b, s);
                        cur[x] = guess(j, &prev, &cur, x, y).wrapping_add(diff) & 0xffff;
                        if let Some(at) = place(p, part.index, y * row + x) {
                            img[at] = cur[x] as u16;
                        }
                    }
                    std::mem::swap(&mut prev, &mut cur);
                }
            }
        }
    }
    Some(img)
}

/// The coded strip of part i, made again from the samples, `head` in front. `None` if it grows past `most` bytes or
/// the code has no word for what it would have to say.
pub fn strip(p: &Plan, i: usize, img: &[u16], head: &[u8], most: usize) -> Option<Vec<u8>> {
    let mut d = Vec::new();
    d.try_reserve_exact(most + 1024).ok()?;
    d.extend_from_slice(head);
    let part = p.parts.get(i)?;
    match p.kind {
        Kind::Nikon { tree, vpred } => {
            let code = nikon(tree)?.codes;
            let mut o = Out { d, acc: 0, n: 0, stuffed: false, most };
            let (mut vpred, mut hpred) = (vpred, [0i32; 2]);
            for y in 0..p.h {
                for x in 0..p.w {
                    let v = i32::from(img[y * p.w + x]);
                    let from = if x < 2 { vpred[(y & 1) * 2 + x] } else { hpred[x & 1] };
                    let diff = v - from;
                    if x < 2 {
                        vpred[(y & 1) * 2 + x] = v;
                    }
                    hpred[x & 1] = v;
                    let len = 32 - diff.unsigned_abs().leading_zeros();
                    let (c, n) = *code.get(len as usize)?;
                    if n == 0 {
                        return None;
                    }
                    o.put(c, n);
                    if len != 0 {
                        o.put((if diff < 0 { diff + (1 << len) - 1 } else { diff }) as u32, len);
                    }
                }
                if o.d.len() > o.most {
                    return None;
                }
            }
            Some(o.end())
        }
        Kind::Jpeg { .. } => {
            let j = p.heads.get(i)?;
            let row = j.fw * j.nc;
            // every sample takes a bit at least
            if row * j.fh > most.checked_mul(8)? {
                return None;
            }
            let mut o = Out { d, acc: 0, n: 0, stuffed: true, most };
            let tables = j.tables()?;
            let (mut prev, mut cur) = (vec![0i32; row], vec![0i32; row]);
            for y in 0..j.fh {
                for x in 0..row {
                    cur[x] = place(p, part.index, y * row + x).map_or(0, |at| i32::from(img[at]));
                    let mut diff = (cur[x] - guess(j, &prev, &cur, x, y)) & 0xffff;
                    if diff > 32768 {
                        diff -= 65536;
                    }
                    let s = if diff == 32768 { 16 } else { 32 - diff.unsigned_abs().leading_zeros() };
                    let (c, n) = *tables[x % j.nc].codes.get(s as usize)?;
                    if n == 0 {
                        return None;
                    }
                    o.put(c, n);
                    if s != 0 && s != 16 {
                        o.put((if diff < 0 { diff + (1 << s) - 1 } else { diff }) as u32, s);
                    }
                }
                if o.d.len() > o.most {
                    return None;
                }
                std::mem::swap(&mut prev, &mut cur);
            }
            Some(o.end())
        }
    }
}
