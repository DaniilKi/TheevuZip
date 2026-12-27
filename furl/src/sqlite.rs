//! SQLite databases taken apart, page by page, into streams of like things: a reversible step in front of the
//! compressor. From the public description of the file format (sqlite.org/fileformat2.html); no SQLite code. Nothing of
//! SQL is known here: pages, cells, records. A page that is not what it claims to be is kept as it is, and so is all of
//! a file that does not begin like a database.
//!
//! The data is a row of segments, each kept as it is or taken apart:
//! `u32 count; count x (u8 kind, u32 length, u32 length as written); the segments`. A segment that is taken apart is
//! `S Q 1, log2(page size), reserved, page1, u32 lead, u32 length, u32 pages; lead; tail; u32 length of every section;
//! the sections`. A section holds the pages of 4 MiB and is rebuilt on its own. All numbers of our own are little
//! endian; those of the database stay as they are.
use core::ops::Range;
use std::collections::HashMap;
use std::sync::Mutex;

use crate::base::pool::{Pool, Priority};
use crate::base::{Fault, Res};

const PRIORITY: Priority = Priority::Urgent;
/// The highest tree number.
const TREES: u32 = 5000;
const SECTION: usize = 4 << 20;
/// The fixed streams of a section.
const MAP: usize = 0;
const RAW: usize = 1;
const PAGE1: usize = 2;
const HDR: usize = 3;
const PTR: usize = 4;
const PLEN: usize = 5;
const OVER: usize = 6;
const GAP: usize = 7;
const FIXED: usize = 8;
/// Columns of the directory that are not columns of the database.
const C_RIGHT: u32 = 252;
const C_CHILD: u32 = 253;
const C_ROWID: u32 = 254;
const C_TYPES: u32 = 255;

#[derive(Clone, Copy)]
pub struct Geo {
    pub ps: usize,
    /// Usable bytes of a page.
    pub u: usize,
}

fn be16(p: &[u8], at: usize) -> usize {
    usize::from(u16::from_be_bytes([p[at], p[at + 1]]))
}
fn be32(p: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([p[at], p[at + 1], p[at + 2], p[at + 3]])
}

/// What the first 100 bytes of a database say; None for anything else.
pub fn geometry(d: &[u8]) -> Option<Geo> {
    if d.len() < 100 || &d[..16] != b"SQLite format 3\0" {
        return None;
    }
    let ps = match be16(d, 16) {
        1 => 65536,
        n => n,
    };
    let reserved = usize::from(d[20]);
    (ps >= 512 && ps.is_power_of_two() && reserved < ps && ps - reserved >= 480).then(|| Geo { ps, u: ps - reserved })
}

// ---- varints: big endian, 7 bits a byte, the ninth byte whole

#[inline]
fn rvar(p: &[u8]) -> Option<(u64, usize)> {
    let mut v = 0u64;
    for i in 0..8 {
        let b = *p.get(i)?;
        v = v << 7 | u64::from(b & 127);
        if b < 128 {
            return Some((v, i + 1));
        }
    }
    Some((v << 8 | u64::from(*p.get(8)?), 9))
}

#[inline]
fn wvar(out: &mut [u8], mut v: u64) -> usize {
    if v < 128 {
        out[0] = v as u8;
        return 1;
    }
    if v >> 56 != 0 {
        out[8] = v as u8;
        v >>= 8;
        for i in (0..8).rev() {
            out[i] = (v & 127) as u8 | 128;
            v >>= 7;
        }
        return 9;
    }
    let n = (70 - v.leading_zeros() as usize) / 7;
    for i in (0..n).rev() {
        out[i] = (v & 127) as u8 | if i + 1 < n { 128 } else { 0 };
        v >>= 7;
    }
    n
}

fn pvar(out: &mut Vec<u8>, v: u64) {
    let mut t = [0; 9];
    let n = wvar(&mut t, v);
    out.extend_from_slice(&t[..n]);
}

/// Only the shortest form of a value, so that it can be written again.
#[inline]
fn cvar(p: &[u8]) -> Option<(u64, usize)> {
    let (v, n) = rvar(p)?;
    let mut t = [0; 9];
    (wvar(&mut t, v) == n && t[..n] == p[..n]).then_some((v, n))
}

/// Bytes of the length in front of a record's header whose types take `types` bytes: the fewest that can say the sum.
fn header_bytes(types: u64) -> usize {
    let mut t = [0; 9];
    (1..9).find(|&k| wvar(&mut t, types + k as u64) <= k).unwrap_or(9)
}

/// Bytes of a value of serial type `t` (never 10 or 11 here).
#[inline]
fn tsize(t: u64) -> usize {
    const SMALL: [u8; 10] = [0, 1, 2, 3, 4, 6, 8, 8, 0, 0];
    if t < 10 { usize::from(SMALL[t as usize]) } else { ((t - 12) / 2) as usize }
}

fn value_class(t: u64) -> u32 {
    if t <= 7 { t as u32 } else if t & 1 != 0 { 0 } else { 8 }
}

/// The bytes of a payload of `l` bytes that lie in the cell, and whether the rest overflows.
fn local_of(l: u64, u: usize, table: bool) -> (usize, bool) {
    let x = if table { u - 35 } else { (u - 12) * 64 / 255 - 23 };
    if l <= x as u64 {
        return (l as usize, false);
    }
    let m = (u - 12) * 32 / 255 - 23;
    let k = m + ((l - m as u64) % (u as u64 - 4)) as usize;
    (if k <= x { k } else { m }, true)
}

struct Cell {
    c: usize,
    end: usize,
    child: u32,
    l: u64,
    rowid: u64,
    over: bool,
    /// Where the payload begins.
    pay: usize,
    loc: usize,
    /// Its serial types in `Page::types`.
    types: Range<usize>,
}

#[derive(Default)]
struct Page {
    kind: u8,
    hl: usize,
    cells: Vec<Cell>,
    types: Vec<u64>,
    /// Start and end of every cell, in address order.
    spans: Vec<(usize, usize)>,
}

#[cfg(test)]
thread_local!(static PARSED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) });

/// A b-tree page whose cells can all be read and do not overlap; None for any other.
fn parse(p: &[u8], h: usize, g: Geo, pg: &mut Page) -> Option<()> {
    #[cfg(test)]
    PARSED.set(PARSED.get() + 1);
    let kind = p[h];
    if !matches!(kind, 2 | 5 | 10 | 13) {
        return None;
    }
    let hl = if kind == 2 || kind == 5 { 12 } else { 8 };
    let n = be16(p, h + 3);
    let lowest = h + hl + 2 * n;
    if lowest > g.u {
        return None;
    }
    pg.kind = kind;
    pg.hl = hl;
    pg.cells.clear();
    pg.types.clear();
    pg.spans.clear();
    // (checked cell by cell: pointers that all lead to one long cell would have its types listed again and again)
    let mut held = 0;
    for i in 0..n {
        let start = be16(p, h + hl + 2 * i);
        if start < lowest || start + 4 > g.ps {
            return None;
        }
        let mut at = start;
        let mut c = Cell { c: start, end: 0, child: 0, l: 0, rowid: 0, over: false, pay: 0, loc: 0, types: 0..0 };
        if hl == 12 {
            c.child = be32(p, at);
            at += 4;
        }
        if kind != 5 {
            let (v, k) = cvar(&p[at..])?;
            if v >= 1 << 31 {
                return None;
            }
            c.l = v;
            at += k;
        }
        if kind == 5 || kind == 13 {
            let (v, k) = cvar(&p[at..])?;
            c.rowid = v;
            at += k;
        }
        if kind != 5 {
            (c.loc, c.over) = local_of(c.l, g.u, kind == 13);
            c.pay = at;
            if c.over {
                if at + c.loc + 4 > g.ps {
                    return None;
                }
                at += c.loc + 4;
            } else {
                let stop = at + c.loc;
                if stop > g.ps {
                    return None;
                }
                let (header, k) = cvar(&p[at..stop])?;
                // SQLite's length, which the way back writes: the types and the fewest bytes that say it (never 128
                // for 126 bytes of types, though that can be read)
                if header < k as u64 || header > c.loc as u64 || k != header_bytes(header - k as u64) {
                    return None;
                }
                let (mut q, he) = (at + k, at + header as usize);
                let mut total = header;
                let from = pg.types.len();
                while q < he {
                    let (t, m) = cvar(&p[q..he])?;
                    if t == 10 || t == 11 || t >= 1 << 32 {
                        return None;
                    }
                    pg.types.push(t);
                    total += tsize(t) as u64;
                    q += m;
                    if total > c.loc as u64 || pg.types.len() - from > 32767 {
                        return None;
                    }
                }
                if total != c.loc as u64 {
                    return None;
                }
                c.types = from..pg.types.len();
                at = stop;
            }
        }
        held += at - start;
        if held > g.ps {
            return None;
        }
        c.end = at;
        pg.spans.push((c.c, c.end));
        pg.cells.push(c);
    }
    // cells are mostly written from the end of the page backwards
    if pg.spans.windows(2).all(|w| w[0].0 > w[1].0) {
        pg.spans.reverse();
    } else {
        pg.spans.sort_unstable();
    }
    pg.spans.windows(2).all(|w| w[0].1 <= w[1].0).then_some(())
}

// ---- the way there

/// The tree that every page belongs to: the packer's free choice, the way back only reads the numbers.
fn trees(body: &[u8], g: Geo, page1: bool) -> Vec<u16> {
    let count = body.len() / g.ps;
    let mut of = vec![u16::MAX; count];
    let mut pg = Page::default();
    let mut roots: Vec<u32> = Vec::new();
    let mut walk = |of: &mut [u16], root: u32, tree: u16, schema: bool, roots: &mut Vec<u32>| {
        let mut todo = vec![root];
        while let Some(n) = todo.pop() {
            let n = n as usize;
            if n < 1 || n > count || of[n - 1] != u16::MAX {
                continue;
            }
            let p = &body[(n - 1) * g.ps..n * g.ps];
            let h = if n == 1 { 100 } else { 0 };
            if parse(p, h, g, &mut pg).is_none() {
                // marked too: many cells may lead to one page, and reading it again for each takes hours
                of[n - 1] = TREES as u16;
                continue;
            }
            of[n - 1] = tree;
            if pg.hl == 12 {
                todo.push(be32(p, h + 8));
                todo.extend(pg.cells.iter().rev().map(|c| c.child));
            } else if schema && pg.kind == 13 {
                // the fourth column of the schema table is the root page of a table or index
                for c in &pg.cells {
                    if c.over || c.types.len() < 4 {
                        continue;
                    }
                    let types = &pg.types[c.types.clone()];
                    let Some((header, _)) = rvar(&p[c.pay..]) else { continue };
                    let q = c.pay + header as usize + types[..3].iter().map(|&t| tsize(t)).sum::<usize>();
                    let t = types[3];
                    let mut v = u32::from(t == 9);
                    if (1..=4).contains(&t) {
                        v = p[q..q + tsize(t)].iter().fold(0, |v, &b| v << 8 | u32::from(b));
                    }
                    if v != 0 && roots.len() < count {
                        roots.push(v);
                    }
                }
            }
        }
    };
    if page1 && count != 0 {
        walk(&mut of, 1, 0, true, &mut roots);
        let mut none = Vec::new();
        for (i, &root) in roots.clone().iter().enumerate() {
            walk(&mut of, root, (i + 1).min(4000) as u16, false, &mut none);
        }
    }
    // pages that no walk reaches: by the number of their columns
    let mut pg = Page::default();
    for (n, tree) in of.iter_mut().enumerate() {
        if *tree == u16::MAX {
            let p = &body[n * g.ps..(n + 1) * g.ps];
            let h = if page1 && n == 0 { 100 } else { 0 };
            *tree = match parse(p, h, g, &mut pg) {
                Some(()) if !pg.cells.is_empty() => 4100 + pg.cells[0].types.len().min(60) as u16,
                _ => TREES as u16,
            };
        }
    }
    of
}

/// log2(v) with 16 bits behind the point, the same on every machine.
fn log2_fixed(v: u32) -> u64 {
    let whole = 31 - v.leading_zeros();
    let mut m = (u64::from(v) << 31) >> whole; // in [1, 2), 31 bits behind the point
    let mut frac = 0u64;
    for _ in 0..16 {
        m = (m * m) >> 31;
        frac <<= 1;
        if m >> 32 != 0 {
            frac |= 1;
            m >>= 1;
        }
    }
    u64::from(whole) << 16 | frac
}

/// The order-0 size by byte position, in bits with 16 behind the point.
fn entropy(b: &[u8], w: usize) -> u64 {
    let mut counts = vec![[0u32; 256]; w];
    for value in b.chunks_exact(w) {
        for (lane, &byte) in value.iter().enumerate() {
            counts[lane][usize::from(byte)] += 1;
        }
    }
    let mut total = 0u64;
    for lane in &counts {
        let n: u32 = lane.iter().sum();
        for &v in lane.iter().filter(|&&v| v != 0) {
            total += u64::from(v) * (log2_fixed(n) - log2_fixed(v));
        }
    }
    total
}

struct Stream {
    key: u32,
    last: u64,
    bytes: Vec<u8>,
}

/// The streams of one tree: where they are in the list, plus one.
#[derive(Clone)]
struct Slots {
    other: [u32; 7],
    val: [[u32; 9]; 61],
}

struct Directory {
    of_tree: Vec<u32>,
    trees: Vec<Slots>,
    streams: Vec<Stream>,
}

impl Directory {
    fn tree(&mut self, tree: u16) -> usize {
        let t = usize::from(tree);
        if self.of_tree[t] == 0 {
            self.trees.push(Slots { other: [0; 7], val: [[0; 9]; 61] });
            self.of_tree[t] = self.trees.len() as u32;
        }
        self.of_tree[t] as usize - 1
    }
    fn stream(streams: &mut Vec<Stream>, slot: &mut u32, key: u32) -> usize {
        if *slot == 0 {
            streams.push(Stream { key, last: 0, bytes: Vec::new() });
            *slot = streams.len() as u32;
        }
        *slot as usize - 1
    }
    /// `which`: right, child, rowid of kind 5 and 13, types of kind 2, 10 and 13.
    fn other(&mut self, tree: u16, at: usize, which: usize, col: u32, cls: u8) -> &mut Stream {
        let key = u32::from(tree) << 16 | col << 8 | u32::from(cls);
        let i = Self::stream(&mut self.streams, &mut self.trees[at].other[which], key);
        &mut self.streams[i]
    }
    fn value(&mut self, tree: u16, at: usize, col: usize, cls: u32) -> &mut Stream {
        let key = u32::from(tree) << 16 | (col as u32) << 8 | cls;
        let i = Self::stream(&mut self.streams, &mut self.trees[at].val[col][cls as usize], key);
        &mut self.streams[i]
    }
}

fn put32(out: &mut Vec<u8>, v: usize) {
    out.extend_from_slice(&(v as u32).to_le_bytes());
}

/// The section of the pages `from..from + pages` of `body`.
fn section(body: &[u8], from: usize, pages: usize, g: Geo, page1: bool, of: &[u16]) -> Vec<u8> {
    let mut fix: [Vec<u8>; FIXED] = Default::default();
    let mut dir = Directory { of_tree: vec![0; TREES as usize + 1], trees: Vec::new(), streams: Vec::new() };
    let mut pg = Page::default();
    for n in from..from + pages {
        // what is taken apart is the bytes of the pages, moved: far more than these and something is wrong, and the run
        // is given up before memory is
        if held_by(&fix, &dir) > MOST_HELD * (n - from) * g.ps + (1 << 20) {
            return Vec::new();
        }
        let p = &body[n * g.ps..(n + 1) * g.ps];
        let h = if page1 && n == 0 { 100 } else { 0 };
        if parse(p, h, g, &mut pg).is_none() {
            fix[MAP].push(0);
            fix[RAW].extend_from_slice(p);
            continue;
        }
        let (kind, tree) = (pg.kind, of[n]);
        fix[MAP].push(kind);
        fix[MAP].extend_from_slice(&tree.to_le_bytes());
        if h != 0 {
            fix[PAGE1].extend_from_slice(&p[..100]);
        }
        fix[HDR].extend_from_slice(&p[h + 1..h + 8]);
        let at = dir.tree(tree);
        if pg.hl == 12 {
            let s = dir.other(tree, at, 0, C_RIGHT, 0);
            let x = be32(p, h + 8);
            s.bytes.extend_from_slice(&x.wrapping_sub(s.last as u32).to_be_bytes());
            s.last = u64::from(x);
        }
        let mut prev = g.u;
        for c in &pg.cells {
            fix[PTR].extend_from_slice(&(prev.wrapping_sub(c.end) as u16).to_be_bytes());
            prev = c.c;
            if pg.hl == 12 {
                let s = dir.other(tree, at, 1, C_CHILD, 0);
                s.bytes.extend_from_slice(&c.child.wrapping_sub(s.last as u32).to_be_bytes());
                s.last = u64::from(c.child);
            }
            if kind != 5 {
                pvar(&mut fix[PLEN], c.l);
            }
            if kind == 5 || kind == 13 {
                let s = dir.other(tree, at, 2 + usize::from(kind == 13), C_ROWID, kind);
                pvar(&mut s.bytes, c.rowid.wrapping_sub(s.last));
                s.last = c.rowid;
            }
            if kind == 5 {
                continue;
            }
            if c.over {
                fix[OVER].extend_from_slice(&p[c.pay..c.pay + c.loc + 4]);
                continue;
            }
            let which = 4 + match kind {
                2 => 0,
                10 => 1,
                _ => 2,
            };
            let types = &pg.types[c.types.clone()];
            let s = dir.other(tree, at, which, C_TYPES, kind);
            pvar(&mut s.bytes, types.len() as u64);
            for &t in types {
                pvar(&mut s.bytes, t);
            }
            let header = rvar(&p[c.pay..]).map_or(0, |x| x.0) as usize;
            let mut q = c.pay + header;
            for (i, &t) in types.iter().enumerate() {
                let size = tsize(t);
                if size != 0 {
                    dir.value(tree, at, i.min(60), value_class(t)).bytes.extend_from_slice(&p[q..q + size]);
                    q += size;
                }
            }
        }
        let mut pos = h + pg.hl + 2 * pg.cells.len();
        for &(start, end) in &pg.spans {
            fix[GAP].extend_from_slice(&p[pos..start]);
            pos = end;
        }
        fix[GAP].extend_from_slice(&p[pos..]);
    }
    // columns of integers: the differences, where the estimate says so
    for s in &mut dir.streams {
        let (col, cls) = (s.key >> 8 & 255, s.key & 255);
        if col > 60 || !(1..=6).contains(&cls) || s.bytes.len() <= 64 {
            continue;
        }
        let w = tsize(u64::from(cls));
        let mut turned = Vec::with_capacity(s.bytes.len());
        let mut prev = 0u64;
        for value in s.bytes.chunks_exact(w) {
            let x = value.iter().fold(0u64, |x, &b| x << 8 | u64::from(b));
            turned.extend_from_slice(&x.wrapping_sub(prev).to_be_bytes()[8 - w..]);
            prev = x;
        }
        if u128::from(entropy(&turned, w)) * 10 < u128::from(entropy(&s.bytes, w)) * 9 {
            s.bytes = turned;
            s.key |= 128;
        }
    }
    dir.streams.sort_unstable_by_key(|s| s.key & !128);
    let total: usize = fix.iter().map(Vec::len).sum::<usize>() + dir.streams.iter().map(|s| s.bytes.len() + 8).sum::<usize>();
    let mut out = Vec::with_capacity(total + 4 + 4 * FIXED);
    put32(&mut out, dir.streams.len());
    for s in &dir.streams {
        put32(&mut out, s.key as usize);
        put32(&mut out, s.bytes.len());
    }
    for f in &fix {
        put32(&mut out, f.len());
    }
    for f in fix {
        out.extend_from_slice(&f);
    }
    for s in dir.streams {
        out.extend_from_slice(&s.bytes);
    }
    out
}

/// What a run of pages may hold while it is taken apart, in bytes of its own.
const MOST_HELD: usize = 3;

fn held_by(fix: &[Vec<u8>; FIXED], dir: &Directory) -> usize {
    fix.iter().map(Vec::len).sum::<usize>() + dir.streams.iter().map(|s| s.bytes.len()).sum::<usize>()
}

fn section_pages(ps: usize) -> usize {
    (SECTION / ps).max(1)
}

/// Appends one segment taken apart. `page1`: `d` begins where the database begins.
/// `of`: the trees of its whole pages.
fn piece(d: &[u8], g: Geo, page1: bool, of: &[u16], out: &mut Vec<u8>, pool: &Pool) -> Res {
    let pages = d.len() / g.ps;
    let (body, tail) = d.split_at(pages * g.ps);
    let page1 = page1 && pages != 0;
    out.extend_from_slice(&[b'S', b'Q', 1, g.ps.trailing_zeros() as u8, (g.ps - g.u) as u8, u8::from(page1)]);
    put32(out, 0); // no bytes in front of the first whole page: our segments begin where their file does
    put32(out, d.len());
    put32(out, pages);
    out.extend_from_slice(tail);
    let s = section_pages(g.ps);
    let count = pages.div_ceil(s);
    let done: Vec<Mutex<Vec<u8>>> = (0..count).map(|_| Mutex::new(Vec::new())).collect();
    pool.each(count, PRIORITY, |i| {
        let made = section(body, i * s, s.min(pages - i * s), g, page1, of);
        if made.is_empty() {
            return Err(Fault::Damaged);
        }
        *done[i].lock().unwrap_or_else(|e| e.into_inner()) = made;
        Ok(())
    })?;
    let done: Vec<Vec<u8>> = done.into_iter().map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner())).collect();
    for made in &done {
        put32(out, made.len());
    }
    let total = done.iter().map(Vec::len).sum();
    out.try_reserve(total).map_err(|_| Fault::NoMemory)?;
    for made in done {
        out.extend_from_slice(&made);
    }
    Ok(())
}

/// A database, or a later part of one, among the bytes to be packed.
#[derive(Clone, Copy)]
pub struct Db {
    pub from: usize,
    pub to: usize,
    pub geo: Geo,
    /// It begins where the database does.
    pub page1: bool,
}

/// The trees of the databases at `dbs`, for `trial` and `forward`.
pub fn all_trees(data: &[u8], dbs: &[Db], pool: &Pool) -> Res<Vec<Vec<u16>>> {
    let done: Vec<Mutex<Vec<u16>>> = dbs.iter().map(|_| Mutex::new(Vec::new())).collect();
    pool.each(dbs.len(), PRIORITY, |i| {
        let db = dbs[i];
        let d = &data[db.from..db.to];
        let of = trees(&d[..d.len() / db.geo.ps * db.geo.ps], db.geo, db.page1);
        *done[i].lock().unwrap_or_else(|e| e.into_inner()) = of;
        Ok(())
    })?;
    Ok(done.into_iter().map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner())).collect())
}

/// `data` with the databases at `dbs` (in order, apart) taken apart, and the rest as it is.
pub fn forward(data: &[u8], dbs: &[Db], of: &[Vec<u16>], pool: &Pool) -> Res<Vec<u8>> {
    let mut segments: Vec<(Range<usize>, Option<(Db, usize)>)> = Vec::new();
    let mut at = 0;
    for (k, &db) in dbs.iter().enumerate() {
        if db.from > at {
            segments.push((at..db.from, None));
        }
        segments.push((db.from..db.to, Some((db, k))));
        at = db.to;
    }
    if data.len() > at {
        segments.push((at..data.len(), None));
    }
    let mut out = Vec::new();
    out.try_reserve(data.len() + data.len() / 64 + (64 << 10)).map_err(|_| Fault::NoMemory)?;
    put32(&mut out, segments.len());
    let table = out.len();
    out.resize(table + 9 * segments.len(), 0);
    for (i, (range, db)) in segments.into_iter().enumerate() {
        let before = out.len();
        match db {
            Some((db, k)) => piece(&data[range.clone()], db.geo, db.page1, &of[k], &mut out, pool)?,
            None => out.extend_from_slice(&data[range.clone()]),
        }
        let written = out.len() - before;
        let entry = &mut out[table + 9 * i..table + 9 * i + 9];
        entry[0] = u8::from(db.is_some());
        entry[1..5].copy_from_slice(&(range.len() as u32).to_le_bytes());
        entry[5..9].copy_from_slice(&(written as u32).to_le_bytes());
    }
    Ok(out)
}

// ---- the way back: every length is checked

#[derive(Clone, Copy, Default)]
struct Str<'a> {
    rest: &'a [u8],
    last: u64,
    delta: bool,
}

impl<'a> Str<'a> {
    fn new(rest: &'a [u8]) -> Self {
        Str { rest, last: 0, delta: false }
    }
    #[inline]
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.rest.split_at_checked(n)?;
        self.rest = rest;
        Some(head)
    }
    #[inline]
    fn var(&mut self) -> Option<u64> {
        let (v, n) = rvar(self.rest)?;
        self.rest = &self.rest[n..];
        Some(v)
    }
}

fn get32(d: &mut Str) -> Option<usize> {
    let b = d.take(4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
}

/// The streams of one tree: where they are in the list; 0 is an empty stream.
#[derive(Clone)]
struct Takes {
    other: [u32; 7],
    val: [[u32; 9]; 61],
}

/// Rebuilds the pages in `body`, the first of them page 1 where `page1`.
fn unsection(data: &[u8], body: &mut [u8], g: Geo, page1: bool) -> Option<()> {
    let mut d = Str::new(data);
    let nd = get32(&mut d)?;
    if nd > 1 << 20 {
        return None;
    }
    let mut table = Str::new(d.take(nd * 8)?);
    let mut lengths = [0; FIXED];
    for l in &mut lengths {
        *l = get32(&mut d)?;
    }
    let mut fix = [Str::default(); FIXED];
    for (f, l) in fix.iter_mut().zip(lengths) {
        *f = Str::new(d.take(l)?);
    }
    let mut of_tree = vec![0u32; TREES as usize + 1];
    let none = Takes { other: [0; 7], val: [[0; 9]; 61] };
    let mut takes: Vec<Takes> = vec![none.clone()];
    let mut streams: Vec<Str> = Vec::new();
    streams.try_reserve_exact(nd + 1).ok()?;
    streams.push(Str::default());
    let mut before = None;
    for _ in 0..nd {
        let key = get32(&mut table)? as u32;
        let n = get32(&mut table)?;
        let (tree, col, cls) = (key >> 16, key >> 8 & 255, (key & 127) as u8);
        // one stream of a kind, in order
        if tree > TREES || before >= Some(key & !128) {
            return None;
        }
        before = Some(key & !128);
        if of_tree[tree as usize] == 0 {
            of_tree[tree as usize] = takes.len() as u32;
            takes.push(none.clone());
        }
        let t = &mut takes[of_tree[tree as usize] as usize];
        let delta = key & 128 != 0;
        let slot = match col {
            C_RIGHT if cls == 0 && !delta => &mut t.other[0],
            C_CHILD if cls == 0 && !delta => &mut t.other[1],
            C_ROWID if (cls == 5 || cls == 13) && !delta => &mut t.other[2 + usize::from(cls == 13)],
            C_TYPES if matches!(cls, 2 | 10 | 13) && !delta => {
                &mut t.other[4 + usize::from(cls != 2) + usize::from(cls == 13)]
            }
            0..=60 if cls <= 8 && (!delta || (1..=6).contains(&cls)) => &mut t.val[col as usize][usize::from(cls)],
            _ => return None,
        };
        *slot = streams.len() as u32;
        let mut s = Str::new(d.take(n)?);
        s.delta = delta;
        streams.push(s);
    }
    if !d.rest.is_empty() {
        return None;
    }
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut types: Vec<u64> = Vec::new();
    for (n, p) in body.chunks_exact_mut(g.ps).enumerate() {
        let kind = fix[MAP].take(1)?[0];
        if kind == 0 {
            p.copy_from_slice(fix[RAW].take(g.ps)?);
            continue;
        }
        if !matches!(kind, 2 | 5 | 10 | 13) {
            return None;
        }
        let tree = fix[MAP].take(2)?;
        let tree = u32::from(u16::from_le_bytes([tree[0], tree[1]]));
        if tree > TREES {
            return None;
        }
        let h = if page1 && n == 0 { 100 } else { 0 };
        let hl = if kind == 2 || kind == 5 { 12 } else { 8 };
        if h != 0 {
            p[..100].copy_from_slice(fix[PAGE1].take(100)?);
        }
        p[h] = kind;
        p[h + 1..h + 8].copy_from_slice(fix[HDR].take(7)?);
        let ncells = be16(p, h + 3);
        let low = h + hl + 2 * ncells;
        if low > g.u {
            return None;
        }
        let t = &takes[of_tree[tree as usize] as usize];
        if hl == 12 {
            let s = &mut streams[t.other[0] as usize];
            let x = (s.last as u32).wrapping_add(be32(s.take(4)?, 0));
            s.last = u64::from(x);
            p[h + 8..h + 12].copy_from_slice(&x.to_be_bytes());
        }
        let mut prev = g.u;
        spans.clear();
        let mut down = true;
        for i in 0..ncells {
            let mut end = prev.wrapping_sub(be16(fix[PTR].take(2)?, 0)) & 0xffff;
            if end == 0 {
                end = 65536;
            }
            if end > g.ps {
                return None;
            }
            // the cell is written from its front; its length is known once its parts are read
            let mut head = [0u8; 32];
            let mut hn = 0;
            if hl == 12 {
                let s = &mut streams[t.other[1] as usize];
                let x = (s.last as u32).wrapping_add(be32(s.take(4)?, 0));
                s.last = u64::from(x);
                head[..4].copy_from_slice(&x.to_be_bytes());
                hn = 4;
            }
            let mut l = 0;
            if kind != 5 {
                l = fix[PLEN].var()?;
                if l >= 1 << 31 {
                    return None;
                }
                hn += wvar(&mut head[hn..], l);
            }
            if kind == 5 || kind == 13 {
                let s = &mut streams[t.other[2 + usize::from(kind == 13)] as usize];
                let v = s.var()?;
                s.last = s.last.wrapping_add(v);
                hn += wvar(&mut head[hn..], s.last);
            }
            let (loc, over) = if kind == 5 { (0, false) } else { local_of(l, g.u, kind == 13) };
            let cell = hn + loc + if over { 4 } else { 0 };
            if cell > end || end - cell < low {
                return None;
            }
            let c = end - cell;
            p[c..c + hn].copy_from_slice(&head[..hn]);
            let w = &mut p[c + hn..end];
            if over {
                w.copy_from_slice(fix[OVER].take(loc + 4)?);
            } else if kind != 5 {
                let which = 4 + usize::from(kind != 2) + usize::from(kind == 13);
                let ty = &mut streams[t.other[which] as usize];
                let columns = ty.var()?;
                if columns > 32767 {
                    return None;
                }
                types.clear();
                // the header's type bytes are these, as they stand
                let bytes = ty.rest;
                let mut length = 0u64;
                for _ in 0..columns {
                    let v = ty.var()?;
                    if v >= 1 << 32 || v == 10 || v == 11 {
                        return None;
                    }
                    length += tsize(v) as u64;
                    types.push(v);
                }
                let taken = bytes.len() - ty.rest.len();
                let mut header = taken + 1;
                let mut tmp = [0; 9];
                while wvar(&mut tmp, header as u64) + taken != header {
                    header += 1;
                }
                if header as u64 + length != loc as u64 {
                    return None;
                }
                let mut at = wvar(&mut tmp, header as u64);
                w[..at].copy_from_slice(&tmp[..at]);
                w[at..at + taken].copy_from_slice(&bytes[..taken]);
                at += taken;
                for (j, &v) in types.iter().enumerate() {
                    let size = tsize(v);
                    if size == 0 {
                        continue;
                    }
                    let s = &mut streams[t.val[j.min(60)][value_class(v) as usize] as usize];
                    let from = s.take(size)?;
                    let to = &mut w[at..at + size];
                    if s.delta {
                        // (the width of a class of integers is that of its values)
                        let x = from.iter().fold(0u64, |x, &b| x << 8 | u64::from(b));
                        s.last = s.last.wrapping_add(x);
                        to.copy_from_slice(&s.last.to_be_bytes()[8 - size..]);
                    } else {
                        to.copy_from_slice(from);
                    }
                    at += size;
                }
            }
            if end > prev {
                down = false;
            }
            prev = c;
            p[h + hl + 2 * i..h + hl + 2 * i + 2].copy_from_slice(&(c as u16).to_be_bytes());
            spans.push((c, end));
        }
        if down {
            spans.reverse();
        } else {
            spans.sort_unstable();
        }
        let mut pos = low;
        for &(start, end) in &spans {
            if start < pos {
                return None;
            }
            p[pos..start].copy_from_slice(fix[GAP].take(start - pos)?);
            pos = end;
        }
        p[pos..].copy_from_slice(fix[GAP].take(g.ps - pos)?);
    }
    // nothing may be left over
    fix.iter().chain(&streams).all(|s| s.rest.is_empty()).then_some(())
}

/// One section to rebuild, and where to.
struct Job<'a, 'b> {
    data: &'a [u8],
    body: &'b mut [u8],
    g: Geo,
    page1: bool,
}

/// Reads the head of a segment taken apart, writes what lies outside of pages, and lists its sections.
fn open_piece<'a, 'b>(data: &'a [u8], out: &'b mut [u8], jobs: &mut Vec<Mutex<Option<Job<'a, 'b>>>>) -> Option<()> {
    let mut d = Str::new(data);
    let head = d.take(6)?;
    if head[..3] != [b'S', b'Q', 1] || !(9..=16).contains(&head[3]) || head[5] > 1 {
        return None;
    }
    let ps = 1usize << head[3];
    let g = Geo { ps, u: ps.checked_sub(usize::from(head[4]))? };
    let page1 = head[5] == 1;
    let (lead, length, pages) = (get32(&mut d)?, get32(&mut d)?, get32(&mut d)?);
    if g.u < 480 || length != out.len() || lead >= ps || lead > length || pages != (length - lead) / ps {
        return None;
    }
    let (front, rest) = out.split_at_mut(lead);
    let (body, tail) = rest.split_at_mut(pages * ps);
    front.copy_from_slice(d.take(front.len())?);
    tail.copy_from_slice(d.take(tail.len())?);
    let s = section_pages(ps);
    let count = pages.div_ceil(s);
    let mut lengths = Str::new(d.take(count * 4)?);
    for (i, body) in body.chunks_mut(s * ps).enumerate() {
        let n = get32(&mut lengths)?;
        jobs.push(Mutex::new(Some(Job { data: d.take(n)?, body, g, page1: page1 && i == 0 })));
    }
    d.rest.is_empty().then_some(())
}

/// Reads the table of segments, writes those kept as they are, and lists the sections of the others.
fn open_segments<'a, 'b>(data: &'a [u8], out: &'b mut [u8], jobs: &mut Vec<Mutex<Option<Job<'a, 'b>>>>) -> Option<()> {
    let mut d = Str::new(data);
    let n = get32(&mut d)?;
    let mut table = Str::new(d.take(n.checked_mul(9)?)?);
    let mut rest = out;
    for _ in 0..n {
        let kind = table.take(1)?[0];
        let (length, written) = (get32(&mut table)?, get32(&mut table)?);
        let part = d.take(written)?;
        let (to, after) = std::mem::take(&mut rest).split_at_mut_checked(length)?;
        rest = after;
        match kind {
            0 if length == written => to.copy_from_slice(part),
            1 => open_piece(part, to, jobs)?,
            _ => return None,
        }
    }
    (rest.is_empty() && d.rest.is_empty()).then_some(())
}

/// The data that `forward` was given, which was `size` bytes long. An error for anything that `forward` cannot have
/// made. Besides the result, a section takes less than 64 MiB of memory while it is rebuilt.
pub fn inverse(data: &[u8], size: usize, pool: &Pool) -> Res<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(size).map_err(|_| Fault::NoMemory)?;
    out.resize(size, 0);
    let mut jobs = Vec::new();
    let opened = open_segments(data, &mut out, &mut jobs);
    if opened.is_none() {
        return Err(Fault::Damaged);
    }
    pool.each(jobs.len(), PRIORITY, |i| {
        let job = jobs[i].lock().unwrap_or_else(|e| e.into_inner()).take();
        let job = job.ok_or(Fault::Damaged)?;
        unsection(job.data, job.body, job.g, job.page1).ok_or(Fault::Damaged)
    })?;
    drop(jobs);
    Ok(out)
}

// ---- where to use it

/// Whether taking a file apart is worth a trial: up to 32 pages spread over it, and what share of their bytes are
/// blobs, overflow or pages that do not parse. Text does not count: long rows of text still gain.
fn worth_a_trial(d: &[u8], g: Geo, page1: bool) -> bool {
    let count = d.len() / g.ps;
    if count == 0 || d.len() >= 1 << 31 {
        return false;
    }
    let want = ((256 << 10) / g.ps).clamp(8, 32);
    let step = (count / want).max(1);
    let (mut seen, mut long) = (0u64, 0u64);
    let mut pg = Page::default();
    for n in (0..count).step_by(step) {
        let p = &d[n * g.ps..(n + 1) * g.ps];
        if p.iter().all(|&b| b == 0) {
            continue;
        }
        seen += g.ps as u64;
        if parse(p, if page1 && n == 0 { 100 } else { 0 }, g, &mut pg).is_none() {
            long += g.ps as u64;
            continue;
        }
        for c in &pg.cells {
            if c.over {
                long += c.loc as u64;
            }
            for &t in &pg.types[c.types.clone()] {
                if t >= 12 && t & 1 == 0 && tsize(t) > 32 {
                    long += tsize(t) as u64;
                }
            }
        }
    }
    long * 2 < seen
}

/// Those of `files` that are databases worth a trial: what `driver::pack_filtered_files` may take apart. `later`: the
/// first of them, at the start of `data`, is a later part of a database of this shape.
pub fn taken(data: &[u8], files: &[(usize, usize)], later: Option<Geo>) -> Vec<Db> {
    files
        .iter()
        .filter_map(|&(from, to)| {
            let d = data.get(from..to)?;
            let (geo, page1) = match later {
                Some(g) if from == 0 => (g, false),
                _ => (geometry(d)?, true),
            };
            worth_a_trial(d, geo, page1).then_some(Db { from, to, geo, page1 })
        })
        .collect()
}

/// Places in `d` that its own bytes pick (one in 256): a hash of the 64 bytes before each.
fn anchors(d: &[u8], mut at: impl FnMut(u64)) {
    let mut h = 0u64;
    for (i, &b) in d.iter().enumerate() {
        // (a gear hash: a byte is gone from it after 64 more)
        h = (h << 1).wrapping_add((u64::from(b) + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        if h >> 56 == 0 && i >= 63 {
            at(h);
        }
    }
}

/// How many of the anchors of the databases at `files` also occur in the bytes that are none of them (a write-ahead
/// log, a journal, a copy with stretches missing), and how many there are. Taking a database apart loses those matches.
pub fn shared(data: &[u8], dbs: &[Db]) -> (usize, usize) {
    let mut own: HashMap<u64, bool> = HashMap::new();
    for db in dbs {
        anchors(&data[db.from..db.to], |h| {
            own.insert(h, false);
        });
    }
    let mut at = 0;
    let spans = dbs.iter().map(|db| (db.from, db.to)).chain([(data.len(), data.len())]);
    for (from, to) in spans {
        anchors(&data[at..from], |h| {
            if let Some(found) = own.get_mut(&h) {
                *found = true;
            }
        });
        at = to;
    }
    (own.values().filter(|&&f| f).count(), own.len())
}

/// Databases of up to this size in all are tried whole.
pub const WHOLE_TRIAL: usize = 4 << 20;
/// What is tried of more.
const SAMPLE: usize = 4 << 20;
/// The length of a run of neighbouring pages in a sample.
const RUN: usize = 256 << 10;

/// The databases at `files` as they are and taken apart, whole or in samples, for the caller to pack and compare. The
/// third value: whether these are samples.
pub fn trial(data: &[u8], dbs: &[Db], trees: &[Vec<u16>], pool: &Pool) -> Res<(Vec<u8>, Vec<u8>, bool)> {
    let total: usize = dbs.iter().map(|db| db.to - db.from).sum();
    if total <= WHOLE_TRIAL {
        let mut plain = Vec::with_capacity(total);
        let mut apart = Vec::new();
        for &db in dbs {
            apart.push(Db { from: plain.len(), to: plain.len() + (db.to - db.from), ..db });
            plain.extend_from_slice(&data[db.from..db.to]);
        }
        let turned = forward(&plain, &apart, trees, pool)?;
        return Ok((plain, turned, false));
    }
    let mut plain = Vec::new();
    let mut turned = Vec::new();
    // up to eight of them, spread over the list, each with as much of the sample
    let taken = dbs.len().min(8);
    for k in 0..taken {
        let n = k * dbs.len() / taken;
        let db = dbs[n];
        let (d, g) = (&data[db.from..db.to], db.geo);
        let pages = d.len() / g.ps;
        let most = (SAMPLE / taken / g.ps).max(1);
        // runs of neighbouring pages, spread over the file, taken apart as one: their trees are those of the file
        let of = &trees[n];
        let runs = if pages <= most { 1 } else { (most * g.ps / RUN).max(1) };
        let each = (most / runs).clamp(1, pages);
        let (mut some, mut its) = (Vec::new(), Vec::new());
        for r in 0..runs {
            let at = if runs == 1 { (pages - each) / 2 } else { (pages - each) * r / (runs - 1) };
            some.extend_from_slice(&d[at * g.ps..(at + each) * g.ps]);
            its.extend_from_slice(&of[at..at + each]);
        }
        plain.extend_from_slice(&some);
        piece(&some, g, false, &its, &mut turned, pool)?;
    }
    Ok((plain, turned, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn random(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    fn put_record(page: &mut [u8], end: usize, rowid: u64, seed: &mut u64) -> usize {
        let mut types = Vec::new();
        let mut values = Vec::new();
        for _ in 0..1 + random(seed) % 5 {
            let t = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 13, 21, 14, 40][(random(seed) % 14) as usize];
            pvar(&mut types, t);
            values.extend((0..tsize(t)).map(|_| (random(seed) % 7) as u8));
        }
        let header = types.len() + 1;
        let mut cell = Vec::new();
        pvar(&mut cell, (header + values.len()) as u64);
        pvar(&mut cell, rowid);
        cell.push(header as u8);
        cell.extend(types);
        cell.extend(values);
        page[end - cell.len()..end].copy_from_slice(&cell);
        end - cell.len()
    }

    /// A database made by hand: page 1 and table leaves, with every `junk`th page random.
    fn database(ps: usize, pages: usize, junk: usize, seed: &mut u64) -> Vec<u8> {
        let mut d = vec![0; ps * pages];
        let mut rowid = 0;
        for n in 0..pages {
            let p = &mut d[n * ps..(n + 1) * ps];
            if junk != 0 && n % junk == junk - 1 {
                p.iter_mut().for_each(|b| *b = random(seed) as u8);
                continue;
            }
            let h = if n == 0 { 100 } else { 0 };
            if n == 0 {
                p[..16].copy_from_slice(b"SQLite format 3\0");
                p[16..18].copy_from_slice(&(if ps == 65536 { 1 } else { ps as u16 }).to_be_bytes());
            }
            p[h] = 13;
            let mut end = ps;
            let mut count = 0;
            while end > h + 8 + 2 * (count + 1) + 120 && count < 200 {
                rowid += 1 + random(seed) % 3;
                end = put_record(p, end, rowid, seed);
                p[h + 8 + 2 * count..h + 10 + 2 * count].copy_from_slice(&(end as u16).to_be_bytes());
                count += 1;
            }
            p[h + 3..h + 5].copy_from_slice(&(count as u16).to_be_bytes());
        }
        d
    }

    #[test]
    fn restores_and_refuses() {
        let pool = Pool::new(3).unwrap();
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        let mut apart = 0;
        for round in 0..300 {
            let ps = 512 << (random(&mut seed) % 8);
            let mut d = database(ps, 1 + (random(&mut seed) % 6) as usize, (round % 4) as usize, &mut seed);
            // damaged, cut off, grown
            match round % 5 {
                1 => (0..random(&mut seed) % 40).for_each(|_| {
                    let k = random(&mut seed) as usize % d.len();
                    d[k] = random(&mut seed) as u8;
                }),
                2 => d.truncate(random(&mut seed) as usize % (d.len() + 1)),
                3 => d.extend((0..random(&mut seed) % 3000).map(|i| i as u8)),
                _ => {}
            }
            // alone, and between other bytes
            let front = (round % 3) as usize * 77;
            let mut all = vec![7; front];
            all.extend_from_slice(&d);
            all.extend_from_slice(b"after");
            let dbs: Vec<Db> = geometry(&d)
                .map(|geo| Db { from: front, to: front + d.len(), geo, page1: true })
                .into_iter()
                .collect();
            let of = all_trees(&all, &dbs, &pool).unwrap();
            let t = forward(&all, &dbs, &of, &pool).unwrap();
            assert_eq!(inverse(&t, all.len(), &pool).unwrap(), all, "{round} {ps}");
            apart += u32::from(geometry(&d).is_some());
            let mut t = t;
            for _ in 0..30 {
                let mut bad = t.clone();
                let k = random(&mut seed) as usize % bad.len();
                match random(&mut seed) % 4 {
                    0 => bad[k] = random(&mut seed) as u8,
                    1 => bad.truncate(k),
                    2 => bad.insert(k, 200),
                    _ => bad[k] = bad[k].wrapping_add(1),
                }
                // no panic; what comes out has the size that was asked for
                if let Ok(x) = inverse(&bad, all.len(), &pool) {
                    assert_eq!(x.len(), all.len());
                }
            }
            t.truncate(3);
            assert!(inverse(&t, all.len(), &pool).is_err());
        }
        assert!(apart > 150, "{apart}");
    }

    #[test]
    fn sizes_of_varints() {
        for shift in 0..64 {
            for v in [1u64 << shift, (1u64 << shift) - 1, u64::MAX >> shift] {
                let mut t = [0; 9];
                let n = wvar(&mut t, v);
                assert_eq!(rvar(&t[..n]), Some((v, n)), "{v}");
                assert_eq!(cvar(&t[..n]), Some((v, n)), "{v}");
            }
        }
    }

    /// Table leaves whose records have `types` one-byte columns and state `header` as the length of their header.
    fn leaves(types: usize, header: u64, pages: usize) -> Vec<u8> {
        let (ps, mut d, mut row) = (4096usize, Vec::new(), 1u64);
        for n in 0..pages {
            let (mut p, h) = (vec![0u8; ps], if n == 0 { 100 } else { 0 });
            if n == 0 {
                p[..16].copy_from_slice(b"SQLite format 3\0");
                p[16..18].copy_from_slice(&(ps as u16).to_be_bytes());
            }
            let (mut end, mut count) = (ps, 0);
            loop {
                let mut record = Vec::new();
                pvar(&mut record, header);
                record.resize(record.len() + types, 1);
                record.extend((0..types).map(|i| ((row as usize + i) & 127) as u8));
                let mut cell = Vec::new();
                pvar(&mut cell, record.len() as u64);
                pvar(&mut cell, row);
                cell.extend(record);
                if end < cell.len() + h + 8 + 2 * (count + 1) {
                    break;
                }
                end -= cell.len();
                p[end..end + cell.len()].copy_from_slice(&cell);
                p[h + 8 + 2 * count..h + 10 + 2 * count].copy_from_slice(&(end as u16).to_be_bytes());
                (count, row) = (count + 1, row + 1);
            }
            p[h] = 13;
            p[h + 3..h + 5].copy_from_slice(&(count as u16).to_be_bytes());
            d.extend(p);
        }
        d
    }

    /// One page whose cell pointers all lead to one record of `columns` columns.
    fn one_cell_many_times(cells: usize, columns: usize) -> Vec<u8> {
        let ps = 65536;
        let mut record = Vec::new();
        pvar(&mut record, columns as u64 + 3);
        record.resize(record.len() + columns, 8);
        let mut cell = Vec::new();
        pvar(&mut cell, record.len() as u64);
        cell.push(1);
        cell.extend(record);
        let mut p = vec![0u8; ps];
        p[..16].copy_from_slice(b"SQLite format 3\0");
        p[17] = 1;
        let at = ps - cell.len();
        p[at..].copy_from_slice(&cell);
        p[100] = 13;
        p[103..105].copy_from_slice(&(cells as u16).to_be_bytes());
        for i in 0..cells {
            p[108 + 2 * i..110 + 2 * i].copy_from_slice(&(at as u16).to_be_bytes());
        }
        p
    }

    fn comes_back(d: &[u8], pool: &Pool) {
        use crate::archive::driver::{pack_filtered, unpack_filtered};
        for level in [crate::Level::Balanced, crate::Level::Strong] {
            let (packed, mode) = pack_filtered(d, "x.db", level, pool).expect("packs");
            assert!(unpack_filtered(&packed, mode, d.len(), pool).unwrap() == d);
        }
    }

    /// Both from the review: a header one byte longer than SQLite writes it made packing fail, and pointers that share
    /// a cell took 4 GB.
    #[test]
    fn each_page_read_once() {
        // interior pages whose 8000 cells all lead to one page that fails only after it has been read
        let (ps, at) = (65536usize, 60000usize);
        let mut body = vec![0u8; 3 * ps];
        let put = |p: &mut [u8], i: usize, v: usize| p[i..i + 2].copy_from_slice(&(v as u16).to_be_bytes());
        for n in [0, 2] {
            let p = &mut body[n * ps..(n + 1) * ps];
            let h = if n == 0 { 100 } else { 0 };
            p[h] = 5;
            put(p, h + 3, 8000);
            put(p, h + 5, at);
            // the right child is the page that does not parse (page 2), and so is every cell's
            p[h + 8..h + 12].copy_from_slice(&2u32.to_be_bytes());
            p[at..at + 5].copy_from_slice(&[0, 0, 0, 2, 1]);
            for i in 0..8000 {
                put(p, h + 12 + 2 * i, at);
            }
        }
        PARSED.set(0);
        assert_eq!(trees(&body, Geo { ps, u: ps }, true).len(), 3);
        assert!(PARSED.get() <= 2 * 3, "{}", PARSED.get());
    }

    #[test]
    fn odd_pages() {
        let pool = Pool::new(2).unwrap();
        let g = Geo { ps: 4096, u: 4096 };
        let mut pg = Page::default();
        let (good, odd) = (leaves(126, 127, 60), leaves(126, 128, 60));
        assert!(parse(&good[4096..8192], 0, g, &mut pg).is_some());
        assert!(parse(&odd[4096..8192], 0, g, &mut pg).is_none());
        comes_back(&good, &pool);
        comes_back(&odd, &pool);
        let big = one_cell_many_times(16000, 32000);
        assert!(parse(&big, 100, Geo { ps: 65536, u: 65536 }, &mut pg).is_none());
        assert!(pg.types.len() <= 2 * 65536);
        comes_back(&big, &pool);
    }
}
