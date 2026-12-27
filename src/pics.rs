//! JPEG pictures, stored by themselves in a form about a fifth smaller, found whole files and inside other files.
//! The coder is the photo-module (Microsoft's Lepton port, borrowed); it gives a frame only after it has unpacked
//! it and compared. What it does not take stays in the chunk's ordinary content.
//! Near copies of a picture (other metadata, cut short) are found before the coder sees them: the longest of a group is
//! coded, the others are kept as their differences from it (see near.rs).
use std::collections::HashMap;
use std::sync::Mutex;

use furl_linux::base::pool::{Pool, Priority};

use super::near;
use super::raws;
use super::share::{Ref, number, put_number};

/// Pictures worked on together need about this much at most (one picture alone may need more).
pub const BATCH: usize = 384 << 20;
/// The shortest picture the scan reports, and the longest the coder takes.
pub const LEAST: usize = 256;
pub const MOST: usize = 128 << 20;

/// Bytes [at, at+len) of a chunk, kept apart.
pub struct Pic {
    pub at: u64,
    pub len: u64,
    pub what: What,
}
pub enum What {
    /// The bytes themselves: a stretch that does not shrink (see stored.rs). As long as what it stands for.
    Raw(Vec<u8>),
    Frame(Vec<u8>),
    /// The same bytes as an earlier picture of this chunk.
    Same(usize),
    /// A near copy of another picture of this chunk: how to make it from that one's bytes.
    Near(usize, Vec<u8>),
    /// The first of several stretches that one frame stands for; the others are `Part`s of it, in place order.
    Many(Vec<u8>),
    Part(usize),
}

/// Roughly what coding one picture takes: its coefficients, two bytes a sample, and buffers around the bytes.
fn need(jpeg: &[u8]) -> usize {
    // the frame header: FF C0..C2, length, precision, height, width, components
    let mut i = 2;
    while i + 10 <= jpeg.len() && jpeg[i] == 0xff {
        let (mark, len) = (jpeg[i + 1], usize::from(jpeg[i + 2]) << 8 | usize::from(jpeg[i + 3]));
        if (0xc0..=0xc2).contains(&mark) {
            let side = |k: usize| usize::from(jpeg[i + k]) << 8 | usize::from(jpeg[i + k + 1]);
            let samples = side(5) * side(7) * usize::from(jpeg[i + 9]).min(4);
            return (2 * samples).min(384 << 20) + 4 * jpeg.len() + (8 << 20);
        }
        if mark == 0xda || len < 2 {
            break;
        }
        i += 2 + len;
    }
    32 * jpeg.len() + (8 << 20)
}

/// Calls work(k) for k in 0..needs.len() on the pool, in batches that stay within BATCH.
fn in_batches<T: Send>(pool: &Pool, needs: &[usize], work: impl Fn(usize) -> T + Sync) -> Result<Vec<T>, String> {
    let done: Vec<Mutex<Option<T>>> = needs.iter().map(|_| Mutex::new(None)).collect();
    let mut first = 0;
    while first < needs.len() {
        let (mut last, mut sum) = (first + 1, needs[first]);
        while last < needs.len() && sum + needs[last] <= BATCH {
            sum += needs[last];
            last += 1;
        }
        pool.each(last - first, Priority::Urgent, |i| {
            let r = work(first + i);
            if let Ok(mut slot) = done[first + i].lock() {
                *slot = Some(r);
            }
            Ok(())
        })
        .map_err(|_| "the picture coder gave up".to_string())?;
        first = last;
    }
    done.into_iter()
        .map(|x| x.into_inner().ok().flatten().ok_or_else(|| "the picture coder gave up".into()))
        .collect()
}

/// The pictures of a chunk whose files lie at `files`, leaving what `refs` already covers. Depends on these only.
pub fn find(chunk: &[u8], files: &[(usize, usize)], refs: &[Ref], jpegs: bool, pool: &Pool) -> Result<Vec<Pic>, String> {
    // raw samples first: what the other coder takes must not lie in them
    let raws = raws::find(chunk, files, refs, pool)?;
    let files = if jpegs { files } else { &[] };
    // `spans`: what the coder can take. `others`: files that begin as a JPEG and are not one whole, as cut copies are.
    let (mut spans, mut others) = (Vec::new(), Vec::new());
    let threads = pool.size();
    let free = |from: u64, to: u64| {
        let i = refs.partition_point(|r| r.at + r.len <= from);
        let k = raws.partition_point(|p| p.at + p.len <= from);
        refs.get(i).is_none_or(|r| r.at >= to) && raws.get(k).is_none_or(|p| p.at >= to)
    };
    for &(a, b) in files {
        // the scan walks the file on one thread; most files that are not pictures have no start of one at all
        if !super::stored::holds(&chunk[a..b], &[0xff, 0xd8, 0xff], |_| true, threads) {
            continue;
        }
        let mut whole = false;
        for p in photo_module::split(&chunk[a..b]) {
            if !p.jpeg || p.end - p.start > MOST {
                continue;
            }
            whole |= p.start == 0;
            if free((a + p.start) as u64, (a + p.end) as u64) {
                spans.push((a + p.start, a + p.end));
            }
        }
        let begins = chunk[a..b].starts_with(&[0xff, 0xd8, 0xff]) && (LEAST..=MOST).contains(&(b - a));
        if !whole && begins && free(a as u64, b as u64) {
            others.push((a, b));
        }
    }
    // which of them are near copies, and of what; a span inside a near copy goes with it
    let near = near::find(chunk, &spans, &others, pool)?;
    let spans = near.spans;
    let mut seen: HashMap<&[u8], usize> = HashMap::new();
    let mut first = Vec::new(); // spans to be coded
    let same: Vec<Option<usize>> = spans
        .iter()
        .enumerate()
        .map(|(i, &(a, b))| {
            let was = *seen.entry(&chunk[a..b]).or_insert(i);
            (was != i).then_some(was)
        })
        .collect();
    for (i, s) in same.iter().enumerate() {
        if s.is_none() && near.what[i].is_none() && !near.left[i] {
            first.push(i);
        }
    }
    let needs: Vec<usize> = first.iter().map(|&i| need(&chunk[spans[i].0..spans[i].1])).collect();
    let frames = in_batches(pool, &needs, |k| {
        let (a, b) = spans[first[k]];
        photo_module::pack(&chunk[a..b])
    })?;
    let mut frames = first.into_iter().zip(frames).collect::<HashMap<_, _>>();
    // span number -> picture number, for those taken
    let mut number_of = HashMap::new();
    let mut pics = Vec::new();
    // near copies: (picture number, span of the one it is like)
    let mut likes = Vec::new();
    for (i, &(a, b)) in spans.iter().enumerate() {
        // a group whose pictures are not all worth their differences stays in the ordinary content, all of it
        if let Some((base, delta, group)) = &near.what[i] {
            if !near.out[*group] {
                likes.push((pics.len(), *base));
                pics.push(Pic { at: a as u64, len: (b - a) as u64, what: What::Near(0, delta.clone()) });
            }
            continue;
        }
        if near.left[i] {
            continue;
        }
        let what = match same[i] {
            Some(was) => number_of.get(&was).map(|&n| What::Same(n)),
            None => frames.remove(&i).flatten().map(What::Frame),
        };
        if let Some(what) = what {
            number_of.insert(i, pics.len());
            pics.push(Pic { at: a as u64, len: (b - a) as u64, what });
        }
    }
    // the coder may have refused the one they are like: then they stay in the ordinary content too
    let mut gone = vec![false; pics.len()];
    for (n, base) in likes {
        match number_of.get(&base) {
            Some(&k) => {
                if let What::Near(to, _) = &mut pics[n].what {
                    *to = k;
                }
            }
            None => gone[n] = true,
        }
    }
    Ok(merge(drop_marked(pics, &gone), raws))
}

/// Two lists in place order, of stretches that do not overlap, as one; `Same` and `Near` point at numbers, which move.
fn merge(a: Vec<Pic>, b: Vec<Pic>) -> Vec<Pic> {
    let mut all = Vec::with_capacity(a.len() + b.len());
    let (mut moved_a, mut moved_b) = (Vec::with_capacity(a.len()), Vec::with_capacity(b.len()));
    let (mut a, mut b) = (a.into_iter().peekable(), b.into_iter().peekable());
    let mut from_b = Vec::new();
    loop {
        let second = match (a.peek(), b.peek()) {
            (None, None) => break,
            (Some(x), Some(y)) => y.at < x.at,
            (x, _) => x.is_none(),
        };
        let (list, moved) = if second { (&mut b, &mut moved_b) } else { (&mut a, &mut moved_a) };
        let Some(p) = list.next() else { break };
        moved.push(all.len());
        from_b.push(second);
        all.push(p);
    }
    for (p, second) in all.iter_mut().zip(from_b) {
        if let What::Same(k) | What::Near(k, _) | What::Part(k) = &mut p.what {
            *k = if second { moved_b[*k] } else { moved_a[*k] };
        }
    }
    all
}

/// The list without the marked near copies, and the numbers that others point at moved along.
fn drop_marked(pics: Vec<Pic>, gone: &[bool]) -> Vec<Pic> {
    let mut moved = Vec::with_capacity(pics.len());
    let mut n = 0;
    for &g in gone {
        moved.push(n);
        n += usize::from(!g);
    }
    let mut out = Vec::with_capacity(n);
    for (mut p, &gone) in pics.into_iter().zip(gone) {
        if gone {
            continue;
        }
        if let What::Same(k) | What::Near(k, _) | What::Part(k) = &mut p.what {
            *k = moved[*k];
        }
        out.push(p);
    }
    out
}

/// Adds the stretches of `keep` that neither a copy nor a picture covers, as they are.
pub fn add_raw(pics: Vec<Pic>, chunk: &[u8], keep: &[(u64, u64)], refs: &[Ref]) -> Vec<Pic> {
    if keep.is_empty() {
        return pics;
    }
    let mut taken: Vec<(u64, u64)> = refs.iter().map(|r| (r.at, r.at + r.len)).collect();
    taken.extend(pics.iter().map(|p| (p.at, p.at + p.len)));
    taken.sort_unstable();
    let mut raw = Vec::new();
    let mut k = 0;
    for &(mut from, len) in keep {
        let to = from + len;
        while taken.get(k).is_some_and(|t| t.1 <= from) {
            k += 1;
        }
        let mut j = k;
        while from < to {
            let next = taken.get(j).filter(|t| t.0 < to);
            let end = next.map_or(to, |t| t.0.max(from));
            if end - from >= LEAST as u64 {
                let bytes = chunk[from as usize..end as usize].to_vec();
                raw.push(Pic { at: from, len: end - from, what: What::Raw(bytes) });
            }
            let Some(t) = next else { break };
            from = from.max(t.1);
            j += 1;
        }
    }
    // one list by place; `Same` points at a number in the list, which moves
    let mut moved = Vec::with_capacity(pics.len());
    let mut all = Vec::with_capacity(pics.len() + raw.len());
    let mut raw = raw.into_iter().peekable();
    for p in pics {
        while let Some(r) = raw.next_if(|r| r.at < p.at) {
            all.push(r);
        }
        moved.push(all.len());
        all.push(p);
    }
    all.extend(raw);
    for p in &mut all {
        if let What::Same(k) | What::Near(k, _) | What::Part(k) = &mut p.what {
            *k = moved[*k];
        }
    }
    all
}

/// Columns: count, gaps, lengths, frame lengths (0: then how far back the same one is; 0 again: a near copy, then of
/// which one and how long its differences are), then the frames and differences.
pub fn write(pics: &[Pic]) -> Vec<u8> {
    let mut out = Vec::new();
    put_number(&mut out, pics.len() as u64);
    let mut end = 0;
    for p in pics {
        put_number(&mut out, p.at - end);
        end = p.at + p.len;
    }
    for p in pics {
        put_number(&mut out, p.len);
    }
    for (i, p) in pics.iter().enumerate() {
        match &p.what {
            What::Raw(f) | What::Frame(f) => put_number(&mut out, f.len() as u64),
            What::Same(k) => {
                put_number(&mut out, 0);
                put_number(&mut out, (i - k) as u64);
            }
            What::Near(k, d) => {
                for n in [0, 0, *k as u64, d.len() as u64] {
                    put_number(&mut out, n);
                }
            }
            // a part: differences of no length. The first of several: it names itself, and its frame length follows
            What::Part(k) => {
                for n in [0, 0, *k as u64, 0] {
                    put_number(&mut out, n);
                }
            }
            What::Many(f) => {
                for n in [0, 0, i as u64, f.len() as u64] {
                    put_number(&mut out, n);
                }
            }
        }
    }
    for p in pics {
        if let What::Frame(f) | What::Raw(f) | What::Near(_, f) | What::Many(f) = &p.what {
            out.extend_from_slice(f);
        }
    }
    out
}

/// Nothing unless the pictures lie in order inside a chunk of `size` bytes and every frame is where it says.
pub fn read(mut data: &[u8], size: u64) -> Option<Vec<Pic>> {
    let count = number(&mut data)?;
    if count > size / LEAST as u64 || count > data.len() as u64 {
        return None;
    }
    let mut pics: Vec<Pic> = (0..count).map(|_| Pic { at: 0, len: 0, what: What::Same(0) }).collect();
    for p in &mut pics {
        p.at = number(&mut data)?; // the gap, for now
    }
    let mut end = 0u64;
    for p in &mut pics {
        p.len = number(&mut data)?;
        p.at = p.at.checked_add(end)?;
        end = p.at.checked_add(p.len)?;
        if p.len < LEAST as u64 || p.len > MOST as u64 || end > size {
            return None;
        }
    }
    let mut lens = Vec::with_capacity(pics.len());
    for i in 0..pics.len() {
        let n = number(&mut data)?;
        if n == 0 {
            let back = usize::try_from(number(&mut data)?).ok()?;
            if back == 0 {
                let k = usize::try_from(number(&mut data)?).ok().filter(|&k| k < pics.len())?;
                let n = number(&mut data)?;
                if k == i {
                    if n == 0 || n > size {
                        return None;
                    }
                    pics[i].what = What::Many(Vec::new());
                    lens.push(n as usize);
                    continue;
                }
                if n == 0 {
                    if k > i || !matches!(pics[k].what, What::Many(_)) {
                        return None;
                    }
                    pics[i].what = What::Part(k);
                    lens.push(0);
                    continue;
                }
                if n >= pics[i].len {
                    return None;
                }
                pics[i].what = What::Near(k, Vec::new());
                lens.push(n as usize);
                continue;
            }
            let k = i.checked_sub(back).filter(|&k| k < i)?;
            if !matches!(pics[k].what, What::Frame(_) | What::Many(_) | What::Part(_)) || pics[k].len != pics[i].len {
                return None;
            }
            pics[i].what = What::Same(k);
            lens.push(0);
        } else {
            if n > pics[i].len {
                return None;
            }
            // a frame is always shorter than its picture
            pics[i].what = if n == pics[i].len { What::Raw(Vec::new()) } else { What::Frame(Vec::new()) };
            lens.push(n as usize);
        }
    }
    for (p, n) in pics.iter_mut().zip(lens) {
        if let What::Frame(f) | What::Raw(f) | What::Near(_, f) | What::Many(f) = &mut p.what {
            let (frame, rest) = data.split_at_checked(n)?;
            *f = frame.to_vec();
            data = rest;
        }
    }
    let whole = |k: usize| matches!(pics[k].what, What::Frame(_) | What::Many(_) | What::Part(_));
    if pics.iter().any(|p| matches!(p.what, What::Near(k, _) if !whole(k))) {
        return None;
    }
    // a frame of several stretches is shorter than all of them together
    for (i, p) in pics.iter().enumerate() {
        if let What::Many(f) = &p.what {
            let parts = pics.iter().filter(|q| matches!(q.what, What::Part(k) if k == i));
            if f.len() as u64 >= p.len + parts.map(|q| q.len).sum::<u64>() {
                return None;
            }
        }
    }
    data.is_empty().then_some(pics)
}

/// Turns every frame back into its picture.
pub fn unpack(pics: &mut [Pic], pool: &Pool) -> Result<(), String> {
    let needs: Vec<usize> = pics
        .iter()
        .map(|p| match &p.what {
            What::Frame(f) if !raws::is_frame(f) => 32 * p.len as usize + (8 << 20),
            What::Frame(_) | What::Raw(_) | What::Same(_) | What::Near(..) | What::Many(_) | What::Part(_) => 0,
        })
        .collect();
    let whole = in_batches(pool, &needs, |i| match &pics[i].what {
        What::Frame(f) if !raws::is_frame(f) => {
            let len = pics[i].len as usize;
            photo_module::unpack(f, len).ok().filter(|x| x.len() == len)
        }
        What::Frame(_) | What::Raw(_) | What::Same(_) | What::Near(..) | What::Many(_) | What::Part(_) => Some(Vec::new()),
    })?;
    for (p, w) in pics.iter_mut().zip(whole) {
        let len = p.len as usize;
        if let What::Frame(f) = &mut p.what {
            // raw photos one at a time, outside the batches
            *f = if raws::is_frame(f) { raws::unpack(f, len, pool)? } else { w.ok_or("a picture is damaged")? };
        }
    }
    // frames of several stretches: decoded once and dealt out in place order
    for i in 0..pics.len() {
        if !matches!(pics[i].what, What::Many(_)) {
            continue;
        }
        let parts: Vec<usize> =
            (i..pics.len()).filter(|&j| j == i || matches!(pics[j].what, What::Part(k) if k == i)).collect();
        let total: usize = parts.iter().map(|&j| pics[j].len as usize).sum();
        let What::Many(frame) = &pics[i].what else { continue };
        let joined = raws::unpack(frame, total, pool)?;
        let mut from = 0;
        for j in parts {
            let to = from + pics[j].len as usize;
            pics[j].what = What::Raw(joined[from..to].to_vec());
            from = to;
        }
    }
    if pics.iter().any(|p| matches!(p.what, What::Part(_))) {
        return Err("a picture is missing".into());
    }
    // near copies, from the pictures just decoded
    for i in 0..pics.len() {
        let made = match &pics[i].what {
            What::Near(k, delta) => match &pics[*k].what {
                What::Frame(base) | What::Raw(base) => near::apply(base, delta, pics[i].len as usize).ok_or("a picture is damaged")?,
                _ => return Err("a picture is missing".into()),
            },
            _ => continue,
        };
        pics[i].what = What::Raw(made);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_picture_lists() {
        let pics = [
            Pic { at: 3, len: 300, what: What::Frame(vec![7; 40]) },
            Pic { at: 303, len: 1000, what: What::Frame((0..90).collect()) },
            Pic { at: 2000, len: 300, what: What::Same(0) },
            Pic { at: 2300, len: 500, what: What::Near(1, vec![3; 30]) },
            Pic { at: 2800, len: 300, what: What::Many(vec![5; 400]) },
            Pic { at: 3100, len: 300, what: What::Part(4) },
            Pic { at: 3400, len: 300, what: What::Same(5) },
        ];
        let good = write(&pics);
        assert!(read(&good, 3700).is_some());
        assert!(read(&good, 3699).is_none(), "a picture past the end of the chunk");
        let pool = Pool::new(2).unwrap();
        let mut state = 1u64;
        let mut next = |n: usize| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 33) as usize % n
        };
        for i in 0..3000 {
            let mut bad = good.clone();
            match i % 3 {
                0 => bad[next(good.len())] ^= 1 << next(8),
                1 => bad.truncate(next(good.len())),
                _ => bad[next(24)] = next(256) as u8,
            }
            if let Some(mut list) = read(&bad, 3700) {
                let mut end = 0;
                for p in &list {
                    assert!(p.at >= end && p.at + p.len <= 3700);
                    end = p.at + p.len;
                }
                // none of these frames is one the coder wrote
                if list.iter().any(|p| matches!(p.what, What::Frame(_) | What::Many(_))) {
                    assert!(unpack(&mut list, &pool).is_err());
                }
            }
        }
    }
}
