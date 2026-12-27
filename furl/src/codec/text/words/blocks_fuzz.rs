//! The restore by blocks against `run_fast` (the earlier restore) and the plain loop, on random and damaged
//! tokens and dictionaries. Each stream and each output ends at a page that may not be touched, so a read or a write
//! past either stops the test. `FUZZ_CASES` sets the number of cases (default 200,000).
use super::*;

#[cfg(not(windows))]
unsafe extern "C" {
    fn mmap(at: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn mprotect(at: *mut u8, len: usize, prot: i32) -> i32;
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualAlloc(at: *mut u8, len: usize, kind: u32, protect: u32) -> *mut u8;
    fn VirtualProtect(at: *mut u8, len: usize, protect: u32, old: *mut u32) -> i32;
}

/// `len` bytes that may be read and written, with a page after them that may not be touched.
#[cfg(not(windows))]
unsafe fn mapping(len: usize) -> *mut u8 {
    // SAFETY: a fresh private mapping, one page longer than used
    unsafe {
        let at = mmap(core::ptr::null_mut(), len + 4096, 3, 0x22, -1, 0);
        assert!(at as isize != -1);
        assert_eq!(mprotect(at.add(len), 4096, 0), 0);
        at
    }
}
#[cfg(windows)]
unsafe fn mapping(len: usize) -> *mut u8 {
    // SAFETY: fresh pages (reserve and commit, read and write), one page more than used; the last gets no access
    unsafe {
        let at = VirtualAlloc(core::ptr::null_mut(), len + 4096, 0x3000, 4);
        assert!(!at.is_null());
        let mut old = 0;
        assert_ne!(VirtualProtect(at.add(len), 4096, 1, &mut old), 0);
        at
    }
}

/// A buffer that ends where a forbidden page begins.
struct Guarded {
    end: *mut u8,
    most: usize,
}
impl Guarded {
    fn new(most: usize) -> Self {
        let most = most.next_multiple_of(4096);
        // SAFETY: `end` is inside the mapping
        unsafe {
            let at = mapping(most);
            Self { end: at.add(most), most }
        }
    }
    fn last(&mut self, len: usize) -> &mut [u8] {
        assert!(len <= self.most);
        // SAFETY: inside the mapping
        unsafe { core::slice::from_raw_parts_mut(self.end.sub(len), len) }
    }
}

struct Random(u64);
impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// A dictionary in its stored form: any code bytes, any words, sometimes damaged.
fn dictionary(r: &mut Random) -> Dictionary {
    loop {
        let most = if r.below(4) == 0 { 125 } else { 20 };
        let codes = 4 + r.below(most);
        let single = r.below(codes - 3 + 1);
        let leads = codes - 3 - single;
        let room = single + leads.min(3) * 256;
        if room == 0 {
            continue;
        }
        let count = 1 + if r.below(2) == 0 { r.below(room) } else { room - 1 - r.below(room.min(40)) };
        let mut bytes: Vec<u8> = (0..=255).collect();
        for i in 0..codes {
            let j = i + r.below(256 - i);
            bytes.swap(i, j);
        }
        let mut stored = (count as u16).to_le_bytes().to_vec();
        stored.extend([codes as u8, single as u8]);
        stored.extend(&bytes[..codes]);
        let lens: Vec<u8> = (0..count)
            .map(|_| {
                let most = if r.below(3) == 0 { 16 } else { 6 };
                1 + r.below(most) as u8
            })
            .collect();
        stored.extend(std::iter::repeat_n(0, count));
        stored.extend(&lens);
        for len in &lens {
            for _ in 0..*len {
                stored.push(match r.below(10) {
                    0 => b'A' + r.below(26) as u8,
                    1 => 1 + r.below(255) as u8,
                    _ => b'a' + r.below(26) as u8,
                });
            }
        }
        if r.below(3) == 0 {
            for _ in 0..1 + r.below(6) {
                let at = r.below(stored.len());
                stored[at] = r.below(256) as u8;
            }
        }
        if let Some(d) = Dictionary::parse(&stored) {
            if !d.is_empty() {
                return d;
            }
        }
    }
}

/// Mostly what an encoder writes, with signs in odd places and plain noise now and then.
fn tokens(r: &mut Random, d: &Dictionary, to: &mut Vec<u8>) {
    to.clear();
    let want = if r.below(20) == 0 { r.below(2000) } else { r.below(330) };
    let odd = [0, 0, 1, 20, 200][r.below(5)];
    let words = d.len.len();
    let word = |r: &mut Random, to: &mut Vec<u8>| {
        let i = r.below(words);
        let code = d.code[i];
        to.push(code as u8);
        if code >> 16 == 2 {
            to.push((code >> 8) as u8);
        }
    };
    while to.len() < want {
        if r.below(1000) < odd {
            match r.below(6) {
                0 => to.push(d.codes[0]),
                1 => to.push(d.codes[1]),
                2 => to.push(d.codes[2]),
                3 => to.push(d.codes[r.below(d.codes.len())]),
                _ => to.push(r.below(256) as u8),
            }
            continue;
        }
        match r.below(12) {
            0 => {
                to.push(d.codes[0]);
                word(r, to);
            }
            1 if r.below(4) == 0 => {
                to.push(d.codes[1]);
                word(r, to);
            }
            2 => {
                let c = r.below(256) as u8;
                if matches!(d.kind[usize::from(c)], Kind::Letter | Kind::Other) {
                    to.push(c);
                } else {
                    to.extend([d.codes[2], c]);
                }
            }
            _ => word(r, to),
        }
    }
    // damage
    if !to.is_empty() && r.below(10) == 0 {
        for _ in 0..1 + r.below(4) {
            let at = r.below(to.len());
            to[at] = r.below(256) as u8;
        }
    }
}

#[test]
fn agrees_with_the_one_before() {
    let cases: usize = std::env::var("FUZZ_CASES").ok().and_then(|x| x.parse().ok()).unwrap_or(200_000);
    let mut r = Random(0x9E37_79B9_7F4A_7C15);
    let mut input = Guarded::new(1 << 16);
    let (mut a, mut b) = (Guarded::new(1 << 16), Guarded::new(1 << 16));
    let mut probe = vec![0u8; 1 << 17];
    let mut stream = Vec::new();
    let mut d = dictionary(&mut r);
    let (mut taken, mut refused, mut not_mine) = (0, 0, 0);
    for case in 0..cases {
        if case % 256 == 0 {
            d = dictionary(&mut r);
        }
        tokens(&mut r, &d, &mut stream);
        let p = input.last(stream.len());
        p.copy_from_slice(&stream);
        // the size the plain loop would give, then sometimes a wrong one
        let mut x = Decoding {
            d: &d,
            p: p.as_ptr(),
            // SAFETY: the slice's own end; the probe is far longer than any output
            end: unsafe { p.as_ptr().add(p.len()) },
            o: probe.as_mut_ptr(),
            limit: unsafe { probe.as_mut_ptr().add(probe.len() - 64) },
            prev: 0,
            flag: 0,
        };
        // SAFETY: room as asked for
        let whole = unsafe { x.run::<true>() && x.run::<false>() };
        // SAFETY: both point into the probe
        let mut size = unsafe { x.o.offset_from(probe.as_ptr()) } as usize;
        if !whole || r.below(5) == 0 {
            size = match r.below(3) {
                0 => size.saturating_sub(r.below(40)),
                1 => size + r.below(40),
                _ => r.below(3000),
            };
        }
        let size = size.min(1 << 16);
        let (old_out, new_out) = (a.last(size), b.last(size));
        old_out.fill(0xA5);
        new_out.fill(0x5A);
        // SAFETY: the input ends at a forbidden page and so does each output
        let old = unsafe { d.decode_by(p, old_out.as_mut_ptr(), size, 0, false) };
        let new = unsafe { d.decode_by(p, new_out.as_mut_ptr(), size, 0, true) };
        assert_eq!(old, new, "case {case}: one takes it, one refuses it");
        if old {
            assert!(old_out == new_out, "case {case}: different bytes");
            taken += 1;
        } else {
            refused += 1;
        }
        if size >= 32 {
            let mut x = Decoding {
                d: &d,
                p: p.as_ptr(),
                // SAFETY: as above
                end: unsafe { p.as_ptr().add(p.len()) },
                o: new_out.as_mut_ptr(),
                limit: unsafe { new_out.as_mut_ptr().add(size) },
                prev: 0,
                flag: 0,
            };
            // SAFETY: as above
            not_mine += usize::from(!unsafe { d.run_blocks(&mut x) });
        }
    }
    println!("{cases} cases: {taken} restored, {refused} refused, {not_mine} left to the restore before");
    assert!(taken > cases / 4 && refused > cases / 20);
}
