//! Text without line breaks, such as the XML in an office file: a line break is put after each record, and the lines are
//! turned into columns (`crate::shape`). The breaks that the text had are marked first, so that every break of the lines
//! is one that was put in: taking all of them out gives the text again.
use super::sheet;
use crate::base::Buffer;
use crate::shape;

pub const KIND: u64 = 1;
/// Where a line break of the text stands. Text that has this byte, or the byte 1 that the columns need, is left alone.
const BREAK: u8 = 2;
/// Smaller streams do not pay for their entry.
const LEAST: usize = 4096;
/// Stretches that are looked at to find the record end and to try the form.
const STRETCH: usize = 1 << 16;

/// Four stretches spread over the data, or all of it.
fn stretches(data: &[u8]) -> Vec<&[u8]> {
    if data.len() <= 4 * STRETCH {
        return vec![data];
    }
    (0..4).map(|k| &data[(data.len() - STRETCH) * k / 3..][..STRETCH]).collect()
}

fn find_all(data: &[u8], what: &[u8], mut f: impl FnMut(usize)) {
    let first = what[0];
    let mut at = 0usize;
    while at + what.len() <= data.len() {
        match data[at..=data.len() - what.len()].iter().position(|&c| c == first) {
            Some(k) => at += k,
            None => break,
        }
        if &data[at..at + what.len()] == what {
            f(at);
            at += what.len();
        } else {
            at += 1;
        }
    }
}

/// The most common closing tags of a stretch.
fn closing_tags<'a>(part: &'a [u8], found: &mut Vec<&'a [u8]>) {
    let mut tags: std::collections::HashMap<&[u8], (usize, usize)> = std::collections::HashMap::new();
    find_all(part, b"</", |at| {
        let name = &part[at + 2..];
        if !name.first().is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_') {
            return;
        }
        let n = name.iter().take(32).position(|c| !(c.is_ascii_alphanumeric() || b"_:.-".contains(c)));
        if let Some(n) = n.filter(|&n| name[n] == b'>') {
            tags.entry(&part[at..at + n + 3]).or_insert((0, at)).0 += 1;
        }
    });
    let mut tags: Vec<_> = tags.into_iter().collect();
    tags.sort_unstable_by_key(|&(_, (n, first))| (core::cmp::Reverse(n), first));
    found.extend(tags.into_iter().take(12).map(|t| t.0));
}

/// What ends a record: of the usual ones and the closing tags, the one that is most evenly spaced.
fn record_end(data: &[u8]) -> Option<&[u8]> {
    const USUAL: [&[u8]; 11] = [b"},{", b"},", b"],[", b"],", b",{", b"),(", b";", b"/>", b"><", b",\"", b"}"];
    let parts = stretches(data);
    let total: usize = parts.iter().map(|p| p.len()).sum();
    let mut all: Vec<&[u8]> = USUAL.to_vec();
    parts.iter().for_each(|p| closing_tags(p, &mut all));
    all.sort_unstable();
    all.dedup();
    let mut best: Option<(f64, f64, &[u8])> = None;
    let mut gaps = Vec::new();
    for what in all {
        gaps.clear();
        let mut count = 0usize;
        for p in &parts {
            let mut last = None;
            find_all(p, what, |at| {
                count += 1;
                if let Some(l) = last.replace(at) {
                    gaps.push((at - l) as f64);
                }
            });
        }
        if count < 16 || gaps.len() < 8 {
            continue;
        }
        let each = total as f64 / count as f64;
        if !(24.0..=1500.0).contains(&each) {
            continue;
        }
        let mean = gaps.iter().sum::<f64>() / gaps.len() as f64;
        let spread = (gaps.iter().map(|g| (g - mean) * (g - mean)).sum::<f64>() / gaps.len() as f64).sqrt() / mean;
        let this = (spread, -each, what);
        if best.is_none_or(|b| this < b) {
            best = Some(this);
        }
    }
    best.map(|b| b.2)
}

fn marked(out: &mut Vec<u8>, data: &[u8]) {
    out.extend(data.iter().map(|&c| if c == b'\n' { BREAK } else { c }));
}

/// The text with its own breaks marked and a break behind every record.
fn broken(data: &[u8], end: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(data.len() + data.len() / 16).ok()?;
    let mut done = 0;
    find_all(data, end, |at| {
        marked(&mut out, &data[done..at + end.len()]);
        out.push(b'\n');
        done = at + end.len();
    });
    marked(&mut out, &data[done..]);
    Some(out)
}

/// Another form of the content of an opened stream.
pub struct Form {
    pub kind: u64,
    pub bytes: Vec<u8>,
    /// About how many packed bytes it saves.
    pub saved: usize,
}

/// The one place where a form is chosen and applied: `size` is about what the packer makes of a sample. A sheet is split
/// by the parser of its XML (`super::sheet`); what that does not take, and other text without usable lines, has its
/// lines turned into columns.
pub fn turn(data: &[u8], mut size: impl FnMut(&[u8]) -> Option<usize>) -> Option<Form> {
    if data.len() as u64 > super::pictures::MOST_PICTURE {
        return None;
    }
    // the group has room for the content as it is
    if let Some(bytes) = sheet::turn(data).filter(|b| b.len() <= data.len()) {
        let mut scaled = |all: &[u8]| {
            let sample: Vec<u8> = stretches(all).concat();
            Some((size(&sample)? as u128 * all.len() as u128 / sample.len() as u128) as usize)
        };
        let (new, old) = (scaled(&bytes)?, scaled(data)?);
        if new * 10 < old * 9 {
            return Some(Form { kind: sheet::KIND, bytes, saved: old - new });
        }
    }
    let (bytes, saved) = turn_lines(data, size)?;
    Some(Form { kind: KIND, bytes, saved })
}

/// The lines of text without usable lines turned into columns, if `size` says that the form is at least a fifth smaller.
/// A smaller margin lets through forms that grow the file as a whole.
fn turn_lines(data: &[u8], mut size: impl FnMut(&[u8]) -> Option<usize>) -> Option<(Vec<u8>, usize)> {
    if data.len() < LEAST {
        return None;
    }
    // 0 is binary
    if data.iter().any(|&c| c <= BREAK) {
        return None;
    }
    // lines that the filter for whole files can use stay as they are
    let lines = data.iter().filter(|&&c| c == b'\n').count() + 1;
    if lines >= 16 && data.len() / lines <= 2000 {
        return None;
    }
    let end = record_end(data)?;
    let sample: Vec<u8> = stretches(data).concat();
    let turned = shape::forward(&broken(&sample, end)?, shape::Mode::Numbers)?;
    let (new, old) = (size(&turned)?, size(&sample)?);
    if new * 5 >= old * 4 {
        return None;
    }
    let saved = ((old - new) as u128 * data.len() as u128 / sample.len() as u128) as usize;
    let whole = shape::forward(&broken(data, end)?, shape::Mode::Numbers)?;
    // the group has room for the content as it is, and it has to give the same bytes again
    (whole.len() <= data.len() && unturn(&whole, data.len() as u64)?[..] == *data).then_some((whole, saved))
}

/// The `raw` bytes of the content again.
pub fn unturn(stored: &[u8], raw: u64) -> Option<Buffer<u8>> {
    let raw = usize::try_from(raw).ok().filter(|&n| n as u64 <= super::pictures::MOST_PICTURE)?;
    // a break behind every byte at most
    let text = shape::inverse(stored, shape::Mode::Numbers, raw.checked_mul(2)?)?;
    let mut out = Buffer::<u8>::with_size(raw);
    let mut at = 0usize;
    for line in text.split(|&c| c == b'\n') {
        let to = out.get_mut(at..at.checked_add(line.len())?)?;
        to.copy_from_slice(line);
        at += line.len();
    }
    if at != raw {
        return None;
    }
    out.iter_mut().for_each(|c| *c = if *c == BREAK { b'\n' } else { *c });
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_and_refuses() {
        let mut data = b"<?xml version=\"1.0\"?>\r\n<sheet>".to_vec();
        for i in 0..3000 {
            data.extend(format!("<row r=\"{i}\"><c r=\"A{i}\"><v>{}</v></c></row>", i * 7 % 101).bytes());
        }
        data.extend_from_slice(b"</sheet>\n");
        let stored = turn(&data, |s| Some(if s.starts_with(b"<") { 1000 } else { 100 })).unwrap().bytes;
        assert!(unturn(&stored, data.len() as u64).unwrap()[..] == data[..]);
        for raw in [0, data.len() as u64 - 1, data.len() as u64 + 1] {
            assert!(unturn(&stored, raw).is_none());
        }
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..20_000 {
            let mut bad = stored.clone();
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let at = seed as usize % bad.len();
            match seed >> 62 {
                0 => bad.truncate(at),
                1 => bad.insert(at, b'9'),
                _ => bad[at] = (seed >> 32) as u8,
            }
            let _ = unturn(&bad, data.len() as u64);
        }
        assert!(turn(&data, |_| Some(100)).is_none());
        data[100] = 1;
        assert!(turn(&data, |_| Some(1)).is_none());
    }
}
