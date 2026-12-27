//! Sheets and shared strings of an XLSX, split by what the bytes are. The XML is cut into tags and texts. A record (a
//! cell `c`, a string `si`) is kept as a template, which is all of its bytes with holes for the reference and the texts;
//! everything else is a template tag by tag. So every byte of the text is in a template or in a value, and unusual XML
//! only makes more templates. The values of a hole go to one stream for each column and element.
//!
//! The form: counts, the templates (each closed by END), one code for each record or tag, the references and row
//! numbers that are not the foreseen ones, then each value stream with its column and element name. A list closes every
//! entry but the last with a line break; line breaks of the text are kept as BREAK.
use std::collections::HashMap;

use crate::base::Buffer;

pub const KIND: u64 = 2;
/// Most content of one stream. It is restored in one piece.
pub const MOST: u64 = 32 << 20;
/// Where a value goes into a template, what closes a template, a line break of a value, a value kept as it is.
/// Marks of the form: bytes that no UTF-8 text has. Not control bytes, or the packer would take the form for a program.
const HOLE: u8 = 0xF8;
const END: u8 = 0xF9;
const BREAK: u8 = 0xFA;
const PLAIN: u8 = 0xFB;
/// Before a number that is the difference to the one before it in the column.
const DIFF: u8 = b'~';
/// The codes, all of them printable so that the packer takes the form for the text that it mostly is: the record of the
/// column as above, the tag as before, a record without a reference as above, or a template by its number.
const ABOVE: u8 = b'=';
const AGAIN: u8 = b'-';
const PLAIN_ABOVE: u8 = b'+';
/// Closes the digits of a template's number.
const NAMED: u8 = b';';
const NONE: u32 = u32::MAX;
/// Columns are `A` to `ZZZ`.
const COLUMNS: usize = 18279;
const LONGEST_NAME: usize = 24;
/// Smaller streams do not pay for their entry.
const LEAST: usize = 2048;

/// Whether this is a sheet or the shared strings of a workbook.
pub fn is_sheet(data: &[u8]) -> bool {
    let head = &data[..data.len().min(600)];
    let Some(mut at) = head.iter().position(|&c| c == b'<') else { return false };
    // past the declaration and comments, to the first element
    while matches!(head.get(at + 1), Some(b'?' | b'!')) {
        let Some(n) = head[at + 1..].iter().position(|&c| c == b'<') else { return false };
        at += 1 + n;
    }
    matches!(local(&head[at..]), b"worksheet" | b"sst")
}

/// The name of a tag without its prefix.
fn local(tag: &[u8]) -> &[u8] {
    let from = if tag.get(1) == Some(&b'/') { 2 } else { 1 };
    let name = tag.get(from..).unwrap_or(&[]);
    let n = name.iter().position(|&c| c.is_ascii_whitespace() || c == b'/' || c == b'>').unwrap_or(name.len());
    let name = &name[..n];
    name.iter().rposition(|&c| c == b':').map_or(name, |k| &name[k + 1..])
}

/// How long the tag is that begins `data`. A `>` inside quotes does not end it.
fn tag_len(data: &[u8]) -> Option<usize> {
    let mut quote = 0u8;
    for (i, &c) in data.iter().enumerate().skip(1) {
        if quote != 0 {
            if c == quote {
                quote = 0;
            } else if c == b'<' {
                return None;
            }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == b'>' {
            return Some(i + 1);
        } else if c == b'<' {
            return None;
        }
    }
    None
}

/// The tag or the text that begins `data`.
fn token(data: &[u8]) -> Option<&[u8]> {
    let n = if data[0] == b'<' {
        tag_len(data)?
    } else {
        data.iter().position(|&c| c == b'<').unwrap_or(data.len())
    };
    Some(&data[..n])
}

/// Where the value of the attribute `name` (with the space before it) lies, between its double quotes.
fn attribute(tag: &[u8], name: &[u8]) -> Option<(usize, usize)> {
    let mut i = 1;
    while i < tag.len() {
        let c = tag[i];
        if c == b'"' || c == b'\'' {
            i += 1 + tag[i + 1..].iter().position(|&x| x == c)? + 1;
            continue;
        }
        if c.is_ascii_whitespace() && tag[i + 1..].starts_with(name) && tag[i + 1 + name.len()..].starts_with(b"=\"") {
            let from = i + 1 + name.len() + 2;
            let n = tag[from..].iter().position(|&x| x == b'"')?;
            return Some((from, from + n));
        }
        i += 1;
    }
    None
}

/// Column and length of its letters, of a reference `AB12`.
fn column(cell: &[u8]) -> Option<(usize, usize)> {
    let letters = cell.iter().take_while(|c| c.is_ascii_uppercase()).count();
    if !(1..=3).contains(&letters) {
        return None;
    }
    let col = cell[..letters].iter().fold(0, |n, &c| n * 26 + usize::from(c - b'A' + 1));
    let digits = &cell[letters..];
    ((1..=7).contains(&digits.len()) && digits.iter().all(u8::is_ascii_digit)).then_some((col, letters))
}

fn column_name(mut col: usize, out: &mut Vec<u8>) {
    let mut name = [0u8; 8];
    let mut n = name.len();
    while col != 0 && n != 0 {
        n -= 1;
        name[n] = b'A' + ((col - 1) % 26) as u8;
        col = (col - 1) / 26;
    }
    out.extend_from_slice(&name[n..]);
}

fn decimal(mut v: u64, out: &mut Vec<u8>) {
    let mut name = [0u8; 20];
    let mut n = name.len();
    loop {
        n -= 1;
        name[n] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    out.extend_from_slice(&name[n..]);
}

fn signed(v: i64, out: &mut Vec<u8>) {
    if v < 0 {
        out.push(b'-');
    }
    decimal(v.unsigned_abs(), out);
}

/// A number written the one way it can be written, of 18 digits at most.
fn number(text: &[u8]) -> Option<i64> {
    let digits = text.strip_prefix(b"-").unwrap_or(text);
    if digits.is_empty() || digits.len() > 18 || (digits[0] == b'0' && text.len() > 1) {
        return None;
    }
    let mut v = 0i64;
    for &c in digits {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + i64::from(c - b'0');
    }
    Some(if digits.len() < text.len() { -v } else { v })
}

fn varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn read_varint(data: &mut &[u8]) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..35).step_by(7) {
        let (&c, rest) = data.split_first()?;
        *data = rest;
        v |= u64::from(c & 0x7F) << shift;
        if c < 0x80 {
            return Some(v);
        }
    }
    None
}

fn section<'a>(data: &mut &'a [u8]) -> Option<&'a [u8]> {
    let n = usize::try_from(read_varint(data)?).ok()?;
    let (a, b) = data.split_at_checked(n)?;
    *data = b;
    Some(a)
}

/// What both sides know while they go through the text.
struct State {
    row: u64,
    col: usize,
    /// The next shared string that no cell has named yet.
    next: i64,
    /// The last number of every column.
    last: Vec<Option<i64>>,
}

impl State {
    fn new() -> Self {
        Self { row: 0, col: 0, next: 0, last: vec![None; COLUMNS] }
    }
}

struct Writer<'a> {
    state: State,
    ids: HashMap<Vec<u8>, u32>,
    templates: Vec<u8>,
    codes: Vec<u8>,
    refs: Vec<u8>,
    ref_lines: usize,
    /// (column, element) and the list of its values.
    streams: HashMap<(usize, &'a [u8]), (usize, Vec<u8>)>,
    above: Vec<u32>,
    before: u32,
}

fn entry(list: &mut Vec<u8>, lines: &mut usize, text: &[u8]) {
    if *lines != 0 {
        list.push(b'\n');
    }
    *lines += 1;
    list.extend(text.iter().map(|&c| if c == b'\n' { BREAK } else { c }));
}

impl<'a> Writer<'a> {
    fn put(&mut self, col: usize, name: &'a [u8], value: &[u8]) {
        let (lines, list) = self.streams.entry((col, name)).or_default();
        entry(list, lines, value);
    }
    fn id(&mut self, template: &[u8]) -> u32 {
        if let Some(&id) = self.ids.get(template) {
            return id;
        }
        let id = self.ids.len() as u32;
        self.ids.insert(template.to_vec(), id);
        self.templates.extend_from_slice(template);
        self.templates.push(END);
        id
    }
    fn named(&mut self, id: u32) {
        decimal(id.into(), &mut self.codes);
        self.codes.push(NAMED);
    }
    /// A value of the text of an element in a record.
    fn text(&mut self, col: usize, name: &'a [u8], shared: bool, text: &'a [u8], scratch: &mut Vec<u8>) {
        scratch.clear();
        let is_value = name == b"v";
        let n = if is_value { number(text) } else { None };
        // every value of a cell that names a shared string has a stream of its own, without differences
        let mut key = name;
        if is_value && shared {
            key = b"s";
            if n == Some(self.state.next) {
                self.state.next += 1;
                return self.put(col, key, b"");
            }
        } else if let Some(v) = n {
            if let Some(last) = self.state.last[col].replace(v) {
                scratch.push(DIFF);
                signed(v - last, scratch);
                if scratch.len() < text.len() {
                    return self.put(col, key, scratch);
                }
                scratch.clear();
            }
        }
        if matches!(text.first(), Some(&(DIFF | PLAIN))) {
            scratch.push(PLAIN);
        }
        scratch.extend_from_slice(text);
        self.put(col, key, scratch);
    }
}

/// The form of a sheet. None where there is nothing in it for this, or it is not XML that can be cut.
pub fn turn(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < LEAST || data.len() as u64 > MOST || !is_sheet(data) || data.iter().any(|&c| c < b'\t' || c >= HOLE) {
        return None;
    }
    let mut w = Writer {
        state: State::new(),
        ids: HashMap::new(),
        templates: Vec::new(),
        codes: Vec::new(),
        refs: Vec::new(),
        ref_lines: 0,
        streams: HashMap::new(),
        above: vec![NONE; COLUMNS],
        before: NONE,
    };
    let (mut template, mut scratch, mut records) = (Vec::new(), Vec::new(), 0usize);
    let mut at = 0;
    while at < data.len() {
        let t = token(&data[at..])?;
        at += t.len();
        template.clear();
        let open = t[0] == b'<' && !matches!(t.get(1), Some(b'/' | b'?' | b'!'));
        let name = if open { local(t) } else { &[][..] };
        if name == b"c" || name == b"si" {
            records += 1;
            let shared = attribute(t, b"t").is_some_and(|(a, b)| &t[a..b] == b"s");
            let (mut col, mut with_ref) = (0, false);
            if name == b"c" {
                if let Some((a, b)) = attribute(t, b"r") {
                    if let Some((c, letters)) = column(&t[a..b]) {
                        (col, with_ref) = (c, true);
                        scratch.clear();
                        decimal(w.state.row, &mut scratch);
                        let foreseen = c == w.state.col + 1 && t[a + letters..b] == scratch[..];
                        entry(&mut w.refs, &mut w.ref_lines, if foreseen { b"" } else { &t[a..b] });
                        w.state.col = c;
                        template.extend_from_slice(&t[..a]);
                        template.push(HOLE);
                        template.extend_from_slice(&t[b..]);
                    }
                }
            }
            if !with_ref {
                template.extend_from_slice(t);
            }
            if !t.ends_with(b"/>") {
                let (mut depth, mut inner) = (1, name);
                while depth != 0 {
                    if at >= data.len() {
                        return None;
                    }
                    let u = token(&data[at..])?;
                    at += u.len();
                    if u[0] != b'<' {
                        w.text(col, inner, shared, u, &mut scratch);
                        template.push(HOLE);
                        continue;
                    }
                    let closes = u.get(1) == Some(&b'/');
                    if local(u) == name {
                        if closes {
                            depth -= 1;
                        } else if !u.ends_with(b"/>") {
                            depth += 1;
                        }
                    }
                    if !closes {
                        inner = local(u);
                        if inner.len() > LONGEST_NAME {
                            return None;
                        }
                        // the range and the number of a shared formula
                        if inner == b"f" {
                            let mut from = 0;
                            let mut holes: Vec<((usize, usize), &[u8])> = [(&b"ref"[..], &b"@ref"[..]), (b"si", b"@si")]
                                .iter()
                                .filter_map(|&(a, key)| attribute(u, a).map(|r| (r, key)))
                                .filter(|&((a, b), _)| a < b)
                                .collect();
                            holes.sort_unstable_by_key(|h| h.0);
                            for ((a, b), key) in holes {
                                template.extend_from_slice(&u[from..a]);
                                template.push(HOLE);
                                w.put(col, key, &u[a..b]);
                                from = b;
                            }
                            template.extend_from_slice(&u[from..]);
                            continue;
                        }
                    }
                    template.extend_from_slice(u);
                }
            }
            let id = w.id(&template);
            if w.above[col] == id {
                w.codes.push(if with_ref { ABOVE } else { PLAIN_ABOVE });
                // the reference was taken before the code
            } else {
                w.named(id);
                w.above[col] = id;
            }
            continue;
        }
        if name == b"row" {
            w.state.col = 0;
            if let Some((a, b)) = attribute(t, b"r") {
                if let Some(r) = number(&t[a..b]).and_then(|r| u64::try_from(r).ok()) {
                    let foreseen = r == w.state.row + 1;
                    entry(&mut w.refs, &mut w.ref_lines, if foreseen { b"" } else { &t[a..b] });
                    w.state.row = r;
                    template.extend_from_slice(&t[..a]);
                    template.push(HOLE);
                    template.extend_from_slice(&t[b..]);
                }
            }
            if template.is_empty() {
                template.extend_from_slice(t);
            }
        } else if t[0] != b'<' {
            w.put(0, b"", t);
            template.push(HOLE);
        } else {
            template.extend_from_slice(t);
        }
        let id = w.id(&template);
        if w.before == id {
            w.codes.push(AGAIN);
        } else {
            w.named(id);
            w.before = id;
        }
    }
    if records < 8 {
        return None;
    }
    let mut streams: Vec<_> = w.streams.into_iter().collect();
    streams.sort_unstable_by_key(|s| s.0);
    let mut out = Vec::new();
    let sizes: usize = streams.iter().map(|s| s.1.1.len() + 8 + s.0.1.len()).sum();
    out.try_reserve_exact(w.templates.len() + w.codes.len() + w.refs.len() + sizes + 32).ok()?;
    for part in [&w.templates, &w.codes, &w.refs] {
        varint(part.len() as u64, &mut out);
        out.extend_from_slice(part);
    }
    for ((col, name), (_, list)) in streams {
        varint(col as u64, &mut out);
        varint(name.len() as u64, &mut out);
        out.extend_from_slice(name);
        varint(list.len() as u64, &mut out);
        out.extend_from_slice(&list);
    }
    // it has to give the same bytes again
    (unturn(&out, data.len() as u64)?[..] == *data).then_some(out)
}

/// A step of a template.
#[derive(Clone, Copy)]
enum Op<'a> {
    Bytes(&'a [u8]),
    /// The reference of a cell, the number of a row.
    Ref,
    RowNumber,
    /// A text of an element in a record, an attribute of a formula, a text outside records.
    Text(&'a [u8]),
    Attribute(&'static [u8]),
    Loose,
}

struct Template<'a> {
    record: bool,
    shared: bool,
    row: bool,
    ops: Vec<Op<'a>>,
}

/// The steps of a template; None for one that cannot be.
fn compile(t: &[u8]) -> Option<Template<'_>> {
    let first = if t[0] == b'<' { local(t) } else { &[][..] };
    let open = !matches!(t.get(1), Some(b'/' | b'?' | b'!'));
    let record = open && (first == b"c" || first == b"si");
    let row = open && first == b"row";
    let head = if t[0] == b'<' { tag_len(t)? } else { 0 };
    let shared = record && attribute(&t[..head], b"t").is_some_and(|(a, b)| &t[a..b] == b"s");
    let mut ops = Vec::new();
    let mut bytes = |ops: &mut Vec<_>, from: usize, to: usize| {
        if from < to {
            ops.push(Op::Bytes(&t[from..to]));
        }
    };
    let mut at = 0;
    if let Some(hole) = t[..head].iter().position(|&c| c == HOLE) {
        bytes(&mut ops, 0, hole);
        ops.push(match (record, row) {
            (true, _) => Op::Ref,
            (_, true) => Op::RowNumber,
            _ => return None,
        });
        at = hole + 1;
    }
    // what has been written of the template, and what has been looked at
    let mut done = at;
    let mut inner: &[u8] = first;
    at = head;
    while at < t.len() {
        // the steps take many times the bytes of the template
        if ops.len() > MOST_ENTRIES {
            return None;
        }
        if t[at] == HOLE {
            bytes(&mut ops, done, at);
            ops.push(if record { Op::Text(inner) } else { Op::Loose });
            at += 1;
            done = at;
            continue;
        }
        if t[at] != b'<' {
            return None;
        }
        let tag = &t[at..at + tag_len(&t[at..])?];
        if tag.get(1) != Some(&b'/') {
            inner = local(tag);
            if inner.len() > LONGEST_NAME {
                return None;
            }
        }
        for (i, _) in tag.iter().enumerate().filter(|&(_, &c)| c == HOLE) {
            if inner != b"f" || !record || ops.len() > MOST_ENTRIES {
                return None;
            }
            bytes(&mut ops, done, at + i);
            ops.push(Op::Attribute(if tag[..i].ends_with(b"ref=\"") { b"@ref" } else { b"@si" }));
            done = at + i + 1;
        }
        at += tag.len();
    }
    bytes(&mut ops, done, t.len());
    Some(Template { record, shared, row, ops })
}

/// The entries of a list, one at a time.
#[derive(Clone, Copy)]
struct List<'a>(Option<&'a [u8]>);

impl<'a> List<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self(Some(data))
    }
    fn next(&mut self) -> Option<&'a [u8]> {
        let all = self.0?;
        match all.iter().position(|&c| c == b'\n') {
            Some(n) => {
                self.0 = Some(&all[n + 1..]);
                Some(&all[..n])
            }
            None => {
                self.0 = None;
                Some(all)
            }
        }
    }
}

struct Reader<'a> {
    state: State,
    refs: List<'a>,
    /// By column and element, in order.
    streams: Vec<((usize, &'a [u8]), List<'a>)>,
    out: Buffer<u8>,
    at: usize,
    scratch: Vec<u8>,
}

impl<'a> Reader<'a> {
    fn emit(&mut self, bytes: &[u8]) -> Option<()> {
        let to = self.out.get_mut(self.at..self.at + bytes.len())?;
        to.copy_from_slice(bytes);
        self.at += bytes.len();
        Some(())
    }
    /// A value with its line breaks put back.
    fn put(&mut self, value: &[u8]) -> Option<()> {
        let to = self.out.get_mut(self.at..self.at + value.len())?;
        for (to, &c) in to.iter_mut().zip(value) {
            *to = if c == BREAK { b'\n' } else { c };
        }
        self.at += value.len();
        Some(())
    }
    fn emit_scratch(&mut self) -> Option<()> {
        let scratch = core::mem::take(&mut self.scratch);
        let done = self.emit(&scratch);
        self.scratch = scratch;
        self.scratch.clear();
        done
    }
    fn value(&mut self, col: usize, name: &[u8]) -> Option<&'a [u8]> {
        let i = self.streams.binary_search_by(|s| (s.0.0, s.0.1).cmp(&(col, name))).ok()?;
        self.streams[i].1.next()
    }
    fn text(&mut self, col: usize, name: &[u8], shared: bool) -> Option<()> {
        let is_value = name == b"v";
        if is_value && shared {
            let v = self.value(col, b"s")?;
            if v.is_empty() {
                signed(self.state.next, &mut self.scratch);
                self.state.next = self.state.next.checked_add(1)?;
                return self.emit_scratch();
            }
            return self.put(v.strip_prefix(&[PLAIN]).unwrap_or(v));
        }
        let v = self.value(col, name)?;
        if let Some(diff) = v.strip_prefix(&[DIFF]) {
            if !is_value {
                return None;
            }
            let now = self.state.last[col]?.checked_add(number(diff)?)?;
            number_bounds(now)?;
            self.state.last[col] = Some(now);
            signed(now, &mut self.scratch);
            return self.emit_scratch();
        }
        let v = v.strip_prefix(&[PLAIN]).unwrap_or(v);
        if is_value {
            if let Some(n) = number(v) {
                self.state.last[col] = Some(n);
            }
        }
        self.put(v)
    }
}

fn number_bounds(v: i64) -> Option<()> {
    (v.unsigned_abs() < 1_000_000_000_000_000_000).then_some(())
}

/// Templates, streams and compiled steps that one form may have, and steps that one template may have.
const MOST_ENTRIES: usize = 1 << 18;

/// The `raw` bytes of the content again. None for what cannot be it.
pub fn unturn(stored: &[u8], raw: u64) -> Option<Buffer<u8>> {
    let raw = usize::try_from(raw).ok().filter(|&n| n as u64 <= MOST)?;
    // `turn` is given no more, and keeps no form that is longer than the content
    if stored.len() as u64 > MOST {
        return None;
    }
    let mut data = stored;
    let templates = section(&mut data)?;
    let mut codes = section(&mut data)?;
    let refs = section(&mut data)?;
    let mut streams: Vec<((usize, &[u8]), List)> = Vec::new();
    while !data.is_empty() {
        let col = usize::try_from(read_varint(&mut data)?).ok().filter(|&c| c < COLUMNS)?;
        let name = section(&mut data)?;
        let list = section(&mut data)?;
        let in_order = streams.last().is_none_or(|s| s.0 < (col, name));
        if name.len() > LONGEST_NAME || streams.len() == MOST_ENTRIES || !in_order {
            return None;
        }
        streams.push(((col, name), List::new(list)));
    }
    let mut r = Reader {
        state: State::new(),
        refs: List::new(refs),
        streams,
        out: Buffer::<u8>::with_size(raw),
        at: 0,
        scratch: Vec::with_capacity(32),
    };
    // where the templates begin and end
    let mut all: Vec<(u32, u32)> = Vec::new();
    let mut from = 0;
    for (i, &c) in templates.iter().enumerate() {
        if c == END {
            if i == from || all.len() == MOST_ENTRIES {
                return None;
            }
            all.push((from as u32, i as u32));
            from = i + 1;
        }
    }
    // the steps are kept for as many templates as have this many together; the others are compiled when used
    let mut kept: Vec<Option<Template>> = core::iter::repeat_with(|| None).take(all.len()).collect();
    let mut steps = 0;
    let mut once;
    let mut above = vec![NONE; COLUMNS];
    let mut before = NONE;
    while let Some((&code, rest)) = codes.split_first() {
        codes = rest;
        // the reference, where the code alone says that there is one
        let mut taken = None;
        let id = match code {
            ABOVE => {
                let cell = r.refs.next()?;
                let col = if cell.is_empty() { r.state.col + 1 } else { column(cell)?.0 };
                taken = Some(cell);
                *above.get(col)?
            }
            AGAIN => before,
            PLAIN_ABOVE => above[0],
            b'0'..=b'9' => {
                let mut id = u32::from(code - b'0');
                loop {
                    let (&c, rest) = codes.split_first()?;
                    codes = rest;
                    match c {
                        NAMED => break id,
                        b'0'..=b'9' => id = id.checked_mul(10)?.checked_add(u32::from(c - b'0'))?,
                        _ => return None,
                    }
                }
            }
            _ => return None,
        };
        let &(a, b) = all.get(id as usize)?;
        let t: &Template = match &kept[id as usize] {
            Some(_) => kept[id as usize].as_ref()?,
            None => {
                let new = compile(&templates[a as usize..b as usize])?;
                if steps + new.ops.len() <= MOST_ENTRIES {
                    steps += new.ops.len();
                    kept[id as usize].insert(new)
                } else {
                    once = new;
                    &once
                }
            }
        };
        if t.row {
            r.state.col = 0;
        }
        let mut col = 0;
        let mut referred = false;
        for &op in &t.ops {
            match op {
                Op::Bytes(bytes) => r.emit(bytes)?,
                Op::Ref => {
                    let cell = match taken {
                        Some(c) => c,
                        None => r.refs.next()?,
                    };
                    referred = true;
                    if cell.is_empty() {
                        col = r.state.col + 1;
                        if col >= COLUMNS {
                            return None;
                        }
                        column_name(col, &mut r.scratch);
                        decimal(r.state.row, &mut r.scratch);
                        r.emit_scratch()?;
                    } else {
                        col = column(cell)?.0;
                        r.emit(cell)?;
                    }
                    r.state.col = col;
                }
                Op::RowNumber => {
                    let text = r.refs.next()?;
                    let now = if text.is_empty() {
                        r.state.row.checked_add(1)?
                    } else {
                        u64::try_from(number(text)?).ok()?
                    };
                    r.state.row = now;
                    decimal(now, &mut r.scratch);
                    r.emit_scratch()?;
                }
                Op::Text(name) => r.text(col, name, t.shared)?,
                Op::Attribute(name) => {
                    let v = r.value(col, name)?;
                    r.put(v)?;
                }
                Op::Loose => {
                    let v = r.value(0, b"")?;
                    r.put(v)?;
                }
            }
        }
        if code == ABOVE && !referred {
            return None;
        }
        if t.record {
            above[col] = id;
        } else {
            before = id;
        }
    }
    (r.at == raw).then_some(r.out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sheet() -> Vec<u8> {
        let mut data = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<x:worksheet xmlns:x=\"u\">\n<x:sheetData>".to_vec();
        for i in 1..400 {
            data.extend(
                format!(
                    "<x:row r=\"{i}\" spans=\"1:5\"><x:c r=\"A{i}\" t=\"s\"><x:v>{}</x:v></x:c><x:c r=\"B{i}\" s=\"2\"><x:v>{}</x:v></x:c><x:c r=\"D{i}\"><x:f t=\"shared\" ref=\"D{i}:D9\" si=\"{i}\">B{i}*2</x:f><x:v>~{i}</x:v></x:c><x:c r=\"E{i}\" t=\"inlineStr\"><x:is><x:t>a\nb > c {i}</x:t></x:is></x:c><x:c/><x:c r=\"Z{}\" t=\"s\"><x:v>{}</x:v></x:c></x:row>\n",
                    i - 1,
                    1000 + i * 3,
                    i + 7,
                    i % 5,
                )
                .bytes(),
            );
        }
        data.extend_from_slice(b"</x:sheetData></x:worksheet>");
        data
    }

    #[test]
    fn restores_and_refuses() {
        let data = sheet();
        let stored = turn(&data).unwrap();
        assert!(stored.len() < data.len());
        assert!(unturn(&stored, data.len() as u64).unwrap()[..] == data[..]);
        for raw in [0, data.len() as u64 - 1, data.len() as u64 + 1, MOST + 1] {
            assert!(unturn(&stored, raw).is_none());
        }
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..30_000 {
            let mut bad = stored.clone();
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let at = seed as usize % bad.len();
            match seed >> 62 {
                0 => bad.truncate(at),
                1 => bad.insert(at, (seed >> 40) as u8),
                _ => bad[at] = (seed >> 32) as u8,
            }
            let _ = unturn(&bad, data.len() as u64);
        }
    }
}
