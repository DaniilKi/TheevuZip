//! Java class files regrouped by role. NOT PROVED.
//!
//! Inside a block of any bytes, every stretch that begins with CA FE BA BE and parses as a class file to its end is
//! taken apart: tags, constant pool indexes, text, opcodes, operands by what they name, table columns and so on each
//! go to a stream of their own, the same kind of thing next to each other; line numbers become differences. Everything else keeps its order in the stream `OTHER`. The result is
//! exactly as long as the block (zeros fill what the dropped magic numbers free), so nothing around it changes.
//!
//!   layout: one varint length for each of the STREAMS streams, the streams, zeros.
//!   `GAPS` holds, for every class, the number of other bytes in front of it plus one, then a zero.
//!
//! One parser (`class_file`) serves both directions, so they walk the same way.
//! `join` accepts any bytes: it never panics, never reads outside its input, never writes more than the length it is
//! given, and the only thing it reserves beyond that is a table of at most 65536 bytes.

const OTHER: usize = 0;
const GAPS: usize = 1;
const HEAD: usize = 2;
const TAG: usize = 3;
const INDEX: usize = 4;
const TEXT_LENGTH: usize = 5;
const TEXT: usize = 6;
const NUMBER: usize = 7;
const COUNT: usize = 8;
const OPCODE: usize = 9;
const LINE_COUNT: usize = 10;
const LOCALS: usize = 11;
const ATTRIBUTE: usize = 12;
const LOCAL: usize = 13;
const BRANCH: usize = 14;
const CONSTANT: usize = 15;
const FIELD_METHOD: usize = 16;
const CLASS_REF: usize = 17;
const LINE: usize = 18;
const LOCAL_START: usize = 19;
const LOCAL_LENGTH: usize = 20;
const LOCAL_NAME: usize = 21;
const LOCAL_TYPE: usize = 22;
const LOCAL_SLOT: usize = 23;
const CODE_HEAD: usize = 24;
const TRAPS: usize = 25;
const ATTRIBUTE_NAME: usize = 26;
const INNER: usize = 27;
const SHORT: usize = 28;
const ATTRIBUTE_LENGTH: usize = 29;
const FLAGS: usize = 30;
const NAME: usize = 31;
const TYPE: usize = 32;
const FRAME: usize = 33;
const FRAME_AT: usize = 34;
const FRAME_ITEM: usize = 35;
const FRAME_CLASS: usize = 36;
const STREAMS: usize = 37;

const MAGIC: [u8; 4] = [0xCA, 0xFE, 0xBA, 0xBE];
/// Fewer classes than this, or less than a 32nd of the block in them, and the block is left alone.
const LEAST_CLASSES: usize = 8;

// what the name of an attribute says about its body
const PLAIN: u8 = 1;
const CODE: u8 = 2;
const LINE_TABLE: u8 = 3;
const LOCAL_TABLE: u8 = 4;
const FRAMES: u8 = 5;
const INNER_TABLE: u8 = 6;
const SHORT_BODY: u8 = 7;

fn kind_of(name: &[u8]) -> u8 {
    match name {
        b"Code" => CODE,
        b"LineNumberTable" => LINE_TABLE,
        b"LocalVariableTable" | b"LocalVariableTypeTable" => LOCAL_TABLE,
        b"StackMapTable" => FRAMES,
        b"InnerClasses" => INNER_TABLE,
        b"Signature" | b"SourceFile" | b"ConstantValue" | b"Exceptions" | b"EnclosingMethod" => SHORT_BODY,
        _ => PLAIN,
    }
}

/// Moves the next `n` bytes of a class from where they are to where they go, and shows them.
trait Io {
    fn take(&mut self, stream: usize, n: usize) -> Option<&[u8]>;
    /// A number of two bytes, kept as its difference to the one before.
    fn delta(&mut self, stream: usize, last: &mut u16) -> Option<()>;
}

fn number<I: Io>(io: &mut I, stream: usize, n: usize) -> Option<usize> {
    Some(io.take(stream, n)?.iter().fold(0, |v, &b| v << 8 | b as usize))
}

/// The instructions of a method: opcodes in one stream, their operands in streams by what they are.
fn bytecode<I: Io>(io: &mut I, n: usize) -> Option<()> {
    let mut at = 0;
    while at < n {
        let op = number(io, OPCODE, 1)? as u8;
        at += 1;
        let (stream, width) = match op {
            0x10 | 0x12 | 0xbc => (CONSTANT, 1),
            0x11 | 0x13 | 0x14 => (CONSTANT, 2),
            0x15..=0x19 | 0x36..=0x3a | 0xa9 => (LOCAL, 1),
            0x84 => (LOCAL, 2),
            0x99..=0xa8 | 0xc6 | 0xc7 => (BRANCH, 2),
            0xc8 | 0xc9 => (BRANCH, 4),
            0xb2..=0xb8 => (FIELD_METHOD, 2),
            0xb9 | 0xba => (FIELD_METHOD, 4),
            0xbb | 0xbd | 0xc0 | 0xc1 => (CLASS_REF, 2),
            0xc5 => (CLASS_REF, 3),
            // wide
            0xc4 => {
                let second = number(io, OPCODE, 1)?;
                at += 1;
                (LOCAL, if second == 0x84 { 4 } else { 2 })
            }
            // the two switches: padding, default, bounds or count, then a table
            0xaa | 0xab => {
                let padding = (4 - at % 4) % 4;
                io.take(BRANCH, padding)?;
                io.take(BRANCH, 4)?;
                at += padding + 4;
                let entries = if op == 0xaa {
                    let low = number(io, BRANCH, 4)? as u32 as i32;
                    let high = number(io, BRANCH, 4)? as u32 as i32;
                    at += 8;
                    usize::try_from(i64::from(high) - i64::from(low) + 1).ok()?
                } else {
                    at += 4;
                    2 * number(io, BRANCH, 4)?
                };
                (BRANCH, entries.checked_mul(4).filter(|&bytes| bytes <= n)?)
            }
            _ => continue,
        };
        io.take(stream, width)?;
        at += width;
    }
    (at == n).then_some(())
}

/// verification_type_info, `count` times.
fn items<I: Io>(io: &mut I, count: usize, used: &mut usize, n: usize) -> Option<()> {
    for _ in 0..count {
        let tag = number(io, FRAME_ITEM, 1)?;
        *used += 1;
        if tag == 7 || tag == 8 {
            io.take(FRAME_CLASS, 2)?;
            *used += 2;
        }
        if *used > n {
            return None;
        }
    }
    Some(())
}

/// The body of a StackMapTable.
fn frames<I: Io>(io: &mut I, n: usize) -> Option<()> {
    let count = number(io, FRAME, 2)?;
    let mut used = 2;
    for _ in 0..count {
        let kind = number(io, FRAME, 1)?;
        used += 1;
        if kind >= 247 {
            io.take(FRAME_AT, 2)?;
            used += 2;
        }
        match kind {
            0..=63 | 248..=251 => {}
            64..=127 | 247 => items(io, 1, &mut used, n)?,
            252..=254 => items(io, kind - 251, &mut used, n)?,
            255 => {
                for _locals_then_stack in 0..2 {
                    let c = number(io, FRAME_AT, 2)?;
                    used += 2;
                    items(io, c, &mut used, n)?;
                }
            }
            _ => return None,
        }
        if used > n {
            return None;
        }
    }
    (used == n).then_some(())
}

/// Walks one class file behind its magic number. `None`: it is not one.
fn class_file<I: Io>(io: &mut I, names: &mut Vec<u8>) -> Option<()> {
    io.take(HEAD, 4)?; // versions
    let count = number(io, HEAD, 2)?;
    names.clear();
    crate::base::heap::Roomy::stretch(names, count, 0); // at most 65535
    let mut i = 1;
    while i < count {
        let tag = number(io, TAG, 1)?;
        let width = match tag {
            1 => {
                let n = number(io, TEXT_LENGTH, 2)?;
                names[i] = kind_of(io.take(TEXT, n)?);
                i += 1;
                continue;
            }
            7 | 8 | 16 | 19 | 20 => 2,
            15 => 3,
            3 | 4 | 9 | 10 | 11 | 12 | 17 | 18 => 4,
            5 | 6 => 8,
            _ => return None,
        };
        io.take(if (3..=6).contains(&tag) { NUMBER } else { INDEX }, width)?;
        // long and double take two places
        i += if tag == 5 || tag == 6 { 2 } else { 1 };
    }
    io.take(HEAD, 6)?; // flags, this, super
    let interfaces = number(io, HEAD, 2)?;
    io.take(HEAD, 2 * interfaces)?;
    // of the class: line numbers go on from method to method
    let mut line = 0;
    for _fields_then_methods in 0..2 {
        for _ in 0..number(io, COUNT, 2)? {
            io.take(FLAGS, 2)?;
            io.take(NAME, 2)?;
            io.take(TYPE, 2)?;
            attributes(io, names, true, &mut line)?;
        }
    }
    attributes(io, names, true, &mut line)?;
    Some(())
}

/// A list of attributes; returns its length in bytes. Only the outer lists may hold code, so there is no recursion
/// deeper than one. A body that is not what its name says makes the whole thing no class file.
fn attributes<I: Io>(io: &mut I, names: &[u8], outer: bool, line: &mut u16) -> Option<usize> {
    let mut length = 2;
    for _ in 0..number(io, COUNT, 2)? {
        let name = number(io, ATTRIBUTE_NAME, 2)?;
        let kind = *names.get(name)?;
        let n = number(io, ATTRIBUTE_LENGTH, 4)?;
        match kind {
            CODE if outer => {
                io.take(CODE_HEAD, 4)?; // stack and locals
                let code = number(io, CODE_HEAD, 4)?;
                bytecode(io, code)?;
                let traps = number(io, TRAPS, 2)?;
                io.take(TRAPS, 8 * traps)?;
                let inner = attributes(io, names, false, line)?;
                if 10 + code + 8 * traps + inner != n {
                    return None;
                }
            }
            0 => return None, // not a name
            LINE_TABLE if n >= 2 => {
                let count = number(io, LINE_COUNT, 2)?;
                if 2 + 4 * count == n {
                    let mut pc = 0;
                    for _ in 0..count {
                        io.delta(LINE, &mut pc)?;
                        io.delta(LINE, line)?;
                    }
                } else {
                    io.take(LINE_COUNT, n - 2)?;
                }
            }
            LOCAL_TABLE if n >= 2 => {
                let count = number(io, LOCALS, 2)?;
                if 2 + 10 * count == n {
                    for _ in 0..count {
                        for column in [LOCAL_START, LOCAL_LENGTH, LOCAL_NAME, LOCAL_TYPE, LOCAL_SLOT] {
                            io.take(column, 2)?;
                        }
                    }
                } else {
                    io.take(LOCALS, n - 2)?;
                }
            }
            FRAMES => frames(io, n)?,
            INNER_TABLE => drop(io.take(INNER, n)?),
            SHORT_BODY => drop(io.take(SHORT, n)?),
            _ => drop(io.take(ATTRIBUTE, n)?),
        }
        length += 6 + n;
    }
    Some(length)
}

struct Split<'a> {
    data: &'a [u8],
    at: usize,
    streams: [Vec<u8>; STREAMS],
}

impl Io for Split<'_> {
    fn take(&mut self, stream: usize, n: usize) -> Option<&[u8]> {
        let piece = self.data.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        self.streams[stream].extend_from_slice(piece);
        Some(piece)
    }
    fn delta(&mut self, stream: usize, last: &mut u16) -> Option<()> {
        let piece = self.data.get(self.at..self.at + 2)?;
        self.at += 2;
        let x = u16::from_be_bytes([piece[0], piece[1]]);
        self.streams[stream].extend_from_slice(&x.wrapping_sub(*last).to_be_bytes());
        *last = x;
        Some(())
    }
}

fn put_varint(out: &mut Vec<u8>, mut v: usize) {
    while v >= 128 {
        out.push(v as u8 | 128);
        v >>= 7;
    }
    out.push(v as u8);
}

fn get_varint(d: &[u8], at: &mut usize) -> Option<usize> {
    let mut v = 0usize;
    for shift in (0..35).step_by(7) {
        let b = *d.get(*at)?;
        *at += 1;
        v |= ((b & 127) as usize) << shift;
        if b < 128 {
            return Some(v);
        }
    }
    None
}

/// The block regrouped, as long as the block; `None` if it is better left alone. What is returned has been joined
/// again and compared with the block.
pub fn split(data: &[u8]) -> Option<Vec<u8>> {
    let mut io = Split { data, at: 0, streams: core::array::from_fn(|_| Vec::new()) };
    let (mut last, mut from, mut classes, mut inside) = (0, 0, 0usize, 0usize);
    let mut names = Vec::new();
    // bytes walked for nothing: crafted input could make every magic number lead far before it fails
    let mut wasted = 0;
    while let Some(found) = data[from..].windows(4).position(|w| w == MAGIC) {
        let start = from + found;
        let lengths: [usize; STREAMS] = core::array::from_fn(|s| io.streams[s].len());
        io.at = start + 4;
        if class_file(&mut io, &mut names).is_some() {
            put_varint(&mut io.streams[GAPS], start - last + 1);
            io.streams[OTHER].extend_from_slice(&data[last..start]);
            classes += 1;
            inside += io.at - start;
            last = io.at;
            from = io.at;
        } else {
            for (s, &n) in io.streams.iter_mut().zip(&lengths) {
                s.truncate(n);
            }
            from = start + 4;
            wasted += io.at - start;
            if wasted > data.len() {
                break;
            }
        }
    }
    if classes < LEAST_CLASSES || inside < data.len() / 32 {
        return None;
    }
    io.streams[GAPS].push(0);
    io.streams[OTHER].extend_from_slice(&data[last..]);
    let mut out = Vec::with_capacity(data.len());
    for s in &io.streams {
        put_varint(&mut out, s.len());
    }
    for s in &io.streams {
        out.extend_from_slice(s);
    }
    if out.len() > data.len() {
        return None;
    }
    out.resize(data.len(), 0);
    (join(&out, data.len()).as_deref() == Some(data)).then_some(out)
}

struct Join<'a> {
    /// What is left of every stream.
    streams: [&'a [u8]; STREAMS],
    out: Vec<u8>,
    most: usize,
}

impl Io for Join<'_> {
    fn take(&mut self, stream: usize, n: usize) -> Option<&[u8]> {
        if n > self.most - self.out.len() {
            return None;
        }
        let (piece, rest) = self.streams[stream].split_at_checked(n)?;
        self.streams[stream] = rest;
        let at = self.out.len();
        self.out.extend_from_slice(piece);
        Some(&self.out[at..])
    }
    fn delta(&mut self, stream: usize, last: &mut u16) -> Option<()> {
        if 2 > self.most - self.out.len() {
            return None;
        }
        let (piece, rest) = self.streams[stream].split_at_checked(2)?;
        self.streams[stream] = rest;
        *last = last.wrapping_add(u16::from_be_bytes([piece[0], piece[1]]));
        self.out.extend_from_slice(&last.to_be_bytes());
        Some(())
    }
}

/// The inverse of `split`. `length` is that of the block, from outside and already bounded by the caller.
pub fn join(data: &[u8], length: usize) -> Option<Vec<u8>> {
    let mut at = 0;
    let mut lengths = [0; STREAMS];
    for n in &mut lengths {
        *n = get_varint(data, &mut at)?;
    }
    let mut streams: [&[u8]; STREAMS] = [&[]; STREAMS];
    for (s, &n) in streams.iter_mut().zip(&lengths) {
        *s = data.get(at..at.checked_add(n)?)?;
        at += n;
    }
    let mut out = Vec::new();
    crate::base::heap::Roomy::make_room_exactly(&mut out, length);
    let mut io = Join { streams, out, most: length };
    let mut names = Vec::new();
    let mut gap = 0;
    loop {
        let n = get_varint(io.streams[GAPS], &mut gap)?;
        if n == 0 {
            break;
        }
        io.take(OTHER, n - 1)?;
        if MAGIC.len() > length - io.out.len() {
            return None;
        }
        io.out.extend_from_slice(&MAGIC);
        class_file(&mut io, &mut names)?;
    }
    let rest = io.streams[OTHER].len();
    io.take(OTHER, rest)?;
    (io.out.len() == length).then_some(io.out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u2(o: &mut Vec<u8>, v: usize) {
        o.extend_from_slice(&(v as u16).to_be_bytes());
    }
    fn u4(o: &mut Vec<u8>, v: usize) {
        o.extend_from_slice(&(v as u32).to_be_bytes());
    }

    /// A small class with every kind of entry and attribute.
    fn class(seed: usize) -> Vec<u8> {
        let mut o = MAGIC.to_vec();
        u4(&mut o, 61);
        u2(&mut o, 11);
        for name in ["Code", "LineNumberTable", "LocalVariableTable", "StackMapTable", "Other"] {
            o.push(1);
            u2(&mut o, name.len());
            o.extend_from_slice(name.as_bytes());
        }
        o.push(5);
        o.extend_from_slice(&(seed as u64).to_be_bytes()); // entries 6 and 7
        o.extend_from_slice(&[15, 1, 0, 1, 7, 0, 1, 3, 0, 0, 0, seed as u8]);
        o.extend_from_slice(&[0, 33, 0, 9, 0, 9]);
        u2(&mut o, 1);
        u2(&mut o, 9);
        u2(&mut o, 0); // fields
        u2(&mut o, 1); // one method
        o.extend_from_slice(&[0, 1, 0, 2, 0, 3]);
        u2(&mut o, 1);
        // plain instructions, both switches, a wide iinc and every kind of operand
        let k = seed as u8;
        let mut code = vec![0x10, k, 0x11, 1, k, 0x12, 6, 0x15, 1, 0x84, 1, 1, 0x99, 0, k, 0xb6, 0, k, 0xbb, 0, 9];
        code.extend_from_slice(&[0xc5, 0, 9, 2, 0xc4, 0x84, 1, 0, 0, k, 0xc4, 0x15, 1, 0, 0xc8, 0, 0, 0, k]);
        code.extend(core::iter::repeat_n(0, seed % 4));
        code.push(0xaa);
        code.resize(code.len().next_multiple_of(4), 0);
        for v in [seed, 2, 4, 1, 2, 3] {
            u4(&mut code, v);
        }
        code.push(0xab);
        code.resize(code.len().next_multiple_of(4), 0);
        for v in [seed, 2, 1, seed, 3, 7] {
            u4(&mut code, v);
        }
        code.push(0xb1);
        let tables: [&[u8]; 3] = [
            &[0, 2, 0, 0, 0, k, 0, 7, 0, 3],
            &[0, 1, 0, 0, 0, k, 0, 1, 0, 2, 0, 3],
            &[0, 5, k % 64, 255, 0, 9, 0, 2, 1, 7, 0, 9, 0, 1, 8, 0, k, 253, 0, k, 1, 2, 247, 0, 1, 6, 250, 0, k],
        ];
        let mut inner = Vec::new();
        u2(&mut inner, 3);
        for (name, table) in (2..5).zip(tables) {
            u2(&mut inner, name);
            u4(&mut inner, table.len());
            inner.extend_from_slice(table);
        }
        u2(&mut o, 1);
        u4(&mut o, 10 + code.len() + 8 + inner.len());
        u4(&mut o, 0x20002);
        u4(&mut o, code.len());
        o.extend_from_slice(&code);
        u2(&mut o, 1);
        o.extend_from_slice(&[0; 8]);
        o.extend_from_slice(&inner);
        u2(&mut o, 1); // of the class
        u2(&mut o, 5);
        u4(&mut o, 3);
        o.extend_from_slice(b"abc");
        o
    }

    fn random(seed: &mut u64) -> usize {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (*seed >> 33) as usize
    }

    #[test]
    fn whatever_is_split_comes_back_and_damage_is_refused() {
        let mut seed = 1;
        let (mut split_blocks, mut refused) = (0, 0);
        for round in 0..300 {
            let mut d = Vec::new();
            for i in 0..random(&mut seed) % 90 {
                let mut c = class(round * 31 + i);
                match random(&mut seed) % 6 {
                    0 => c.truncate(random(&mut seed) % c.len()),
                    1 => {
                        let at = random(&mut seed) % c.len();
                        c[at] ^= 1 << (random(&mut seed) % 8);
                    }
                    2 => c = MAGIC.to_vec(),
                    3 => d.extend((0..random(&mut seed) % 300).map(|_| random(&mut seed) as u8)),
                    _ => {}
                }
                d.extend(c);
            }
            // split() itself compares; here it is the lengths, and that good blocks are taken
            let Some(s) = split(&d) else { continue };
            split_blocks += 1;
            assert_eq!(s.len(), d.len());
            assert_eq!(join(&s, d.len()).as_deref(), Some(&d[..]));
            assert_eq!(join(&s, d.len() - 1), None);
            for _ in 0..200 {
                let mut bad = s.clone();
                for _ in 0..1 + random(&mut seed) % 4 {
                    let at = random(&mut seed) % if random(&mut seed) % 2 == 0 { bad.len() } else { 40.min(bad.len()) };
                    bad[at] = random(&mut seed) as u8;
                }
                bad.truncate(random(&mut seed) % (bad.len() * 2));
                match join(&bad, d.len()) {
                    Some(out) => assert_eq!(out.len(), d.len()),
                    None => refused += 1,
                }
            }
        }
        assert!(split_blocks > 100 && refused > 1000, "{split_blocks} {refused}");
        // noise, and lengths that would ask for the earth
        for _ in 0..20000 {
            let n = random(&mut seed) % 200;
            let mut d: Vec<u8> = (0..n).map(|_| random(&mut seed) as u8).collect();
            if d.len() > 20 && random(&mut seed) % 2 == 0 {
                d[..6].copy_from_slice(&[255, 255, 255, 255, 127, 0]);
            }
            let _ = join(&d, random(&mut seed) % 1000);
            let _ = split(&d);
        }
    }
}
