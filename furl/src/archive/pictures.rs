//! PNG pictures. Where the deflate replay has opened all of a PNG's picture stream, the group may hold, in place of the
//! filtered scanlines, the filter of every line and then either the unfiltered lines, or a lossless WebP stream of them
//! (RFC 9649, without its container). The scanlines are made of that again, exactly, and the stream of them.
//!
//! What restoring runs is safe code only (`image-webp`, which forbids unsafe). The packer's coder is `libwebp-rs`; what
//! it makes is restored and compared before it is taken, and it is told to use no thread.
use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};

use super::driver;
use crate::Level;
use crate::base::pool::{Pool, Priority, attempt};
use crate::base::{Buffer, Res};

/// The limits of both sides: bytes of scanlines (with their filter bytes), pixels, one side.
pub const MOST_PICTURE: u64 = 128 << 20;
const MOST_PIXELS: u64 = 1 << 26;
const MOST_SIDE: u32 = 1 << 20;
/// A side of a WebP picture is at most so long.
const MOST_WEBP_SIDE: u32 = 16383;
/// Form, depth, colour type, interlacing, width, height.
const HEAD: usize = 12;
const LINES: u8 = 0;
const WEBP: u8 = 1;
const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// What a group holds in place of the scanlines of one PNG.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Picture {
    /// Where that lies in the group, and how much it is.
    pub from: u64,
    pub size: u64,
    /// Bytes of the scanlines.
    pub raw: u64,
    /// What kind of form: `PNG`, `super::lines::KIND` or `super::sheet::KIND`. A version that does not know a kind refuses the table.
    pub kind: u64,
}
/// The scanlines of a PNG picture.
pub const PNG: u64 = 0;
/// The last kind that this version knows. 1 and 2 are the forms of `super::lines` and `super::sheet`.
pub const MOST_KIND: u64 = super::sheet::KIND;

#[derive(Clone, Copy)]
pub struct Shape {
    width: u32,
    height: u32,
    depth: u8,
    colour: u8,
    interlace: u8,
}

impl Shape {
    pub fn new(width: u32, height: u32, depth: u8, colour: u8, interlace: u8) -> Option<Self> {
        let depths: &[u8] = match colour {
            0 => &[1, 2, 4, 8, 16],
            3 => &[1, 2, 4, 8],
            2 | 4 | 6 => &[8, 16],
            _ => return None,
        };
        let sides = (1..=MOST_SIDE).contains(&width) && (1..=MOST_SIDE).contains(&height);
        if !depths.contains(&depth) || interlace > 1 || !sides || u64::from(width) * u64::from(height) > MOST_PIXELS {
            return None;
        }
        let shape = Self { width, height, depth, colour, interlace };
        (shape.raw() <= MOST_PICTURE).then_some(shape)
    }

    fn channels(self) -> usize {
        match self.colour {
            2 => 3,
            4 => 2,
            6 => 4,
            _ => 1,
        }
    }

    /// The distance of the byte to the left that the filters look at.
    fn step(self) -> usize {
        (self.channels() * usize::from(self.depth) / 8).max(1)
    }

    /// (bytes of a line without its filter, lines) of every pass.
    fn passes(self) -> impl Iterator<Item = (usize, usize)> {
        const ADAM7: [(u32, u32, u32, u32); 7] =
            [(0, 0, 8, 8), (4, 0, 8, 8), (0, 4, 4, 8), (2, 0, 4, 4), (0, 2, 2, 4), (1, 0, 2, 2), (0, 1, 1, 2)];
        let all: &[(u32, u32, u32, u32)] = if self.interlace == 0 { &[(0, 0, 1, 1)] } else { &ADAM7 };
        let bits = (self.channels() * usize::from(self.depth)) as u64;
        all.iter().filter_map(move |&(x, y, dx, dy)| {
            let wide = u64::from((self.width + dx - 1 - x) / dx);
            let high = ((self.height + dy - 1 - y) / dy) as usize;
            (wide != 0 && high != 0).then(|| ((wide * bits).div_ceil(8) as usize, high))
        })
    }

    /// Whether another form is worth trying at all.
    pub fn tried(&self) -> bool {
        self.depth != 16 && self.raw() >= 4096
    }
    pub fn raw(self) -> u64 {
        self.passes().map(|(n, rows)| (n as u64 + 1) * rows as u64).sum()
    }

    fn lines(self) -> usize {
        self.passes().map(|(_, rows)| rows).sum()
    }

    fn fits_webp(self) -> bool {
        self.depth == 8 && self.interlace == 0 && self.width <= MOST_WEBP_SIDE && self.height <= MOST_WEBP_SIDE
    }
}

/// The shape of the picture whose stream of DEFLATE begins at `at`, behind the two bytes of the zlib header in the first
/// IDAT chunk of a PNG that lies (perhaps deep inside) in `file`.
pub fn shape_at(file: &[u8], at: usize) -> Option<Shape> {
    let data = at.checked_sub(2)?;
    if data.checked_sub(4).is_none_or(|n| file.get(n..data) != Some(&b"IDAT"[..])) {
        return None;
    }
    let low = data.saturating_sub(1 << 20);
    let mut start = data.checked_sub(SIGNATURE.len() + 4)?;
    while file[start] != SIGNATURE[0] || file[start..start + 8] != SIGNATURE[..] {
        start = start.checked_sub(1).filter(|&s| s >= low)?;
    }
    let mut chunk = start + 8;
    let mut shape = None;
    loop {
        let head = file.get(chunk..chunk.checked_add(8)?)?;
        let size = u32::from_be_bytes(head[..4].try_into().unwrap()) as usize;
        if &head[4..] == b"IDAT" {
            return if chunk + 8 == data { shape } else { None };
        }
        if &head[4..] == b"IHDR" && size == 13 && chunk == start + 8 {
            let x = file.get(chunk + 8..chunk + 21)?;
            let number = |i: usize| u32::from_be_bytes(x[i..i + 4].try_into().unwrap());
            if x[10] != 0 || x[11] != 0 {
                return None;
            }
            shape = Shape::new(number(0), number(4), x[8], x[9], x[12]);
        }
        chunk = chunk.checked_add(12)?.checked_add(size).filter(|&c| c < data)?;
    }
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    let (pa, pb, pc) = ((p - i16::from(a)).abs(), (p - i16::from(b)).abs(), (p - i16::from(c)).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// What a filter expects at `i` of `line`, which is unfiltered up to there; `above` is empty in the first line of a pass.
#[inline]
fn expected(filter: u8, line: &[u8], above: &[u8], i: usize, step: usize) -> u8 {
    let a = if i >= step { line[i - step] } else { 0 };
    let b = above.get(i).copied().unwrap_or(0);
    match filter {
        0 => 0,
        1 => a,
        2 => b,
        3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
        _ => paeth(a, b, if i >= step { above.get(i - step).copied().unwrap_or(0) } else { 0 }),
    }
}

/// Splits scanlines into the filters and the unfiltered lines, which go one behind the other into `lines`.
fn unfilter(shape: Shape, raw: &[u8], filters: &mut [u8], lines: &mut [u8]) -> Option<()> {
    let step = shape.step();
    let (mut from, mut to, mut line) = (0, 0, 0);
    for (n, rows) in shape.passes() {
        for y in 0..rows {
            let filter = raw[from];
            if filter > 4 {
                return None;
            }
            filters[line] = filter;
            let (done, rest) = lines.split_at_mut(to);
            let above = if y == 0 { &[][..] } else { &done[to - n..] };
            let here = &mut rest[..n];
            let coded = &raw[from + 1..from + 1 + n];
            for i in 0..n {
                here[i] = coded[i].wrapping_add(expected(filter, here, above, i, step));
            }
            (from, to, line) = (from + 1 + n, to + n, line + 1);
        }
    }
    Some(())
}

/// The reverse, into `raw`.
fn filter(shape: Shape, filters: &[u8], lines: &[u8], raw: &mut [u8]) {
    let step = shape.step();
    let (mut from, mut to, mut line) = (0, 0, 0);
    for (n, rows) in shape.passes() {
        for y in 0..rows {
            let f = filters[line];
            let above = if y == 0 { &[][..] } else { &lines[from - n..from] };
            let here = &lines[from..from + n];
            raw[to] = f;
            let out = &mut raw[to + 1..to + 1 + n];
            match f {
                0 => out.copy_from_slice(here),
                _ => {
                    for i in 0..n {
                        out[i] = here[i].wrapping_sub(expected(f, here, above, i, step));
                    }
                }
            }
            (from, to, line) = (from + n, to + 1 + n, line + 1);
        }
    }
}

/// A lossless WebP stream without its container, to samples of the shape.
fn from_webp(shape: Shape, stream: &[u8], lines: &mut [u8]) -> Option<()> {
    // the container that the decoder wants: RIFF, size, WEBP, VP8L, size, the stream, and a byte if that is odd
    let n = u32::try_from(stream.len()).ok().filter(|&n| n < 1 << 30)?;
    let pad = n & 1;
    let mut file = Buffer::<u8>::with_size(20 + stream.len() + pad as usize);
    file[..4].copy_from_slice(b"RIFF");
    file[4..8].copy_from_slice(&(12 + n + pad).to_le_bytes());
    file[8..16].copy_from_slice(b"WEBPVP8L");
    file[16..20].copy_from_slice(&n.to_le_bytes());
    file[20..20 + stream.len()].copy_from_slice(stream);
    if pad != 0 {
        file[20 + stream.len()] = 0;
    }
    let mut decoder = image_webp::WebPDecoder::new(Cursor::new(&file[..])).ok()?;
    // before anything is taken for the picture
    if decoder.dimensions() != (shape.width, shape.height) {
        return None;
    }
    let pixels = shape.width as usize * shape.height as usize;
    let size = decoder.output_buffer_size()?;
    let of = size / pixels;
    if size != of * pixels || !(of == 3 || of == 4) {
        return None;
    }
    let mut out = Buffer::<u8>::with_size(size);
    decoder.read_image(&mut out).ok()?;
    let channels = shape.channels();
    // grey lies in all three colours
    let take: [usize; 4] = match channels {
        1 => [1, 0, 0, 0],
        2 => [1, 3, 0, 0],
        _ => [0, 1, 2, 3],
    };
    for (to, pixel) in lines.chunks_exact_mut(channels).zip(out.chunks_exact(of)) {
        for (t, &k) in to.iter_mut().zip(&take) {
            *t = pixel.get(k).copied().unwrap_or(255);
        }
    }
    Some(())
}

/// The content again, from the form that the table names. None for what cannot be it.
pub fn restore(p: &Picture, stored: &[u8]) -> Option<Buffer<u8>> {
    match p.kind {
        PNG => restore_png(stored, p.raw),
        super::lines::KIND => super::lines::unturn(stored, p.raw),
        super::sheet::KIND => super::sheet::unturn(stored, p.raw),
        _ => None,
    }
}

/// The scanlines of what a group holds. `None` if that is damaged.
pub fn restore_png(held: &[u8], raw: u64) -> Option<Buffer<u8>> {
    let head = held.get(..HEAD)?;
    let number = |i: usize| u32::from_le_bytes(head[i..i + 4].try_into().unwrap());
    let shape = Shape::new(number(4), number(8), head[1], head[2], head[3])?;
    if shape.raw() != raw {
        return None;
    }
    let (filters, body) = held[HEAD..].split_at_checked(shape.lines())?;
    if filters.iter().any(|&f| f > 4) {
        return None;
    }
    let size = raw as usize - filters.len();
    let mut out;
    match head[0] {
        LINES if body.len() == size => {
            out = Buffer::<u8>::with_size(raw as usize);
            filter(shape, filters, body, &mut out);
        }
        WEBP if shape.fits_webp() => {
            let mut lines = Buffer::<u8>::with_size(size);
            // the decoder is safe code; should it ever give up loudly, that is damage too
            catch_unwind(AssertUnwindSafe(|| from_webp(shape, body, &mut lines))).ok()??;
            out = Buffer::<u8>::with_size(raw as usize);
            filter(shape, filters, &lines, &mut out);
        }
        _ => return None,
    }
    Some(out)
}

/// The stream of `lines` without its container. `None` if the coder does not make one.
fn to_webp(shape: Shape, lines: &[u8], method: i32, quality: f32) -> Option<Vec<u8>> {
    use webp::enc::config::WebPConfig;
    let channels = shape.channels();
    let pixels = shape.width as usize * shape.height as usize;
    let mut argb = Vec::new();
    argb.try_reserve_exact(pixels).ok()?;
    argb.extend(lines.chunks_exact(channels).map(|p| {
        let (r, g, b, a) = match channels {
            1 => (p[0], p[0], p[0], 255),
            2 => (p[0], p[0], p[0], p[1]),
            3 => (p[0], p[1], p[2], 255),
            _ => (p[0], p[1], p[2], p[3]),
        };
        u32::from_be_bytes([a, r, g, b])
    }));
    let config =
        WebPConfig { lossless: 1, exact: 1, method, quality, thread_level: 0, ..WebPConfig::default() };
    let mut picture = webp::enc::picture::webp_picture_init();
    picture.use_argb = 1;
    picture.width = shape.width as i32;
    picture.height = shape.height as i32;
    picture.argb_stride = shape.width as i32;
    picture.argb = argb.into();
    let writer = picture.set_memory_writer();
    if !webp::enc::webp::webp_encode(&config, &mut picture) {
        return None;
    }
    let file = writer.borrow();
    let file = file.bytes();
    let size = u32::from_le_bytes(file.get(16..20)?.try_into().unwrap()) as usize;
    if file.get(8..16) != Some(&b"WEBPVP8L"[..]) {
        return None;
    }
    Some(file.get(20..20 + size)?.to_vec())
}

/// The effort by level: method and quality of the picture coder, and the level of the packer that says what the
/// scanlines would come to without all this.
pub type Effort = (i32, f32, Level);

/// What our packer makes of `data`. It gets threads of its own to hand work to: this one is in the middle of a loop
/// of the caller's pool, which a second packing must not wait in.
fn packed_size(data: &[u8], level: Level, threads: usize) -> Res<usize> {
    let pool = Pool::new(threads as u32)?;
    attempt(|| driver::pack(data, "", level, &pool).map(|p| p.size()))
}

/// Bytes of a piece by which resemblance is seen, and about one in how many places is looked at.
const SEEN: usize = 32;
const EACH: u32 = 6;
/// A picture of which this many hundredths of the looked-at pieces, or more, are in another picture of its group is
/// one of the group's company.
const COMPANY: usize = 15;
/// Where the company packed as one is under this many hundredths of the sum of its pictures packed one by one, both by
/// the quickest level, the picture coder has nothing to add and is not asked.
const CLOSE: usize = 65;

/// About this many bytes of a company's scanlines are looked at to judge it, in this many runs of pictures that follow
/// each other, spread evenly over the company.
const JUDGED_COMPANY: usize = 48 << 20;
const RUNS: usize = 8;

/// Which pictures of a company are looked at. It depends on their sizes only.
pub fn judged(company: &[&[u8]]) -> Vec<bool> {
    let total: usize = company.iter().map(|c| c.len()).sum();
    if total <= JUDGED_COMPANY {
        return crate::base::heap::gather(company.iter().map(|_| true));
    }
    // a run begins with the first picture at or after every step, and goes on until it has its share
    let step = total / RUNS;
    let (mut at, mut next, mut left) = (0, 0, 0usize);
    crate::base::heap::gather(company.iter().map(|c| {
        if left == 0 && at >= next {
            (left, next) = (JUDGED_COMPANY / RUNS, (at / step + 1) * step);
        }
        let take = left != 0;
        left = left.saturating_sub(c.len());
        at += c.len();
        take
    }))
}

/// The pieces of scanlines that stand for them: chosen by their content, so that they are found again wherever they
/// lie, each counted once. Flat stretches and short patterns say nothing and are left out.
fn pieces(lines: &[u8]) -> Vec<u64> {
    let mut out = Vec::new();
    // every byte pushes the hash up by two bits, so it stands for the last 32 of them
    let mut hash = 0u64;
    for (i, &b) in lines.iter().enumerate() {
        hash = (hash << 2).wrapping_add((u64::from(b) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        if i + 1 >= SEEN && hash.wrapping_mul(0xD6E8_FEB8_6659_FD93) >> (64 - EACH) == 0 {
            let w = &lines[i + 1 - SEEN..=i];
            if !(1..=4).any(|k| w[k..] == w[..SEEN - k]) {
                out.push(hash);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Which of the pictures of one group resemble others of it: the group's company. `None` stands for a stream that is no
/// picture to be tried. The answer depends on the pictures only.
pub fn in_company(pictures: &[Option<&[u8]>], pool: &Pool) -> Res<Vec<bool>> {
    let mut seen: Vec<Vec<u64>> = pictures.iter().map(|_| Vec::new()).collect();
    if pictures.iter().flatten().nth(1).is_some() {
        let mut each: Vec<(usize, &mut Vec<u64>)> = seen.iter_mut().enumerate().collect();
        pool.each_of(&mut each, Priority::Urgent, |_, (i, out)| {
            if let Some(lines) = pictures[*i] {
                **out = pieces(lines);
            }
            Ok(())
        })?;
    }
    let mut all: Vec<u64> = seen.iter().flatten().copied().collect();
    all.sort_unstable();
    // those that more than one picture has
    let shared: Vec<u64> = all.chunk_by(|a, b| a == b).filter(|c| c.len() > 1).map(|c| c[0]).collect();
    Ok(seen
        .iter()
        .map(|own| {
            let n = own.iter().filter(|x| shared.binary_search(x).is_ok()).count();
            n != 0 && n * 100 >= own.len() * COMPANY
        })
        .collect())
}

/// What the company costs as it is: `level` packs all of it as one, with `threads`.
pub fn together(company: &[&[u8]], level: Level, threads: usize) -> Res<usize> {
    let mut all = Vec::new();
    all.try_reserve_exact(company.iter().map(|c| c.len()).sum()).map_err(|_| crate::base::Fault::NoMemory)?;
    company.iter().for_each(|c| all.extend_from_slice(c));
    packed_size(&all, level, threads)
}

/// The first megabytes of the company, which is all that is looked at of it, and what they come to by the quickest
/// level.
pub fn near<'a>(company: &[&'a [u8]], pool: &Pool) -> Res<(Vec<&'a [u8]>, usize)> {
    let mut room = 8 << 20;
    let mut near: Vec<&[u8]> = Vec::new();
    for c in company {
        let n = c.len().min(room);
        near.push(&c[..n]);
        room -= n;
    }
    let size = together(&near, Level::Fast, pool.size())?;
    Ok((near, size))
}

/// What `one` adds to what `near` has given, and what it comes to by itself, both by the quickest level.
pub fn added(near: &[&[u8]], before: usize, one: &[u8], pool: &Pool) -> Res<(usize, usize)> {
    let mut all = near.to_vec();
    all.push(one);
    let added = together(&all, Level::Fast, pool.size())?.saturating_sub(before);
    Ok((added, packed_size(one, Level::Fast, 1)?))
}

/// Whether the company is so much alike that another form of its pictures cannot win.
pub fn close(company: &[&[u8]], pool: &Pool) -> Res<bool> {
    let mut alone: Vec<(usize, usize)> = company.iter().enumerate().map(|(i, _)| (i, 0)).collect();
    pool.each_of(&mut alone, Priority::Urgent, |_, (i, size)| {
        *size = packed_size(company[*i], Level::Fast, 1)?;
        Ok(())
    })?;
    let alone: usize = alone.iter().map(|x| x.1).sum();
    Ok(together(company, Level::Fast, pool.size())? * 100 < alone * CLOSE)
}

/// What a picture has to give instead of its scanlines, with what that comes to when packed by itself, and what the
/// scanlines come to.
pub struct Offer {
    pub form: Option<(Buffer<u8>, usize)>,
    pub scanlines: usize,
}

/// What the group had better hold in place of `raw`, if the picture stood alone. Every form has been restored and
/// compared.
pub fn store(shape: Shape, raw: &[u8], effort: Effort, pool: &Pool) -> Res<Offer> {
    let none = |scanlines| Ok(Offer { form: None, scanlines });
    // A small one has nothing to give that would pay for what goes with it. 16 bit would go by plain lines only,
    // which gave half a percent for as much time again as the rest: it stays today's way.
    if !shape.tried() || shape.raw() != raw.len() as u64 {
        return none(0);
    }
    let count = shape.lines();
    let mut lines_form = Buffer::<u8>::with_size(HEAD + raw.len());
    let head = &mut lines_form[..HEAD];
    head[..4].copy_from_slice(&[LINES, shape.depth, shape.colour, shape.interlace]);
    head[4..8].copy_from_slice(&shape.width.to_le_bytes());
    head[8..12].copy_from_slice(&shape.height.to_le_bytes());
    {
        let (filters, lines) = lines_form[HEAD..].split_at_mut(count);
        if unfilter(shape, raw, filters, lines).is_none() {
            return none(0);
        }
    }
    // our quickest level ranks the plain lines
    let quick = packed_size(&lines_form, Level::Fast, 1)?;
    // where the picture coder cannot hold it, only lines that are well smaller so than the scanlines are tried
    if !shape.fits_webp() && quick >= packed_size(raw, Level::Fast, 1)? / 10 * 9 {
        return none(0);
    }
    // Beside the picture coder, our own packer says what the scanlines come to as they are: a quick estimate says far
    // too little about them. Both at once where there is a second thread.
    let mut made: [Option<Vec<u8>>; 2] = [None, None];
    let mut filtered = 0;
    // beside the picture coder's thread
    // A small one has no work for many: threads of its own for each of them would only be started and stopped. What
    // comes out is the same with any number.
    let own = pool.size().min(1 + (raw.len() >> 21));
    let apart = own.min(pool.size().saturating_sub(1).max(1));
    {
        let mut tasks: [(&mut Option<Vec<u8>>, Option<&mut usize>); 2] = {
            let [a, b] = &mut made;
            [(a, None), (b, Some(&mut filtered))]
        };
        pool.each_of(&mut tasks, Priority::Urgent, |_, (stream, size)| {
            match size {
                Some(size) => **size = packed_size(raw, effort.2, apart)?,
                None if shape.fits_webp() => {
                    let lines = &lines_form[HEAD + count..];
                    **stream = catch_unwind(AssertUnwindSafe(|| to_webp(shape, lines, effort.0, effort.1))).ok().flatten();
                }
                None => {}
            }
            Ok(())
        })?;
    }
    let webp_form = made[0].take().map(|stream| {
        let mut out = Buffer::<u8>::with_size(HEAD + count + stream.len());
        out[..HEAD + count].copy_from_slice(&lines_form[..HEAD + count]);
        out[0] = WEBP;
        out[HEAD + count..].copy_from_slice(&stream);
        out
    });
    // plain lines are asked about properly only where the quickest level comes near the picture coder
    let coded = webp_form.as_ref().map_or(usize::MAX, |w| w.len());
    let plain = match quick < coded.saturating_add(coded / 4) {
        true => packed_size(&lines_form, effort.2, own)?,
        false => usize::MAX,
    };
    let (best, size) = match webp_form {
        Some(w) if w.len() <= plain => (w, coded),
        _ if plain != usize::MAX => (lines_form, plain),
        _ => return none(filtered),
    };
    // a margin for what goes beside the form, and for a level that was asked for and packs better than the one asked
    if size >= filtered - filtered / 25 {
        return none(filtered);
    }
    let back = restore_png(&best, raw.len() as u64);
    Ok(Offer { form: back.filter(|b| b[..] == *raw).map(|_| (best, size)), scanlines: filtered })
}
