//! Content that no coder of ours can shrink is found by samples and kept as it is, and the threads that the folder work
//! itself (reading, writing, hashing, testing) is spread over. Integer arithmetic on fixed places only: the same
//! answer at every thread count and on every machine.
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Calls `work` once for each job, on up to `threads` threads, and gives the results in the order of the jobs.
pub fn each<J: Send, T: Send>(threads: usize, jobs: Vec<J>, work: impl Fn(J) -> T + Sync) -> Vec<T> {
    let threads = threads.min(16).min(jobs.len());
    if threads <= 1 {
        return jobs.into_iter().map(work).collect();
    }
    let n = jobs.len();
    let jobs: Vec<Mutex<Option<J>>> = jobs.into_iter().map(|j| Mutex::new(Some(j))).collect();
    let next = AtomicUsize::new(0);
    let done: Vec<Mutex<Option<T>>> = (0..n).map(|_| Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(i).and_then(|j| j.lock().ok()?.take()) else { break };
                    let r = work(job);
                    if let Ok(mut slot) = done[i].lock() {
                        *slot = Some(r);
                    }
                }
            });
        }
    });
    // a panic in `work` has already ended the scope with a panic
    done.into_iter().filter_map(|x| x.into_inner().ok().flatten()).collect()
}

const BLOCK: usize = 64 << 10;
const WINDOW: usize = 4 << 10;
const APART: usize = 16 << 10;
/// Sum of the squared byte counts of a window: about 69,600 for random bytes (deviation 360); text, tables and code
/// are far above this. A block is random if its windows average no more than MEAN and none is above MOST.
const MEAN: u32 = 72_300;
const MOST: u32 = 82_000;

/// The largest of the sums over the bytes and their differences at 1, 2 and 4 bytes; none if the window is surely not
/// random: a sum above MOST, or four bytes coming again more than by chance.
fn flatness(w: &[u8]) -> Option<u32> {
    let mut worst = 0;
    for stride in [0usize, 1, 2, 4] {
        let mut count = [0u32; 256];
        if stride == 0 {
            for &c in w {
                count[usize::from(c)] += 1;
            }
        } else {
            for (a, b) in w[stride..].iter().zip(w) {
                count[usize::from(a.wrapping_sub(*b))] += 1;
            }
        }
        worst = worst.max(count.iter().map(|&c| c * c).sum::<u32>());
        if worst > MOST {
            return None;
        }
    }
    let mut seen = [0u32; 4096];
    let mut again = 0;
    for x in w.windows(4) {
        let v = u32::from_le_bytes([x[0], x[1], x[2], x[3]]);
        let slot = &mut seen[(v.wrapping_mul(0x9E37_79B1) >> 20) as usize];
        again += u32::from(*slot == v);
        *slot = v;
    }
    (again < 40).then_some(worst)
}

fn random_block(b: &[u8]) -> bool {
    let last = b.len() - WINDOW;
    let (mut sum, mut n) = (0u64, 0u64);
    for at in (0..last).step_by(APART).chain([last]) {
        let Some(f) = flatness(&b[at..at + WINDOW]) else { return false };
        sum += u64::from(f);
        n += 1;
    }
    sum <= n * u64::from(MEAN)
}

/// Calls `hit(place)` for every place of `data` that holds `byte`, until it says yes.
fn any_at(data: &[u8], byte: u8, hit: impl Fn(usize) -> bool) -> bool {
    for (n, run) in data.chunks(64).enumerate() {
        if run.iter().fold(false, |any, &c| any | (c == byte)) {
            for (i, &c) in run.iter().enumerate() {
                if c == byte && hit(n * 64 + i) {
                    return true;
                }
            }
        }
    }
    false
}

/// Does `data` hold `what` (not empty) at a place where `then` agrees? Looked for on several threads.
pub fn holds(data: &[u8], what: &[u8], then: impl Fn(&[u8]) -> bool + Sync, threads: usize) -> bool {
    const PART: usize = 4 << 20;
    let parts: Vec<usize> = (0..data.len()).step_by(PART).collect();
    each(threads, parts, |from| {
        let part = &data[from..data.len().min(from + PART)];
        any_at(part, what[0], |i| data[from + i..].starts_with(what) && then(&data[from + i..]))
    })
    .contains(&true)
}

/// How far a stream is followed when nothing says how long it is. Deflate in documents and in ZIP members written as a
/// stream is rarely longer; a longer one would be cut, and then the codec could not make it again.
const REACH: usize = 16 << 20;

fn le(x: &[u8], at: usize, n: usize) -> usize {
    x.get(at..at + n).map_or(0, |b| b.iter().rev().fold(0, |v, &c| v << 8 | usize::from(c)))
}

/// The size a tar header just before `at` gives, if there is one there.
fn tar_member(data: &[u8], at: usize) -> Option<usize> {
    let h = data.get(at.checked_sub(512)?..at)?;
    if &h[257..262] != b"ustar" {
        return None;
    }
    let digits = h[124..136].iter().skip_while(|&&c| c == b' ').take_while(|c| (b'0'..=b'7').contains(c));
    Some(digits.fold(0, |v, &c| v * 8 + usize::from(c - b'0')))
}

/// Every place where `what` begins.
fn places(data: &[u8], what: &[u8], threads: usize) -> Vec<usize> {
    const PART: usize = 4 << 20;
    let parts: Vec<usize> = (0..data.len()).step_by(PART).collect();
    each(threads, parts, |from| {
        let part = &data[from..data.len().min(from + PART)];
        let found = Mutex::new(Vec::new());
        any_at(part, what[0], |i| {
            if data[from + i..].starts_with(what) && let Ok(mut f) = found.lock() {
                f.push(from + i);
            }
            false
        });
        found.into_inner().unwrap_or_default()
    })
    .concat()
}

/// The stretches (from, to) of a file that hold deflate streams the codec can make again, and so packs far better than
/// they look: gzip (a file, or a member of a tar), deflated ZIP members, PNG and PDF. Each as long as its own header
/// says; ordered and not overlapping.
fn deflate_stretches(data: &[u8], threads: usize) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    for at in (0..data.len()).step_by(512) {
        if data[at..].starts_with(&[0x1f, 0x8b, 8]) {
            // no length in the stream: the tar member, or else the rest of the file
            found.push((at, tar_member(data, at).map_or(data.len(), |n| at + n)));
        }
    }
    for at in places(data, b"PK\x03\x04", threads) {
        let x = &data[at..];
        if le(x, 8, 2) != 8 || le(x, 4, 2) > 63 || !(1..=1024).contains(&le(x, 26, 2)) {
            continue;
        }
        let packed = le(x, 18, 4);
        let known = le(x, 6, 2) & 8 == 0 && packed != 0 && packed != 0xffff_ffff;
        found.push((at, at + 30 + le(x, 26, 2) + le(x, 28, 2) + if known { packed } else { REACH }));
    }
    for at in places(data, b"\x89PNG\r\n\x1a\n", threads) {
        // chunk after chunk (length, name, content, check) to the one named IEND
        let mut end = at + 8;
        while let Some(head) = data.get(end..end + 8) {
            let n = head[..4].iter().fold(0, |v, &c| v << 8 | usize::from(c));
            end += 12 + n;
            if &head[4..] == b"IEND" || end - at > REACH {
                break;
            }
        }
        found.push((at, end.min(at + REACH)));
    }
    for at in places(data, b"/FlateDecode", threads) {
        let rest = &data[at..data.len().min(at + REACH)];
        let end = std::cell::Cell::new(None);
        any_at(rest, b'e', |i| {
            let hit = rest[i..].starts_with(b"endstream");
            if hit {
                end.set(Some(i));
            }
            hit
        });
        found.push((at, at + end.get().unwrap_or(REACH)));
    }
    found.sort_unstable();
    let mut joined: Vec<(usize, usize)> = Vec::new();
    for (a, b) in found {
        let b = b.min(data.len());
        match joined.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => joined.push((a, b)),
        }
    }
    joined
}

/// The stretches (start, length) of the files at `files` to be kept as they are. Not those holding one of `again`
/// (stretches that occur twice in the chunk: the codec stores them once). With `keep_deflate`, not those that touch a
/// deflate stream.
pub fn find(
    chunk: &[u8],
    files: &[(usize, usize)],
    again: &[(usize, usize)],
    keep_deflate: bool,
    threads: usize,
) -> Vec<(u64, u64)> {
    let mut again = again.to_vec();
    again.sort_unstable();
    // blocks of BLOCK bytes, the last of a file taking the rest; small files are left to the codec
    let mut blocks = Vec::new();
    for (file, &(a, b)) in files.iter().enumerate() {
        let n = (b - a) / BLOCK;
        for i in 0..n {
            let from = a + i * BLOCK;
            blocks.push((file, from, if i + 1 == n { b } else { from + BLOCK }));
        }
    }
    let random = each(threads, blocks.clone(), |(_, a, b)| random_block(&chunk[a..b]));
    let mut spans: Vec<(u64, u64)> = Vec::new();
    let (mut file_seen, mut deflate, mut d) = (usize::MAX, Vec::new(), 0);
    let mut k = 0;
    for ((file, a, b), random) in blocks.into_iter().zip(random) {
        if !random {
            continue;
        }
        let start = files[file].0;
        if file != file_seen {
            file_seen = file;
            d = 0;
            if keep_deflate {
                deflate = deflate_stretches(&chunk[start..files[file].1], threads);
            }
        }
        while deflate.get(d).is_some_and(|x| start + x.1 <= a) {
            d += 1;
        }
        while again.get(k).is_some_and(|x| x.0 + x.1 <= a) {
            k += 1;
        }
        if deflate.get(d).is_some_and(|x| start + x.0 < b) || again.get(k).is_some_and(|x| x.0 < b) {
            continue;
        }
        match spans.last_mut() {
            Some(s) if s.0 + s.1 == a as u64 && s.1 < 64 << 20 => s.1 += (b - a) as u64,
            _ => spans.push((a as u64, (b - a) as u64)),
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, mut x: u64) -> Vec<u8> {
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn random_is_told_from_the_rest() {
        let n = 1 << 20;
        let random = noise(n, 5);
        for t in [1, 2, 8] {
            assert_eq!(find(&random, &[(0, n)], &[], false, t), [(0, n as u64)]);
        }
        // counters, small steps, text and a repeated stretch are left to the codec
        let counters: Vec<u8> = (0..n as u32 / 4).flat_map(|i| (i.wrapping_mul(7919)).to_le_bytes()).collect();
        let walk: Vec<u8> = random
            .iter()
            .scan(0u8, |s, &c| {
                *s = s.wrapping_add(c & 3);
                Some(*s)
            })
            .collect();
        let text: Vec<u8> = random.iter().map(|&c| b"etaoin shrdlu"[usize::from(c) % 13]).collect();
        let repeated: Vec<u8> = random[..1000].iter().cycle().take(n).copied().collect();
        for (i, data) in [counters, walk, text, repeated].iter().enumerate() {
            assert_eq!(find(data, &[(0, data.len())], &[], false, 2), [], "kind {i}");
        }
        // text inside random bytes stays with the codec
        let mut mixed = random.clone();
        mixed[300_000..400_000].fill(b'x');
        let got = find(&mixed, &[(0, n)], &[], false, 2);
        let block = BLOCK as u64;
        assert!(got.iter().all(|s| s.0 + s.1 <= 300_000 + block || s.0 >= 400_000 - block));
        assert!(got.iter().map(|s| s.1).sum::<u64>() >= 800_000);
        // what occurs twice, small files, and files with deflate streams are not kept
        assert_eq!(find(&random, &[(0, n)], &[(0, n)], false, 2), []);
        assert_eq!(find(&random, &[(0, 1000)], &[], false, 2), []);
        let mut zip = random.clone();
        zip[700_000..700_010].copy_from_slice(b"PK\x03\x04\x14\0\0\0\x08\0");
        zip[700_010..700_030].fill(0);
        zip[700_026] = 5;
        // a ZIP member of unknown length is followed to the end of this short file; before it, all is kept
        let got = find(&zip, &[(0, n)], &[], true, 2);
        assert!(got.iter().all(|s| s.0 + s.1 <= 700_000) && got.iter().map(|s| s.1).sum::<u64>() >= 600_000, "{got:?}");
        assert!(find(&zip, &[(0, n)], &[], false, 2).iter().any(|s| s.0 + s.1 > 800_000));
        // one that says its length protects only that
        zip[700_000..700_030].fill(0);
        zip[700_000..700_010].copy_from_slice(b"PK\x03\x04\x14\0\0\0\x08\0");
        zip[700_018..700_022].copy_from_slice(&100_000u32.to_le_bytes());
        zip[700_026] = 5;
        let got = find(&zip, &[(0, n)], &[], true, 2);
        assert!(got.iter().any(|s| s.0 + s.1 == n as u64), "{got:?}");
        assert!(got.iter().all(|s| s.0 + s.1 <= 700_000 || s.0 >= 800_000), "{got:?}");
    }
}
