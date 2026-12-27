//! Content cuts: where joined data holds big files of different kinds, text beside what is not text, each stretch is
//! packed by itself, as a group of its own, with its own lanes, blocks, dictionary and models. The files are known from tar headers or from a list of
//! starts that the caller has. Data with neither is never cut, and the result does not depend on the number of threads.
use core::ops::Range;

/// A file of at least this size may get a stretch of its own.
const BIG: usize = 1 << 20;
/// Stretches are at least this long, so that many small files never become many small blocks.
const LEAST: usize = 1 << 20;
/// Neighbours whose byte frequencies differ by less than this much (sum of differences, 0 to 2) stay together: they
/// may well repeat each other.
const ALIKE: f64 = 0.80;

/// The size in the header at `h`, if that is one.
fn member(h: &[u8]) -> Option<usize> {
    if &h[257..262] != b"ustar" {
        return None;
    }
    let octal = |f: &[u8]| {
        f.iter()
            .skip_while(|&&c| c == b' ')
            .take_while(|&&c| (b'0'..=b'7').contains(&c))
            .try_fold(0u64, |x, &c| x.checked_mul(8)?.checked_add(u64::from(c - b'0')))
    };
    let sum: u64 = h.iter().enumerate().map(|(i, &c)| if (148..156).contains(&i) { 32 } else { u64::from(c) }).sum();
    if octal(&h[148..156])? != sum {
        return None;
    }
    let s = &h[124..136];
    let size = if s[0] & 0x80 != 0 {
        s[1..].iter().try_fold(u64::from(s[0] & 0x7f), |x, &c| x.checked_mul(256)?.checked_add(u64::from(c)))?
    } else {
        octal(s)?
    };
    usize::try_from(size).ok()
}

fn counts(d: &[u8]) -> [u64; 256] {
    let mut n = [[0u64; 256]; 4];
    let (fours, rest) = d.as_chunks::<4>();
    for x in fours {
        for k in 0..4 {
            n[k][usize::from(x[k])] += 1;
        }
    }
    for &c in rest {
        n[0][usize::from(c)] += 1;
    }
    core::array::from_fn(|c| n[0][c] + n[1][c] + n[2][c] + n[3][c])
}

fn apart(a: &[u64; 256], b: &[u64; 256]) -> f64 {
    let (m, n) = (a.iter().sum::<u64>().max(1) as f64, b.iter().sum::<u64>().max(1) as f64);
    a.iter().zip(b).map(|(&x, &y)| (x as f64 / m - y as f64 / n).abs()).sum()
}

/// Control bytes other than tab and the line ends are what text does not have.
fn is_text(d: &[u8]) -> bool {
    let n = counts(d);
    (0..32).filter(|c| ![9, 10, 12, 13].contains(c)).map(|c| n[c]).sum::<u64>() < d.len() as u64 / 100
}

/// Hashes of windows that the content itself picks: of 64 bytes, about one in 4096, which tells of long repeats; and of
/// 16 bytes that are not mostly one value, about one in 256, which tells of files that share much in small pieces, as
/// builds of the same code do.
fn marks(d: &[u8]) -> [Vec<u64>; 2] {
    const GEAR: [u64; 256] = {
        let mut t = [0; 256];
        let mut i = 0;
        while i < 256 {
            let mut x = (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            x = (x ^ x >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x = (x ^ x >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
            t[i] = x ^ x >> 31;
            i += 1;
        }
        t
    };
    let (mut long, mut short) = (0u64, 0u64);
    let mut out: [Vec<u64>; 2] = Default::default();
    for (i, &c) in d.iter().enumerate() {
        long = (long << 1).wrapping_add(GEAR[usize::from(c)]);
        short = (short << 4).wrapping_add(GEAR[usize::from(c)]);
        if long >> 52 == 0 && i >= 64 {
            out[0].push(long);
        }
        if short >> 56 == 0 && i >= 16 {
            let mut seen = [false; 256];
            let new = d[i - 15..=i].iter().filter(|&&c| !core::mem::replace(&mut seen[usize::from(c)], true));
            if new.count() >= 6 {
                out[1].push(short);
            }
        }
    }
    for list in &mut out {
        list.sort_unstable();
        list.dedup();
    }
    out
}

/// Joins a stretch to an earlier one, and all between them, where much of it is found there, since a group cannot refer
/// to another group: more than a thirty-second of its long marks, or, where neither is text, more than a 256th of its
/// short ones. (Texts in one language share many short strings without gaining from each other.)
fn keep_repeats(data: &[u8], parts: Vec<Range<usize>>, threads: usize) -> Vec<Range<usize>> {
    if parts.len() < 2 {
        return parts;
    }
    // of each kind of mark: where it was first
    let mut seen: [std::collections::HashMap<u64, usize>; 2] = Default::default();
    let mut out: Vec<Range<usize>> = Vec::new();
    // looking takes the time, and every stretch can be looked at by itself
    let found: Vec<std::sync::OnceLock<[Vec<u64>; 2]>> = parts.iter().map(|_| Default::default()).collect();
    let next = core::sync::atomic::AtomicUsize::new(0);
    let look = || {
        loop {
            let i = next.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            let Some(part) = parts.get(i) else { break };
            found[i].get_or_init(|| marks(&data[part.clone()]));
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..threads.min(parts.len()) {
            // one that does not start leaves its work to the others
            let _ = std::thread::Builder::new().spawn_scoped(scope, look);
        }
        look();
    });
    for (part, here) in parts.into_iter().zip(found) {
        let here = here.into_inner().unwrap_or_default();
        let text = is_text(&data[part.clone()]);
        // the earliest place that the stretch has much in common with
        let mut back = None;
        for (kind, share) in [32, 256].into_iter().enumerate() {
            if kind == 1 && text {
                break;
            }
            let mut shared = std::collections::BTreeMap::new();
            for m in &here[kind] {
                if let Some(&at) = seen[kind].get(m) {
                    *shared.entry(at).or_insert(0usize) += 1;
                }
            }
            let found = shared.iter().find(|&(_, &n)| n * share > here[kind].len()).map(|(&at, _)| at);
            back = [back, found].into_iter().flatten().min();
        }
        let [long, short] = here;
        for m in long {
            seen[0].entry(m).or_insert(part.start);
        }
        // nothing is compared with text by its short marks
        if !text {
            for m in short {
                seen[1].entry(m).or_insert(part.start);
            }
        }
        match back {
            Some(at) => {
                // everything from the stretch that holds `at` up to here becomes one
                while out.len() > 1 && out.last().is_some_and(|l| l.start > at) {
                    out.pop();
                }
                out.last_mut().expect("something came before").end = part.end;
            }
            None => out.push(part),
        }
    }
    out
}

/// The stretches to pack one by one, for data that may be a tar. They cover `data` in order; there is always one.
/// Up to `threads` threads look, with the same result for any number.
pub fn stretches(data: &[u8], threads: usize) -> Vec<Range<usize>> {
    let mut borders = Vec::new();
    let mut at = 0;
    while at + 512 <= data.len() {
        let Some(size) = member(&data[at..at + 512]) else { break };
        let Some(next) = size.checked_next_multiple_of(512).and_then(|s| s.checked_add(at + 512)) else { break };
        if next > data.len() {
            break;
        }
        if size >= BIG {
            borders.push(at);
            borders.push(next);
        }
        at = next;
    }
    join(data, borders, threads)
}

/// The same where the caller knows where every file begins. A file ends where the next one begins. Starts that are out
/// of order or past the end are passed over.
pub fn from_starts(data: &[u8], starts: &[usize], threads: usize) -> Vec<Range<usize>> {
    let mut borders = Vec::new();
    for (i, &start) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map_or(data.len(), |&e| e.min(data.len()));
        if end.checked_sub(start).is_some_and(|n| n >= BIG) {
            borders.push(start);
            borders.push(end);
        }
    }
    join(data, borders, threads)
}

fn join(data: &[u8], mut borders: Vec<usize>, threads: usize) -> Vec<Range<usize>> {
    borders.sort_unstable();
    borders.dedup();
    borders.retain(|&b| b > 0 && b < data.len());
    borders.push(data.len());

    let mut out: Vec<Range<usize>> = Vec::new();
    let mut begin = 0;
    let mut last_counts = [0; 256];
    let text = |c: &[u64; 256]| {
        let control: u64 = (0..32).filter(|c| ![9, 10, 12, 13].contains(c)).map(|i| c[i]).sum();
        control < c.iter().sum::<u64>() / 100
    };
    for end in borders {
        let here = counts(&data[begin..end]);
        match out.last_mut() {
            // too short on either side, both text or both not, or of a kind: together
            Some(last)
                if end - begin < LEAST
                    || last.len() < LEAST
                    || text(&last_counts) == text(&here)
                    || apart(&last_counts, &here) < ALIKE =>
            {
                last.end = end;
                last_counts.iter_mut().zip(here).for_each(|(a, b)| *a += b);
            }
            _ => {
                out.push(begin..end);
                last_counts = here;
            }
        }
        begin = end;
    }
    keep_repeats(data, out, threads)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, seed: u64, every: usize) -> Vec<u8> {
        let mut x = seed;
        (0..n)
            .map(|i| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                if every == 1 {
                    b"etaoin shrdlu\n"[(x >> 59) as usize % 14]
                } else if i % every == 0 {
                    (x >> 56) as u8
                } else {
                    0
                }
            })
            .collect()
    }

    fn covers(parts: &[Range<usize>], n: usize) {
        assert_eq!(parts.first().map(|p| p.start), Some(0));
        assert_eq!(parts.last().map(|p| p.end), Some(n));
        assert!(parts.windows(2).all(|w| w[0].end == w[1].start));
    }

    #[test]
    fn unlike_files_are_cut_and_repeats_are_not() {
        let (a, b) = (noise(3 << 19, 1, 1), noise(3 << 19, 2, 4));
        let ab = [a.clone(), b.clone()].concat();
        assert_eq!(from_starts(&ab, &[0, a.len()], 2), vec![0..a.len(), a.len()..ab.len()]);
        let aba = [a.clone(), b.clone(), a.clone()].concat();
        let parts = from_starts(&aba, &[0, a.len(), a.len() + b.len()], 2);
        covers(&parts, aba.len());
        assert_eq!(parts.len(), 1);
    }

    #[test]
    fn small_files_and_odd_lists() {
        let d = noise(5 << 20, 3, 1);
        let many: Vec<usize> = (0..d.len()).step_by(1000).collect();
        assert_eq!(from_starts(&d, &many, 2), vec![0..d.len()]);
        for starts in [&[][..], &[9 << 20, 1, usize::MAX, 0][..], &[usize::MAX, usize::MAX][..]] {
            covers(&from_starts(&d, starts, 2), d.len());
        }
        assert_eq!(stretches(&d, 2), vec![0..d.len()]);
        assert_eq!(stretches(&[], 2), vec![0..0]);
    }
}
