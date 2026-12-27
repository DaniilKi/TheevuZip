//! Two steps on whole files, before grouping.
//! ARM64 programs: branch and page targets are made absolute.
//! Long base64 runs: taken out of their file and packed as files of their own kind.
//! Both are written from the public instruction encoding and file formats; no code of other packers.

// ---- numbers

pub fn put(out: &mut Vec<u8>, mut n: u64) {
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
}
pub fn get(data: &mut &[u8]) -> Option<u64> {
    let mut n = 0u64;
    for shift in (0..64).step_by(7) {
        let (&b, rest) = data.split_first()?;
        *data = rest;
        n |= u64::from(b & 127) << shift;
        if b < 128 {
            return Some(n);
        }
    }
    None
}

// ---- ARM64

/// Programs with less code than this are left alone: the gain does not pay for what it disturbs.
/// Chosen on a first set of test files.
pub const LEAST_CODE: usize = 32 << 10;
const MOST_RANGES: usize = 1 << 16;

fn number(d: &[u8], at: usize, n: usize) -> Option<u64> {
    let b = d.get(at..at.checked_add(n)?)?;
    Some(b.iter().rev().fold(0, |x, &c| x << 8 | u64::from(c)))
}

/// The executable sections of an AArch64 ELF or PE file, as (first byte, end) in the file: rules 1 to 3.
pub fn code_of(d: &[u8]) -> Vec<(usize, usize)> {
    let mut found: Vec<(u64, u64)> = Vec::new();
    let mut read = || -> Option<()> {
        if d.len() > 64 && d[..6] == *b"\x7fELF\x02\x01" && number(d, 18, 2)? == 183 {
            let (off, size, count) = (number(d, 40, 8)?, number(d, 58, 2)?, number(d, 60, 2)?);
            if off == 0 || off > d.len() as u64 || size < 64 {
                return None;
            }
            for k in 0..count {
                let s = (off + k * size) as usize;
                if number(d, s + 4, 4)? == 1 && number(d, s + 8, 8)? & 4 != 0 {
                    let at = number(d, s + 24, 8)?;
                    found.push((at, at.saturating_add(number(d, s + 32, 8)?)));
                }
            }
        } else if d.len() > 64 && d[..2] == *b"MZ" {
            let o = number(d, 60, 4)? as usize;
            if d.get(o..o.checked_add(4)?)? != b"PE\0\0" || number(d, o + 4, 2)? != 0xAA64 {
                return None;
            }
            let (count, optional) = (number(d, o + 6, 2)?, number(d, o + 20, 2)?);
            for k in 0..count {
                let s = o + 24 + optional as usize + 40 * k as usize;
                if number(d, s + 36, 4)? & 0x2000_0000 != 0 {
                    let at = number(d, s + 20, 4)?;
                    found.push((at, at + number(d, s + 16, 4)?));
                }
            }
        }
        Some(())
    };
    let _ = read(); // a table that ends early: what was read stands
    let mut all: Vec<(usize, usize)> = found
        .into_iter()
        .map(|(a, b)| (a.min(d.len() as u64) as usize / 4 * 4, b.min(d.len() as u64) as usize))
        .filter(|r| r.1 >= r.0 + 4)
        .map(|(a, b)| (a, a + (b - a) / 4 * 4))
        .collect();
    all.sort_unstable();
    let mut apart: Vec<(usize, usize)> = Vec::new();
    for (a, b) in all {
        match apart.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => apart.push((a, b)),
        }
    }
    apart
}

/// Words that were converted: `words` of them at byte `at` of what is coded, the first being word `origin` of its file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Range {
    pub at: u64,
    pub words: u64,
    pub origin: u64,
}

/// Rules 4 to 7 on the words of `data`, the first of which is word `p` of its file.
fn convert(data: &mut [u8], p: u64, back: bool) {
    for (k, four) in data.chunks_exact_mut(4).enumerate() {
        let w = u32::from_le_bytes([four[0], four[1], four[2], four[3]]);
        let at = (p as u32).wrapping_add(k as u32);
        let new = if w & 0xFC00_0000 == 0x9400_0000 {
            let moved = if back { w.wrapping_sub(at) } else { w.wrapping_add(at) };
            0x9400_0000 | (moved & 0x03FF_FFFF)
        } else if w & 0x9F00_0000 == 0x9000_0000 {
            let v = ((w >> 3) & 0x1F_FFFC) | ((w >> 29) & 3);
            if v.wrapping_add(0x2_0000) & 0x1C_0000 != 0 {
                continue;
            }
            let page = at >> 10;
            let mut v = if back { v.wrapping_sub(page) } else { v.wrapping_add(page) } & 0x3_FFFF;
            if v & 0x2_0000 != 0 {
                v |= 0x1C_0000;
            }
            (w & 0x9F00_001F) | ((v & 3) << 29) | ((v & 0x1F_FFFC) << 3)
        } else {
            continue;
        };
        four.copy_from_slice(&new.to_le_bytes());
    }
}

/// Finds the programs among `whole` (stretches of `chunk` that are one whole file each) and converts their code where
/// it lies in `data`, which is `chunk` without the stretches `gone` (ordered, apart). Gives what was done.
pub fn filter(chunk: &[u8], whole: &[(usize, usize)], gone: &[(u64, u64)], data: &mut [u8]) -> Vec<Range> {
    let mut done = Vec::new();
    let (mut next, mut before) = (0, 0u64); // of `gone`
    for &(a, b) in whole {
        let code = code_of(&chunk[a..b]);
        if code.iter().map(|r| r.1 - r.0).sum::<usize>() < LEAST_CODE {
            continue;
        }
        for (x, y) in code {
            let (mut x, y) = ((a + x) as u64, (a + y) as u64);
            while x < y && done.len() < MOST_RANGES {
                while next < gone.len() && gone[next].0 + gone[next].1 <= x {
                    before += gone[next].1;
                    next += 1;
                }
                let end = match gone.get(next) {
                    Some(&(from, len)) if from <= x => {
                        // on to the next whole word behind what is gone
                        x = a as u64 + (from + len - a as u64).div_ceil(4) * 4;
                        continue;
                    }
                    Some(&(from, _)) => y.min(from),
                    None => y,
                };
                let words = (end - x) / 4;
                if words != 0 {
                    let r = Range { at: x - before, words, origin: (x - a as u64) / 4 };
                    convert(&mut data[r.at as usize..(r.at + 4 * r.words) as usize], r.origin, false);
                    done.push(r);
                }
                x = if end == y { y } else { a as u64 + (end - a as u64).div_ceil(4) * 4 };
            }
        }
    }
    done
}

pub fn write_ranges(ranges: &[Range]) -> Vec<u8> {
    let mut out = Vec::new();
    put(&mut out, ranges.len() as u64);
    let mut end = 0;
    for r in ranges {
        put(&mut out, r.at - end);
        put(&mut out, r.words);
        put(&mut out, r.origin);
        end = r.at + 4 * r.words;
    }
    out
}

/// Nothing unless the ranges are ordered, apart and inside `size` bytes.
pub fn read_ranges(mut t: &[u8], size: u64) -> Option<Vec<Range>> {
    let n = get(&mut t)?;
    if n == 0 || n > MOST_RANGES as u64 {
        return None;
    }
    let mut all = Vec::with_capacity(n as usize);
    let mut end = 0u64;
    for _ in 0..n {
        let at = end.checked_add(get(&mut t)?)?;
        let words = get(&mut t)?;
        let origin = get(&mut t)?;
        end = at.checked_add(words.checked_mul(4)?)?;
        if words == 0 || end > size || origin > 1 << 40 {
            return None;
        }
        all.push(Range { at, words, origin });
    }
    t.is_empty().then_some(all)
}

pub fn undo(data: &mut [u8], ranges: &[Range]) {
    for r in ranges {
        convert(&mut data[r.at as usize..(r.at + 4 * r.words) as usize], r.origin, true);
    }
}

// ---- base64

/// The fewest base64 characters that are taken out.
pub const LEAST_RUN: usize = 512;
/// The shortest first line, and line of a wrapped run.
const LEAST_LINE: usize = 32;
const MOST_SEP: usize = 20;
pub const MOST_RUNS: usize = 1 << 16;
/// Larger files are left alone.
pub const MOST_SPLIT: u64 = 64 << 20;
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn value(c: u8) -> Option<u32> {
    Some(u32::from(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    }))
}

fn encode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let v = c.iter().enumerate().fold(0u32, |x, (i, &b)| x | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= c.len() { ALPHABET[(v >> (18 - 6 * i)) as usize & 63] } else { b'=' });
        }
    }
    out
}

/// The bytes of characters without padding; the caller encodes them again and compares.
fn decode(chars: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(chars.len() / 4 * 3 + 3);
    let (mut v, mut bits) = (0u32, 0);
    for &c in chars {
        v = v << 6 | value(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((v >> bits) as u8);
        }
    }
    Some(out)
}

/// How the characters of a run lie in the text.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    /// '/' is written "\/".
    pub escaped: bool,
    /// Characters of the first line and of each further one; the last may have fewer.
    pub first: u64,
    pub width: u64,
    pub sep: Vec<u8>,
}

#[derive(Debug)]
pub struct Run {
    /// Where it stood, in what is left of the file.
    pub at: u64,
    pub layout: Layout,
    /// The decoded bytes.
    pub data: Vec<u8>,
}

/// The characters of one line at `i`: (characters taken into `chars`, end of the line). '=' ends it.
fn line(d: &[u8], mut i: usize, escaped: &mut Option<bool>, most: usize, chars: &mut Vec<u8>) -> (usize, usize) {
    let mut n = 0;
    while i < d.len() && n < most {
        let c = d[i];
        let (c, len) = if c == b'\\' && d.get(i + 1) == Some(&b'/') { (b'/', 2) } else { (c, 1) };
        if value(c).is_none() {
            break;
        }
        if c == b'/' && *escaped.get_or_insert(len == 2) != (len == 2) {
            break;
        }
        chars.push(c);
        n += 1;
        i += len;
    }
    (n, i)
}

fn separator(d: &[u8]) -> Option<usize> {
    let n = [&b"\r\n"[..], b"\n", b"\\r\\n", b"\\n"].iter().find(|s| d.starts_with(s))?.len();
    Some(n + d[n..].iter().take(16).take_while(|&&c| c == b' ' || c == b'\t').count())
}

/// The run that begins at `s`: (layout, characters with padding, end in `d`), or where to look on.
fn run_at(d: &[u8], s: usize) -> Result<(Layout, Vec<u8>, usize), usize> {
    let mut chars = Vec::new();
    let mut escaped = None;
    let (first, mut end) = line(d, s, &mut escaped, usize::MAX, &mut chars);
    if first < LEAST_LINE {
        return Err(end);
    }
    // ends of the lines, to give up the last ones if need be
    let mut lines = vec![(chars.len(), end)];
    let mut sep: &[u8] = &[];
    let mut width = first;
    while d.get(end) != Some(&b'=') {
        let Some(n) = separator(&d[end..]) else { break };
        let this = &d[end..end + n];
        if !sep.is_empty() && this != sep {
            break;
        }
        let at = chars.len();
        let most = if lines.len() < 2 { usize::MAX } else { width + 1 };
        let (got, e) = line(d, end + n, &mut escaped, most, &mut chars);
        if got == 0 || got > most.saturating_sub(1) {
            chars.truncate(at);
            break;
        }
        if lines.len() == 1 {
            // the second line sets the width; a short one is the last, unless it is followed by its like
            let mut ahead = Vec::new();
            let more = separator(&d[e..]).filter(|&m| d[e..e + m] == d[end..end + n]);
            let third = more.map_or(0, |m| line(d, e + m, &mut escaped.clone(), got + 1, &mut ahead).0);
            width = if got >= LEAST_LINE && third != 0 && third <= got { got } else { got.max(first) };
        }
        sep = this;
        end = e;
        lines.push((chars.len(), end));
        if got < width {
            break;
        }
    }
    let mut pad = 0;
    while pad < 2 && d.get(end + pad) == Some(&b'=') {
        pad += 1;
    }
    let mut n = chars.len();
    if pad != 0 && (n + pad) % 4 == 0 {
        chars.extend(std::iter::repeat_n(b'=', pad));
        end += pad;
    } else {
        // cut back to whole quartets: the characters left over stay text
        let drop = n % 4;
        if drop != 0 {
            let before = if lines.len() < 2 { 0 } else { lines[lines.len() - 2].0 };
            if n - before <= drop {
                return Err(end);
            }
            for _ in 0..drop {
                end -= if d[end - 1] == b'/' && escaped == Some(true) { 2 } else { 1 };
            }
            n -= drop;
            chars.truncate(n);
        }
    }
    let layout = Layout { escaped: escaped == Some(true), first: first as u64, width: width as u64, sep: sep.to_vec() };
    if n < LEAST_RUN {
        return Err(end);
    }
    Ok((layout, chars, end))
}

fn render(layout: &Layout, chars: &[u8], out: &mut Vec<u8>) {
    let (mut i, mut width) = (0, layout.first as usize);
    while i < chars.len() {
        if i != 0 {
            out.extend_from_slice(&layout.sep);
        }
        let n = width.min(chars.len() - i);
        for &c in &chars[i..i + n] {
            if c == b'/' && layout.escaped {
                out.push(b'\\');
            }
            out.push(c);
        }
        i += n;
        width = (layout.width as usize).max(1);
    }
}

/// Takes the runs out of a file: what is left, and the runs. Nothing if there are none.
pub fn split(d: &[u8]) -> Option<(Vec<u8>, Vec<Run>)> {
    let mut runs: Vec<Run> = Vec::new();
    let mut rest = Vec::new();
    let (mut done, mut probe) = (0, 0); // `done`: the text up to here is dealt with
    while probe < d.len() && runs.len() < MOST_RUNS {
        // every first line of LEAST_LINE or more holds a multiple of LEAST_LINE
        if value(d[probe]).is_none() && !(d[probe] == b'\\' && d.get(probe + 1) == Some(&b'/')) {
            probe += LEAST_LINE;
            continue;
        }
        let mut s = probe;
        // a run is met within its first LEAST_LINE bytes: what reaches further back was looked at already
        while s > done && probe - s <= LEAST_LINE && (value(d[s - 1]).is_some() || (d[s - 1] == b'\\' && d.get(s) == Some(&b'/'))) {
            s -= 1;
        }
        if probe - s > LEAST_LINE {
            probe += LEAST_LINE;
            continue;
        }
        // the letter of an escape before the run is not part of it
        if s > 0 && d[s - 1] == b'\\' && matches!(d[s], b'n' | b'r' | b't') {
            s += 1;
        }
        let end = match run_at(d, s) {
            Err(end) => end,
            Ok((layout, chars, end)) => {
                let bare = chars.len() - chars.iter().rev().take_while(|&&c| c == b'=').count();
                let head = &chars[..bare.min(4096)];
                let mixed = [b'A'..=b'Z', b'a'..=b'z', b'0'..=b'9']
                    .into_iter()
                    .all(|r| head.iter().filter(|c| r.contains(c)).count() * 50 >= head.len());
                if let Some(data) = mixed.then(|| decode(&chars[..bare])).flatten() {
                    let mut again = Vec::with_capacity(end - s);
                    render(&layout, &encode(&data), &mut again);
                    if again == d[s..end] {
                        rest.extend_from_slice(&d[done..s]);
                        runs.push(Run { at: rest.len() as u64, layout, data });
                        done = end;
                    }
                }
                end
            }
        };
        probe = (end.max(probe + 1)).next_multiple_of(LEAST_LINE);
    }
    if runs.is_empty() {
        return None;
    }
    rest.extend_from_slice(&d[done..]);
    Some((rest, runs))
}

/// Length of the text of `n` bytes in this layout.
pub fn text_len(layout: &Layout, n: u64) -> Option<u64> {
    let chars = n.checked_add(2)? / 3 * 4;
    let lines = if chars <= layout.first { 1 } else { 1 + (chars - layout.first).div_ceil(layout.width.max(1)) };
    (lines - 1).checked_mul(layout.sep.len() as u64)?.checked_add(chars)
}

// ---- the list of split files, behind the catalogue

/// What kind of file the decoded bytes look like: the extension under which they are grouped.
pub const KINDS: [&str; 8] = ["bin", "jpg", "png", "zip", "gz", "pdf", "gif", "der"];
pub fn kind_of(d: &[u8]) -> u8 {
    let magic: [&[u8]; 7] = [b"\xff\xd8\xff", b"\x89PNG", b"PK\x03\x04", b"\x1f\x8b", b"%PDF", b"GIF8", b"\x30\x82"];
    magic.iter().position(|m| d.starts_with(m)).map_or(0, |i| i as u8 + 1)
}

pub struct Blob {
    pub at: u64,
    pub layout: Layout,
    pub size: u64,
    pub kind: u8,
}
pub struct Split {
    /// Which of the files, in the catalogue's order.
    pub file: usize,
    /// Of the file as it was.
    pub size: u64,
    pub crc: u32,
    pub runs: Vec<Blob>,
}

/// The decoded runs in the order in which they follow the files in the stream: by kind, then as they stand.
pub fn order(all: &[Split]) -> Vec<(usize, usize)> {
    let mut o: Vec<(usize, usize)> = all.iter().enumerate().flat_map(|(k, s)| (0..s.runs.len()).map(move |r| (k, r))).collect();
    o.sort_by_key(|&(k, r)| (all[k].runs[r].kind, k, r));
    o
}

pub fn write_splits(all: &[Split]) -> Vec<u8> {
    let mut out = Vec::new();
    put(&mut out, all.len() as u64);
    let mut next = 0;
    for s in all {
        put(&mut out, (s.file - next) as u64);
        next = s.file + 1;
        put(&mut out, s.size);
        out.extend_from_slice(&s.crc.to_le_bytes());
        put(&mut out, s.runs.len() as u64);
        let mut at = 0;
        for r in &s.runs {
            put(&mut out, r.at - at);
            at = r.at;
            out.extend_from_slice(&[r.kind, u8::from(r.layout.escaped)]);
            put(&mut out, r.size);
            put(&mut out, r.layout.first);
            put(&mut out, r.layout.width);
            put(&mut out, r.layout.sep.len() as u64);
            out.extend_from_slice(&r.layout.sep);
        }
    }
    out
}

/// `sizes`: of the files as the catalogue has them, which for a split file is what is left of it. Nothing unless every
/// number fits: at most MOST_RUNS runs in all, no file over MOST_SPLIT, and the text of the runs exactly what is missing.
pub fn read_splits(mut t: &[u8], sizes: &[u64]) -> Option<Vec<Split>> {
    let n = get(&mut t)?;
    if n == 0 || n > MOST_RUNS as u64 {
        return None;
    }
    let (mut all, mut next, mut total) = (Vec::new(), 0u64, 0u64);
    for _ in 0..n {
        let file = next.checked_add(get(&mut t)?)?;
        next = file.checked_add(1)?;
        let rest = *sizes.get(usize::try_from(file).ok()?)?;
        let size = get(&mut t)?;
        let crc = u32::from_le_bytes(t.get(..4)?.try_into().ok()?);
        t = &t[4..];
        let count = get(&mut t)?;
        total = total.checked_add(count)?;
        if count == 0 || total > MOST_RUNS as u64 || size > MOST_SPLIT || rest >= size {
            return None;
        }
        let (mut at, mut text) = (0u64, 0u64);
        let mut runs = Vec::new();
        for _ in 0..count {
            at = at.checked_add(get(&mut t)?)?;
            let (kind, escaped) = (*t.first()?, *t.get(1)?);
            t = &t[2..];
            let (bytes, first, width, len) = (get(&mut t)?, get(&mut t)?, get(&mut t)?, get(&mut t)?);
            if at > rest || usize::from(kind) >= KINDS.len() || escaped > 1 || bytes > size || bytes == 0 {
                return None;
            }
            if first == 0 || width == 0 || len > MOST_SEP as u64 {
                return None;
            }
            let sep = t.get(..len as usize)?.to_vec();
            t = &t[len as usize..];
            let layout = Layout { escaped: escaped == 1, first, width, sep };
            text = text.checked_add(text_len(&layout, bytes)?)?;
            // the escapes come on top
            if text > size - rest {
                return None;
            }
            runs.push(Blob { at, layout, size: bytes, kind });
        }
        all.push(Split { file: file as usize, size, crc, runs });
    }
    t.is_empty().then_some(all)
}

/// The file as it was, from what is left of it and the decoded runs. Nothing if the length does not come out.
pub fn join(rest: &[u8], runs: &[Blob], data: &[Vec<u8>], size: u64) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(size as usize).ok()?;
    let mut done = 0;
    for (r, d) in runs.iter().zip(data) {
        let at = r.at as usize;
        if d.len() as u64 != r.size || at < done || at > rest.len() {
            return None;
        }
        out.extend_from_slice(&rest[done..at]);
        done = at;
        render(&r.layout, &encode(d), &mut out);
        if out.len() as u64 > size {
            return None;
        }
    }
    out.extend_from_slice(&rest[done..]);
    (out.len() as u64 == size).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, seed: u64) -> Vec<u8> {
        let mut x = seed | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }

    fn there_and_back(text: &[u8]) -> usize {
        let Some((rest, runs)) = split(text) else { return 0 };
        let blobs: Vec<Blob> = runs
            .iter()
            .map(|r| Blob { at: r.at, layout: r.layout.clone(), size: r.data.len() as u64, kind: kind_of(&r.data) })
            .collect();
        let data: Vec<Vec<u8>> = runs.iter().map(|r| r.data.clone()).collect();
        assert_eq!(join(&rest, &blobs, &data, text.len() as u64).as_deref(), Some(text));
        let all = [Split { file: 0, size: text.len() as u64, crc: 0, runs: blobs }];
        let read = read_splits(&write_splits(&all), &[rest.len() as u64]).expect("own list");
        assert_eq!(write_splits(&read), write_splits(&all));
        data.iter().map(Vec::len).sum()
    }

    #[test]
    fn runs() {
        for (n, seed) in [(400, 3), (1000, 5), (1001, 7), (5002, 9)] {
            let b = encode(&noise(n, seed));
            let plain = [b"x data:image/png;base64,".as_slice(), &b, b"\" y"].concat();
            assert_eq!(there_and_back(&plain), n, "plain {n}");
            for (width, sep, escaped) in [(76, "\r\n", false), (64, "\n", false), (76, "\\n", true), (60, "\n    ", false)] {
                let layout = Layout { escaped, first: width, width, sep: sep.into() };
                let mut t = b"head:\"".to_vec();
                render(&layout, &b, &mut t);
                t.extend_from_slice(b"\\n\"\nThe end.\n");
                assert!(there_and_back(&t) >= n / 100 * 90, "{n} {width} {sep:?} {}", there_and_back(&t));
            }
        }
        assert_eq!(there_and_back(&[b'a'; 4000]), 0);
        // slashes written both ways, over megabytes: must end soon
        let odd = b"abcdefghijklmnopqrstuvwxyzABCDEF0123456789\\/abcdefghijklmnopqrstuvwxyzABCDEF/".repeat(100_000);
        there_and_back(&odd);
        assert_eq!(there_and_back(&encode(&noise(300, 1))), 0, "below the least");
        // damage of every sort: never a wrong file
        let base = encode(&noise(3000, 11));
        for k in 0..4000u64 {
            let r = noise(64, k + 100);
            let mut t = b"a\n".to_vec();
            render(&Layout { escaped: k % 2 == 0, first: 70, width: 76, sep: b"\n".to_vec() }, &base, &mut t);
            for p in r.chunks_exact(4).take(1 + (k % 9) as usize) {
                let at = (usize::from(p[0]) * 256 + usize::from(p[1])) % t.len();
                t[at] = [b'=', b'\\', b'/', b'\n', b'\r', b' ', b'A', p[3]][usize::from(p[2] % 8)];
            }
            there_and_back(&t);
        }
    }

    #[test]
    fn forged_lists() {
        let text = [b"<".as_slice(), &encode(&noise(900, 2)), b">"].concat();
        let (rest, runs) = split(&text).unwrap();
        let blob = Blob { at: runs[0].at, layout: runs[0].layout.clone(), size: 900, kind: 0 };
        let good = write_splits(&[Split { file: 0, size: text.len() as u64, crc: 1, runs: vec![blob] }]);
        let sizes = [rest.len() as u64];
        assert!(read_splits(&good, &sizes).is_some());
        for k in 0..200_000u64 {
            let r = noise(16, k + 7);
            let mut bad = good.clone();
            for p in r.chunks_exact(4).take(1 + (k % 3) as usize) {
                let at = usize::from(p[0]) % bad.len();
                match p[1] % 4 {
                    0 => bad[at] ^= 1 << (p[2] % 8),
                    1 => bad[at] = p[3],
                    2 => bad.truncate(at.max(1)),
                    _ => bad.splice(at..at, [0xff, 0xff, 0xff, 0xff, 0x0f]).for_each(drop),
                }
            }
            if let Some(all) = read_splits(&bad, &sizes) {
                for s in all {
                    assert!(s.size <= MOST_SPLIT);
                    let data: Vec<Vec<u8>> = s.runs.iter().map(|r| vec![0; r.size as usize]).collect();
                    if let Some(back) = join(&rest, &s.runs, &data, s.size) {
                        assert_eq!(back.len() as u64, s.size);
                    }
                }
            }
        }
    }

    #[test]
    fn arm64_words() {
        let data = noise(1 << 16, 4);
        let mut words = data.clone();
        // many of the two instructions
        for (i, w) in words.chunks_exact_mut(4).enumerate() {
            match i % 3 {
                0 => w[3] = 0x94 | (w[3] & 3),
                1 => w[3] = 0x90 | (w[3] & 0x60),
                _ => {}
            }
        }
        for p in [0u64, 1023, 1 << 20, (1 << 32) + 5] {
            let mut x = words.clone();
            convert(&mut x, p, false);
            assert_ne!(x, words);
            convert(&mut x, p, true);
            assert_eq!(x, words);
        }
        // with stretches gone, every range lies in what is left and comes back
        let mut chunk = words.clone();
        chunk[..6].copy_from_slice(b"\x7fELF\x02\x01");
        chunk[18..20].copy_from_slice(&183u16.to_le_bytes());
        chunk[40..48].copy_from_slice(&64u64.to_le_bytes());
        chunk[58..62].copy_from_slice(&[64, 0, 1, 0]);
        chunk[68..72].copy_from_slice(&1u32.to_le_bytes());
        chunk[72..80].copy_from_slice(&4u64.to_le_bytes());
        chunk[88..96].copy_from_slice(&128u64.to_le_bytes());
        chunk[96..104].copy_from_slice(&60_000u64.to_le_bytes());
        let whole = [(0, chunk.len())];
        for gone in [vec![], vec![(130u64, 5u64)], vec![(129, 1), (133, 1), (200, 4000), (4201, 2), (59_000, 6000)]] {
            let mut rest = chunk.clone();
            for &(a, n) in gone.iter().rev() {
                rest.drain(a as usize..(a + n) as usize);
            }
            let was = rest.clone();
            let ranges = filter(&chunk, &whole, &gone, &mut rest);
            assert!(!ranges.is_empty() && rest != was, "{gone:?}");
            let read = read_ranges(&write_ranges(&ranges), rest.len() as u64).expect("own table");
            assert_eq!(read, ranges);
            undo(&mut rest, &read);
            assert_eq!(rest, was, "{gone:?}");
        }
    }
}
