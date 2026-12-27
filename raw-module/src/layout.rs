//! What a raw file says about its coded samples. Everything read here may be anything: all of it is checked.

use crate::{MAX_PARTS, MAX_SAMPLES};

/// One run of coded samples in the file.
pub struct Part {
    pub at: usize,
    pub len: usize,
    /// Which tile of the picture, counted along the rows.
    pub index: usize,
}

#[derive(Clone, Copy)]
pub enum Kind {
    Nikon { tree: usize, vpred: [i32; 4] },
    /// Lossless JPEG. `slices`: for CR2 how many slices of the first width, that width, the width of the last one; all
    /// zero for tiles.
    Jpeg { slices: [usize; 3], tile_w: usize, tile_h: usize },
}

pub struct Plan {
    pub kind: Kind,
    /// Size of the picture, the padding of its tiles included.
    pub w: usize,
    pub h: usize,
    pub parts: Vec<Part>,
    /// Lossless JPEG: the header of each part.
    pub heads: Vec<Jpeg>,
}

impl Plan {
    /// Where the stretch with all parts begins, and how long it is.
    pub fn span(&self) -> (usize, usize) {
        let at = self.parts.first().map_or(0, |p| p.at);
        let end = self.parts.last().map_or(0, |p| p.at + p.len);
        (at, end - at)
    }

    /// The rules that bound the work and keep every sample inside the picture.
    pub fn sound(&self) -> bool {
        let (w, h, n) = (self.w, self.h, self.parts.len());
        if w == 0 || h == 0 || w > 0xffff || h > 0xffff || w * h > MAX_SAMPLES || n == 0 || n > MAX_PARTS {
            return false;
        }
        match self.kind {
            Kind::Nikon { tree, .. } => (tree == 2 || tree == 5) && n == 1 && self.heads.is_empty(),
            Kind::Jpeg { slices: [count, first, last], tile_w, tile_h } => {
                if self.heads.len() != n || tile_w == 0 || tile_h == 0 || tile_w > w || tile_h > h {
                    return false;
                }
                let samples = |j: &Jpeg| j.fw.checked_mul(j.fh).and_then(|x| x.checked_mul(j.nc));
                if count > 0 {
                    // one strip, cut into upright slices
                    n == 1
                        && (tile_w, tile_h) == (w, h)
                        && count < 1000
                        && first > 0
                        && last > 0
                        && first <= w
                        && count.checked_mul(first).and_then(|x| x.checked_add(last)) == Some(w)
                        && samples(&self.heads[0]) == Some(w * h)
                } else {
                    // tiles that cover the picture exactly; a part is as wide as its tile and not higher
                    w % tile_w == 0
                        && h.div_ceil(tile_h) * (w / tile_w) == n
                        && self.heads.iter().all(|j| j.fw * j.nc == tile_w && j.fh >= 1 && j.fh <= tile_h)
                }
            }
        }
    }
}

struct Tiff<'a> {
    d: &'a [u8],
    le: bool,
}
struct Tag {
    tag: u16,
    values: Vec<usize>,
    at: usize,
}
struct Ifd(Vec<Tag>);
impl Ifd {
    fn tag(&self, t: u16) -> &[usize] {
        self.0.iter().find(|x| x.tag == t).map_or(&[], |x| &x.values)
    }
    fn one(&self, t: u16) -> usize {
        self.tag(t).first().copied().unwrap_or(0)
    }
}
impl<'a> Tiff<'a> {
    fn new(d: &'a [u8]) -> Option<Self> {
        match d.get(..2)? {
            b"II" => Some(Tiff { d, le: true }),
            b"MM" => Some(Tiff { d, le: false }),
            _ => None,
        }
    }
    fn u16(&self, at: usize) -> Option<usize> {
        let b: [u8; 2] = self.d.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(usize::from(if self.le { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) }))
    }
    fn u32(&self, at: usize) -> Option<usize> {
        let b: [u8; 4] = self.d.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some((if self.le { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) }) as usize)
    }
    fn ifd(&self, at: usize) -> Option<(Ifd, usize)> {
        let n = self.u16(at)?;
        if n > 1024 {
            return None;
        }
        let mut tags = Vec::with_capacity(n);
        for i in 0..n {
            let p = at + 2 + 12 * i;
            let (tag, typ, count) = (self.u16(p)? as u16, self.u16(p + 2)?, self.u32(p + 4)?);
            let size = match typ {
                1 | 2 | 6 | 7 => 1,
                3 | 8 => 2,
                _ => 4,
            };
            let at = if size * count.min(1 << 20) <= 4 { p + 8 } else { self.u32(p + 8)? };
            // only the lists that are asked for, each once: so what is held stays small
            let wanted = [256, 257, 258, 259, 273, 278, 279, 322, 323, 324, 325, 330, 34665, 0xC640].contains(&tag)
                && !tags.iter().any(|t: &Tag| t.tag == tag);
            let count = if wanted { count.min(MAX_PARTS + 1) } else { 0 };
            // a list that lies outside the file is left out
            let values = match size {
                2 => (0..count).map(|k| self.u16(at + 2 * k)).collect::<Option<Vec<_>>>(),
                4 => (0..count).map(|k| self.u32(at + 4 * k)).collect::<Option<Vec<_>>>(),
                _ => None,
            };
            tags.push(Tag { tag, values: values.unwrap_or_default(), at });
        }
        Some((Ifd(tags), self.u32(at + 2 + 12 * n).unwrap_or(0)))
    }
    /// All directories, a few dozen at most.
    fn all(&self) -> Vec<Ifd> {
        let (mut todo, mut out, mut seen) = (vec![self.u32(4).unwrap_or(0)], Vec::new(), Vec::new());
        while let Some(at) = todo.pop() {
            if at == 0 || seen.contains(&at) || seen.len() > 30 {
                continue;
            }
            seen.push(at);
            let Some((f, next)) = self.ifd(at) else { continue };
            todo.extend(f.tag(330).iter().take(16));
            todo.extend(f.tag(34665).iter().take(1));
            todo.push(next);
            out.push(f);
        }
        out
    }
}

/// Only the lossless kinds: anything else is not touched.
pub fn plans(d: &[u8]) -> Vec<Plan> {
    let Some(t) = Tiff::new(d).filter(|t| t.u16(2) == Some(42)) else { return Vec::new() };
    let ifds = t.all();
    let Some((first, like)) = largest(d, &ifds) else { return Vec::new() };
    let mut out = vec![first];
    // further pictures of the very same size and coding (pixel shift): apart from each other, in the order of the file
    for f in &ifds {
        if out.len() < crate::MAX_PICTURES
            && like.is_some_and(|s| s == [f.one(256), f.one(257), f.one(258), f.one(259)])
            && let Some(p) = picture(d, &ifds, f)
        {
            let (at, len) = p.span();
            if out.iter().all(|o| at >= o.span().0 + o.span().1 || at + len <= o.span().0) {
                out.push(p);
            }
        }
    }
    out.sort_by_key(|p| p.span().0);
    out
}

/// The picture of the file, and what names others like it.
fn largest(d: &[u8], ifds: &[Ifd]) -> Option<(Plan, Option<[usize; 4]>)> {
    let inside = |at: usize, len: usize| len > 0 && at.checked_add(len).is_some_and(|e| e <= d.len());
    // Canon: one lossless JPEG strip, in slices
    if let Some(f) = ifds.iter().find(|f| f.tag(0xC640).len() == 3) {
        let (at, len) = (f.one(273), f.one(279));
        if !inside(at, len) {
            return None;
        }
        let j = jpeg(&d[at..at + len])?;
        let c = f.tag(0xC640);
        let slices = [c[0], c[1], c[2]];
        // Some cameras put more than one row of the sensor on one line of the JPEG picture: the slices say how wide the
        // sensor is, the number of samples then how high.
        let (mut w, mut h) = (j.fw * j.nc, j.fh);
        if slices[0] != 0 {
            let across = slices[0].checked_mul(slices[1])?.checked_add(slices[2])?;
            let all = w.checked_mul(h)?;
            if across != w {
                if across == 0 || all % across != 0 {
                    return None;
                }
                (w, h) = (across, all / across);
            }
        }
        // without slices the strip is a plain picture
        let kind = Kind::Jpeg { slices: if slices[0] == 0 { [0; 3] } else { slices }, tile_w: w, tile_h: h };
        let p = Plan { kind, w, h, parts: vec![Part { at, len, index: 0 }], heads: vec![j] };
        return p.sound().then_some((p, None));
    }
    // the largest picture coded losslessly: its width, height, coding, bits
    let mut best: Option<(&Ifd, usize)> = None;
    for f in ifds {
        let c = f.one(259);
        let area = f.one(256).saturating_mul(f.one(257));
        if (c == 34713 || c == 7) && (12..=16).contains(&f.one(258)) && area > best.map_or(0, |b| b.1) {
            best = Some((f, area));
        }
    }
    let (f, _) = best?;
    let like = [f.one(256), f.one(257), f.one(258), f.one(259)];
    Some((picture(d, ifds, f)?, Some(like)))
}

/// The plan for the picture of one directory.
fn picture(d: &[u8], ifds: &[Ifd], f: &Ifd) -> Option<Plan> {
    let inside = |at: usize, len: usize| len > 0 && at.checked_add(len).is_some_and(|e| e <= d.len());
    let (w, h, comp, bits) = (f.one(256), f.one(257), f.one(259), f.one(258));
    let tiled = f.tag(273).is_empty();
    let (o, n) = if tiled { (f.tag(324), f.tag(325)) } else { (f.tag(273), f.tag(279)) };
    let (tile_w, tile_h) = if tiled { (f.one(322), f.one(323)) } else { (w, f.one(278).max(1).min(h)) };
    if o.is_empty() || o.len() != n.len() || o.len() > MAX_PARTS || w > 0xffff || h > 0xffff || tile_w == 0 || tile_h == 0 {
        return None;
    }
    let parts: Vec<Part> = o.iter().zip(n).enumerate().map(|(index, (&at, &len))| Part { at, len, index }).collect();
    // in the order of the tiles, one behind the other, little between them
    let mut end = parts[0].at;
    let mut gaps = 0;
    for p in &parts {
        if !inside(p.at, p.len) || p.at < end {
            return None;
        }
        gaps += p.at - end;
        end = p.at + p.len;
    }
    if gaps > 1 << 16 {
        return None;
    }
    if comp == 34713 {
        // Nikon keeps what the decoder needs in its maker note, a TIFF of its own
        let note = ifds.iter().flat_map(|f| &f.0).find(|x| x.tag == 37500)?.at;
        let base = note.checked_add(10)?;
        let inner = Tiff::new(d.get(base..)?)?;
        let (m, _) = inner.ifd(inner.u32(4)?)?;
        let at = m.0.iter().find(|x| x.tag == 0x96)?.at;
        let (v0, v1) = (*inner.d.get(at)?, *inner.d.get(at.checked_add(1)?)?);
        if v0 != 0x46 || parts.len() != 1 {
            return None; // lossy kinds are left alone
        }
        let q = at + 2 + if v1 == 0x58 { 2110 } else { 0 };
        let mut vpred = [0i32; 4];
        for (k, v) in vpred.iter_mut().enumerate() {
            *v = inner.u16(q + 2 * k)? as i32;
        }
        let kind = Kind::Nikon { tree: if bits == 14 { 5 } else { 2 }, vpred };
        let p = Plan { kind, w, h, parts, heads: Vec::new() };
        return p.sound().then_some(p);
    }
    let heads = parts.iter().map(|p| jpeg(&d[p.at..p.at + p.len])).collect::<Option<Vec<_>>>()?;
    // tiles may hang over the right and lower edges: the samples there are coded like any
    let (across, down) = (w.div_ceil(tile_w), h.div_ceil(tile_h));
    let (w, h) = (across.checked_mul(tile_w)?, if tiled { down.checked_mul(tile_h)? } else { h });
    let kind = Kind::Jpeg { slices: [0; 3], tile_w, tile_h };
    let p = Plan { kind, w, h, parts, heads };
    p.sound().then_some(p)
}

/// A Huffman code: for each value its code and length (0: none), and the table for reading.
pub struct Table {
    pub codes: [(u32, u32); 17],
    /// By the next 16 bits: length and value. Length 0: no code.
    pub read: Vec<(u8, u8)>,
}
impl Table {
    /// Canonical code from the counts by length and the values. Values are lengths of differences, 0 to 16.
    pub fn new(counts: &[u8], values: &[u8]) -> Option<Table> {
        let mut t = Table { codes: [(0, 0); 17], read: vec![(0u8, 0u8); 1 << 16] };
        let (mut code, mut k) = (0usize, 0);
        for len in 1..=16u32 {
            for _ in 0..counts[len as usize - 1] {
                let v = *values.get(k)?;
                if code >= 1 << len || v > 16 || t.codes[usize::from(v)].1 != 0 {
                    return None;
                }
                let from = code << (16 - len);
                t.read[from..from + (1 << (16 - len))].fill((len as u8, v));
                t.codes[usize::from(v)] = (code as u32, len);
                code += 1;
                k += 1;
            }
            code <<= 1;
        }
        (k > 0).then_some(t)
    }
}

pub struct Jpeg {
    /// Where the codes begin.
    pub start: usize,
    pub prec: u32,
    pub fw: usize,
    pub fh: usize,
    pub nc: usize,
    pub pred: usize,
    pub pt: u32,
    /// Counts by length, values and their number: the tables are made when used, not kept for every part.
    tables: [Option<([u8; 16], [u8; 17], usize)>; 4],
    of: [usize; 4],
}
impl Jpeg {
    /// The tables of the components, in their order.
    pub fn tables(&self) -> Option<Vec<Table>> {
        (0..self.nc.min(4))
            .map(|c| {
                let (counts, values, n) = self.tables[self.of[c] & 3].as_ref()?;
                Table::new(counts, &values[..*n])
            })
            .collect()
    }
}

/// The header of a lossless JPEG, up to the codes.
pub fn jpeg(d: &[u8]) -> Option<Jpeg> {
    let byte = |at: usize| d.get(at).map(|&b| usize::from(b));
    let be = |at: usize| Some(byte(at)? << 8 | byte(at + 1)?);
    if d.get(..2)? != [0xff, 0xd8] {
        return None;
    }
    let mut j = Jpeg { start: 0, prec: 0, fw: 0, fh: 0, nc: 0, pred: 0, pt: 0, tables: Default::default(), of: [0; 4] };
    let mut at = 2;
    // a handful of segments, all within the first 64 KiB
    let mut tables = 0;
    loop {
        if at > 1 << 16 || byte(at)? != 0xff {
            return None;
        }
        let (marker, len) = (byte(at + 1)?, be(at + 2)?);
        if len < 2 {
            return None;
        }
        let s = at + 4;
        let end = at + 2 + len;
        if end > d.len() {
            return None;
        }
        match marker {
            0xc3 => {
                (j.prec, j.fh, j.fw, j.nc) = (byte(s)? as u32, be(s + 1)?, be(s + 3)?, byte(s + 5)?);
            }
            0xc4 => {
                let mut p = s;
                while p < end {
                    tables += 1;
                    let id = byte(p)? & 3;
                    let counts = d.get(p + 1..p + 17)?;
                    let n: usize = counts.iter().map(|&c| usize::from(c)).sum();
                    if tables > 4 || n > 17 || p + 17 + n > end {
                        return None;
                    }
                    let mut values = [0u8; 17];
                    values[..n].copy_from_slice(d.get(p + 17..p + 17 + n)?);
                    j.tables[id] = Some((counts.try_into().ok()?, values, n));
                    p += 17 + n;
                }
            }
            0xdd => return None,
            0xda => {
                let ns = byte(s)?;
                if !(1..=4).contains(&j.nc) || ns != j.nc {
                    return None;
                }
                for i in 0..ns {
                    j.of[i] = (byte(s + 2 + 2 * i)? >> 4) & 3;
                }
                j.pred = byte(s + 1 + 2 * ns)?;
                j.pt = (byte(s + 3 + 2 * ns)? & 15) as u32;
                j.start = end;
                let fits = (2..=16).contains(&j.prec)
                    && j.pt < j.prec
                    && (1..=7).contains(&j.pred)
                    && j.fw > 0
                    && j.fh > 0
                    && (0..j.nc).all(|i| j.tables[j.of[i]].is_some());
                return fits.then_some(j);
            }
            _ => {}
        }
        at = end;
    }
}
