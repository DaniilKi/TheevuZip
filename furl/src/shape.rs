//! Lines of the same shape, turned into columns. A filter in front of the compressor for logs and tables; the ideas
//! (templates and variables as in log compressors such as CLP or LogReducer, column order for tables) are old.
//!
//! Every line is split into a shape and values. `Numbers`: the values are the numbers (`-?digits(.digits)*`), the shape
//! is what is left, with a 1 byte at each hole. `Quotes`: the values are what lies between quote marks, the shape is
//! their count. Written out: the number of lines, the shapes, one shape per line, then the values column by column.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Numbers = 1,
    Quotes = 2,
    /// Not of lines: SQLite pages taken apart (`crate::sqlite`). `forward` and `inverse` here refuse it.
    Pages = 4,
}

const HOLE: u8 = 1;
const MOST_HOLES: usize = 4096; // in one line

fn put(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(n.to_string().as_bytes());
    out.push(b'\n');
}

/// The length of the number that begins at `i`, or 0.
fn number_at(line: &[u8], i: usize) -> usize {
    let digit = |k: usize| line.get(k).is_some_and(u8::is_ascii_digit);
    let mut k = i + usize::from(line[i] == b'-');
    if !digit(k) {
        return 0;
    }
    loop {
        while digit(k) {
            k += 1;
        }
        if line.get(k) == Some(&b'.') && digit(k + 1) {
            k += 1;
        } else {
            return k - i;
        }
    }
}

/// None where the filter cannot or should not be used: a 1 byte in the data, very long lines, too many shapes.
pub fn forward(data: &[u8], mode: Mode) -> Option<Vec<u8>> {
    Some(forward_with_borders(data, mode)?.0)
}

/// `forward`, and where each column begins.
pub fn forward_with_borders(data: &[u8], mode: Mode) -> Option<(Vec<u8>, Vec<usize>)> {
    use std::collections::HashMap;
    if mode == Mode::Pages || (mode == Mode::Numbers && data.contains(&HOLE)) {
        return None;
    }
    let lines = data.iter().filter(|&&c| c == b'\n').count() + 1;
    if lines < 16 || data.len() / lines > 2000 {
        return None;
    }
    let mut known: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut shapes: Vec<Vec<u8>> = Vec::new();
    let mut columns: Vec<Vec<Vec<u8>>> = Vec::new(); // Numbers: by shape, then hole. Quotes: one list, by field.
    if mode == Mode::Quotes {
        columns.push(Vec::new());
    }
    let mut ids = Vec::with_capacity(lines * 3);
    let mut shape = Vec::new();
    let mut values: Vec<&[u8]> = Vec::new();
    for line in data.split(|&c| c == b'\n') {
        match mode {
            Mode::Quotes => {
                let mut n = 0;
                for (j, field) in line.split(|&c| c == b'"').enumerate() {
                    if j >= MOST_HOLES {
                        return None;
                    }
                    if j == columns[0].len() {
                        columns[0].push(Vec::new());
                    }
                    columns[0][j].extend_from_slice(field);
                    columns[0][j].push(b'\n');
                    n += 1;
                }
                put(&mut ids, n);
            }
            Mode::Pages => return None,
            Mode::Numbers => {
                shape.clear();
                values.clear();
                let mut i = 0;
                while i < line.len() {
                    let n = if line[i] == b'-' || line[i].is_ascii_digit() { number_at(line, i) } else { 0 };
                    if n != 0 {
                        shape.push(HOLE);
                        values.push(&line[i..i + n]);
                        i += n;
                    } else {
                        shape.push(line[i]);
                        i += 1;
                    }
                }
                if values.len() > MOST_HOLES {
                    return None;
                }
                let s = match known.get(&shape) {
                    Some(&s) => s,
                    None => {
                        let s = shapes.len();
                        if s > 64 + lines / 8 {
                            return None;
                        }
                        known.insert(shape.clone(), s);
                        shapes.push(shape.clone());
                        columns.push(vec![Vec::new(); values.len()]);
                        s
                    }
                };
                put(&mut ids, s);
                for (to, v) in columns[s].iter_mut().zip(&values) {
                    to.extend_from_slice(v);
                    to.push(b'\n');
                }
            }
        }
    }
    // room for all of it at once: growing would hold it twice
    let in_columns: usize = columns.iter().flatten().map(Vec::len).sum();
    let in_shapes: usize = shapes.iter().map(|s| s.len() + 1).sum();
    let mut out = Vec::with_capacity(64 + ids.len() + in_shapes + in_columns);
    put(&mut out, lines);
    if mode == Mode::Numbers {
        put(&mut out, shapes.len());
        for s in &shapes {
            out.extend_from_slice(s);
            out.push(b'\n');
        }
    }
    out.extend_from_slice(&ids);
    let mut borders = Vec::new();
    drop(ids);
    // each column is given back as soon as it is copied
    for c in columns.into_iter().flatten() {
        borders.push(out.len());
        out.extend_from_slice(&c);
    }
    Some((out, borders))
}

/// Turned data of `len` bytes, cut at column borders: neighbouring columns together until they have a sixty-fourth of
/// it, 64 KB at least and 512 KB at most. Each stretch then gets the coder that suits it, and they are restored side by
/// side. From the data alone, never from the threads.
/// `whole`: the length of the turned file that `len` bytes are a sample of, or `len`. The sample is cut as finely, for
/// its size, as the file would be: it shows what cutting costs.
pub fn column_stretches(borders: &[usize], len: usize, whole: usize) -> Vec<core::ops::Range<usize>> {
    let least = (whole / 64).clamp(64 << 10, 512 << 10);
    let least = (least as u128 * len as u128 / whole.max(1) as u128) as usize;
    let mut parts: Vec<core::ops::Range<usize>> = Vec::new();
    let mut from = 0;
    for &b in borders {
        if b - from >= least {
            parts.push(from..b);
            from = b;
        }
    }
    match parts.last_mut() {
        Some(last) if len - from < least => last.end = len,
        _ => parts.push(from..len),
    }
    // one column of a large table is cut again: a group holds only so much
    let mut out = Vec::with_capacity(parts.len());
    for p in parts {
        let n = p.len().div_ceil(MOST_STRETCH);
        let each = p.len().div_ceil(n.max(1));
        out.extend((0..n).map(|i| p.start + i * each..(p.start + (i + 1) * each).min(p.end)));
    }
    out
}

const MOST_STRETCH: usize = 32 << 20;

/// Which of the 32 bytes of `data` from `at` end a line. `at + 32 <= data.len()`.
#[inline(always)]
fn ends(data: &[u8], at: usize) -> u32 {
    use core::arch::x86_64::*;
    let part: &[u8; 32] = data[at..at + 32].try_into().unwrap();
    // SAFETY: 32 bytes are there, and the crate is built for AVX2
    unsafe {
        let v = _mm256_loadu_si256(part.as_ptr().cast());
        _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, _mm256_set1_epi8(b'\n' as i8))) as u32
    }
}

/// The next line of `rest`, without its end.
#[inline(always)]
fn line<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let data = *rest;
    let mut at = 0;
    let end = loop {
        if at + 32 > data.len() {
            break at + data[at..].iter().position(|&c| c == b'\n')?;
        }
        let found = ends(data, at);
        if found != 0 {
            break at + found.trailing_zeros() as usize;
        }
        at += 32;
    };
    *rest = &data[end + 1..];
    Some(&data[..end])
}

/// Drops the next `n` lines of `rest`.
fn skip(rest: &mut &[u8], mut n: usize) -> Option<()> {
    let data = *rest;
    let mut at = 0;
    while at + 32 <= data.len() {
        let found = ends(data, at).count_ones() as usize;
        if found >= n {
            break;
        }
        n -= found;
        at += 32;
    }
    *rest = &data[at..];
    for _ in 0..n {
        line(rest)?;
    }
    Some(())
}

/// Adds `what` to `out`, which may not grow beyond `most`. Short pieces, the rule here, go as one block of 16 bytes,
/// read from `from` where the bytes of `what` are followed by others.
#[inline(always)]
fn add(out: &mut Vec<u8>, what: &[u8], from: &[u8], most: usize) -> Option<()> {
    let (n, len) = (what.len(), out.len());
    if n > most - len {
        return None;
    }
    match from.first_chunk::<16>() {
        Some(block) if n <= 16 && out.capacity() - len >= 16 => {
            // SAFETY: there is room for 16 bytes, and the first `n` of them are those of `what`
            unsafe {
                out.as_mut_ptr().add(len).cast::<[u8; 16]>().write_unaligned(*block);
                out.set_len(len + n);
            }
        }
        _ => out.extend_from_slice(what),
    }
    Some(())
}

fn count(rest: &mut &[u8]) -> Option<usize> {
    std::str::from_utf8(line(rest)?).ok()?.parse().ok()
}

/// An empty list with room for `n`, or None.
fn room<T>(n: usize) -> Option<Vec<T>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).ok()?;
    Some(v)
}

/// `most`: the largest size the result may have. None for data that `forward` cannot have made, and where there is no
/// memory. Its lists are bounded by `most` before they are made: less than 72 `most` bytes and 64 KiB in all.
pub fn inverse(data: &[u8], mode: Mode, most: usize) -> Option<Vec<u8>> {
    if mode == Mode::Pages {
        return None;
    }
    let mut rest = data;
    let lines = count(&mut rest)?;
    // a line of the result takes its end at least, the last one none
    if lines == 0 || lines > rest.len() || lines - 1 > most {
        return None;
    }
    let mut shapes: Vec<&[u8]> = Vec::new();
    if mode == Mode::Numbers {
        // no more shapes than `forward` allows, and every one of them is that of a line: all together are no longer
        // than the result
        let n = count(&mut rest)?;
        if n > 65 + lines / 8 {
            return None;
        }
        shapes = room(n)?;
        let (mut plain, mut holes) = (most, most);
        for _ in 0..n {
            let shape = line(&mut rest)?;
            let h = shape.iter().filter(|&&c| c == HOLE).count();
            plain = plain.checked_sub(shape.len() - h)?;
            holes = holes.checked_sub(h)?;
            shapes.push(shape);
        }
    }
    let mut ids = room(lines)?;
    for _ in 0..lines {
        ids.push(u32::try_from(count(&mut rest)?).ok()?);
    }
    // how many values each column has
    let mut sizes: Vec<Vec<usize>> = room(shapes.len().max(1))?;
    for s in &shapes {
        let h = s.iter().filter(|&&c| c == HOLE).count();
        let mut zeros = room(h)?;
        zeros.resize(h, 0);
        sizes.push(zeros);
    }
    if mode == Mode::Quotes {
        sizes.push(room(MOST_HOLES)?);
    }
    let mut budget = data.len() + 1; // every value takes a byte of its own
    for &id in &ids {
        let id = id as usize;
        match mode {
            Mode::Pages => return None,
            Mode::Numbers => {
                let columns = sizes.get_mut(id)?;
                budget = budget.checked_sub(columns.len())?;
                columns.iter_mut().for_each(|c| *c += 1);
            }
            Mode::Quotes => {
                if id == 0 || id > MOST_HOLES {
                    return None;
                }
                budget = budget.checked_sub(id)?;
                if sizes[0].len() < id {
                    sizes[0].resize(id, 0);
                }
                sizes[0][..id].iter_mut().for_each(|c| *c += 1);
            }
        }
    }
    // where each column begins
    let mut columns: Vec<Vec<&[u8]>> = room(sizes.len())?;
    for by_shape in &sizes {
        let mut starts = room(by_shape.len())?;
        for &n in by_shape {
            starts.push(rest);
            skip(&mut rest, n)?;
        }
        columns.push(starts);
    }
    if !rest.is_empty() {
        return None;
    }
    // every shape once: the plain stretches, each with whether a value follows it
    let mut parts: Vec<Vec<(&[u8], bool)>> = room(shapes.len())?;
    for shape in &shapes {
        let split = shape.split_inclusive(|&c| c == HOLE);
        let mut own = room(split.clone().count())?;
        own.extend(split.map(|part| match part.split_last() {
            Some((&HOLE, plain)) => (plain, true),
            _ => (part, false),
        }));
        parts.push(own);
    }
    let mut out = Vec::new();
    // a damaged stream may name a size that there is no memory for
    out.try_reserve_exact(most.checked_add(16)?).ok()?;
    for (k, &id) in ids.iter().enumerate() {
        let id = id as usize;
        if k != 0 {
            add(&mut out, b"\n", b"\n", most)?;
        }
        match mode {
            Mode::Pages => return None,
            Mode::Numbers => {
                let mut values = columns.get_mut(id)?.iter_mut();
                for &(plain, hole) in parts.get(id)? {
                    add(&mut out, plain, plain, most)?;
                    if hole {
                        let column = values.next()?;
                        let from = *column;
                        add(&mut out, line(column)?, from, most)?;
                    }
                }
            }
            Mode::Quotes => {
                for (j, column) in columns[0].get_mut(..id)?.iter_mut().enumerate() {
                    if j != 0 {
                        add(&mut out, b"\"", b"\"", most)?;
                    }
                    let from = *column;
                    add(&mut out, line(column)?, from, most)?;
                }
            }
        }
    }
    Some(out)
}

/// Whole lines from the middle of `data`, `most` bytes at most.
fn middle(data: &[u8], most: usize) -> Option<&[u8]> {
    let from = data.len().saturating_sub(most) / 2;
    let sample = &data[from..(from + most).min(data.len())];
    let first = sample.iter().position(|&c| c == b'\n')?;
    let last = sample.iter().rposition(|&c| c == b'\n')?;
    (first < last).then(|| &sample[first + 1..last])
}

/// A table with every field quoted: nearly all lines begin and end with a quote mark and have the same number of them,
/// eight or more.
fn is_table(sample: &[u8]) -> bool {
    let mut counts = [0usize; 256];
    let mut lines = 0;
    for line in sample.split(|&c| c == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        lines += 1;
        if line.first() == Some(&b'"') && line.last() == Some(&b'"') {
            counts[line.iter().filter(|&&c| c == b'"').count().min(255)] += 1;
        }
    }
    (8..255).any(|n| counts[n] * 10 > lines * 9)
}

/// Whether quoted fields may pay: of more than half of the lines the first and the last byte are quote marks, with two
/// fields or more. Tables of different widths, and text before a table, are all right: the caller tries it.
fn is_quoted(sample: &[u8]) -> bool {
    let (mut lines, mut quoted) = (0, 0);
    for line in sample.split(|&c| c == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        lines += 1;
        quoted += usize::from(
            line.first() == Some(&b'"')
                && line.last() == Some(&b'"')
                && line.iter().filter(|&&c| c == b'"').count() >= 4,
        );
    }
    quoted * 2 > lines
}

/// Whole lines from four places spread evenly over `data`, a sixty-fourth of it or 64 KB each.
fn spread(data: &[u8]) -> Vec<u8> {
    let each = (data.len() / 64).max(1 << 16);
    let mut out = Vec::new();
    for k in 0..4 {
        let from = (data.len() / 8 * (2 * k + 1)).saturating_sub(each / 2);
        let part = &data[from..(from + each).min(data.len())];
        let (Some(first), Some(last)) = (part.iter().position(|&c| c == b'\n'), part.iter().rposition(|&c| c == b'\n'))
        else {
            continue;
        };
        out.extend_from_slice(&part[first + 1..(last + 1).max(first + 1)]);
    }
    out
}

/// Which filter to use. A quoted table is turned into columns without a trial: on the tables seen, that paid on
/// megabytes and not on samples, and a trial on megabytes costs as much as packing. Numbers are tried: `size` has to
/// save a quarter of a sample of 256 KB from the middle.
pub fn choose(data: &[u8], mut size: impl FnMut(&[u8]) -> usize) -> Option<Mode> {
    if crate::without::without("columns") {
        return None;
    }
    let sample = middle(data, 1 << 18)?;
    if sample.contains(&0) {
        return None;
    }
    if is_table(sample) {
        return Some(Mode::Quotes);
    }
    if sample.iter().filter(|c| c.is_ascii_digit()).count() <= sample.len() / 16 {
        return None;
    }
    let turned = forward(sample, Mode::Numbers)?;
    (size(&turned) < size(sample) / 4 * 3).then_some(Mode::Numbers)
}

/// What may be done with a whole file before it is packed. The first answer is `Numbers` where a trial says it pays:
/// it packs four stretches spread over the data, a sixteenth of it and 256 KB at least, as it is and turned (`size`
/// packs: the way -2 does for -2, the way -1 does for -1 and -3), and the filter has to save 3 %. The second is for a
/// table with quoted fields: whether turning it pays, and in which form, is for the caller to find out on a sample.
pub fn choose_in_front(data: &[u8], mut size: impl FnMut(&[u8]) -> usize) -> (Option<Mode>, Option<Mode>) {
    if crate::without::without("columns") {
        return (None, None);
    }
    let sample = &spread(data);
    if sample.len() < 1 << 10 || sample.contains(&0) {
        return (None, None);
    }
    // (for a table the caller tries the numbers too, on the same sample as the rest)
    if is_quoted(sample) {
        return (None, Some(Mode::Quotes));
    }
    if sample.iter().filter(|c| c.is_ascii_digit()).count() <= sample.len() / 16 {
        return (None, None);
    }
    let turned = forward(sample, Mode::Numbers);
    let first = turned.filter(|t| size(t) < size(sample) / 100 * 97).map(|_| Mode::Numbers);
    (first, None)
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

    #[test]
    fn restores_and_refuses() {
        let words: [&[u8]; 14] =
            [b"a", b" ", b"-", b".", b"0", b"12", b"\n", b"\"", b",", b"-7.5.1", b"\xff", b"\0", b"\x01", b"\r"];
        let mut seed = 0x1234_5678_9abc_def1;
        let mut done = 0;
        for round in 0..20_000 {
            let mut d = Vec::new();
            let kinds = if round % 3 == 0 { words.len() } else { 9 };
            for _ in 0..random(&mut seed) % 400 {
                d.extend_from_slice(words[random(&mut seed) as usize % kinds]);
            }
            for mode in [Mode::Numbers, Mode::Quotes] {
                let Some(mut t) = forward(&d, mode) else { continue };
                assert_eq!(inverse(&t, mode, d.len()).as_deref(), Some(&d[..]), "{mode:?} {round}");
                done += 1;
                // damaged: no panic, nothing larger than allowed
                for _ in 0..4 {
                    let k = random(&mut seed) as usize % t.len().max(1);
                    match random(&mut seed) % 3 {
                        0 if k < t.len() => t[k] = random(&mut seed) as u8,
                        1 => t.truncate(k.max(1)),
                        _ => t.insert(k.min(t.len()), b'9'),
                    }
                    if let Some(x) = inverse(&t, mode, d.len()) {
                        assert!(x.len() <= d.len());
                    }
                }
            }
        }
        assert!(done > 10_000, "{done}");
    }
}
