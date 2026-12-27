//! What the head of `driver.rs` promises, on changed and hand-made input. Run under a memory limit:
//! `ulimit -v 3000000; cargo test --release --lib contract -- --test-threads 1 --nocapture`
use super::*;
use crate::archive::index::Repeat;
use crate::base::bytes::ByteWriter;
use crate::base::heap::Roomy;

fn rnd(s: &mut u64) -> usize {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    (*s >> 3) as usize
}

fn quoted(rows: usize) -> Vec<u8> {
    let mut s = 7u64;
    let mut out = Vec::new();
    for i in 0..rows {
        let a = rnd(&mut s);
        let line = format!(
            "\"{a:016X}\",\"{i}\",\"{}\",\"2024-{:02}-{:02}\",\"{}\",\"N\",\"{}\",\"TOWN {}\"\n",
            a % 100_000, a % 12 + 1, a % 28 + 1, a % 7, a % 977, a % 31
        );
        out.extend_from_slice(line.as_bytes());
    }
    out
}

fn logs(rows: usize) -> Vec<u8> {
    (0..rows).flat_map(|i| format!("{i} node-{} took {}.5 ms code {}\n", i % 7, i * 37 % 911, i % 3).into_bytes()).collect()
}

fn prose(n: usize) -> Vec<u8> {
    let words = ["the ", "of ", "and ", "stone ", "river ", "a ", "went ", "over ", "it.\n", "was "];
    let mut s = 11u64;
    let mut out = Vec::with_capacity(n + 8);
    while out.len() < n {
        out.extend_from_slice(words[rnd(&mut s) % words.len()].as_bytes());
    }
    out.truncate(n);
    out
}

fn twice(n: usize) -> Vec<u8> {
    let mut out = prose(n / 2);
    let again = out.clone();
    out.extend_from_slice(&again);
    out
}

fn sealed_table(groups: &[Group], filtered: bool) -> u64 {
    table_sum(&table_bytes(groups), filtered)
}

fn copy_of(p: &Packed) -> Packed {
    Packed { groups: p.groups.clone(), payload: p.payload.clone(), ..*p }
}

/// The result is the content or there is none.
fn holds(r: Res<Vec<u8>>, data: &[u8], what: &str) -> bool {
    match r {
        Ok(back) => {
            assert!(back == data, "{what}: {} of {} bytes, or other ones", back.len(), data.len());
            true
        }
        Err(_) => false,
    }
}

/// Changes one field of a group table, as somebody might who writes one by hand.
fn change(groups: &mut Vec<Group>, s: &mut u64) {
    let n = groups.len();
    let value = |old: u64, s: &mut u64| match rnd(s) % 7 {
        0 => old.wrapping_add(1),
        1 => old.wrapping_sub(1),
        2 => old ^ 1 << (rnd(s) % 64),
        3 => 0,
        4 => u64::MAX,
        5 => (rnd(s) % (600 << 20)) as u64,
        _ => old * 2 + (rnd(s) % 100) as u64,
    };
    if n == 0 {
        return;
    }
    let i = rnd(s) % n;
    match rnd(s) % 12 {
        0 => groups[i].start = value(groups[i].start, s),
        1 => groups[i].raw_size = value(groups[i].raw_size, s),
        2 => groups[i].opened = value(groups[i].opened, s),
        3 => groups[i].held = value(groups[i].held, s),
        4 => groups[i].at = value(groups[i].at, s),
        5 => groups[i].size = value(groups[i].size, s),
        6 => _ = groups.remove(i),
        7 => {
            let g = groups[i].clone();
            groups.insert(i, g);
        }
        8 | 9 => {
            let m = groups[i].blocks.len();
            if m == 0 {
                return;
            }
            let b = &mut groups[i].blocks[rnd(s) % m];
            match rnd(s) % 4 {
                0 => b.size = value(b.size.into(), s) as u32,
                1 => b.check = value(b.check.into(), s) as u32,
                _ => {
                    let k = b.pieces.len();
                    if k == 0 {
                        return;
                    }
                    let p = &mut b.pieces[rnd(s) % k];
                    match rnd(s) % 5 {
                        0 => p.offset = value(p.offset, s),
                        1 => p.size = value(p.size.into(), s) as u32,
                        2 => p.transform ^= 1 << (rnd(s) % 8),
                        3 => p.coded = value(p.coded.into(), s) as u32,
                        _ => p.narrow = value(p.narrow.into(), s) as u32,
                    }
                }
            }
        }
        _ => {
            let m = groups[i].repeats.len();
            if m == 0 {
                groups[i].repeats.add_all(&[Repeat { to: (rnd(s) % 1000) as u64, from: 0, size: 8 }]);
                return;
            }
            let r = &mut groups[i].repeats[rnd(s) % m];
            match rnd(s) % 3 {
                0 => r.to = value(r.to, s),
                1 => r.from = value(r.from as u64, s) as i64,
                _ => r.size = value(r.size, s),
            }
        }
    }
}

/// 24,000 damaged group tables, 12,000 damaged blocks, mode and size.
#[test]
fn damaged_tables_and_blocks() {
    let pool = Pool::new(2).ok().unwrap();
    let mut s = 0x9e3779b97f4a7c15u64;
    let cases: [(Vec<u8>, Level); 6] = [
        (quoted(3_000), Level::Balanced),
        (quoted(800), Level::Fast),
        (logs(1_500), Level::Maximum),
        (prose(100_000), Level::Balanced),
        (twice(1 << 17), Level::Balanced),
        (twice(200_000), Level::Maximum),
    ];
    let (mut bytes_tried, mut hand_tried, mut forged_same) = (0, 0, 0);
    for (data, level) in &cases {
        let (p, mode) = pack_filtered(data, "t.txt", *level, &pool).ok().unwrap();
        let n = data.len();
        assert!(holds(unpack_filtered(&p, mode, n, &pool), data, "untouched"));
        let mut plain = ByteWriter::new();
        Index { level: *level, groups: p.groups.clone(), ..Default::default() }.serialize_groups(&mut plain, 3);
        let table = plain.data().to_vec();
        for round in 0..6000 {
            let mut q = copy_of(&p);
            match round % 3 {
                // the bytes of the table, the sums as they were
                0 => {
                    let mut t = table.clone();
                    for _ in 0..1 + rnd(&mut s) % 3 {
                        let at = rnd(&mut s) % t.len();
                        match rnd(&mut s) % 5 {
                            0 => t[at] ^= 1 << (rnd(&mut s) % 8),
                            1 => t[at] = rnd(&mut s) as u8,
                            2 => t[at] = t[at].wrapping_add(1),
                            3 => _ = t.remove(at),
                            _ => t.insert(at, rnd(&mut s) as u8),
                        }
                    }
                    let mut read = Index::default();
                    if read.parse_groups(&t, p.payload.len() as u64, 3).is_none() {
                        continue;
                    }
                    q.groups = read.groups;
                    bytes_tried += 1;
                    holds(unpack_filtered(&q, mode, n, &pool), data, "table bytes");
                }
                // fields by hand, the table sum as it was
                1 => {
                    change(&mut q.groups, &mut s);
                    hand_tried += 1;
                    holds(unpack_filtered(&q, mode, n, &pool), data, "fields");
                }
                // fields by hand and the table sum made to fit: only the checks and the content sum are left
                _ => {
                    for _ in 0..1 + rnd(&mut s) % 3 {
                        change(&mut q.groups, &mut s);
                    }
                    q.sums.table = sealed_table(&q.groups, q.filtered);
                    hand_tried += 1;
                    forged_same += u32::from(holds(unpack_filtered(&q, mode, n, &pool), data, "forged"));
                }
            }
        }
        for _ in 0..2000 {
            let mut q = copy_of(&p);
            let (mut m, mut size) = (mode, n);
            match rnd(&mut s) % 4 {
                0 | 1 => {
                    let at = rnd(&mut s) % q.payload.len();
                    q.payload[at] ^= 1 << (rnd(&mut s) % 8);
                }
                2 => {
                    use shape::Mode::*;
                    m = [None, Some(Numbers), Some(Quotes)][rnd(&mut s) % 3];
                    size = [n, n / 2, n * 2, n - 1, n + 1, 0][rnd(&mut s) % 6];
                }
                _ => {
                    q.sums.content ^= 1 << (rnd(&mut s) % 64);
                }
            }
            let ok = holds(unpack_filtered(&q, m, size, &pool), data, "block, mode or size");
            assert!(!ok || (m == mode && size == n && q.payload == p.payload && q.sums == p.sums));
            holds(unpack_at_most(&q, &pool, n as u64), data, "unpack_at_most");
        }
    }
    println!("tables: {bytes_tried} from damaged bytes, {hand_tried} by hand, {forged_same} forged ones harmless");
    assert!(bytes_tried + hand_tried >= 20_000);
}

/// Groups taken away, a larger size than the content.
#[test]
fn never_short() {
    let pool = Pool::new(2).ok().unwrap();
    for data in [prose(40 << 20), quoted(100_000)] {
        let (p, mode) = pack_filtered(&data, "t.txt", Level::Balanced, &pool).ok().unwrap();
        let g = p.groups.len();
        for keep in [0, 1, g / 2, g - 1].into_iter().filter(|&k| k < g) {
            let mut q = copy_of(&p);
            q.groups.truncate(keep);
            assert!(unpack_filtered(&q, mode, data.len(), &pool).is_err(), "{keep} of {g}");
            assert!(unpack(&q, &pool).is_err());
            q.sums.table = sealed_table(&q.groups, q.filtered);
            assert!(unpack_filtered(&q, mode, data.len(), &pool).is_err(), "forged, {keep} of {g}");
        }
        for size in [0, data.len() - 1, data.len() + 1, data.len() + 1000] {
            assert!(unpack_filtered(&p, mode, size, &pool).is_err(), "size {size}");
        }
    }
}

/// A small table that claims to have opened a lot.
#[test]
fn opened_counts_against_the_limit() {
    let pool = Pool::new(2).ok().unwrap();
    let small = pack(&prose(100), "t", Level::Fast, &pool).ok().unwrap();
    for n in [1usize, 2, 4, 6, 40] {
        let mut groups = Vec::new();
        let mut payload = Vec::new();
        let mut held = 0;
        for i in 0..n {
            let mut g = small.groups[0].clone();
            g.opened = (500 << 20) - 100;
            let mut cur = 100;
            while cur < g.raw_size + g.opened {
                let size = cur.min(g.raw_size + g.opened - cur);
                g.repeats.add_all(&[Repeat { to: cur, from: 0, size }]);
                cur += size;
            }
            (g.start, g.held, g.at) = (i as u64 * 100, held, payload.len() as u64);
            held += g.raw_size + g.opened;
            payload.extend_from_slice(&small.payload);
            groups.push(g);
        }
        let sums = Sums { content: 0, table: sealed_table(&groups, false) };
        let q = Packed { groups, payload, index_bytes: 0, filtered: false, sums };
        assert!(matches!(unpack_filtered(&q, None, n * 100, &pool), Err(Fault::Damaged)), "{n}");
        assert!(unpack_at_most(&q, &pool, n as u64 * 100).is_err(), "{n}");
    }
}

/// `stream` in the place of the turned data of a file of `size` bytes, with sums that fit.
fn turned_is(stream: &[u8], size: usize, pool: &Pool) -> Packed {
    let mut p = pack(stream, "t", Level::Fast, pool).ok().unwrap();
    p.filtered = true;
    p.sums = Sums { content: 0, table: sealed_table(&p.groups, true) };
    assert!(stream.len() as u64 <= most_turned(size), "{}", stream.len());
    p
}

/// Turned streams that would make the inverse list more than any memory holds.
#[test]
fn hostile_turned_streams() {
    let pool = Pool::new(2).ok().unwrap();
    use shape::Mode::*;
    let size = 64 << 20;
    let room = 4 * size + (1 << 16);
    let fill = |head: String, piece: &str| {
        let mut out = head.into_bytes();
        while out.len() + piece.len() <= room {
            out.extend_from_slice(piece.as_bytes());
        }
        out
    };
    // the most shapes and holes that the bounds let through, with no values behind them
    let widest = {
        let lines = size;
        let shapes = 64 + lines / 8;
        let mut out = format!("{lines}\n{shapes}\n").into_bytes();
        let each = size / shapes;
        for _ in 0..shapes {
            out.resize(out.len() + each, 1);
            out.push(b'\n');
        }
        for i in 0..lines {
            out.extend_from_slice(format!("{}\n", i % 3).as_bytes());
        }
        out
    };
    let streams = [
        ("ids", Numbers, fill(format!("{}\n1\nx\n", room / 2 - 16), "0\n")),
        ("shapes", Numbers, fill(format!("1\n{}\n", room - 100), "\n")),
        ("quotes", Quotes, fill(format!("{}\n", room / 8200), "4096\n")),
        ("widest", Numbers, widest),
    ];
    for (name, mode, stream) in streams {
        let p = turned_is(&stream, size, &pool);
        assert!(unpack_filtered(&p, Some(mode), size, &pool).is_err(), "{name}");
        // the caller's size is a lie of any height
        assert!(unpack_filtered(&p, Some(mode), usize::MAX / 2, &pool).is_err(), "{name}");
    }
}

/// 6,000 damaged filtered streams, through the whole library.
#[test]
fn damaged_filtered_streams() {
    let pool = Pool::new(2).ok().unwrap();
    use shape::Mode::*;
    let mut s = 0x1234_5678_9abc_def1u64;
    let (mut tried, mut same) = (0, 0);
    for (mode, data) in [(Quotes, quoted(300)), (Numbers, logs(400))] {
        let turned = shape::forward(&data, mode).unwrap();
        for _ in 0..3000 {
            let mut t = turned.clone();
            for _ in 0..1 + rnd(&mut s) % 4 {
                if t.is_empty() {
                    break;
                }
                let at = rnd(&mut s) % t.len().min(if rnd(&mut s) % 2 == 0 { 2000 } else { usize::MAX });
                match rnd(&mut s) % 5 {
                    0 => t[at] = b"0123456789\n\x01\"9"[rnd(&mut s) % 14],
                    1 => t.insert(at, b"9\n\x01\""[rnd(&mut s) % 4]),
                    2 => _ = t.remove(at),
                    3 => t.truncate(at.max(1)),
                    _ => _ = t.splice(at..at, *b"999999999").count(),
                }
            }
            if t.is_empty() {
                continue;
            }
            let mut p = turned_is(&t, data.len(), &pool);
            p.sums.content = content_sum(&data, &pool).ok().unwrap();
            tried += 1;
            same += u32::from(holds(unpack_filtered(&p, Some(mode), data.len(), &pool), &data, "stream"));
        }
    }
    println!("streams: {tried} tried, {same} of them still the file");
    assert!(tried >= 5000);
}

#[test]
fn container() {
    let pool = Pool::new(2).ok().unwrap();
    let mut s = 5u64;
    for (data, level) in [(quoted(400), Level::Balanced), (prose(20_000), Level::Fast), (Vec::new(), Level::Fast), (logs(300), Level::Maximum)] {
        let (p, mode) = pack_filtered(&data, "t.txt", level, &pool).ok().unwrap();
        let c = seal(&p, mode, data.len(), &pool).ok().unwrap();
        assert!(open(&c, data.len() as u64, &pool).ok().unwrap() == data);
        assert!(data.is_empty() || open(&c, data.len() as u64 - 1, &pool).is_err());
        for i in 0..c.len() {
            for flip in [1, 0x80, 0xff] {
                let mut bad = c.clone();
                bad[i] ^= flip;
                holds(open(&bad, data.len() as u64, &pool), &data, "container byte");
            }
        }
        for n in 0..c.len() {
            holds(open(&c[..n], data.len() as u64, &pool), &data, "cut container");
        }
        for _ in 0..500 {
            let noise: Vec<u8> = c[..8.min(c.len())].iter().copied().chain((0..rnd(&mut s) % 200).map(|_| rnd(&mut s) as u8)).collect();
            holds(open(&noise, 1 << 20, &pool), &data, "noise");
        }
        // said to know of pictures when it does not
        let mut pictured = c.clone();
        pictured[3] = FORMAT_PICTURES;
        holds(open(&pictured, data.len() as u64, &pool), &data, "format byte");
        let mut newer = c.clone();
        newer[3] = FORMAT_PICTURES + 1;
        assert!(matches!(open(&newer, 1 << 30, &pool), Err(Fault::Error(e)) if e.detail.contains("format")));
    }
}

/// Sums of content in groups that end inside a leaf, against one thread's.
#[test]
fn sums_over_leaf_borders() {
    let pool = Pool::new(2).ok().unwrap();
    let data = prose((5 << 20) + 12345);
    for cuts in [vec![0], vec![0, 1, 2], vec![0, HASH_LEAF - 1, HASH_LEAF, HASH_LEAF + 1], vec![0, 100, 3 << 20, (3 << 20) + 7]] {
        let p = pack_files(&data, &cuts, "x", Level::Fast, &pool).ok().unwrap();
        assert_eq!(p.sums.content, crate::base::hash::hash_bytes(&data));
        assert!(unpack(&p, &pool).ok().unwrap() == data, "{cuts:?}");
    }
    for n in [0, 1, HASH_LEAF - 1, HASH_LEAF, HASH_LEAF + 1, 3 * HASH_LEAF] {
        assert_eq!(content_sum(&data[..n], &pool).ok().unwrap(), crate::base::hash::hash_bytes(&data[..n]), "{n}");
    }
}

/// `FURL_FILE=path`: a file that holds much that is packed (the cap on what is opened must not stop it coming back).
#[test]
#[ignore]
fn file_comes_back() {
    let pool = Pool::new(2).ok().unwrap();
    let name = std::env::var("FURL_FILE").unwrap();
    let data = std::fs::read(&name).unwrap();
    for level in [Level::Fast, Level::Balanced, Level::Strong, Level::Maximum] {
        let (p, mode) = pack_filtered(&data, &name, level, &pool).ok().unwrap();
        println!("{level:?}: {} -> {}, opened {}", data.len(), p.size(), opened_of(&p.groups));
        let c = seal(&p, mode, data.len(), &pool).ok().unwrap();
        assert!(open(&c, data.len() as u64, &pool).ok().unwrap() == data);
    }
}

fn is_err<T>(r: Res<T>) -> bool {
    r.is_err()
}

/// Nothing behind the end, no table that the caller's limit does not allow, and `needs` says so as `open` does.
#[test]
fn bytes_behind_and_long_tables() {
    let pool = Pool::new(2).ok().unwrap();
    let data = prose(2000);
    let p = pack(&data, "t", Level::Fast, &pool).ok().unwrap();
    let file = seal(&p, None, data.len(), &pool).ok().unwrap();
    assert!(needs(&file, data.len() as u64, 2).ok().unwrap().total() <= memory_most(data.len() as u64, 2));
    let mut long = file.clone();
    long.resize(file.len() + (4 << 20), 7);
    assert!(is_err(open(&long, 1000_000, &pool)) && is_err(needs(&long, 1000_000, 2)));
    let mut q = copy_of(&p);
    q.payload.push(0);
    assert!(is_err(unpack_filtered(&q, None, data.len(), &pool)));
    // empty groups by the hundred thousand
    q.payload.clear();
    q.groups = (0..200_000).map(|_| Group::default()).collect();
    q.sums.table = sealed_table(&q.groups, false);
    let bomb = seal(&q, None, 0, &pool).ok().unwrap();
    assert!(is_err(open(&bomb, 100, &pool)) && is_err(needs(&bomb, 100, 2)));
    assert!(is_err(unpack_filtered(&q, None, 100, &pool)));
}

fn status(key: &str) -> u64 {
    let text = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = text.lines().find(|l| l.starts_with(key)).unwrap();
    line.split_whitespace().nth(1).unwrap().parse::<u64>().unwrap() << 10
}

/// What `open` took at its peak, and what `needs` had said.
fn peak_of(file: &[u8], limit: u64, pool: &Pool) -> Option<(u64, u64)> {
    let said = needs(file, limit, pool.size() as u32).ok()?.total();
    crate::base::memory::trim();
    let _ = std::fs::write("/proc/self/clear_refs", "5");
    let before = status("VmRSS");
    let _ = open(file, limit, pool);
    Some((status("VmHWM").saturating_sub(before), said))
}

/// Peaks against `needs`, over sound, damaged and made-up files at 1 and 8 threads. It measures the process, so it runs
/// alone: `cargo test --release --lib contract::peaks -- --ignored --nocapture`. FURL_FILE adds a file of yours.
#[test]
#[ignore]
fn peaks() {
    let pool = Pool::new(2).ok().unwrap();
    let mut inputs = vec![
        (quoted(30_000), Level::Balanced),
        (logs(12_000), Level::Maximum),
        (prose(600_000), Level::Balanced),
        (twice(3 << 20), Level::Balanced),
        (prose(40 << 20), Level::Fast),
        (twice(48 << 20), Level::Maximum),
    ];
    if let Ok(name) = std::env::var("FURL_FILE") {
        let data = std::fs::read(name).unwrap();
        inputs.extend([Level::Fast, Level::Balanced, Level::Strong, Level::Maximum].map(|l| (data.clone(), l)));
    }
    let packed: Vec<_> = inputs
        .iter()
        .map(|(data, level)| (data.len(), pack_filtered(data, "t.txt", *level, &pool).ok().unwrap()))
        .collect();
    for threads in [1, 8] {
        let pool = Pool::new(threads).ok().unwrap();
        let (mut s, mut ran, mut worst, mut largest) = (9u64, 0, 0f64, 0);
        for round in 0..1500 {
            let i = if round < packed.len() { round } else { rnd(&mut s) % 4 };
            let (size, (p, mode)) = (packed[i].0, (&packed[i].1.0, packed[i].1.1));
            let mut q = copy_of(p);
            if round >= packed.len() {
                if round % 3 == 0 {
                    change(&mut q.groups, &mut s);
                } else if let Some(b) = q.groups[0].blocks.first() {
                    let (at, n) = ((q.groups[0].at + b.at) as usize, b.size as usize);
                    let k = at + rnd(&mut s) % n.clamp(1, 24);
                    q.payload[k] = rnd(&mut s) as u8;
                    q.groups[0].blocks[0].check = hash_leaf(&q.payload[at..at + n], 0) as u32;
                }
                q.sums.table = sealed_table(&q.groups, q.filtered);
            }
            let Ok(file) = seal(&q, mode, size, &pool) else { continue };
            let Some((peak, said)) = peak_of(&file, size as u64, &pool) else { continue };
            assert!(peak <= said && said <= memory_most(size as u64, threads), "round {round}: {peak} of {said}");
            ran += 1;
            worst = f64::max(worst, peak as f64 / said as f64);
            largest = largest.max(peak);
        }
        println!("peaks threads={threads}: {ran} opened, largest {} MB, worst peak/needs {worst:.2}", largest >> 20);
    }
}

/// Text that brotli's coder takes: words, a table, one byte over and over, noise without zeros.
fn lone_sample(kind: usize, n: usize, s: &mut u64) -> Vec<u8> {
    let mut out = match kind {
        0 => prose(n),
        1 => logs(n / 20 + 1),
        2 => vec![b'x'; n],
        _ => (0..n).map(|_| (rnd(s) % 255 + 1) as u8).collect(),
    };
    out.truncate(n);
    out
}

/// A small text file alone: brotli's coder where that is smaller, the short container, its limits. The group-returning
/// call never takes it.
#[test]
fn lone_files() {
    let pool = Pool::new(2).ok().unwrap();
    let mut s = 3u64;
    let mut kept = 0;
    for n in [1, 2, 127, 128, 1000, 16383, 16384, 65535, 65536, 131056, 131057, lone::MOST - 16, lone::MOST - 1, lone::MOST] {
        for kind in 0..4 {
            let data = lone_sample(kind, n, &mut s);
            for level in [Level::Fast, Level::Balanced, Level::Strong, Level::Maximum] {
                let (p, mode) = pack_filtered(&data, "t.txt", level, &pool).ok().unwrap();
                assert!(!p.groups.is_empty(), "{n} {kind} {level:?}");
                assert!(would_restore(&p, mode, n).is_ok());
                assert!(unpack_filtered(&p, mode, n, &pool).ok().unwrap() == data);
                let c = pack_sealed(&data, "t.txt", level, &pool).ok().unwrap();
                assert!(c.len() <= seal(&p, mode, n, &pool).ok().unwrap().len(), "{n} {kind} {level:?}");
                assert!(open(&c, n as u64, &pool).ok().unwrap() == data, "{n} {kind} {level:?}");
                assert!(open(&c, n as u64 - 1, &pool).is_err() && needs(&c, n as u64 - 1, 2).is_err());
                if c[3] == 2 {
                    kept += 1;
                    assert!(needs(&c, n as u64, 2).ok().unwrap().total() <= memory_most(n as u64, 2));
                    // shorter and longer
                    for keep in [0, 4, 5, 12, c.len() - 1] {
                        assert!(open(&c[..keep.min(c.len() - 1)], n as u64, &pool).is_err(), "{keep}");
                    }
                    let mut long = c.clone();
                    long.push(0);
                    assert!(open(&long, n as u64, &pool).is_err());
                }
            }
        }
    }
    assert!(kept > 100, "{kept}");
    // not tried: a zero byte, and longer than the limit
    for data in [[prose(500), vec![0], prose(500)].concat(), prose(lone::MOST + 1)] {
        let c = pack_sealed(&data, "t.txt", Level::Balanced, &pool).ok().unwrap();
        assert!(c[3] == 1);
    }
    // empty blocks in front of a sound stream: longer than the file allows
    let data = vec![b'a'];
    let mut c = lone::seal(&[0x6b, 0x00], 1, content_sum(&data, &pool).ok().unwrap()).ok().unwrap();
    let head = lone::header(1);
    c.splice(head + 1..head + 1, std::iter::repeat_n(0x86, 4096));
    assert!(open(&c, 1, &pool).is_err() && needs(&c, 1, 1).is_err());
    // no groups and some payload is no result of ours
    let (mut p, mode) = pack_filtered(&data, "t.txt", Level::Balanced, &pool).ok().unwrap();
    p.groups.clear();
    p.sums.table = 0;
    assert!(unpack_filtered(&p, mode, 1, &pool).is_err() && would_restore(&p, mode, 1).is_err());
    let c = seal(&p, mode, 1, &pool).ok().unwrap();
    assert!(open(&c, 1, &pool).is_err() && needs(&c, 1, 1).is_err());
}

/// A million changed and made-up files of the short form: the content or an error, and no panic in the decoder.
/// `cargo test --release --lib contract::lone_damaged -- --ignored --nocapture`
#[test]
#[ignore]
fn lone_damaged() {
    let pool = Pool::new(1).ok().unwrap();
    let mut s = 17u64;
    let mut files = Vec::new();
    for n in [1, 40, 300, 700, 2000, 2001, 6000, 20000] {
        for kind in 0..4 {
            let data = lone_sample(kind, n, &mut s);
            for level in [Level::Fast, Level::Balanced, Level::Maximum] {
                let c = pack_sealed(&data, "t.txt", level, &pool).ok().unwrap();
                if c[3] == 2 {
                    files.push((data.clone(), c));
                }
            }
        }
    }
    for (n, kind) in [(100_000, 0), (lone::MOST, 0), (100_000, 2), (lone::MOST, 2), (100_000, 3)] {
        let data = lone_sample(kind, n, &mut s);
        let c = pack_sealed(&data, "t.txt", Level::Balanced, &pool).ok().unwrap();
        if c[3] != 2 {
            continue;
        }
        files.push((data.clone(), c));
    }
    let long = files.iter().filter(|f| f.0.len() >= 100_000).count();
    assert!(long >= 1 && files.len() > long + 40, "{long} of {}", files.len());
    let (mut tried, mut same, mut decoded) = (0u32, 0u32, 0u32);
    let mut bad = Vec::new();
    while tried < 1_000_000 {
        // the long ones once in a while
        let i = rnd(&mut s) % if tried % 200 == 0 { files.len() } else { files.len() - long };
        let (data, file) = &files[i];
        let head = lone::header(data.len());
        bad.clear();
        bad.extend_from_slice(file);
        let at = |s: &mut u64, len: usize| if rnd(s) % 4 == 0 { rnd(s) % len.min(head + 8) } else { rnd(s) % len };
        for _ in 0..1 + rnd(&mut s) % 3 {
            if bad.is_empty() {
                break;
            }
            let k = at(&mut s, bad.len());
            match rnd(&mut s) % 8 {
                0 => bad[k] ^= 1 << (rnd(&mut s) % 8),
                1 => bad[k] = rnd(&mut s) as u8,
                2 => bad.truncate(k),
                3 => bad.insert(k, rnd(&mut s) as u8),
                4 => _ = bad.remove(k),
                5 => {
                    let end = k + rnd(&mut s) % (bad.len() - k).min(64);
                    let piece = bad[k..end].to_vec();
                    _ = bad.splice(k..k, piece);
                }
                // the stream made up from here on
                6 => bad.iter_mut().skip(k.max(head)).for_each(|b| *b = rnd(&mut s) as u8),
                // another file's stream behind this head
                _ => {
                    let other = &files[rnd(&mut s) % (files.len() - long)].1;
                    bad.truncate(head);
                    bad.extend_from_slice(&other[other.len().min(head)..]);
                }
            }
        }
        if bad == *file {
            continue;
        }
        tried += 1;
        same += u32::from(holds(open(&bad, data.len() as u64, &pool), data, "changed"));
        // the decoder by itself, where a panic is not caught
        if bad.len() > head {
            decoded += u32::from(lone::unpack(&bad[head..], data.len() as u64).is_ok());
        }
    }
    println!("lone: {tried} tried from {} files; {same} still the file, {decoded} streams decoded at all", files.len());
}
