//! NOT PROVED. Lossless packing of the losslessly coded samples of camera raw photos, for the folder tool: Canon CR2,
//! Nikon NEF (the lossless kind) and DNG with lossless JPEG (ITU T.81 process 14). Integers only, no unsafe code.
//!
//! The coded strips of the file are decoded to samples, the samples are coded again by prediction and contexts, and
//! unpacking codes them the old way once more, which gives the same bytes. Only the stretch of the file that holds the
//! strips is taken (`Raw::at`, `Raw::len`); headers and camera previews stay with the caller.
//!
//! Frame: "RAW1", length of the stretch, CRC-32 of the stretch, CRC-32 of the body (u32 little endian each), body.
//! A file with several coded pictures of one size: "RAW2", the same three numbers for the stretches joined, then the
//! number of pictures and for each its length and its body. Pictures are done one after the other, with the samples of
//! one in memory at a time. (An earlier picture of a pixel-shift file as context for the next gave 2.9% on the one such
//! file at hand: not taken.)
//!
//! The caller must build with `panic = "unwind"` (the default): a panic here is a mistake, and is caught.

mod layout;
mod model;
mod strips;

use std::panic::{AssertUnwindSafe, catch_unwind};

use layout::{Kind, Plan};

/// Longest stretch taken, and longest one that `unpack` gives back.
pub const MAX_LEN: usize = 256 << 20;
/// Most samples of a picture, padding of its tiles included. Two bytes each in memory.
pub const MAX_SAMPLES: usize = 128 << 20;
const MAX_PARTS: usize = 4096;
/// The picture is cut into bands of rows that are coded apart, one for each this many samples, at most `BANDS`: the
/// count follows from the size of the picture alone, never from the threads.
const SAMPLES_PER_BAND: usize = 3 << 20;
const BANDS: usize = 8;
const MAGIC: &[u8; 4] = b"RAW1";
/// A frame of several pictures of one file.
const MAGIC_MANY: &[u8; 4] = b"RAW2";
const MAX_PICTURES: usize = 8;
const HEAD: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Not a frame of this crate.
    NotPacked,
    /// The original is longer than the caller's limit.
    TooLarge,
    /// The frame is damaged.
    Damaged,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Error::NotPacked => "not a packed raw photo",
            Error::TooLarge => "raw photo longer than the limit",
            Error::Damaged => "packed raw photo is damaged",
        })
    }
}
impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// Stretches of a file, in its order, and the one frame that stands for all of them. `unpack` gives them back joined.
pub struct Raw {
    pub spans: Vec<(usize, usize)>,
    pub frame: Vec<u8>,
}

/// Roughly the memory that `pack` takes for this file, for batching; `None` if it would not take it.
pub fn need(file: &[u8]) -> Option<usize> {
    catch_unwind(AssertUnwindSafe(|| {
        let plans = layout::plans(file);
        let p = plans.first()?;
        let spans: usize = plans.iter().map(|p| p.span().1).sum();
        // the samples of one picture at a time
        Some(2 * p.w * p.h + 4 * spans + (BANDS << 20))
    }))
    .ok()
    .flatten()
}

/// One thread. See `pack_threads`.
pub fn pack(file: &[u8]) -> Option<Raw> {
    pack_threads(file, 1)
}

/// `Some` only when the frame is 3% at least smaller than the stretches and than a code for single bytes would make
/// them, and unpacking it was run and gave them back. A picture that does not reach that is left out. The bytes do not
/// depend on `threads`.
pub fn pack_threads(file: &[u8], threads: usize) -> Option<Raw> {
    catch_unwind(AssertUnwindSafe(|| {
        let mut spans = Vec::new();
        let mut bodies = Vec::new();
        let mut joined = Vec::new();
        for p in layout::plans(file) {
            let (at, len) = p.span();
            if len > MAX_LEN - joined.len() {
                continue;
            }
            let Some(body) = encode(file, &p, threads) else { continue };
            // strips that the ordinary path would shrink by itself (flat or repeating pictures) are left to it: the
            // frame has to beat what coding the bytes one by one would give
            let plain = bytewise(&file[at..at + len]).min(len);
            if HEAD + body.len() >= plain - plain / 32 {
                continue;
            }
            joined.extend_from_slice(&file[at..at + len]);
            spans.push((at, len));
            bodies.push((len, body));
        }
        let count = spans.len();
        let body = if count == 1 {
            bodies.pop()?.1
        } else {
            if count == 0 {
                return None;
            }
            let mut body = Vec::new();
            put(&mut body, count);
            for (len, b) in bodies {
                put(&mut body, len);
                put_bytes(&mut body, &b);
            }
            body
        };
        let mut frame = Vec::with_capacity(HEAD + body.len());
        frame.extend_from_slice(if count == 1 { MAGIC } else { MAGIC_MANY });
        frame.extend_from_slice(&(joined.len() as u32).to_le_bytes());
        frame.extend_from_slice(&crc32fast::hash(&joined).to_le_bytes());
        frame.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
        frame.extend_from_slice(&body);
        drop(body);
        let back = unpack_threads(&frame, joined.len(), threads).ok()?;
        (back == joined).then_some(Raw { spans, frame })
    }))
    .ok()
    .flatten()
}

/// One thread. See `unpack_threads`.
pub fn unpack(frame: &[u8], limit: usize) -> Result<Vec<u8>> {
    unpack_threads(frame, limit, 1)
}

/// The stretches, joined, or an error. Never more than `limit` bytes of output.
pub fn unpack_threads(frame: &[u8], limit: usize, threads: usize) -> Result<Vec<u8>> {
    if frame.len() < HEAD || (&frame[..4] != MAGIC && &frame[..4] != MAGIC_MANY) {
        return Err(Error::NotPacked);
    }
    let word = |i: usize| u32::from_le_bytes([frame[i], frame[i + 1], frame[i + 2], frame[i + 3]]);
    let len = word(4) as usize;
    if len > limit || len > MAX_LEN {
        return Err(Error::TooLarge);
    }
    let body = &frame[HEAD..];
    if body.len() >= len || crc32fast::hash(body) != word(12) {
        return Err(Error::Damaged);
    }
    let many = &frame[..4] == MAGIC_MANY;
    let out = catch_unwind(AssertUnwindSafe(|| {
        let mut out = Vec::new();
        out.try_reserve_exact(len).ok()?;
        if !many {
            decode(body, len, threads, &mut out)?;
            return Some(out);
        }
        let mut t = Take(body);
        let count = t.u32()?;
        if !(2..=MAX_PICTURES).contains(&count) {
            return None;
        }
        for _ in 0..count {
            let part = t.u32()?;
            let b = t.bytes()?;
            if part > len - out.len() {
                return None;
            }
            decode(b, part, threads, &mut out)?;
        }
        t.0.is_empty().then_some(out)
    }))
    .ok()
    .flatten()
    .ok_or(Error::Damaged)?;
    if out.len() != len || crc32fast::hash(&out) != word(8) {
        return Err(Error::Damaged);
    }
    Ok(out)
}

/// Length that an ideal code for single bytes would give.
fn bytewise(d: &[u8]) -> usize {
    let mut n = [0u64; 256];
    for &b in d {
        n[usize::from(b)] += 1;
    }
    let all = d.len() as f64;
    let bits: f64 = n.iter().filter(|&&c| c > 0).map(|&c| c as f64 * (all / c as f64).log2()).sum();
    (bits / 8.0) as usize
}

// ---- the body

fn put(out: &mut Vec<u8>, v: usize) {
    out.extend_from_slice(&(v as u32).to_le_bytes());
}
fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put(out, b.len());
    out.extend_from_slice(b);
}
struct Take<'a>(&'a [u8]);
impl<'a> Take<'a> {
    fn exact(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a)
    }
    fn u32(&mut self) -> Option<usize> {
        let b = self.exact(4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()?;
        self.exact(n)
    }
}

/// Rows of the bands: an even number each, so that the colour pattern lies the same way in all.
fn bands(w: usize, h: usize) -> Vec<usize> {
    let n = (w * h / SAMPLES_PER_BAND).clamp(1, BANDS).min((h / 2).max(1));
    let each = (h / 2 / n) * 2;
    let mut rows = vec![each; n];
    rows[n - 1] = h - each * (n - 1);
    rows
}

/// Runs the jobs on up to `threads` threads; the results in the order of the jobs.
fn on_threads<J: Send, T: Send>(jobs: Vec<J>, threads: usize, work: impl Fn(J) -> T + Sync) -> Option<Vec<T>> {
    let n = jobs.len();
    if threads <= 1 || n <= 1 {
        return Some(jobs.into_iter().map(work).collect());
    }
    let todo = std::sync::Mutex::new(jobs.into_iter().enumerate());
    let done = std::sync::Mutex::new((0..n).map(|_| None).collect::<Vec<Option<T>>>());
    std::thread::scope(|s| {
        for _ in 0..threads.min(n) {
            s.spawn(|| {
                loop {
                    let Some((i, job)) = todo.lock().ok().and_then(|mut t| t.next()) else { break };
                    let r = work(job);
                    if let Ok(mut d) = done.lock() {
                        d[i] = Some(r);
                    }
                }
            });
        }
    });
    done.into_inner().ok()?.into_iter().collect()
}

fn encode(file: &[u8], p: &Plan, threads: usize) -> Option<Vec<u8>> {
    let img = strips::samples(file, p)?;
    let mut out = Vec::new();
    // the first byte: the camera's kind, and 2 more if the low bits are coded apart (an older unpacker refuses that)
    let low = model::low_apart(&img, p.w, p.h);
    out.push(match p.kind {
        Kind::Nikon { .. } => 0,
        Kind::Jpeg { .. } => 1,
    } + 2 * u8::from(low));
    put(&mut out, p.w);
    put(&mut out, p.h);
    match p.kind {
        Kind::Nikon { tree, vpred } => {
            out.push(tree as u8);
            for v in vpred {
                put(&mut out, v as usize);
            }
        }
        Kind::Jpeg { slices, tile_w, tile_h } => {
            for v in [slices[0], slices[1], slices[2], tile_w, tile_h] {
                put(&mut out, v);
            }
        }
    }
    put(&mut out, p.parts.len());
    let mut end = p.parts.first()?.at;
    for (i, part) in p.parts.iter().enumerate() {
        put_bytes(&mut out, &file[end..part.at]);
        end = part.at + part.len;
        let old = &file[part.at..end];
        let start = p.heads.get(i).map_or(0, |j| j.start);
        let again = strips::strip(p, i, &img, &old[..start], old.len() + 64)?;
        // What follows the codes (an end marker, the filling of the last byte) is kept as it was; everything before
        // that has to come out the same.
        let same = old.iter().zip(&again).take_while(|(a, b)| a == b).count();
        if same + 64 < again.len() || same < start {
            return None;
        }
        put(&mut out, part.len);
        put_bytes(&mut out, &old[..start]);
        put_bytes(&mut out, &old[same..]);
    }
    let mut from = 0;
    let mut jobs = Vec::new();
    for rows in bands(p.w, p.h) {
        let to = from + rows * p.w;
        jobs.push((&img[from..to], rows));
        from = to;
    }
    let coded = on_threads(jobs, threads, |(band, rows)| model::encode(band, p.w, rows, low))?;
    for c in coded {
        put_bytes(&mut out, &c);
    }
    Some(out)
}

/// Adds the stretch of one picture to `out`.
fn decode(body: &[u8], len: usize, threads: usize, out: &mut Vec<u8>) -> Option<()> {
    let mut t = Take(body);
    let first = t.exact(1)?[0];
    let (kind, low) = (first & !2, first & 2 != 0);
    let (w, h) = (t.u32()?, t.u32()?);
    // every sample takes a bit of the camera's code at least; twice that and more, for tiles that hang over the edges
    if w == 0 || h == 0 || w > 0xffff || h > 0xffff || w * h > MAX_SAMPLES || w * h > 16 * len + (1 << 16) {
        return None;
    }
    let kind = match kind {
        0 => {
            let tree = usize::from(t.exact(1)?[0]);
            let mut vpred = [0i32; 4];
            for v in &mut vpred {
                *v = i32::from(u16::try_from(t.u32()?).ok()?);
            }
            Kind::Nikon { tree, vpred }
        }
        1 => {
            let slices = [t.u32()?, t.u32()?, t.u32()?];
            let (tile_w, tile_h) = (t.u32()?, t.u32()?);
            Kind::Jpeg { slices, tile_w, tile_h }
        }
        _ => return None,
    };
    let count = t.u32()?;
    if count == 0 || count > MAX_PARTS {
        return None;
    }
    let mut p = Plan { kind, w, h, parts: Vec::new(), heads: Vec::new() };
    // gap, head and tail of every part
    let mut kept = Vec::with_capacity(count);
    let mut total = 0usize;
    for i in 0..count {
        let gap = t.bytes()?;
        let part_len = t.u32()?;
        let head = t.bytes()?;
        let tail = t.bytes()?;
        total = total.checked_add(gap.len())?.checked_add(part_len)?;
        if total > len || tail.len() > part_len || head.len() > part_len - tail.len() {
            return None;
        }
        if matches!(p.kind, Kind::Jpeg { .. }) {
            let j = layout::jpeg(head)?;
            if j.start != head.len() {
                return None;
            }
            p.heads.push(j);
        } else if !head.is_empty() {
            return None;
        }
        p.parts.push(layout::Part { at: 0, len: part_len, index: i });
        kept.push((gap, head, tail));
    }
    // the same rules as for a file: they bound the work
    if total != len || !p.sound() {
        return None;
    }
    let rows = bands(w, h);
    let mut codes = Vec::with_capacity(rows.len());
    for _ in &rows {
        codes.push(t.bytes()?);
    }
    if !t.0.is_empty() {
        return None;
    }
    let mut img = Vec::new();
    img.try_reserve_exact(w * h).ok()?;
    img.resize(w * h, 0u16);
    let mut rest = &mut img[..];
    let mut jobs = Vec::new();
    for (&rows, code) in rows.iter().zip(codes) {
        let (band, after) = std::mem::take(&mut rest).split_at_mut(rows * w);
        rest = after;
        jobs.push((band, rows, code));
    }
    on_threads(jobs, threads, |(band, rows, code)| model::decode(band, w, rows, code, low))?;
    let start = out.len();
    for (i, (gap, head, tail)) in kept.into_iter().enumerate() {
        out.extend_from_slice(gap);
        let same = p.parts[i].len - tail.len();
        let again = strips::strip(&p, i, &img, head, p.parts[i].len + 64)?;
        out.extend_from_slice(again.get(..same)?);
        out.extend_from_slice(tail);
    }
    (out.len() - start == len).then_some(())
}
