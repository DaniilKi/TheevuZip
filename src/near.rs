//! Near copies of pictures: the same compressed data under other metadata, or cut short. Once the longest of them has
//! gone to the picture coder, matching in the chunk's content could not see them, so they are found first: pieces cut by
//! content, and a picture half of whose bytes lie in pieces of a longer one is kept as its differences from that one.
//! A group whose differences are not small is not coded at all, so its matching is as it would be without the coder.
use std::collections::HashMap;

use furl_linux::base::hash::hash_leaf;
use furl_linux::base::pool::{Pool, Priority};

use super::share::{number, put_number};

/// The differences of all of a group together may be this part of its longest picture: the coder saves about a fifth.
const WORTH: usize = 8;
/// A copy shorter than this is not worth its two numbers.
const SHORTEST: usize = 32;

pub struct Near {
    /// What the coder and the near copies are made of, in place order.
    pub spans: Vec<(usize, usize)>,
    /// For a near copy: the span of the one it is like, its differences, and its group.
    pub what: Vec<Option<(usize, Vec<u8>, usize)>>,
    /// A span whose group is left alone.
    pub left: Vec<bool>,
    /// By group: left in the ordinary content.
    pub out: Vec<bool>,
}

/// Hashes and lengths of pieces that the content cuts, about 1 KiB each.
fn pieces(data: &[u8]) -> Vec<(u64, u32)> {
    let mut out = Vec::new();
    let (mut from, mut h) = (0, 0u32);
    for (i, &b) in data.iter().enumerate() {
        // each byte's effect has left after 32 more
        h = (h << 1).wrapping_add((u32::from(b) + 1).wrapping_mul(0x9E37_79B1).rotate_left(u32::from(b) % 31));
        let n = i + 1 - from;
        if (n >= 256 && h >> 22 == 0) || n >= 4096 || i + 1 == data.len() {
            out.push((hash_leaf(&data[from..=i], 0), n as u32));
            from = i + 1;
        }
    }
    out
}

fn eight(d: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(d[at..at + 8].try_into().unwrap())
}

/// `data` as stretches of `base` and bytes of its own, or nothing if its own bytes are more than `most`.
/// Parts: (own length, own bytes, copy length, and if that is not 0, where in `base`).
pub fn delta(base: &[u8], data: &[u8], most: usize) -> Option<Vec<u8>> {
    let mut at = HashMap::new();
    let mut i = 0;
    while i + 8 <= base.len() {
        at.entry(eight(base, i)).or_insert(i);
        i += 8;
    }
    let mut out = Vec::new();
    let (mut own, mut from, mut i) = (0, 0, 0);
    while i + 8 <= data.len() {
        if let Some(&b) = at.get(&eight(data, i)) {
            let ahead = data[i..].iter().zip(&base[b..]).take_while(|(x, y)| x == y).count();
            let back = data[from..i].iter().rev().zip(base[..b].iter().rev()).take_while(|(x, y)| x == y).count();
            if ahead + back >= SHORTEST {
                let start = i - back;
                own += start - from;
                put_number(&mut out, (start - from) as u64);
                out.extend_from_slice(&data[from..start]);
                put_number(&mut out, (ahead + back) as u64);
                put_number(&mut out, (b - back) as u64);
                i += ahead;
                from = i;
                continue;
            }
        }
        i += 1;
        if own + (i - from) > most + 64 {
            return None;
        }
    }
    if from < data.len() {
        own += data.len() - from;
        put_number(&mut out, (data.len() - from) as u64);
        out.extend_from_slice(&data[from..]);
        put_number(&mut out, 0);
    }
    (own <= most && out.len() < data.len()).then_some(out)
}

/// The picture of `len` bytes that `delta` makes of `base`, or nothing if the two do not fit.
pub fn apply(base: &[u8], mut delta: &[u8], len: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(len).ok()?;
    while out.len() < len {
        let own = usize::try_from(number(&mut delta)?).ok()?;
        if own > len - out.len() {
            return None;
        }
        let (bytes, rest) = delta.split_at_checked(own)?;
        out.extend_from_slice(bytes);
        delta = rest;
        let n = usize::try_from(number(&mut delta)?).ok()?;
        if n > len - out.len() || (n == 0 && own == 0) {
            return None;
        }
        if n != 0 {
            let b = usize::try_from(number(&mut delta)?).ok()?;
            out.extend_from_slice(base.get(b..b.checked_add(n)?)?);
        }
    }
    delta.is_empty().then_some(out)
}

/// `spans`: whole pictures; `others`: files that begin like one and are not. The longest whole picture of a kind is the
/// one the others are compared with.
pub fn find(chunk: &[u8], spans: &[(usize, usize)], others: &[(usize, usize)], pool: &Pool) -> Result<Near, String> {
    let all: Vec<(usize, usize, bool)> =
        spans.iter().map(|&(a, b)| (a, b, true)).chain(others.iter().map(|&(a, b)| (a, b, false))).collect();
    let gave_up = || "the picture coder gave up".to_string();
    let mut cut: Vec<Vec<(u64, u32)>> = vec![Vec::new(); all.len()];
    if all.len() > 1 {
        pool.each_of(&mut cut, Priority::Urgent, |i, c| {
            *c = pieces(&chunk[all[i].0..all[i].1]);
            Ok(())
        })
        .map_err(|_| gave_up())?;
    }
    // whole ones first, the longest first
    let mut order: Vec<usize> = (0..all.len()).collect();
    order.sort_by_key(|&i| (!all[i].2, std::cmp::Reverse(all[i].1 - all[i].0), all[i].0));
    let mut owner: HashMap<u64, usize> = HashMap::new();
    let mut like: Vec<Option<usize>> = vec![None; all.len()];
    for &i in &order {
        let (a, b, whole) = all[i];
        let mut shared: HashMap<usize, usize> = HashMap::new();
        for (h, n) in &cut[i] {
            if let Some(&o) = owner.get(h) {
                *shared.entry(o).or_insert(0) += *n as usize;
            }
        }
        let best = shared.iter().max_by_key(|&(&o, &n)| (n, std::cmp::Reverse(o))).map(|(&o, &n)| (o, n));
        match best {
            Some((o, n)) if 2 * n >= b - a => {
                let (x, y, _) = all[o];
                // equal bytes are the coder's own business
                if chunk[x..y] != chunk[a..b] {
                    like[i] = Some(o);
                }
            }
            _ if whole => {
                for (h, _) in &cut[i] {
                    owner.entry(*h).or_insert(i);
                }
            }
            _ => {}
        }
    }
    // the differences, and what they come to in each group
    let mut deltas: Vec<Option<Vec<u8>>> = vec![None; all.len()];
    if like.iter().any(Option::is_some) {
        pool.each_of(&mut deltas, Priority::Urgent, |i, d| {
            if let Some(o) = like[i] {
                let base = &chunk[all[o].0..all[o].1];
                *d = delta(base, &chunk[all[i].0..all[i].1], base.len() / WORTH);
            }
            Ok(())
        })
        .map_err(|_| gave_up())?;
    }
    let mut spent = vec![0usize; all.len()];
    let mut out = vec![false; all.len()];
    for i in 0..all.len() {
        if let Some(o) = like[i] {
            match &deltas[i] {
                Some(d) => spent[o] += d.len(),
                None => out[o] = true,
            }
        }
    }
    for o in 0..all.len() {
        out[o] |= spent[o] > (all[o].1 - all[o].0) / WORTH;
    }
    // what is kept: every whole picture and every near copy, in place order, none inside another
    let mut kept: Vec<usize> = (0..all.len()).filter(|&i| all[i].2 || like[i].is_some()).collect();
    kept.sort_by_key(|&i| (all[i].0, std::cmp::Reverse(all[i].1)));
    let mut end = 0;
    kept.retain(|&i| {
        let fits = all[i].0 >= end;
        if fits {
            end = all[i].1;
        }
        fits
    });
    let mut number_of = vec![usize::MAX; all.len()];
    for (n, &i) in kept.iter().enumerate() {
        number_of[i] = n;
    }
    let left = kept.iter().map(|&i| out[i]).collect();
    let what = kept
        .iter()
        .map(|&i| {
            let o = like[i]?;
            Some((number_of[o], deltas[i].take().unwrap_or_default(), o))
        })
        .collect();
    Ok(Near { spans: kept.iter().map(|&i| (all[i].0, all[i].1)).collect(), what, left, out })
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
    fn differences_make_the_copy_and_damage_is_refused() {
        let base = noise(40_000, 3);
        let mut edited = base.clone();
        edited.splice(20..40, noise(33, 5));
        edited.truncate(30_000);
        let d = delta(&base, &edited, base.len() / WORTH).unwrap();
        assert!(d.len() < 100);
        assert_eq!(apply(&base, &d, edited.len()), Some(edited.clone()));
        assert!(delta(&base, &noise(30_000, 9), base.len() / WORTH).is_none());
        let mut seed = 1u64;
        for i in 0..3000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let mut bad = d.clone();
            let k = (seed >> 33) as usize % d.len();
            match i % 3 {
                0 => bad[k] ^= 1 << (seed % 8),
                1 => bad.truncate(k),
                _ => bad[k] = (seed >> 11) as u8,
            }
            assert!(apply(&base, &bad, edited.len()).is_none_or(|x| x.len() == edited.len()));
        }
    }
}
