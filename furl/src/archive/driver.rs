//! Linux port: what Furl's `archive/writer.rs` does with ONE input that fits in one group (up to 192 MB), and its
//! counterpart for restoring it. Kept close to `load()`, `open_alone()`, `map()` and `finish()` there; the input is in
//! memory, never mapped. Everything below `encode_group()` and `decode_group()` is Furl's own code, unchanged.
//!
//! What restoring promises (`unpack`, `unpack_at_most`, `unpack_filtered`, `open`), for any `Packed` or bytes, changed
//! or made by hand:
//! - The result is exactly what was packed, or an error. Never shorter or longer, and never other bytes for a single
//!   change to the group table, the blocks, the mode, the size or the sums. `Sums` holds two hashes, 16 bytes: of the
//!   content and of the group table (`base::hash`, 64 bits in leaves of 1 MB). Accidental damage gets past one with a
//!   chance of about 1 in 2^64. It is not cryptographic: it is no defence against somebody who means to forge.
//! - No unwind leaves these functions.
//! - The caller names the largest content it accepts, L (`unpack`: 2 GiB; `unpack_filtered`: the file's size). Bytes
//!   behind the last block are refused.
//! - Memory, besides the packed input the caller holds, is at most `memory_most(L, threads)` =
//!   128 L + 10 `opened_most(L)` + (threads + 1) (80 MiB + 68 min(16 MiB, 4 L + `opened_most(L)`)). Every reservation that grows with the input is checked before
//!   it is made: first L; then the length of the group table (at most `table_most`) and the number of groups; then, from
//!   the table and the length fields in the blocks, the sum in `Needs`, which `needs` also hands to the caller before
//!   anything is restored. The terms of `Needs` and their factors are reasoned from the code (see each), not proved;
//!   the tests measure that peaks stay below it.
//! - Memory that cannot be had is an error. Not covered: the few small allocations that the standard library makes
//!   itself (job handles of the pool, boxed errors), which abort the process if even they fail, and the stacks of the
//!   pool's threads, which the caller's `Pool::new` has made before.
use core::ops::Range;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

use super::classify::{Survey, count_words};
use super::decode::{Ends, decode_whole, unpack_parts};
use super::encode::encode_group;
use super::group::{FilePart, GROUP_SIZES, Job, Owner, PATIENCE, RawBytes, RawGroup, pack_in_parts};
use super::index::{Codec, Group, Index, MOST_WITH_COPIES, NUMBERS, table_version, WITH_PICTURES, WITH_REMAKES};
use super::lone;
use crate::base::heap::{self, Roomy};
use super::opened::{self, Hands, Opened};
use super::repeats::{RepeatFinder, Window};
use crate::shape;
use crate::sqlite;
use crate::without::without;
use crate::base::bytes::{ByteReader, ByteWriter};
use crate::base::hash::{HASH_LEAF, hash_combine, hash_leaf};
use crate::base::memory::Stock;
use crate::base::pool::{Pool, Priority, attempt};
use crate::base::{Buffer, Fault, Res, SLACK};
use crate::cut;
use crate::codec::text::words::WordCounter;
use crate::{Level, StopToken};

pub struct Packed {
    /// One for every stretch of the input, in order.
    pub groups: Vec<Group>,
    /// All block payloads.
    pub payload: Vec<u8>,
    /// What Furl's index says about the group, packed as Furl packs it. Without header and file entries.
    pub index_bytes: usize,
    /// The groups hold what the line filter made of the file, not the file.
    pub filtered: bool,
    /// What restoring is checked against. Kept with `payload` and `groups` wherever they are kept.
    pub sums: Sums,
}
/// See the head of the file.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Sums {
    /// Of the file.
    pub content: u64,
    /// Of the group table and of `Packed::filtered`.
    pub table: u64,
}
impl Packed {
    /// Comparable with the size of an archive, short of its header and the entry of the file.
    pub fn size(&self) -> usize {
        self.payload.len() + self.index_bytes
    }
}

const PRIORITY: Priority = Priority::Urgent;

/// The name under which streams in the data stay as they are: for trials that are made while streams are opened.
pub const CLOSED: &str = "\0closed";

fn opens_files(level: Level) -> bool {
    matches!(level, Level::Balanced | Level::Strong | Level::Maximum)
}

/// The levels that take every group the thorough way.
fn thorough_level(level: Level) -> bool {
    matches!(level, Level::Strong | Level::Maximum)
}

/// `name` only matters for how Furl treats a big ZIP, gzip, PNG or PDF file. A tar of unlike files is cut into groups.
pub fn pack(data: &[u8], name: &str, level: Level, pool: &Pool) -> Res<Packed> {
    check_restorable(data.len() as u64)?;
    pack_cut(data, name, level, pool)
}

/// Refuses what `unpack` would refuse, before any work.
fn check_restorable(size: u64) -> Res {
    if size <= MOST_OUTPUT {
        return Ok(());
    }
    let detail = format!("{size} bytes in one input: at most {MOST_OUTPUT} can be restored");
    Err(crate::Error { code: crate::Errc::Io, detail, ..Default::default() }.into())
}

/// `pack` without its limit on the whole, which `unpack_filtered` does not have.
fn pack_cut(data: &[u8], name: &str, level: Level, pool: &Pool) -> Res<Packed> {
    if opens_files(level) && !without("cuts") {
        let parts = optional(|| Ok(Some(cut::stretches(data, pool.size()))), None)?;
        let parts = parts.unwrap_or_else(|| core::iter::once(0..data.len()).collect());
        pack_stretches(data, &parts, name, level, pool, false)
    } else {
        pack_stretches(data, core::slice::from_ref(&(0..data.len())), name, level, pool, false)
    }
}

/// The same for files joined one behind the other, where the caller knows where each begins: no headers are needed.
pub fn pack_files(data: &[u8], starts: &[usize], name: &str, level: Level, pool: &Pool) -> Res<Packed> {
    check_restorable(data.len() as u64)?;
    if without("cuts") {
        return pack_stretches(data, core::slice::from_ref(&(0..data.len())), name, level, pool, false);
    }
    let parts = optional(|| Ok(Some(cut::from_starts(data, starts, pool.size()))), None)?;
    let parts = parts.unwrap_or_else(|| core::iter::once(0..data.len()).collect());
    pack_stretches(data, &parts, name, level, pool, false)
}

/// A file with the line filter in front, where it pays. The mode says which: it has to be kept with the result.
/// The result always has groups: the short form of `lone` exists only sealed (`shorter_lone`, `pack_sealed`).
pub fn pack_filtered(data: &[u8], name: &str, level: Level, pool: &Pool) -> Res<(Packed, Option<shape::Mode>)> {
    pack_filtered_files(data, &[(0, data.len())], None, name, level, pool)
}

/// `pack_filtered` where the caller knows which stretches of `data` are whole files (in order, apart): each of them
/// that is a database can be taken apart. `later`: `data` begins with a later part of a database of this shape.
pub fn pack_filtered_files(
    data: &[u8], files: &[(usize, usize)], later: Option<sqlite::Geo>, name: &str, level: Level, pool: &Pool,
) -> Res<(Packed, Option<shape::Mode>)> {
    if let Some(turned) = turn_pages(data, files, later, name, level, pool)? {
        match pack_pages_turned(turned, name, level, pool)? {
            Ok(packed) => return Ok((packed, Some(shape::Mode::Pages))),
            Err(_) => return Ok((pack_cut(data, name, level, pool)?, None)),
        }
    }
    pack_filtered_lines(data, name, level, pool)
}

/// `pack_filtered` without databases taken apart: the filters for lines only.
pub fn pack_filtered_lines(data: &[u8], name: &str, level: Level, pool: &Pool) -> Res<(Packed, Option<shape::Mode>)> {
    if matches!(level, Level::Store) || data.is_empty() {
        return Ok((pack_cut(data, name, level, pool)?, None));
    }
    let filtered = || {
        // the thorough levels ask the standard one: what the fastest makes of a filter misled them on small tables
        let trial = if matches!(level, Level::Fast) { Level::Fast } else { Level::Balanced };
        let (mut mode, table) =
            shape::choose_in_front(data, |s| pack(s, name, trial, pool).map_or(usize::MAX, |p| p.size()));
        let mut columns = false;
        if let Some(table) = table {
            (mode, columns) = table_form(&sample_lines(data), data.len(), table, name, level, pool)?;
        }
        pack_turned(data, mode, columns, data.len(), name, level, pool).map(Some)
    };
    match optional(filtered, None)? {
        Some(made) => Ok(made),
        None => Ok((pack_cut(data, name, level, pool)?, None)),
    }
}

/// Data with its databases taken apart, ready for `pack_pages_turned`. The caller may let go of the data in between.
pub struct Turned {
    bytes: Vec<u8>,
    /// Of the data, as it was.
    size: usize,
    sum: u64,
    /// One database and nothing else.
    lone: bool,
}

/// The databases among `files` taken apart, where a trial at the standard level says that it pays. None at -1 and
/// without databases. Where all of `data` is small it is tried as a whole, and has to gain 1 %. Else the databases
/// alone, in samples (then 5 %) or whole (3 %), and what they share with the other bytes is held against them. The way back
/// has been checked.
pub fn turn_pages(
    data: &[u8], files: &[(usize, usize)], later: Option<sqlite::Geo>, name: &str, level: Level, pool: &Pool,
) -> Res<Option<Turned>> {
    optional(|| taken_apart(data, files, later, name, level, pool), None)
}

/// Runs what packing can do without. Its failure, whatever it is, a panic too, gives `without` instead: no filter and
/// no second coder may make packing fail. The caller's own word to stop and a failed disk are passed on, and so is any
/// lack of memory: what is packed must not depend on the machine.
pub(super) fn optional<T>(work: impl FnOnce() -> Res<T>, without: T) -> Res<T> {
    let before = heap::refusals();
    let made = attempt(work);
    // (a step may have given up quietly where the heap refused it)
    if heap::refusals() != before {
        return Err(Fault::NoMemory);
    }
    match made {
        Err(e @ (Fault::Cancelled | Fault::DiskFailed | Fault::NoMemory)) => Err(e),
        made => Ok(made.unwrap_or(without)),
    }
}

fn taken_apart(
    data: &[u8], files: &[(usize, usize)], later: Option<sqlite::Geo>, name: &str, level: Level, pool: &Pool,
) -> Res<Option<Turned>> {
    // (not at -1: rebuilding pages takes longer than restoring the file as it is)
    if !opens_files(level) || without("pages") {
        return Ok(None);
    }
    let taken = &sqlite::taken(data, files, later)[..];
    if taken.is_empty() {
        return Ok(None);
    }
    // one database that is all there is shares nothing
    let lone = taken.len() == 1 && taken[0].from == 0 && taken[0].to == data.len();
    let size = |d: &[u8]| pack(d, name, Level::Balanced, pool).map(|p| p.size() as u128);
    let trees = sqlite::all_trees(data, taken, pool)?;
    let pays = if data.len() <= sqlite::WHOLE_TRIAL {
        size(&sqlite::forward(data, taken, &trees, pool)?)? * 100 < size(data)? * 99
    } else {
        let (plain, apart, sampled) = sqlite::trial(data, taken, &trees, pool)?;
        let (found, of) = if lone { (0, 1) } else { sqlite::shared(data, taken) };
        let (found, of) = (found as u128, of.max(1) as u128);
        // a large database that would gain under 5 % is left as it is: the way back takes longer
        let most = if sampled { 95 } else { 97 };
        size(&apart)? * 100 * of < size(&plain)? * (most * of).saturating_sub(100 * found)
    };
    if !pays {
        return Ok(None);
    }
    let bytes = sqlite::forward(data, taken, &trees, pool)?;
    if bytes.len() as u64 > most_turned(data.len()) || sqlite::inverse(&bytes, data.len(), pool)? != data {
        return Ok(None);
    }
    Ok(Some(Turned { size: data.len(), sum: content_sum(data, pool)?, bytes, lone }))
}

/// Turned data is cut into groups of at most this size.
const PAGES_GROUP: usize = 40 << 20;

/// Packs what `turn_pages` made; the mode of the result is `Pages`. Where that could not be restored within the limits,
/// the data comes back as it was.
pub fn pack_pages_turned(turned: Turned, name: &str, level: Level, pool: &Pool) -> Res<Result<Packed, Vec<u8>>> {
    let Turned { bytes, size, sum, lone } = turned;
    // in groups side by side: one group leaves threads idle, when packing and when restoring (the number goes by size only).
    // Not where there are other bytes: these may repeat each other across any cut.
    let n = if lone { bytes.len().div_ceil(PAGES_GROUP) } else { 1 };
    let parts: Vec<_> = (0..n).map(|i| bytes.len() * i / n..bytes.len() * (i + 1) / n).collect();
    let made = optional(|| pack_stretches(&bytes, &parts, name, level, pool, false).map(Some), None)?;
    let Some(mut packed) = made.filter(|p| restorable(p, most_turned(size), size as u64, true)) else {
        return Ok(Err(sqlite::inverse(&bytes, size, pool)?));
    };
    packed.filtered = true;
    let table = table_sum(&table_bytes(&packed.groups), true);
    packed.sums = Sums { content: sum, table };
    Ok(Ok(packed))
}

/// A small text file is also given to brotli's coder (`lone`). The finished sealed stream of that, if it is smaller
/// than `packed_size` (`Packed::size` of what our own coder made of the same data).
pub fn shorter_lone(data: &[u8], level: Level, packed_size: usize, pool: &Pool) -> Res<Option<Vec<u8>>> {
    let other = || {
        if matches!(level, Level::Store) || !lone::fits(data) {
            return Ok(None);
        }
        let stream = lone::pack(data, level)?;
        // the sealed form, less one: what `Packed::size` counts in front of the blocks
        if stream.len() + lone::header(data.len()) - 1 >= packed_size || stream.len() > lone::most_stream(data.len()) {
            return Ok(None);
        }
        lone::seal(&stream, data.len(), content_sum(data, pool)?).map(Some)
    };
    optional(other, None)
}

/// `pack_filtered` and `seal` in one, with the short form where that is smaller. For `open`.
pub fn pack_sealed(data: &[u8], name: &str, level: Level, pool: &Pool) -> Res<Vec<u8>> {
    let (packed, mode) = pack_filtered(data, name, level, pool)?;
    match shorter_lone(data, level, packed.size(), pool)? {
        Some(sealed) => Ok(sealed),
        None => seal(&packed, mode, data.len(), pool),
    }
}

/// How a table is best taken: turned at its fields, whole or cut at its columns; or as any other file, with the filter
/// for numbers where that saves 3 %. Tried on a sample at the level itself. Cut, it restores many times sooner: taken
/// unless that makes it 0.5 % larger. Turned at all, it has to come out smaller than the other way, and by 1 % unless it
/// is not slower to restore. Gives the mode and whether to cut.
fn table_form(
    sample: &[u8],
    // the length of the file
    of: usize,
    table: shape::Mode,
    name: &str,
    level: Level,
    pool: &Pool,
) -> Res<(Option<shape::Mode>, bool)> {
    // size and cycles to restore; None where that filter cannot be used
    let tried = |mode, columns| -> Res<Option<(u64, u64)>> {
        let (packed, done) = pack_turned(sample, mode, columns, of, name, level, pool)?;
        let cycles = restoring_cycles(&packed, done, sample.len());
        Ok((done == mode).then_some((packed.size() as u64, cycles)))
    };
    let Some(mut plain) = tried(None, false)? else { return Ok((None, false)) };
    let mut first = None;
    if let Some(numbers) = tried(Some(shape::Mode::Numbers), false)?
        && numbers.0 * 100 < plain.0 * 97
    {
        (plain, first) = (numbers, Some(shape::Mode::Numbers));
    }
    let (Some(whole), Some(cut)) = (tried(Some(table), false)?, tried(Some(table), true)?) else {
        return Ok((first, false));
    };
    let columns = cut.0 * 200 <= whole.0 * 201;
    let turned = if columns { cut } else { whole };
    let pays = turned.0 < plain.0 && (turned.0 * 100 <= plain.0 * 99 || turned.1 <= plain.1);
    Ok(if pays { (Some(table), columns) } else { (first, false) })
}

/// Packs `data` with the filter in front; without one where there is no mode or the filter cannot be used. `columns`:
/// cut at the borders of the columns, one group each, and nothing that only one thread can restore.
fn pack_turned(
    data: &[u8],
    mode: Option<shape::Mode>,
    columns: bool,
    // the length of the file that `data` is, or is a sample of
    of: usize,
    name: &str,
    level: Level,
    pool: &Pool,
) -> Res<(Packed, Option<shape::Mode>)> {
    let turned = mode.and_then(|m| Some((m, shape::forward_with_borders(data, m)?)));
    // (what `unpack_filtered` accepts)
    let Some((mode, (turned, borders))) = turned.filter(|(_, t)| t.0.len() as u64 <= most_turned(data.len())) else {
        return Ok((pack_cut(data, name, level, pool)?, None));
    };
    let made = optional(
        || {
            Ok(Some(if columns {
                // (the filter changes the length of the file as it does that of the sample)
                let whole = (turned.len() as u128 * of as u128 / data.len().max(1) as u128) as usize;
                let parts = shape::column_stretches(&borders, turned.len(), whole);
                pack_stretches(&turned, &parts, name, level, pool, true)?
            } else {
                pack_cut(&turned, name, level, pool)?
            }))
        },
        None,
    )?;
    let Some(packed) = made.filter(|p| restorable(p, most_turned(data.len()), data.len() as u64, true)) else {
        return Ok((pack_cut(data, name, level, pool)?, None));
    };
    // the sum is that of the file, not of what the groups hold
    let mut packed = packed;
    packed.filtered = true;
    let table = table_sum(&table_bytes(&packed.groups), true);
    packed.sums = Sums { content: content_sum(data, pool)?, table };
    Ok((packed, Some(mode)))
}

/// What restoring costs on one thread, in cycles, roughly: by the coder of each block, measured per byte where it is not
/// counted, and the filter on top. From the packed data alone, so that the choice does not depend on the machine.
fn restoring_cycles(packed: &Packed, mode: Option<shape::Mode>, size: usize) -> u64 {
    let blocks = packed.groups.iter().flat_map(|g| &g.blocks);
    let coded: u64 = blocks
        .map(|b| {
            let raw: u64 = b.pieces.iter().map(|p| u64::from(p.size)).sum();
            match b.codec {
                Codec::Lz => b.work,
                Codec::Stored | Codec::Dictionary => raw,
                Codec::Quick => 7 * raw,
                Codec::Sorted => 45 * raw,
                _ => 135 * raw,
            }
        })
        .sum();
    coded + if mode.is_some() { 4 * size as u64 } else { 0 }
}

/// Whole lines from six places spread from the start to the end of `data`, together a tenth of it and 48 KB at least.
fn sample_lines(data: &[u8]) -> Vec<u8> {
    const PLACES: usize = 6;
    let each = (data.len() / 64).max(8 << 10);
    if PLACES * each >= data.len() {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(PLACES * each);
    for k in 0..PLACES {
        let from = (data.len() - each) / (PLACES - 1) * k;
        let part = &data[from..from + each];
        let first = if k == 0 { 0 } else { part.iter().position(|&c| c == b'\n').map_or(each, |i| i + 1) };
        let last = part.iter().rposition(|&c| c == b'\n').map_or(0, |i| i + 1);
        out.extend_from_slice(&part[first..last.max(first)]);
    }
    out
}

/// The filter makes a file less than four times as long.
fn most_turned(size: usize) -> u64 {
    (size as u64).saturating_mul(4) + (1 << 16)
}

/// What a group may always have opened: so many times what it holds of the file.
const OPENED_TIMES: u64 = 16;
/// Smaller files may open more: up to this in all, but no more than `FLOOR_TIMES` their size (deflate cannot open
/// further), so that a tiny limit stays tiny.
const OPENED_FLOOR: u64 = 192 << 20;
const FLOOR_TIMES: u64 = 1024;
/// Room for the notes about what has been opened.
const NOTES: u64 = 1 << 20;
/// Work memory of a thread whatever the block's size: model tables of up to 75 MiB, and some.
const PER_THREAD: u64 = 80 << 20;
/// No piece is longer (the packer's `MOST_PIECE`).
const PIECE_MOST: u64 = 16 << 20;

/// What the packer lets a file of `size` bytes open, in all.
fn open_room(size: u64) -> u64 {
    size.saturating_mul(OPENED_TIMES).max(size.saturating_mul(FLOOR_TIMES).min(OPENED_FLOOR))
}

/// No more than this is opened in the restoring of `size` bytes: max(16 size, min(1024 size, 192 MiB)) + 1 MiB.
pub fn opened_most(size: u64) -> u64 {
    open_room(size).saturating_add(NOTES)
}

/// The longest group table for a file of `size` bytes.
pub fn table_most(size: u64) -> u64 {
    (size / 2).saturating_add(1 << 20)
}

/// Stretches are no shorter than 64 KB, except at the ends.
fn groups_most(restored: u64) -> u64 {
    (restored / (16 << 10)).saturating_add(64)
}

/// The bound at the head of the file.
pub fn memory_most(size: u64, threads: u32) -> u64 {
    let piece = size.saturating_mul(4).saturating_add((64 << 10) + opened_most(size)).min(PIECE_MOST);
    size.saturating_mul(128)
        .saturating_add(opened_most(size).saturating_mul(10))
        .saturating_add((u64::from(threads) + 1) * (PER_THREAD + 68 * piece))
}

/// What restoring takes at most, besides the packed input, as a sum of reservations.
#[derive(Clone, Copy, Default, Debug)]
pub struct Needs {
    /// The group table, written out and read back: 64 bytes for every byte of it.
    pub table: u64,
    /// Every group whole, with what it has opened, while its blocks are restored.
    pub groups: u64,
    /// The result, and for a filtered file what the groups hold, which is turned back into it.
    pub output: u64,
    /// For every block 8 bytes for every byte of its content (the stream or the sorted bytes, the text, the copies, the
    /// work memory of the block sort) and a copy of its packed bytes.
    pub blocks: u64,
    /// 8 bytes for every byte that the length field of a dictionary block asks for.
    pub dictionaries: u64,
    /// The lists of `shape::inverse` for pieces that are turned by numbers, 56 bytes for a byte, as many of the largest
    /// as there are threads.
    pub numbers: u64,
    /// The lists of `shape::inverse` for a filtered file: 72 bytes for a byte of it.
    pub inverse: u64,
    /// For every thread: the fixed work memory of the decoders (`PER_THREAD`) and 12 bytes for a byte of the largest block.
    pub threads: u64,
}
impl Needs {
    pub fn total(&self) -> u64 {
        [self.table, self.groups, self.output, self.blocks, self.dictionaries, self.numbers, self.inverse, self.threads]
            .into_iter()
            .fold(0, u64::saturating_add)
    }
}

/// Checks what the table and the length fields ask for, before any of it is reserved, and adds it up. `most`: of what
/// the groups hold of the content; `size`: of the file. `table`: length of the table written out.
fn plan(groups: &[Group], payload: &[u8], table: u64, filtered: bool, most: u64, size: u64, threads: u64) -> Res<Needs> {
    if groups.len() as u64 > groups_most(most) {
        return Err(Fault::Damaged);
    }
    let (mut total, mut end, mut opened) = (0u64, 0u64, 0u64);
    let mut needs = Needs { table: table.saturating_mul(64), ..Default::default() };
    let mut turned: Vec<u64> = Vec::new();
    let mut largest = 0u64;
    for g in groups {
        let whole = g.raw_size.checked_add(g.opened).filter(|&w| w <= MOST_WITH_COPIES).ok_or(Fault::Damaged)?;
        // and the groups follow one another in the content
        if g.start != total {
            return Err(Fault::Damaged);
        }
        total = total.checked_add(g.raw_size).filter(|&t| t <= most).ok_or(Fault::Damaged)?;
        opened = opened.saturating_add(g.opened);
        // blocks lie one behind the other, with nothing between
        if g.at != end {
            return Err(Fault::Damaged);
        }
        end = g.at.checked_add(g.size).filter(|&e| e <= payload.len() as u64).ok_or(Fault::Damaged)?;
        needs.groups += whole + 2 * SLACK as u64;
        for b in &g.blocks {
            let content: u64 = b.pieces.iter().map(|p| u64::from(p.size)).sum();
            largest = largest.max(content);
            needs.blocks = needs.blocks.saturating_add(8 * content + u64::from(b.size));
            if b.pieces.iter().any(|p| u64::from(p.size) > PIECE_MOST) {
                return Err(Fault::Damaged);
            }
            for p in b.pieces.iter().filter(|p| p.transform & NUMBERS != 0) {
                turned.add(p.size.into());
            }
            if b.codec == Codec::Dictionary {
                let from = g.at.checked_add(b.at).ok_or(Fault::Damaged)?;
                let part = payload.get(from as usize..(from + u64::from(b.size)) as usize).ok_or(Fault::Damaged)?;
                let asks = match part.split_first().ok_or(Fault::Damaged)? {
                    (0, rest) => rest.len() as u64,
                    (_, rest) => ByteReader::new(rest).number(),
                };
                if asks > whole + (64 << 10) {
                    return Err(Fault::Damaged);
                }
                needs.dictionaries += 8 * asks;
            }
        }
    }
    // no bytes behind the end, and no more packed bytes than what they can stand for
    let held = needs.groups;
    if opened > opened_most(size) || end != payload.len() as u64 || end > held + held / 8 + (1 << 20) {
        return Err(Fault::Damaged);
    }
    turned.sort_unstable_by_key(|&n| core::cmp::Reverse(n));
    needs.numbers = 56 * turned.iter().take(threads as usize).sum::<u64>();
    if filtered {
        needs.output = total + size;
        needs.inverse = 72 * size.min(total) + (64 << 10);
    } else {
        needs.output = total;
    }
    needs.threads = threads * (12 * largest.min(16 << 20) + PER_THREAD);
    let scanlines = groups.iter().flat_map(|g| &g.pictures).map(|p| p.raw);
    let (all, one) = scanlines.fold((0u64, 0u64), |(all, one), n| (all.saturating_add(n), one.max(n)));
    if all > opened_most(size) {
        return Err(Fault::Damaged);
    }
    needs.groups = needs.groups.saturating_add(all);
    if one != 0 {
        needs.threads += threads * (4 * one + (16 << 20));
    }
    Ok(needs)
}

fn opened_of(groups: &[Group]) -> u64 {
    groups.iter().fold(0, |a, g| a.saturating_add(g.opened))
}

/// The group table as bytes, for its sum and for the checks of Furl's index parser.
fn table_bytes(groups: &[Group]) -> Vec<u8> {
    let mut plain = ByteWriter::new();
    let version = table_version(groups);
    Index::default().serialize_groups(&mut plain, version);
    // the head of an index without groups, but for their number
    let mut all = ByteWriter::new();
    all.bytes(&plain.data()[..plain.data().len() - 1]);
    Index::serialize_list(groups, &mut all, version);
    heap::copy_of(all.data())
}

fn table_sum(table: &[u8], filtered: bool) -> u64 {
    hash_leaf(table, u64::from(filtered))
}

/// `base::hash::hash_bytes` on the pool's threads.
fn content_sum(data: &[u8], pool: &Pool) -> Res<u64> {
    let leaves: Vec<AtomicU64> = heap::gather((0..data.len().div_ceil(HASH_LEAF).max(1)).map(|_| AtomicU64::new(0)));
    pool.each(leaves.len(), PRIORITY, |k| {
        let part = &data[k * HASH_LEAF..data.len().min((k + 1) * HASH_LEAF)];
        leaves[k].store(hash_leaf(part, 0), Ordering::Relaxed);
        Ok(())
    })?;
    let leaves: Vec<u64> = heap::gather(leaves.into_iter().map(AtomicU64::into_inner));
    Ok(hash_combine(&leaves, data.len() as u64))
}

/// The pieces of a stretch that is too long for one group. Small enough that Furl's index parser takes them too.
const PIECE: usize = 256 << 20;

/// Stretches longer than `most` are cut into equal pieces of at most `piece`. All others stay as they are.
fn cut_to_fit(parts: &[Range<usize>], most: usize, piece: usize) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    for p in parts {
        if p.len() <= most {
            out.push(p.clone());
            continue;
        }
        let each = p.len().div_ceil(p.len().div_ceil(piece));
        out.extend(p.clone().step_by(each).map(|at| at..p.end.min(at + each)));
    }
    out
}

/// Restores what `pack_filtered` made. `size`: that of the file.
pub fn unpack_filtered(packed: &Packed, mode: Option<shape::Mode>, size: usize, pool: &Pool) -> Res<Vec<u8>> {
    attempt(|| {
        if packed.filtered != mode.is_some() {
            return Err(Fault::Damaged);
        }
        let most = if mode.is_some() { most_turned(size) } else { size as u64 };
        let (back, sum) = restore(packed, pool, most, size as u64, mode.is_none())?;
        let (out, sum) = match mode {
            Some(mode) => {
                let out = match mode {
                    shape::Mode::Pages => sqlite::inverse(&back, size, pool)?,
                    _ => shape::inverse(&back, mode, size).ok_or(Fault::Damaged)?,
                };
                drop(back);
                let sum = content_sum(&out, pool)?;
                (out, sum)
            }
            None => (back, sum),
        };
        if out.len() != size || sum != packed.sums.content {
            return Err(Fault::Damaged);
        }
        Ok(out)
    })
}

/// Calls body(i) for i in 0..n, each on a thread that is not the pool's (what packs and restores a group expects that),
/// no more of them at a time than the pool has threads.
fn side_by_side<T: Send>(sizes: &[u64], pool: &Pool, body: impl Fn(usize) -> Res<T> + Sync) -> Res<Vec<T>> {
    let n = sizes.len();
    if n == 1 {
        return Ok(vec![body(0)?]);
    }
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| core::cmp::Reverse(sizes[i]));
    let next = AtomicUsize::new(0);
    let done: Vec<Mutex<Option<Res<T>>>> = (0..n).map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| -> Res {
        for _ in 0..pool.size().min(n) {
            std::thread::Builder::new()
                .spawn_scoped(scope, || {
                    loop {
                        let Some(&i) = order.get(next.fetch_add(1, Ordering::Relaxed)) else { break };
                        let r = body(i);
                        *done[i].lock().unwrap() = Some(r);
                    }
                })
                .map_err(|_| Fault::NoMemory)?;
        }
        Ok(())
    })?;
    done.into_iter().map(|x| x.into_inner().unwrap().unwrap_or(Err(Fault::Damaged))).collect()
}

fn pack_stretches(data: &[u8], parts: &[Range<usize>], name: &str, level: Level, pool: &Pool, light: bool) -> Res<Packed> {
    // the unpacker refuses a group of more than MOST_WITH_COPIES bytes
    let parts = &cut_to_fit(parts, MOST_WITH_COPIES as usize, PIECE);
    let sizes: Vec<u64> = parts.iter().map(|p| p.len() as u64).collect();
    // what may be opened is shared by the groups in proportion to their size
    let (room, all) = (u128::from(open_room(data.len() as u64)), data.len().max(1) as u128);
    let done = side_by_side(&sizes, pool, |i| {
        let share = (room * parts[i].len() as u128 / all) as u64;
        pack_group(&data[parts[i].clone()], name, level, pool, light, share)
    })?;
    let mut groups = Vec::new();
    let mut payload = Vec::new();
    let (mut held, mut version) = (0, 2);
    for (part, (mut group, own)) in parts.iter().zip(done) {
        group.start = part.start as u64;
        group.held = held;
        group.at = payload.len() as u64;
        held = group.held_end();
        if !group.remakes.is_empty() {
            version = version.max(table_version(core::slice::from_ref(&group)));
        }
        payload.extend_from_slice(&own);
        groups.push(group);
    }
    for b in groups.iter().flat_map(|g| &g.blocks) {
        let raw: u64 = b.pieces.iter().map(|p| u64::from(p.size)).sum();
        if std::env::var_os("FURL_ACCOUNT").is_none() {
            break;
        }
        eprintln!("BLOCK codec={} lane={} size={} raw={raw}", b.codec as u8, b.lane as u8, b.size);
    }
    let mut plain = ByteWriter::new();
    let index = Index { level, groups, ..Default::default() };
    index.serialize_groups(&mut plain, version);
    let index_bytes = 4 + pack_in_parts(plain.data(), pool)?.len();
    let table = table_sum(&table_bytes(&index.groups), false);
    let sums = Sums { content: content_sum(data, pool)?, table };
    let packed = Packed { groups: index.groups, payload, index_bytes, filtered: false, sums };
    // for the turned data of a filtered file `pack_filtered` asks again, with the file's size
    if !restorable(&packed, data.len() as u64, data.len() as u64, false) {
        let detail = "this input cannot be restored within the library's limits".into();
        return Err(crate::Error { code: crate::Errc::Io, detail, ..Default::default() }.into());
    }
    Ok(packed)
}

/// Whether restoring takes this at any number of threads.
fn restorable(packed: &Packed, most: u64, size: u64, filtered: bool) -> bool {
    let table = table_bytes(&packed.groups).len() as u64;
    // one thread is enough to ask: `memory_most` grows with each further one by more than `Needs` does
    let Ok(needs) = plan(&packed.groups, &packed.payload, table, filtered, most, size, 1) else { return false };
    table <= table_most(size) && needs.total() <= memory_most(size, 1)
}

/// The thorough level is never larger than the standard one on a small group or on what hardly shrinks, where trying
/// both costs little.
fn pack_group(data: &[u8], name: &str, level: Level, pool: &Pool, light: bool, share: u64) -> Res<(Group, Vec<u8>)> {
    let first = pack_group_at(data, name, level, pool, light, share)?;
    if thorough_level(level) && (data.len() <= 128 << 10 || first.1.len() as u64 * 10 > data.len() as u64 * 9) {
        let other = pack_group_at(data, name, Level::Balanced, pool, light, share)?;
        if other.1.len() < first.1.len() {
            return Ok(other);
        }
    }
    Ok(first)
}

fn pack_group_at(
    data: &[u8], name: &str, level: Level, pool: &Pool, light: bool, share: u64,
) -> Res<(Group, Vec<u8>)> {
    let size = data.len();
    let stop = StopToken::new();
    let bytes_done = AtomicU64::new(0);
    let job = Job { pool, stop: &stop, bytes_done: &bytes_done, light };
    let store = level == Level::Store;
    let small = size as u64 <= PATIENCE.file.load(Ordering::Relaxed);
    let thorough = thorough_level(level) || (level == Level::Balanced && small);
    let alone = size as u64 >= GROUP_SIZES.worth_mapping.load(Ordering::Relaxed) && !store;
    let by_name = name.rsplit_once('.').is_some_and(|(_, x)| {
        ["zip", "jar", "apk", "docx", "xlsx", "pptx", "odt", "epub", "gz", "tgz", "png", "pdf"]
            .contains(&x.to_ascii_lowercase().as_str())
    });
    let worth_opening =
        opens_files(level) && (thorough || size as u64 <= PATIENCE.packed.load(Ordering::Relaxed) || by_name);

    let mut raw = Buffer::<u8>::with_size(size);
    raw.clear_slack();
    raw.copy_from_slice(data);
    let files = vec![FilePart { offset: 0, size: size as u64, file_offset: 0 }];
    let check = || Ok(());
    let hands = Hands { pool, priority: PRIORITY, check: &check };
    let most = |thorough: bool| {
        let base = if thorough { &GROUP_SIZES.thorough } else { &GROUP_SIZES.with_copies };
        base.load(Ordering::Relaxed) / 4 * 5
    };
    let look_all = |raw: RawBytes, files: &[FilePart], repeats: &RepeatFinder, quick: bool| -> Res<Survey> {
        let survey = Survey::new(files, raw.len(), quick);
        pool.each(raw.len().div_ceil(Survey::STRETCH), PRIORITY, |i| {
            unsafe {
                survey.look(raw.ptr(), i);
                repeats.sample_all(raw.ptr(), i);
            }
            Ok(())
        })?;
        Ok(survey)
    };

    // ---- Furl's choice of how to look at the group

    let mut parts = files.clone();
    let (mut remakes, mut holes, mut more) = (Vec::new(), Vec::new(), 0u64);
    let mut pictured = Vec::new();
    let effort = match level {
        Level::Strong => Some((4, 0.0, Level::Strong)),
        Level::Maximum => Some((5, 75.0, Level::Maximum)),
        _ => None,
    };
    let forms = opens_files(level);
    let mut words: Vec<WordCounter> = Vec::new();
    let mut draft: Option<Opened> = None;
    if name != CLOSED && ((alone && worth_opening) || (thorough && !store && !alone)) {
        let sure = most(thorough).saturating_sub(size as u64).min(share);
        let room = most(false).saturating_sub(size as u64).min(share);
        let bytes = RawBytes::new(raw.ptr(), size);
        // without the streams opened if opening them fails
        draft = optional(
            || {
                let found = opened::find(bytes, &files, None, room, sure, &hands)?;
                if alone && found.is_empty() {
                    return Ok(None);
                }
                let mut o = Opened::default();
                o.add(found.open(bytes, &files, level, &hands, effort, forms)?);
                Ok(Some(o))
            },
            None,
        )?;
    }
    let mut survey = None;
    let mut repeats = None;
    if draft.is_none() {
        if alone && !thorough {
            // sampled, as when Furl maps a big file
            let s = Survey::new(&files, size, true);
            let r = RepeatFinder::new(size);
            const BATCH: usize = 4;
            let stretches = size.div_ceil(Survey::STRETCH);
            words.resize_with(stretches.div_ceil(BATCH), WordCounter::default);
            let bytes = RawBytes::new(raw.ptr(), size);
            pool.each_of(&mut words, PRIORITY, |b, words| {
                for k in b * BATCH..stretches.min((b + 1) * BATCH) {
                    unsafe { s.look(bytes.ptr(), k) };
                    let samples = s.cells_of(k).flat_map(|c| s.samples(c).map(move |(at, n)| (c, at, n)));
                    let windows: Vec<Window> = samples
                        .map(|(c, at, n)| {
                            let sample = unsafe { bytes.part(at as usize, n) };
                            let x = s.cells()[c as usize].seen();
                            if x.look.is_text() {
                                count_words(sample, x, words);
                            }
                            Window { bytes: sample, at }
                        })
                        .collect();
                    r.sample(k, windows.into_iter(), true);
                }
                Ok(())
            })?;
            (survey, repeats) = (Some(s), Some(r));
        } else if store {
            survey = Some(Survey::new(&files, size, !thorough));
        } else {
            let r = RepeatFinder::new(size);
            survey = Some(look_all(RawBytes::new(raw.ptr(), size), &files, &r, !thorough)?);
            repeats = Some(r);
            if opens_files(level) && name != CLOSED {
                let room = most(false).saturating_sub(size as u64).min(share);
                let bytes = RawBytes::new(raw.ptr(), size);
                draft = optional(
                    || {
                        let found = opened::find(bytes, &files, None, room, room, &hands)?;
                        let mut o = Opened::default();
                        o.add(found.open(bytes, &files, level, &hands, effort, forms)?);
                        Ok((!o.is_empty()).then_some(o))
                    },
                    None,
                )?;
            }
        }
    }
    if let Some(o) = draft {
        // contents of packed streams go behind the file, and all of it is looked at again
        more = o.size();
        if !o.is_empty() {
            let mut all = Buffer::<u8>::with_size(size + more as usize);
            all.clear_slack();
            all[..size].copy_from_slice(data);
            let placed = o.place(size as u64, &mut all[size..], pool, PRIORITY)?;
            raw = all;
            parts.extend_from_slice(&placed.files);
            (remakes, pictured, holes) = (placed.remakes, placed.pictures, placed.holes);
        }
        let whole = size + more as usize;
        let r = RepeatFinder::new(whole);
        survey = Some(look_all(RawBytes::new(raw.ptr(), whole), &parts, &r, false)?);
        repeats = Some(r);
    }
    let survey = survey.expect("looked at");

    // ---- pack

    let whole = size + more as usize;
    let space = Stock::new();
    let group = RawGroup {
        bytes: RawBytes::new(raw.ptr(), whole),
        scratch: true,
        owner: Some(Owner::new(|| {})),
        read: None,
        view: None,
        leaves: &[],
        words: &words,
        space: &space,
        opened: more,
        remakes,
        pictures: pictured,
        holes: &holes,
        last: true,
        alone: true,
        thorough,
        nearly_done: &|| {},
    };
    let payload = Mutex::new(Vec::new());
    let sink = |_: usize, at: u64, block: &[u8]| {
        let mut p = payload.lock().unwrap();
        let end = at as usize + block.len();
        if p.len() < end {
            p.resize(end, 0);
        }
        p[at as usize..end].copy_from_slice(block);
        Ok(())
    };
    let group = encode_group(group, &parts, &survey, repeats.as_ref(), &[], level, job, &sink)?;
    drop(raw);
    Ok((group, payload.into_inner().unwrap()))
}

/// No more than this is restored by `unpack`, whatever the group table says.
const MOST_OUTPUT: u64 = 2 << 30;

/// Asks Linux for large pages for a buffer that is still untouched: a tenth of the page faults.
fn advise_large(out: &mut Vec<u8>) {
    #[cfg(target_os = "linux")]
    if out.capacity() >= 4 << 20 {
        unsafe extern "C" {
            fn madvise(addr: *mut u8, length: usize, advice: i32) -> i32;
        }
        let skip = out.as_ptr().align_offset(4096);
        // SAFETY: inside the buffer; the advice changes no byte
        unsafe { madvise(out.as_mut_ptr().add(skip), (out.capacity() - skip) & !4095, 14) };
    }
}

/// Restores the input.
pub fn unpack(packed: &Packed, pool: &Pool) -> Res<Vec<u8>> {
    unpack_at_most(packed, pool, MOST_OUTPUT)
}

/// The same with the caller's limit on the restored size. Refuses what went through the line filter: that is for
/// `unpack_filtered`.
pub fn unpack_at_most(packed: &Packed, pool: &Pool, limit: u64) -> Res<Vec<u8>> {
    attempt(|| {
        if packed.filtered {
            return Err(Fault::Damaged);
        }
        let (out, sum) = restore(packed, pool, limit, limit, true)?;
        if sum != packed.sums.content {
            return Err(Fault::Damaged);
        }
        Ok(out)
    })
}

/// The library's own container: `FPK`, the format, the mode, the size, the two sums, the length of the group table, the
/// table (packed) and the blocks. Format 1 is the first. Format 2 is the short one of `lone`: `FPK`, 2, the size,
/// the content's sum, the brotli stream. Anything else is refused.
pub const FORMAT: u8 = 1;
const FORMAT_LONE: u8 = 2;
/// As format 1, and the table knows of pictures.
const FORMAT_PICTURES: u8 = 3;
const MAGIC: &[u8; 3] = b"FPK";
const HEADER: usize = 3 + 1 + 1 + 8 + 16 + 4;

/// `size`: that of the file that `pack` or `pack_filtered` was given. The short form is made by `pack_sealed`.
pub fn seal(packed: &Packed, mode: Option<shape::Mode>, size: usize, pool: &Pool) -> Res<Vec<u8>> {
    attempt(|| {
        let table = pack_in_parts(&table_bytes(&packed.groups), pool)?;
        let length = u32::try_from(table.len()).map_err(|_| Fault::NoMemory)?;
        let mut out = Vec::new();
        out.try_reserve_exact(HEADER + table.len() + packed.payload.len()).map_err(|_| Fault::NoMemory)?;
        out.extend_from_slice(MAGIC);
        let format = if table_version(&packed.groups) == WITH_PICTURES { FORMAT_PICTURES } else { FORMAT };
        out.extend_from_slice(&[format, mode.map_or(0, |m| m as u8)]);
        out.extend_from_slice(&(size as u64).to_le_bytes());
        out.extend_from_slice(&packed.sums.content.to_le_bytes());
        out.extend_from_slice(&packed.sums.table.to_le_bytes());
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(&table);
        out.extend_from_slice(&packed.payload);
        Ok(out)
    })
}

fn refused(what: &str) -> Fault {
    crate::Error { code: crate::Errc::Corrupt, detail: what.into(), ..Default::default() }.into()
}

/// What a sealed file says, checked. Nothing is reserved for more than the file's size allows, and no block is copied.
struct Sealed<'a> {
    mode: Option<shape::Mode>,
    size: usize,
    sums: Sums,
    groups: Vec<Group>,
    /// Of the table, written out.
    table: u64,
    packed_table: usize,
    /// Format 2: `payload` is a brotli stream and there are no groups.
    lone: bool,
    payload: &'a [u8],
}

fn read_sealed(bytes: &[u8], limit: u64) -> Res<Sealed<'_>> {
    heap::lay_in()?;
    if let Some(rest) = bytes.strip_prefix(b"FPK\x02") {
        return read_lone(rest, limit);
    }
    let (head, rest) = bytes.split_at_checked(HEADER).ok_or(Fault::Damaged)?;
    if head[..3] != MAGIC[..] {
        return Err(refused("not a packed stream of this library"));
    }
    if head[3] != FORMAT && head[3] != FORMAT_PICTURES {
        return Err(refused("a format that this version does not read"));
    }
    let mode = match head[4] {
        0 => None,
        1 => Some(shape::Mode::Numbers),
        2 => Some(shape::Mode::Quotes),
        4 => Some(shape::Mode::Pages),
        _ => return Err(Fault::Damaged),
    };
    let number = |at: usize| u64::from_le_bytes(head[at..at + 8].try_into().expect("8 bytes"));
    let size = number(5);
    if size > limit {
        return Err(refused("larger than the caller allows"));
    }
    let sums = Sums { content: number(13), table: number(21) };
    let length = u32::from_le_bytes(head[29..33].try_into().expect("4 bytes")) as usize;
    let (table, payload) = rest.split_at_checked(length).ok_or(Fault::Damaged)?;
    // what the packed table asks for, before it gets it
    let asks = match table.split_first().ok_or(Fault::Damaged)? {
        (0, rest) => rest.len() as u64,
        (_, rest) => ByteReader::new(rest).number(),
    };
    if asks > table_most(size) {
        return Err(Fault::Damaged);
    }
    let plain = unpack_parts(table).ok_or(Fault::Damaged)?;
    if plain.len() as u64 > table_most(size) {
        return Err(Fault::Damaged);
    }
    let mut read = Index::default();
    let version = if head[3] == FORMAT_PICTURES { WITH_PICTURES } else { WITH_REMAKES };
    read.parse_groups(&plain, payload.len() as u64, version).ok_or(Fault::Damaged)?;
    let size = usize::try_from(size).map_err(|_| Fault::NoMemory)?;
    let table = plain.len() as u64;
    Ok(Sealed { mode, size, sums, groups: read.groups, table, packed_table: length, lone: false, payload })
}

/// The same for format 2, behind its first four bytes. `packed_table` comes out as `index_bytes` less four.
fn read_lone(rest: &[u8], limit: u64) -> Res<Sealed<'_>> {
    let (mut size, mut used) = (0usize, 0);
    loop {
        let byte = *rest.get(used).ok_or(Fault::Damaged)?;
        size |= usize::from(byte & 127) << (7 * used);
        used += 1;
        if byte < 128 {
            // one way to write a size: no zeros in front
            if byte == 0 && used > 1 {
                return Err(Fault::Damaged);
            }
            break;
        }
        if used == 3 {
            return Err(Fault::Damaged);
        }
    }
    if size as u64 > limit {
        return Err(refused("larger than the caller allows"));
    }
    if size == 0 || size > lone::MOST {
        return Err(Fault::Damaged);
    }
    let (sum, payload) = rest[used..].split_first_chunk::<8>().ok_or(Fault::Damaged)?;
    // the packer keeps no longer a stream, so that nothing can be hidden in empty blocks
    if payload.is_empty() || payload.len() > lone::most_stream(size) {
        return Err(Fault::Damaged);
    }
    let sums = Sums { content: u64::from_le_bytes(*sum), table: 0 };
    let packed_table = lone::header(size) - 5;
    Ok(Sealed { mode: None, size, sums, groups: Vec::new(), table: 0, packed_table, lone: true, payload })
}

impl Sealed<'_> {
    fn needs(&self, threads: u32) -> Res<Needs> {
        if self.lone {
            let size = self.size as u64;
            let blocks = self.payload.len() as u64;
            return Ok(Needs { output: size, blocks, threads: lone::WORK, ..Default::default() });
        }
        let most = if self.mode.is_some() { most_turned(self.size) } else { self.size as u64 };
        let filtered = self.mode.is_some();
        let mut needs =
            plan(&self.groups, self.payload, self.table, filtered, most, self.size as u64, u64::from(threads.max(1)))?;
        // the copy of the blocks that `open` makes
        needs.blocks += self.payload.len() as u64;
        if needs.total() > memory_most(self.size as u64, threads.max(1)) {
            return Err(Fault::Damaged);
        }
        Ok(needs)
    }
}

/// What `open(bytes, limit, ..)` takes at most with a pool of `threads`, besides `bytes`: before anything is restored.
/// An error where `open` would refuse for what the file says about itself.
pub fn needs(bytes: &[u8], limit: u64, threads: u32) -> Res<Needs> {
    attempt(|| read_sealed(bytes, limit)?.needs(threads))
}

/// Restores what `seal` made, if it is no larger than `limit`. Damaged bytes are an error.
pub fn open(bytes: &[u8], limit: u64, pool: &Pool) -> Res<Vec<u8>> {
    attempt(|| {
        let sealed = read_sealed(bytes, limit)?;
        // nothing behind the end, and the sum of the reservations, before any block is copied
        sealed.needs(pool.size() as u32)?;
        if sealed.lone {
            let out = lone::unpack(sealed.payload, sealed.size as u64)?;
            if out.len() != sealed.size || content_sum(&out, pool)? != sealed.sums.content {
                return Err(Fault::Damaged);
            }
            return Ok(out);
        }
        let payload = heap::copy_of(sealed.payload);
        let Sealed { mode, size, sums, groups, packed_table, .. } = sealed;
        let filtered = mode.is_some();
        let packed = Packed { groups, payload, index_bytes: 4 + packed_table, filtered, sums };
        unpack_filtered(&packed, mode, size, pool)
    })
}

/// Everything that restoring checks before it reserves memory or decodes: the groups as it takes them, or a refusal.
fn checked(
    table: &[Group], payload: &[u8], sum: u64, filtered: bool, limit: u64, size: u64, threads: u32,
) -> Res<(Vec<Group>, Needs)> {
    if table.len() as u64 > groups_most(limit) {
        return Err(Fault::Damaged);
    }
    let plain = table_bytes(table);
    if table_sum(&plain, filtered) != sum {
        return Err(Fault::Damaged);
    }
    if plain.len() as u64 > table_most(size) {
        return Err(Fault::Damaged);
    }
    // all that Furl's index parser checks holds for what is decoded, whoever made the table
    let mut read = Index::default();
    read.parse_groups(&plain, payload.len() as u64, table_version(table)).ok_or(Fault::Damaged)?;
    let groups = read.groups;
    let length = plain.len() as u64;
    let needs = plan(&groups, payload, length, filtered, limit, size, u64::from(threads))?;
    if needs.total() > memory_most(size, threads) {
        return Err(Fault::Damaged);
    }
    Ok((groups, needs))
}

/// What `unpack_filtered(packed, mode, size, ..)` would refuse for the table and the limits alone, found without
/// decoding, by the same code. For a packer that keeps a `Packed` itself.
pub fn would_restore(packed: &Packed, mode: Option<shape::Mode>, size: usize) -> Res {
    attempt(|| {
        heap::lay_in()?;
        if packed.filtered != mode.is_some() {
            return Err(Fault::Damaged);
        }
        let most = if mode.is_some() { most_turned(size) } else { size as u64 };
        checked(&packed.groups, &packed.payload, packed.sums.table, packed.filtered, most, size as u64, 1).map(|_| ())
    })
}

/// What the groups hold, one behind the other, and its sum if `summed`. A table that does not add up is refused before
/// anything of its size is made. Groups are restored side by side.
fn restore(packed: &Packed, pool: &Pool, limit: u64, size: u64, summed: bool) -> Res<(Vec<u8>, u64)> {
    heap::lay_in()?;
    let threads = pool.size() as u32;
    let (groups, _) = checked(&packed.groups, &packed.payload, packed.sums.table, packed.filtered, limit, size, threads)?;
    // checked above
    let total: u64 = groups.iter().map(|g| g.raw_size).sum();
    let mut out = Vec::new();
    out.try_reserve_exact(usize::try_from(total).map_err(|_| Fault::NoMemory)?).map_err(|_| Fault::NoMemory)?;
    advise_large(&mut out);
    let mut raws: Vec<Buffer<u8>> =
        heap::gather(groups.iter().map(|g| Buffer::with_size((g.raw_size + g.opened) as usize + SLACK)));
    let bases: Vec<usize> = heap::gather(raws.iter_mut().map(|r| r.mut_ptr() as usize));
    let all = &packed.payload[..];
    let memories: Vec<_> = heap::gather(bases.iter().map(|&base| move || Ok(base as *mut u8)));
    let payloads: Vec<_> = heap::gather(groups
        .iter()
        .map(|group| {
            move |i: usize| {
                let b = &group.blocks[i];
                let at = group.at.checked_add(b.at).ok_or(Fault::Damaged)? as usize;
                let end = at.checked_add(b.size as usize).ok_or(Fault::Damaged)?;
                let from = all.get(at..end).ok_or(Fault::Damaged)?;
                let mut out = Buffer::<u8>::with_size(b.size as usize);
                out.clear_slack();
                out.copy_from_slice(from);
                Ok(out)
            }
        }));
    let ready = |_, _| Ok(());
    let earlier = |_: u64, _: &mut [u8]| Err(Fault::Damaged);
    let parts = heap::gather(groups
        .iter()
        .enumerate()
        .map(|(i, g)| (g, Ends { raw: &memories[i], payload: &payloads[i], ready: &ready, earlier: &earlier })));
    let stop = StopToken::new();
    let bytes_done = AtomicU64::new(0);
    decode_whole(parts, Job { pool, stop: &stop, bytes_done: &bytes_done, light: false })?;
    // each one's memory is given back as soon as its bytes have their place. Copied and summed leaf by leaf of the
    // whole on the pool's threads.
    let total = total as usize;
    let leaves: Vec<AtomicU64> = heap::gather((0..total.div_ceil(HASH_LEAF).max(1)).map(|_| AtomicU64::new(0)));
    let mut shared = Vec::new();
    let to = out.as_mut_ptr() as usize;
    let mut done = 0;
    for (g, mut raw) in groups.iter().zip(raws) {
        let (from, n) = (raw.mut_ptr() as usize, g.raw_size as usize);
        let first = done / HASH_LEAF;
        // several leaves a task: two threads that touch one large page first both clear it
        const TASK: usize = 8 * HASH_LEAF;
        let end = done + n;
        let count = if n == 0 { 0 } else { end.div_ceil(TASK) - done / TASK };
        pool.each(count, PRIORITY, |i| {
            let task = (done / TASK + i) * TASK;
            let (mut lo, stop) = (done.max(task), end.min(task + TASK));
            while lo < stop {
                let k = lo / HASH_LEAF;
                let hi = stop.min((k + 1) * HASH_LEAF);
                // SAFETY: the parts are apart, inside what was reserved and inside what the group holds
                unsafe {
                    core::ptr::copy_nonoverlapping((from + lo - done) as *const u8, (to + lo) as *mut u8, hi - lo);
                    if summed && lo == k * HASH_LEAF && (hi == lo + HASH_LEAF || hi == total) {
                        let part = core::slice::from_raw_parts((to + lo) as *const u8, hi - lo);
                        leaves[k].store(hash_leaf(part, 0), Ordering::Relaxed);
                    }
                }
                lo = hi;
            }
            Ok(())
        })?;
        // a leaf that two groups share is summed at the end
        if n != 0 && done % HASH_LEAF != 0 {
            shared.add(first);
        }
        done += n;
    }
    // SAFETY: every byte up to `total` has been copied
    unsafe { out.set_len(total) };
    if !summed {
        return Ok((out, 0));
    }
    if total == 0 {
        shared.add(0);
    }
    for k in shared {
        let part = &out[k * HASH_LEAF..total.min((k + 1) * HASH_LEAF)];
        leaves[k].store(hash_leaf(part, 0), Ordering::Relaxed);
    }
    let leaves: Vec<u64> = heap::gather(leaves.into_iter().map(AtomicU64::into_inner));
    let sum = hash_combine(&leaves, total as u64);
    Ok((out, sum))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tar(files: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, f) in files.iter().enumerate() {
            let mut h = [0u8; 512];
            h[0] = b'a' + i as u8;
            h[124..135].copy_from_slice(format!("{:011o}", f.len()).as_bytes());
            h[148..156].fill(b' ');
            h[156] = b'0';
            h[257..263].copy_from_slice(b"ustar\0");
            let sum: u64 = h.iter().map(|&c| u64::from(c)).sum();
            h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
            out.extend_from_slice(&h);
            out.extend_from_slice(f);
            out.resize(out.len().next_multiple_of(512), 0);
        }
        out.resize(out.len() + 1024, 0);
        out
    }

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

    fn sample() -> Vec<u8> {
        tar(&[&noise(3 << 19, 1, 1), &noise(3 << 19, 2, 4), &noise(3 << 19, 3, 16)])
    }

    #[test]
    fn groups_come_back_the_same_at_any_number_of_threads() {
        let data = sample();
        let mut first: Option<Vec<u8>> = None;
        for threads in [1, 2, 4] {
            let pool = Pool::new(threads).unwrap();
            for level in [Level::Balanced, Level::Maximum] {
                let p = pack(&data, "x.tar", level, &pool).unwrap();
                assert!(p.groups.len() > 1, "{}", p.groups.len());
                assert!(unpack(&p, &pool).unwrap() == data);
                if level == Level::Maximum {
                    assert!(first.get_or_insert_with(|| p.payload.clone()) == &p.payload);
                }
            }
            let p = pack_files(&data, &[0, 3 << 19, 3 << 20], "x", Level::Maximum, &pool).unwrap();
            assert!(p.groups.len() > 1);
            assert!(unpack(&p, &pool).unwrap() == data);
        }
    }

    #[test]
    fn stretches_are_cut_at_the_border_only() {
        for len in [0, 1, 99, 100] {
            assert_eq!(cut_to_fit(&[0..len], 100, 50), [0..len]);
        }
        assert_eq!(cut_to_fit(&[0..101], 100, 50), [0..34, 34..68, 68..101]);
        assert_eq!(cut_to_fit(&[0..7, 7..208], 100, 100), [0..7, 7..74, 74..141, 141..208]);
        for len in 101..600 {
            let parts = cut_to_fit(&[3..3 + len], 100, 50);
            assert!(parts.iter().all(|p| !p.is_empty() && p.len() <= 50));
            assert!(parts[0].start == 3 && parts[parts.len() - 1].end == 3 + len);
            assert!(parts.windows(2).all(|w| w[0].end == w[1].start));
        }
    }

    #[test]
    fn more_than_can_be_restored_is_refused() {
        let pool = Pool::new(1).unwrap();
        // zeros that are never touched
        let data = vec![0u8; MOST_OUTPUT as usize + 1];
        for r in [pack(&data, "x", Level::Fast, &pool), pack_files(&data, &[0], "x", Level::Fast, &pool)] {
            assert!(matches!(r, Err(Fault::Error(e)) if e.detail.contains("can be restored")));
        }
    }

    /// Real sizes: `cargo test --release -- --ignored border` (3 GB of memory).
    #[test]
    #[ignore]
    fn one_input_around_the_group_border() {
        use std::io::Write;
        let pool = Pool::new(2).unwrap();
        let border = MOST_WITH_COPIES as usize;
        let mut data = Vec::with_capacity(border + (9 << 20));
        let mut x = 1u64;
        while data.len() < border + (8 << 20) {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            writeln!(data, "{},{},{}", x >> 44, x >> 20 & 4095, x >> 54).unwrap();
        }
        for (size, groups) in [(border - 1, 1), (border, 1), (border + 1, 3), (border + (8 << 20), 3)] {
            let p = pack(&data[..size], "x.csv", Level::Fast, &pool).unwrap();
            assert_eq!(p.groups.len(), groups, "{size}");
            assert!(unpack(&p, &pool).unwrap() == data[..size], "{size}");
            let (p, mode) = pack_filtered(&data[..size], "x.csv", Level::Fast, &pool).unwrap();
            assert!(unpack_filtered(&p, mode, size, &pool).unwrap() == data[..size], "filtered {size}");
            println!("{size}: {groups} group(s), filtered {mode:?} in {}", p.groups.len());
        }
    }

    #[test]
    fn quoted_tables_of_different_widths_are_turned() {
        let pool = Pool::new(2).unwrap();
        let mut x = 7usize;
        let mut rows = |n: usize, columns: usize| -> String {
            (0..n)
                .map(|i| {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    let fields: Vec<String> =
                        (0..columns).map(|c| format!("\"{}\"", if c == 0 { i } else { x >> (50 + c) })).collect();
                    fields.join(",") + "\n"
                })
                .collect()
        };
        let (big, other) = (rows(30_000, 3), rows(6_000, 5));
        let header = "free text before the table, line after line\n".repeat(500);
        let half = big[..big.len() / 2].rfind('\n').unwrap() + 1;
        for data in [
            other.clone() + &big,
            big[..half].to_string() + &other + &big[half..],
            big.clone() + &other,
            header + &big,
        ] {
            for level in [Level::Fast, Level::Balanced, Level::Strong, Level::Maximum] {
                let (p, mode) = pack_filtered(data.as_bytes(), "t.csv", level, &pool).unwrap();
                assert!(unpack_filtered(&p, mode, data.len(), &pool).unwrap() == data.as_bytes());
                // at -3 and -4 a small saving may not be worth the time it takes to restore
                assert!(mode.is_some() || matches!(level, Level::Strong | Level::Maximum), "{level:?}");
            }
        }
    }

    #[test]
    fn hostile_group_tables_are_refused() {
        let pool = Pool::new(2).unwrap();
        let data = sample();
        let p = pack(&data, "x.tar", Level::Maximum, &pool).unwrap();
        let limit = data.len() as u64;
        let index = Index { level: Level::Maximum, groups: p.groups.clone(), ..Default::default() };
        let mut plain = ByteWriter::new();
        index.serialize_groups(&mut plain, 2);
        let plain = plain.data().to_vec();
        let try_table = |groups: Vec<Group>| {
            let sums = Sums { table: table_sum(&table_bytes(&groups), false), ..p.sums };
            let q = Packed { groups, payload: p.payload.clone(), sums, index_bytes: 0, filtered: false };
            unpack_at_most(&q, &pool, limit)
        };
        let read = |bytes: &[u8]| {
            let mut x = Index::default();
            x.parse_groups(bytes, p.payload.len() as u64, 2).map(|()| x.groups)
        };
        assert!(try_table(read(&plain).unwrap()).unwrap() == data);
        for n in 0..plain.len() {
            if let Some(g) = read(&plain[..n]) {
                assert!(try_table(g).map_or(true, |d| d.len() as u64 <= limit));
            }
        }
        for i in 0..plain.len() {
            for flip in [1, 0x80, 0xff] {
                let mut bad = plain.clone();
                bad[i] ^= flip;
                if let Some(g) = read(&bad) {
                    let _ = try_table(g);
                }
            }
        }
        let changes: [fn(&mut Vec<Group>); 9] = [
            |g| g[1].start += 1,
            |g| g[0].raw_size = u64::MAX,
            |g| g[0].opened = u64::MAX,
            |g| g[0].raw_size = MOST_WITH_COPIES,
            |g| g[1].at = 0,
            |g| g[1].at = u64::MAX,
            |g| g[1].size = u64::MAX,
            |g| g.swap(0, 1),
            |g| {
                let x = g[0].clone();
                g.resize(100_000, x)
            },
        ];
        for change in changes {
            let mut g = p.groups.clone();
            change(&mut g);
            assert!(try_table(g).is_err());
        }
    }
}

#[cfg(test)]
mod damage {
    use super::*;
    use crate::base::bytes::ByteWriter;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    fn random(state: &mut u64) -> usize {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (*state >> 3) as usize
    }

    fn table(rows: usize) -> Vec<u8> {
        let mut s = 7u64;
        let mut out = Vec::new();
        for i in 0..rows {
            let a = random(&mut s);
            let line = format!(
                "\"{a:016X}\",\"{i}\",\"{}\",\"2024-{:02}-{:02}\",\"{}\",\"N\",\"{}\",\"TOWN {}\",\"A\"\n",
                a % 100_000, a % 12 + 1, a % 28 + 1, a % 7, a % 977, a % 31
            );
            out.extend_from_slice(line.as_bytes());
        }
        out
    }

    /// Damaged group tables, block bytes, mode and size: an error or other bytes, never a crash.
    #[test]
    fn filtered_and_damaged() {
        let pool = Pool::new(4).ok().unwrap();
        let mut s = 0x9e3779b97f4a7c15u64;
        let (mut tried, mut refused, mut same, mut other) = (0, 0, 0, [0u32; 4]);
        for (rows, level) in [(4_000, Level::Maximum), (70_000, Level::Maximum), (70_000, Level::Fast), (20_000, Level::Balanced)] {
            let data = table(rows);
            let (packed, mode) = pack_filtered(&data, "t.csv", level, &pool).ok().unwrap();
            assert!(mode.is_some());
            assert!(unpack_filtered(&packed, mode, data.len(), &pool).ok().unwrap() == data);
            let mut plain = ByteWriter::new();
            Index { level, groups: packed.groups.clone(), ..Default::default() }.serialize_groups(&mut plain, 2);
            let table_bytes = plain.data().to_vec();
            // a large table left whole takes long to restore
            for round in 0..if rows > 20_000 { 160 } else { 1600 } {
                let kind = round % 4;
                let (mut t, mut payload, mut mode, mut size) = (table_bytes.clone(), packed.payload.clone(), mode, data.len());
                match kind {
                    0 => {
                        for _ in 0..1 + random(&mut s) % 3 {
                            let at = random(&mut s) % t.len();
                            t[at] ^= 1 << (random(&mut s) % 8);
                        }
                    }
                    1 => {
                        let at = random(&mut s) % payload.len();
                        payload[at] ^= 1 << (random(&mut s) % 8);
                    }
                    2 => {
                        use shape::Mode::*;
                        mode = [None, Some(Numbers), Some(Quotes)][random(&mut s) % 3];
                        size = [size, size / 2, size * 2, size - 1][random(&mut s) % 4];
                    }
                    _ => t.truncate(random(&mut s) % t.len()),
                }
                let mut index = Index::default();
                if index.parse_groups(&t, payload.len() as u64, 2).is_none() {
                    refused += 1;
                    tried += 1;
                    continue;
                }
                let damaged = Packed { groups: index.groups, payload, index_bytes: 0, ..packed };
                let result = catch_unwind(AssertUnwindSafe(|| unpack_filtered(&damaged, mode, size, &pool)));
                tried += 1;
                match result.expect("a panic") {
                    Err(_) => refused += 1,
                    Ok(back) if back == data => same += 1,
                    Ok(_) => other[kind] += 1,
                }
            }
        }
        println!("damage: {tried} tried, {refused} refused, {same} same bytes, other bytes {other:?} (table, block, mode/size, cut)");
        assert_eq!(other[1], 0, "a damaged block got through");
    }

    /// The turned data itself damaged, as wrong column borders or counts would leave it.
    #[test]
    fn inverse_of_damaged_columns() {
        use shape::Mode::*;
        let logs: Vec<u8> =
            (0..400).flat_map(|i| format!("{i} node-{} took {}.5 ms code {}\n", i % 7, i * 37 % 911, i % 3).into_bytes()).collect();
        let mut s = 0x1234_5678_9abc_def1u64;
        for (mode, data) in [(Quotes, table(400)), (Numbers, logs)] {
            let turned = shape::forward(&data, mode).unwrap();
            assert!(shape::inverse(&turned, mode, data.len()).unwrap() == data);
            for _ in 0..40_000 {
                let mut t = turned.clone();
                for _ in 0..1 + random(&mut s) % 4 {
                    if t.is_empty() {
                        break;
                    }
                    let at = random(&mut s) % t.len().min(if random(&mut s) % 2 == 0 { 2000 } else { usize::MAX });
                    match random(&mut s) % 4 {
                        0 => t[at] = b"0123456789\n\x01\"9"[random(&mut s) % 14],
                        1 => t.insert(at, b"9\n\x01\""[random(&mut s) % 4]),
                        2 => _ = t.remove(at),
                        _ => t.truncate(at.max(1)),
                    }
                }
                let _ = shape::inverse(&t, mode, data.len());
            }
        }
    }
}

#[cfg(test)]
#[path = "contract.rs"]
mod contract;
