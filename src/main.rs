//! TheevuZip: packs a folder into one archive with the library's codecs (Furl via furl, MIT, see
//! THIRD-PARTY-NOTICES.md). UNPROVED CODE: nothing here or in the codec is formally verified.
//!
//! JPEG pictures are kept apart and coded by themselves (see pics.rs).
//! Stretches that no coder can shrink are kept as they are (see stored.rs).
//! Archive: "RFOLD9\r\n" level | data chunks | catalogue chunk | catalogue offset, total length, hash, "RFEND\r\n\0".
//! All file contents, ordered by (extension, path), form one stream that is cut into chunks of at most CHUNK bytes;
//! each chunk is what the library's driver makes of it: one or more groups. The order and the cuts depend on names and sizes only.
//! A chunk can refer to stretches of the stream that earlier chunks hold (see share.rs); then only the rest of it is
//! packed, and unpacking copies the stretches from the files it has written already.
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod fsx;
mod near;
mod raws;
mod pics;
mod pipe;
mod share;
mod stored;
mod xform;
use share::{Index as Pieces, Ref, Source};

use furl_linux::Level;
use furl_linux::archive::decode::{unpack_parts, unpack_small};
use furl_linux::archive::driver::{self, Packed, Sums};
use furl_linux::archive::group::{IN_PARTS, METADATA_PART, pack_in_parts};
use furl_linux::archive::index::{Group, Index, version_for};
use furl_linux::base::bytes::ByteWriter;
use furl_linux::base::hash::{HASH_LEAF, hash_bytes, hash_combine, hash_leaf};
use furl_linux::base::pool::Pool;
use furl_linux::shape;
use furl_linux::sqlite;

type R<T> = Result<T, String>;

const MAGIC: &[u8; 8] = b"RFOLD9\r\n";
/// The released versions before, 0.1.0 (8) and the one before it (7): read, never written. A later version may hold
/// what they do not know.
const MAGIC_8: &[u8; 8] = b"RFOLD8\r\n";
const MAGIC_7: &[u8; 8] = b"RFOLD7\r\n";

/// The level as the archive records it, in the byte behind `MAGIC` (the top bit says that small files were not set
/// apart). Unpacking does not differ between -3 and -4, so they share a number, as they do in the library's own index; an
/// earlier build of format 7, which knew no -3, reads both.
fn level_code(level: Level) -> u8 {
    match level {
        Level::Store => 0,
        Level::Fast => 1,
        Level::Balanced => 2,
        Level::Strong | Level::Maximum => 4,
    }
}
const END: &[u8; 8] = b"RFEND\r\n\0";
const HEADER: u64 = 9;
const TRAILER: u64 = 32;
/// Largest chunk of content (one group of the library, which packs the thorough way up to this).
const CHUNK: usize = 192 << 20;
/// A file of this size or more starts a chunk of its own and ends one.
const BIG: u64 = 16 << 20;
/// At -3 and -4 a chunk that holds PDF or office files ends at this. The library opens the packed streams in them only as
/// far as its largest group leaves room, and its thorough way leaves half what the standard way of -2 does: in bigger
/// chunks most stayed closed, and such a folder came out larger at -3 than at -2. A larger group would cost memory
/// without bound on other content.
const DOCUMENTS_MOST: usize = 32 << 20;
/// A change of extension ends a chunk that has at least this much.
static ENOUGH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(64 << 20);
/// Largest chunk after the line filter; the filter is tried on every chunk up to SHAPE_MOST, so on big files too.
const MOST_CODED: usize = 224 << 20;
const SHAPE_MOST: usize = CHUNK;
/// Contents and what is opened out of packed streams, of all groups of a chunk together: all of it is in memory at once.
const MOST_HELD: u64 = 2 << 30;
/// Groups are stretches of the content, or columns of a table, which may be many and short.
fn most_groups(coded: u64) -> usize {
    (coded >> 12) as usize + 4096
}
const MOST_INDEX: usize = 32 << 20;
const MOST_ITEMS: u64 = 4 << 20;
const PIECE: usize = 1 << 20;
/// In a chunk's mode byte: ARM64 branch targets were made absolute, and the index begins with the list of where.
const BRANCHES: u8 = 0x10;
/// The whole mode byte of a chunk of small text whose payload is the codec's short form, with no index.
const SHORT: u8 = 0x20;
const SHORT_MOST: u64 = 256 << 10;
/// Files that base64 runs are taken out of, together: what is left and the decoded runs are held in memory while packing.
const SPLIT_HELD: u64 = 256 << 20;
const CHUNK_HEAD: usize = 2 + 8 + 8 + 8 + 4 + 8 + 1 + 4 + 4 + 8 + 8;
const MOST_PICS: usize = CHUNK + (16 << 20);
const MOST_REFS: usize = 32 << 20;
/// Content of chunks being packed or unpacked at once, together (one larger chunk alone is let through).
const IN_FLIGHT: usize = 256 << 20;
/// Chunks being unpacked at once, by what their decoding holds: their content and what was opened out of packed streams
/// in them (documents can open to many times their size). One larger chunk alone is let through.
const HELD_IN_FLIGHT: usize = 512 << 20;
/// Packing holds no more chunks at once than their estimated need allows: see `need`.
const PACK_BUDGET: usize = 2400 << 20;
/// A chunk needing more than PACK_BUDGET is packed with no other in work, on all threads up to this.
const ALONE: usize = 2900 << 20;
/// Threads for a chunk whose need is over ALONE. Memory grows with them; the bytes do not depend on them.
const FEW_THREADS: u32 = 4;

/// Estimated memory to pack `len` bytes on all threads: fitted to peaks of 51 to 212 MB chunks (the worst, Java
/// classes, about 16 times the length plus fixed buffers).
fn need(len: usize) -> usize {
    (256 << 20) + 16 * len
}
const DRIVERS: usize = 8;

fn at(path: &Path) -> impl Fn(io::Error) -> String + '_ {
    move |e| format!("{}: {e}", path.display())
}

/// The library's 64-bit hash over a stream.
#[derive(Default)]
struct Leaves {
    buf: Vec<u8>,
    leaves: Vec<u64>,
    size: u64,
}
impl Leaves {
    fn add(&mut self, mut data: &[u8]) {
        self.size += data.len() as u64;
        if self.buf.is_empty() && data.len() >= 4 * HASH_LEAF {
            let whole = data.len() / HASH_LEAF * HASH_LEAF;
            let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
            let parts: Vec<&[u8]> = data[..whole].chunks(16 * HASH_LEAF).collect();
            let leaves = stored::each(threads, parts, |p| p.chunks(HASH_LEAF).map(|l| hash_leaf(l, 0)).collect::<Vec<_>>());
            self.leaves.extend(leaves.concat());
            data = &data[whole..];
        }
        while !data.is_empty() {
            let n = data.len().min(HASH_LEAF - self.buf.len());
            self.buf.extend_from_slice(&data[..n]);
            data = &data[n..];
            if self.buf.len() == HASH_LEAF {
                self.leaves.push(hash_leaf(&self.buf, 0));
                self.buf.clear();
            }
        }
    }
    fn finish(mut self) -> u64 {
        if !self.buf.is_empty() || self.leaves.is_empty() {
            self.leaves.push(hash_leaf(&self.buf, 0));
        }
        hash_combine(&self.leaves, self.size)
    }
}

struct Out {
    file: BufWriter<File>,
    hash: Leaves,
}
impl Out {
    fn put(&mut self, data: &[u8]) -> R<()> {
        self.hash.add(data);
        self.file.write_all(data).map_err(|e| format!("writing the archive: {e}"))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Folder = 0,
    File = 1,
    Link = 2,
}

struct Item {
    kind: Kind,
    /// Relative, '/' separated.
    name: Vec<u8>,
    /// In units of 100 ns since 1970.
    time: i64,
    size: u64,
    crc: u32,
    target: Vec<u8>,
}

#[cfg(unix)]
fn name_bytes(x: &std::ffi::OsStr) -> R<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    Ok(x.as_bytes().to_vec())
}
#[cfg(unix)]
fn os_name(x: &[u8]) -> R<std::ffi::OsString> {
    use std::os::unix::ffi::OsStringExt;
    Ok(std::ffi::OsString::from_vec(x.to_vec()))
}
#[cfg(windows)]
fn name_bytes(x: &std::ffi::OsStr) -> R<Vec<u8>> {
    x.to_str().map(|s| s.as_bytes().to_vec()).ok_or_else(|| format!("{x:?}: name is not valid Unicode"))
}
#[cfg(windows)]
fn os_name(x: &[u8]) -> R<std::ffi::OsString> {
    std::str::from_utf8(x).map(Into::into).map_err(|_| "a name in the archive is not valid Unicode".into())
}

fn time_of(m: &fs::Metadata) -> i64 {
    match m.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => (d.as_nanos() / 100) as i64,
            Err(e) => -((e.duration().as_nanos() / 100) as i64),
        },
        Err(_) => 0,
    }
}
fn system_time(t: i64) -> Option<SystemTime> {
    let n = t.unsigned_abs();
    let d = Duration::new(n / 10_000_000, (n % 10_000_000) as u32 * 100);
    if t < 0 { UNIX_EPOCH.checked_sub(d) } else { UNIX_EPOCH.checked_add(d) }
}

// ---- names

/// Whether Windows can hold a file of this name and means nothing else by it.
fn windows_part(part: &[u8]) -> bool {
    if part.iter().any(|&c| c < 32 || b"<>:\"/\\|?*".contains(&c)) || matches!(part.last(), Some(b'.' | b' ')) {
        return false;
    }
    let text = String::from_utf8_lossy(part);
    let stem = text.split('.').next().unwrap_or("").trim_end_matches(' ').to_uppercase();
    let device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "CLOCK$"].contains(&stem.as_str())
        || ["COM", "LPT"].iter().any(|p| {
            stem.strip_prefix(p).is_some_and(|x| {
                x.chars().count() == 1 && x.chars().all(|c| c.is_ascii_digit() || "\u{b9}\u{b2}\u{b3}".contains(c))
            })
        });
    !device
}

/// Nothing that leaves the destination: no absolute path, "..", drive letter. On Windows also nothing that Windows
/// cannot hold.
fn check_name(name: &[u8], on_windows: bool) -> R<()> {
    let bad = |why: &str| Err(format!("refused name ({why}): {:?}", String::from_utf8_lossy(name)));
    if name.len() > 32000 {
        return bad("too long");
    }
    for (i, part) in name.split(|&c| c == b'/').enumerate() {
        if matches!(part, b"" | b"." | b"..") {
            return bad("absolute, empty, . or ..");
        }
        if part.contains(&0) {
            return bad("zero byte");
        }
        if i == 0 && part.len() == 2 && part[0].is_ascii_alphabetic() && part[1] == b':' {
            return bad("drive letter");
        }
        if on_windows && !windows_part(part) {
            return bad("Windows cannot hold it or reserves it");
        }
    }
    Ok(())
}

fn join(root: &Path, name: &[u8]) -> R<PathBuf> {
    let mut p = root.to_path_buf();
    for part in name.split(|&c| c == b'/') {
        p.push(os_name(part)?);
    }
    Ok(p)
}

fn extension(name: &[u8]) -> Vec<u8> {
    let file = name.rsplit(|&c| c == b'/').next().unwrap_or(name);
    match file.iter().rposition(|&c| c == b'.') {
        Some(i) if i > 0 => file[i + 1..].to_ascii_lowercase(),
        _ => Vec::new(),
    }
}

// ---- chunks

/// Runs a step that packing can do without. None where it panicked: the caller then keeps the data as it is, so the step
/// must not have changed anything that is used afterwards. Not where memory ran short: the bytes would depend on the
/// machine then. `step` names it, for the tests, which make each one fail.
fn optional<T>(step: &str, work: impl FnOnce() -> T) -> R<Option<T>> {
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        #[cfg(test)]
        tests::forced(step);
        let _ = step;
        work()
    }))
    .ok();
    if done.is_none() && raws::ran_short() {
        return Err(raws::NO_MEMORY.into());
    }
    Ok(done)
}

/// Packs what is left of a chunk, with the library's line filter in front where its own rule says so (the only place that
/// decides it). The filter is kept only if it gives the same bytes back.
fn packed(data: &[u8], name: &str, level: Level, pool: &Pool) -> furl_linux::base::Res<(Packed, Option<shape::Mode>)> {
    if level == Level::Store || data.len() > SHAPE_MOST || !SHAPE.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok((driver::pack(data, name, level, pool)?, None));
    }
    let filtered = || -> furl_linux::base::Res<Option<_>> {
        let (packed, mode) = driver::pack_filtered_lines(data, name, level, pool)?;
        let Some(m) = mode else { return Ok(Some((packed, None))) };
        let back = shape::forward(data, m).and_then(|t| shape::inverse(&t, m, data.len()));
        let coded: u64 = packed.groups.iter().map(|g| g.raw_size).sum();
        Ok((coded <= MOST_CODED as u64 && back.as_deref() == Some(data)).then_some((packed, mode)))
    };
    match optional("shape", filtered) {
        Ok(Some(Ok(Some(made)))) => Ok(made),
        Ok(Some(Err(fault))) => Err(fault),
        Ok(_) => Ok((driver::pack(data, name, level, pool)?, None)),
        Err(_) => Err(furl_linux::base::Fault::NoMemory),
    }
}

/// `data` is the whole content of the chunk; `refs` say which stretches of it earlier chunks have.
#[cfg(test)]
fn write_chunk(out: &mut Out, data: &[u8], refs: &[Ref], name: &str, level: Level, pool: &Pool) -> R<()> {
    for part in encode_chunk(data.to_vec(), refs, &[], None, &[], &[], name, level, pool)? {
        out.put(&part)?;
    }
    Ok(())
}

/// The chunk as it lies in the archive, in parts. It depends on the arguments only, not on the pool.
fn encode_chunk(
    data: Vec<u8>,
    refs: &[Ref],
    all_files: &[(usize, usize)],
    later: Option<sqlite::Geo>,
    keep: &[(u64, u64)],
    programs: &[(usize, usize)],
    name: &str,
    level: Level,
    pool: &Pool,
) -> R<[Vec<u8>; 5]> {
    let fault = |e: furl_linux::base::Fault| format!("packing: {e:?}");
    let (full_len, check) = (data.len(), hash_bytes(&data));
    // (the list of files matters to the pictures only where one of these is on)
    let any = PHOTOS.load(std::sync::atomic::Ordering::Relaxed) || raws::ON.load(std::sync::atomic::Ordering::Relaxed);
    let files: &[_] = if any { all_files } else { &[] };
    let pictures = if level == Level::Store {
        Vec::new()
    } else {
        // no picture step may make packing fail: without the pictures taken out then, unless memory ran short, which has
        // its own way
        let found = optional("pictures", || {
            match pics::find(&data, files, refs, PHOTOS.load(std::sync::atomic::Ordering::Relaxed), pool) {
                Err(_) if !raws::ran_short() => Ok(Vec::new()),
                found => found,
            }
        })?;
        found.transpose()?.unwrap_or_default()
    };
    // (a failure here loses the pictures: what they held stays in the chunk)
    let pictures = optional("add_raw", || pics::add_raw(pictures, &data, keep, refs))?.unwrap_or_default();
    let spans = merged(refs, &pictures, full_len as u64).ok_or("internal: stretches overlap")?;
    let whole = data;
    let cut_out = || {
        (!spans.is_empty()).then(|| {
            let cuts: Vec<(u64, u64)> = spans.iter().map(|s| (s.0, s.1)).collect();
            share::residual(&whole, &cuts)
        })
    };
    // branch targets of the ARM64 programs that are whole here
    let filtered = || {
        let code = |&(a, b): &(usize, usize)| xform::code_of(&whole[a..b]).iter().map(|r| r.1 - r.0).sum::<usize>();
        programs.iter().any(|p| code(p) >= xform::LEAST_CODE).then(|| {
            let mut own = cut_out().unwrap_or_else(|| whole.clone());
            let gone: Vec<(u64, u64)> = spans.iter().map(|s| (s.0, s.1)).collect();
            (xform::filter(&whole, programs, &gone, &mut own), own)
        })
    };
    let arm = level != Level::Store && ARM.load(std::sync::atomic::Ordering::Relaxed);
    let mut ranges = Vec::new();
    let rest = match if arm { optional("arm", filtered)?.flatten() } else { None } {
        Some((found, own)) => {
            ranges = found;
            Some(own)
        }
        None => cut_out(),
    };
    // what is left of the chunk, which may be let go of while it is packed
    let mut data = match rest {
        Some(rest) => {
            drop(whole);
            rest
        }
        None => whole,
    };
    let length = data.len();
    let few;
    let pool = if need(data.len()) > ALONE && pool.size() > FEW_THREADS as usize {
        raws::ran_short(); // a new pool forgets it
        few = Pool::new(FEW_THREADS).map_err(|_| "cannot start threads")?;
        &few
    } else {
        pool
    };
    // nothing may be left: then there is nothing to decode either
    let (mut index, mut payload, mut version) = (Vec::new(), Vec::new(), 2);
    let (mut mode, mut coded) = (0u8, 0u64);
    let mut sums = Sums::default();
    if !data.is_empty() {
        // the files that nothing was cut out of, where they lie in what is left
        let (mut whole_files, mut before, mut next) = (Vec::new(), 0, 0);
        for &(a, b) in all_files {
            while spans.get(next).is_some_and(|s| (s.0 + s.1) as usize <= a) {
                before += spans[next].1 as usize;
                next += 1;
            }
            if spans.get(next).is_none_or(|s| s.0 as usize >= b) {
                whole_files.push((a - before, b - before));
            }
        }
        // databases are taken apart before the filters for lines are thought of
        let shaped = level != Level::Store && length <= SHAPE_MOST && SHAPE.load(std::sync::atomic::Ordering::Relaxed);
        let turned = match shaped {
            true => driver::turn_pages(&data, &whole_files, later, name, level, pool).map_err(fault)?,
            false => None,
        };
        let (packed, front) = match turned {
            Some(turned) => {
                // a large chunk is held once while it is packed, not twice; the short form is for small ones only
                if length > SHORT_MOST as usize {
                    data = Vec::new();
                }
                match driver::pack_pages_turned(turned, name, level, pool).map_err(fault)? {
                    Ok(packed) => (packed, Some(shape::Mode::Pages)),
                    Err(back) => {
                        data = back;
                        (driver::pack(&data, name, level, pool).map_err(fault)?, None)
                    }
                }
            }
            None => packed(&data, name, level, pool).map_err(fault)?,
        };
        // small text: the codec's other coder is tried beside its own, and the smaller of the two is kept
        let short = match ranges.is_empty() && !data.is_empty() {
            true => driver::shorter_lone(&data, level, packed.size(), pool).map_err(fault)?,
            false => None,
        };
        if let Some(stream) = short {
            (mode, coded, payload) = (SHORT, data.len() as u64, stream);
        } else {
        mode = front.map_or(0, |m| m as u8);
        coded = packed.groups.iter().map(|g| g.raw_size).sum();
        sums = packed.sums;
        let groups = packed.groups;
        let held: u64 = groups.iter().map(|g| g.raw_size + g.opened + g.pictures.iter().map(|p| p.raw).sum::<u64>()).sum();
        if groups.len() > most_groups(coded) || held > MOST_HELD {
            return Err("limit: a chunk opens into more than unpacking would take".into());
        }
        version = version_for(&groups).max(if groups.iter().all(|g| g.remakes.is_empty()) { 2 } else { 3 });
        let mut plain = ByteWriter::new();
        Index { level, groups, ..Default::default() }.serialize_groups(&mut plain, version);
        if plain.data().len() > most_index(coded) {
            return Err("limit: the index of a chunk is larger than unpacking takes; no archive was written".into());
        }
        index = pack_in_parts(plain.data(), pool).map_err(fault)?;
        if !ranges.is_empty() {
            mode |= BRANCHES;
            let table = xform::write_ranges(&ranges);
            index = [&(table.len() as u32).to_le_bytes()[..], &table, &index].concat();
        }
        payload = packed.payload;
        }
    }
    let refs = if refs.is_empty() { Vec::new() } else { share::write_refs(refs) };
    if refs.len() > MOST_REFS {
        return Err("limit: more repeated stretches in one chunk than unpacking takes; try --no-share".into());
    }
    let refs = if refs.is_empty() { refs } else { pack_in_parts(&refs, pool).map_err(fault)? };
    let pictures = if pictures.is_empty() { Vec::new() } else { pics::write(&pictures) };
    if index.len() > MOST_INDEX || refs.len() > MOST_REFS || pictures.len() > MOST_PICS {
        return Err("limit: the index of a chunk is too large".into());
    }
    let mut head = Vec::with_capacity(CHUNK_HEAD);
    head.extend_from_slice(&[b'C', mode]);
    head.extend_from_slice(&(full_len as u64).to_le_bytes());
    head.extend_from_slice(&coded.to_le_bytes());
    head.extend_from_slice(&check.to_le_bytes());
    head.extend_from_slice(&(index.len() as u32).to_le_bytes());
    head.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    head.push(version);
    head.extend_from_slice(&(refs.len() as u32).to_le_bytes());
    head.extend_from_slice(&(pictures.len() as u32).to_le_bytes());
    head.extend_from_slice(&sums.content.to_le_bytes());
    head.extend_from_slice(&sums.table.to_le_bytes());
    Ok([head, refs, pictures, index, payload])
}

struct Head {
    mode: u8,
    raw: u64,
    coded: u64,
    check: u64,
    index_len: usize,
    payload_len: u64,
    version: u8,
    refs_len: usize,
    pics_len: usize,
    sums: Sums,
    next: u64,
}

/// The archive as a whole has passed its checksum by now, so what fails here is damage that was made on purpose, a
/// fault of the packer, or a machine short of memory, which often cannot be told apart: never "damaged" for that.
fn damaged(why: &str, pos: u64) -> String {
    if raws::ran_short() {
        return NOT_ENOUGH.into();
    }
    format!("cannot unpack: {why} (chunk at byte {pos}). Not enough memory, or the archive is not sound")
}
const NOT_ENOUGH: &str = "not enough memory to unpack; nothing was written. Close other programs and try again";
const CHANGED: &str = ": changed while it was read";

/// A buffer of zeros, or the word that there is no room for it (`vec!` would end the program).
fn buffer(n: usize) -> R<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| NOT_ENOUGH.to_string())?;
    v.resize(n, 0);
    Ok(v)
}

/// A panic ends what was begun as an error, so that temporary files are still removed. The usual cause is a thread or
/// memory that the system refused.
fn guarded<T>(work: impl FnOnce() -> R<T>) -> R<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
        .unwrap_or_else(|_| Err("the program failed, most likely for lack of memory; nothing was written".into()))
}

// The next functions are all that unpacking asks of a chunk before it decodes it. The packer runs them on every chunk
// before the chunk is written (`check_chunk`), so that it cannot write what is then refused for these reasons.

fn parse_head(h: &[u8; CHUNK_HEAD]) -> Option<Head> {
    let long = |i: usize| u64::from_le_bytes(h[i..i + 8].try_into().unwrap());
    let short = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().unwrap()) as usize;
    let head = Head {
        mode: h[1],
        raw: long(2),
        coded: long(10),
        check: long(18),
        index_len: short(26),
        payload_len: long(30),
        version: h[38],
        refs_len: short(39),
        pics_len: short(43),
        sums: Sums { content: long(47), table: long(55) },
        next: 0,
    };
    if h[0] != b'C' || head.raw == 0 || head.raw > CHUNK as u64 || head.coded > MOST_CODED as u64 || (head.mode != SHORT && !matches!(head.mode & !BRANCHES, 0 | 1 | 2 | 4)) {
        return None;
    }
    if head.index_len > MOST_INDEX
        || head.refs_len > MOST_REFS
        || head.pics_len > MOST_PICS
        || !(2..=4).contains(&head.version)
        // packed bytes stand for the content: little more than it at the worst
        || head.payload_len > head.coded + head.coded / 8 + PAYLOAD_EXTRA
        || (head.coded == 0 && (head.index_len != 0 || head.payload_len != 0 || head.mode != 0))
        || (head.mode == SHORT && (head.coded > SHORT_MOST || head.index_len != 0))
    {
        return None;
    }
    Some(head)
}
const PAYLOAD_EXTRA: u64 = 1 << 20;

/// The most a chunk's references may be when unpacked: three numbers of ten bytes each at most for every one of them.
fn most_refs(raw: u64) -> usize {
    MOST_REFS.min(16 + (raw / share::WORTH) as usize * 30)
}
/// The same of its index, from the content that goes through the codec.
fn most_index(coded: u64) -> usize {
    MOST_INDEX.min((64 << 10) + coded as usize)
}

/// The codec's `unpack_parts`, but no size in the data is trusted: nothing over `most` bytes is made, and memory grows
/// only as the parts arrive.
fn unpack_bounded(packed: &[u8], most: usize) -> Option<Vec<u8>> {
    // what a blob in the codec's small form says it stands for
    let says = |b: &[u8]| -> Option<usize> {
        let (&method, mut rest) = b.split_first()?;
        let n = if method == 0 { rest.len() as u64 } else { share::number(&mut rest)? };
        usize::try_from(n).ok().filter(|&n| method == 0 || n <= METADATA_PART)
    };
    if *packed.first()? != IN_PARTS {
        return if says(packed)? <= most { unpack_parts(packed) } else { None };
    }
    let mut rest = &packed[1..];
    let size = usize::try_from(share::number(&mut rest)?).ok().filter(|&n| n <= most)?;
    let mut out = Vec::new();
    while !rest.is_empty() {
        let n = usize::try_from(share::number(&mut rest)?).ok().filter(|&n| n <= rest.len())?;
        let (part, behind) = rest.split_at(n);
        rest = behind;
        if says(part)? > METADATA_PART.min(size - out.len()) {
            return None;
        }
        let part = unpack_small(part)?;
        let whole = part.len() == METADATA_PART || rest.is_empty() && part.len() < METADATA_PART;
        if !whole || part.is_empty() || part.len() > size - out.len() {
            return None;
        }
        out.try_reserve(part.len()).ok()?;
        out.extend_from_slice(&part);
    }
    (out.len() == size).then_some(out)
}

fn parse_refs(packed: &[u8], raw: u64, start: u64) -> Option<Vec<Ref>> {
    let plain = std::panic::catch_unwind(|| unpack_bounded(packed, most_refs(raw))).ok().flatten()?;
    share::read_refs(&plain, raw, start)
}

/// The index of a chunk, and in front of it the list of converted branch words if the mode says so. `size`: of what
/// the chunk itself holds, unfiltered.
fn branches(mode: u8, index: &[u8], size: u64) -> Option<(Vec<xform::Range>, &[u8])> {
    if mode & BRANCHES == 0 {
        return Some((Vec::new(), index));
    }
    let n = u32::from_le_bytes(index.get(..4)?.try_into().ok()?) as usize;
    let table = index.get(4..n.checked_add(4)?)?;
    Some((xform::read_ranges(table, size)?, &index[4 + n..]))
}

fn open_short(payload: &[u8], size: u64, pool: &Pool) -> Option<Vec<u8>> {
    let data = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| driver::open(payload, size, pool))).ok()?.ok()?;
    (data.len() as u64 == size).then_some(data)
}

fn front_of(mode: u8) -> Option<shape::Mode> {
    match mode & !BRANCHES {
        0 => None,
        1 => Some(shape::Mode::Numbers),
        4 => Some(shape::Mode::Pages),
        _ => Some(shape::Mode::Quotes),
    }
}

/// The groups that a chunk's index names, if they add up to what its header says.
fn read_index(index: &[u8], payload_len: u64, coded: u64, version: u8) -> Result<Vec<Group>, &'static str> {
    let plain = unpack_bounded(index, most_index(coded)).ok_or("bad index")?;
    let mut none = ByteWriter::new();
    Index::default().serialize_items(&mut none);
    let i = Index::parse(&plain, none.data(), payload_len, index.len() as u64, version).ok_or("bad index")?;
    let groups = i.groups;
    let (mut raw_total, mut held, mut end) = (0u64, 0u64, 0u64);
    for g in &groups {
        if g.start != raw_total || g.at != end {
            return Err("bad index");
        }
        raw_total = raw_total.checked_add(g.raw_size).ok_or("bad index")?;
        held = held.saturating_add(g.raw_size).saturating_add(g.opened);
        // contents held in another form are restored beside them
        held = held.saturating_add(g.pictures.iter().map(|p| p.raw).sum());
        end = end.checked_add(g.size).ok_or("bad index")?;
    }
    if groups.is_empty() || groups.len() > most_groups(coded) || held > MOST_HELD {
        return Err("bad index");
    }
    if raw_total != coded || end != payload_len {
        return Err("index and header disagree");
    }
    Ok(groups)
}

/// The packer's guard: a chunk as it is about to be written, checked by the unpacker's own functions above and by the
/// library's (`would_restore`). `start`: where its content begins in the stream. Gives the content's length.
fn check_chunk(parts: &mut [Vec<u8>; 5], start: u64) -> R<u64> {
    let refused = |why: &str| format!("the packer made a chunk that unpacking would refuse ({why}); no archive was written");
    let [head, refs, pictures, index, payload] = parts;
    let head = head.as_slice().try_into().ok().and_then(parse_head).ok_or_else(|| refused("bad chunk header"))?;
    if (refs.len(), pictures.len(), index.len(), payload.len() as u64)
        != (head.refs_len, head.pics_len, head.index_len, head.payload_len)
    {
        return Err(refused("lengths differ"));
    }
    let refs = if refs.is_empty() {
        Vec::new()
    } else {
        parse_refs(refs, head.raw, start).ok_or_else(|| refused("bad references"))?
    };
    let pictures = if pictures.is_empty() {
        Vec::new()
    } else {
        pics::read(pictures, head.raw).ok_or_else(|| refused("bad pictures"))?
    };
    let spans = merged(&refs, &pictures, head.raw).ok_or_else(|| refused("stretches overlap"))?;
    let residual_len = head.raw - spans.iter().map(|s| s.1).sum::<u64>();
    if head.coded == 0 {
        return if residual_len == 0 { Ok(head.raw) } else { Err(refused("content is missing")) };
    }
    if head.mode == SHORT {
        let pool = Pool::new(1).map_err(|_| refused("cannot start a thread"))?;
        return match head.coded == residual_len && open_short(payload, residual_len, &pool).is_some() {
            true => Ok(head.raw),
            false => Err(refused("bad short form")),
        };
    }
    let (_, index) = branches(head.mode, index, residual_len).ok_or_else(|| refused("bad list of branches"))?;
    let groups = read_index(index, head.payload_len, head.coded, head.version).map_err(refused)?;
    let front = front_of(head.mode);
    let own = std::mem::take(payload);
    let packed = Packed { groups, payload: own, index_bytes: index.len(), filtered: front.is_some(), sums: head.sums };
    let asked = driver::would_restore(&packed, front, residual_len as usize);
    *payload = packed.payload;
    asked.map_err(|e| refused(&format!("the codec's limits: {e:?}")))?;
    Ok(head.raw)
}

/// Reads the header and the references of the chunk at `pos`, which must end by `end`. `start`: where its content
/// begins in the stream. Leaves the file at the chunk's index.
fn read_head(file: &mut File, pos: u64, end: u64, start: u64) -> R<(Head, Vec<Ref>)> {
    let damaged = |why: &str| damaged(why, pos);
    let io = |e: io::Error| format!("reading the archive: {e}");
    if end.saturating_sub(pos) < CHUNK_HEAD as u64 {
        return Err(damaged("no room for a chunk"));
    }
    file.seek(SeekFrom::Start(pos)).map_err(io)?;
    let mut h = [0u8; CHUNK_HEAD];
    file.read_exact(&mut h).map_err(io)?;
    let mut head = parse_head(&h).ok_or_else(|| damaged("bad chunk header"))?;
    let room = end - pos - CHUNK_HEAD as u64;
    let body = head.refs_len as u64 + head.pics_len as u64 + head.index_len as u64 + head.payload_len;
    if body > room {
        return Err(damaged("the chunk is longer than the archive"));
    }
    head.next = pos + CHUNK_HEAD as u64 + body;
    let mut refs = Vec::new();
    if head.refs_len != 0 {
        let mut packed = buffer(head.refs_len)?;
        file.read_exact(&mut packed).map_err(io)?;
        refs = parse_refs(&packed, head.raw, start).ok_or_else(|| damaged("bad references"))?;
    }
    Ok((head, refs))
}

/// Where a stretch that was taken out of a chunk comes from.
#[derive(Clone, Copy)]
enum From_ {
    Copy(u64),
    Picture(usize),
}

/// Copies and pictures in one list by place, or nothing if they are out of order, overlap or leave the chunk.
fn merged(refs: &[Ref], pictures: &[pics::Pic], size: u64) -> Option<Vec<(u64, u64, From_)>> {
    let mut all: Vec<(u64, u64, From_)> = refs.iter().map(|r| (r.at, r.len, From_::Copy(r.from))).collect();
    all.extend(pictures.iter().enumerate().map(|(i, p)| (p.at, p.len, From_::Picture(i))));
    all.sort_by_key(|s| s.0);
    let mut end = 0u64;
    for s in &all {
        if s.0 < end {
            return None;
        }
        end = s.0.checked_add(s.1)?;
    }
    (end <= size).then_some(all)
}

/// A chunk as read from the archive.
struct Loaded {
    head: Head,
    refs: Vec<Ref>,
    pictures: Vec<pics::Pic>,
    pos: u64,
    index: Vec<u8>,
    payload: Vec<u8>,
}

/// Reads the chunk at `pos`; `head.next` says where the following one begins.
fn load_chunk(file: &mut File, pos: u64, end: u64, start: u64) -> R<Loaded> {
    let (head, refs) = read_head(file, pos, end, start)?;
    let io = |e: io::Error| format!("reading the archive: {e}");
    let mut pictures = Vec::new();
    if head.pics_len != 0 {
        let mut kept = buffer(head.pics_len)?;
        file.read_exact(&mut kept).map_err(io)?;
        pictures = pics::read(&kept, head.raw).ok_or_else(|| damaged("bad pictures", pos))?;
    }
    let mut index = buffer(head.index_len)?;
    file.read_exact(&mut index).map_err(io)?;
    let mut payload = buffer(head.payload_len as usize)?;
    file.read_exact(&mut payload).map_err(io)?;
    Ok(Loaded { head, refs, pictures, pos, index, payload })
}

/// What decoding the chunk holds: its bytes, and what its index says was opened out of packed streams in them. Only
/// decides how many chunks are at work at once; nothing is reserved on its word. `read_index` refuses a sum above
/// `MOST_HELD`. An index that does not read counts as nothing here: `decode_chunk` says what is wrong with it.
fn held_by(c: &Loaded) -> u64 {
    let Head { mode, raw, coded, payload_len, version, .. } = c.head;
    let opened = || {
        if mode == SHORT || coded == 0 {
            return None;
        }
        let spans = merged(&c.refs, &c.pictures, raw)?;
        let residual_len = raw - spans.iter().map(|s| s.1).sum::<u64>();
        let (_, index) = branches(mode, &c.index, residual_len)?;
        let groups = read_index(index, payload_len, coded, version).ok()?;
        Some(groups.iter().map(|g| g.opened + g.pictures.iter().map(|p| p.raw).sum::<u64>()).sum::<u64>())
    };
    let opened = std::panic::catch_unwind(std::panic::AssertUnwindSafe(opened)).ok().flatten();
    raw.saturating_add(opened.unwrap_or(0))
}

/// Decodes what the chunk itself holds. Needs no other chunk.
fn decode_chunk(c: Loaded, pool: &Pool) -> R<Loaded> {
    let Loaded { head, refs, mut pictures, pos, index, mut payload } = c;
    let damaged = |why: &str| damaged(why, pos);
    let Head { mode, raw, coded, index_len, payload_len, version, sums, .. } = head;
    let front = front_of(mode);
    let spans = merged(&refs, &pictures, raw).ok_or_else(|| damaged("stretches overlap"))?;
    let residual_len = raw - spans.iter().map(|s| s.1).sum::<u64>();
    pics::unpack(&mut pictures, pool).map_err(|why| {
        // a lack of memory is not damage
        if why.starts_with("not enough memory") { why.clone() } else { damaged(&why) }
    })?;

    let mut data = Vec::new();
    if mode == SHORT {
        data = open_short(&payload, residual_len, pool).ok_or_else(|| damaged("cannot decode"))?;
    } else if coded != 0 {
        let packed = std::mem::take(&mut payload);
        let (ranges, index) = branches(mode, &index, residual_len).ok_or_else(|| damaged("bad list of branches"))?;
        let index_len = index.len().min(index_len);
        let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let groups = read_index(index, payload_len, coded, version)?;
            let packed = Packed { groups, payload: packed, index_bytes: index_len, filtered: front.is_some(), sums };
            // the library checks its table and its content, and undoes its filter
            driver::unpack_filtered(&packed, front, residual_len as usize, pool).map_err(|_| "cannot decode")
        }));
        data = match decoded {
            Ok(Ok(mut d)) => {
                if d.len() as u64 == residual_len {
                    xform::undo(&mut d, &ranges);
                }
                d
            }
            Ok(Err(why)) => return Err(damaged(why)),
            Err(_) => return Err(damaged("the decoder gave up")),
        };
    }
    if data.len() as u64 != residual_len {
        return Err(damaged("content length differs"));
    }
    // from here on `payload` is the decoded content that is the chunk's own
    Ok(Loaded { head, refs, pictures, pos, index: Vec::new(), payload: data })
}

/// The whole content of a decoded chunk: what earlier chunks have is copied in, and all of it is checked.
fn finish_chunk(c: Loaded, source: &mut dyn Source) -> R<Vec<u8>> {
    let mut data = c.payload;
    if !c.refs.is_empty() || !c.pictures.is_empty() {
        let spans = merged(&c.refs, &c.pictures, c.head.raw).ok_or_else(|| damaged("stretches overlap", c.pos))?;
        let cuts: Vec<(u64, u64)> = spans.iter().map(|s| (s.0, s.1)).collect();
        data = share::rebuild(&data, &cuts, c.head.raw as usize, |i, to| match spans[i].2 {
            From_::Copy(from) => source.read(from, to),
            From_::Picture(k) => {
                let k = match c.pictures[k].what {
                    pics::What::Same(first) => first,
                    pics::What::Raw(_) | pics::What::Frame(_) | pics::What::Near(..) | pics::What::Many(_) | pics::What::Part(_) => k,
                };
                match &c.pictures[k].what {
                    pics::What::Frame(whole) | pics::What::Raw(whole) if whole.len() == to.len() => {
                        to.copy_from_slice(whole);
                        Ok(())
                    }
                    _ => Err(damaged("a picture is missing", c.pos)),
                }
            }
        })?;
    }
    if data.len() as u64 != c.head.raw || hash_bytes(&data) != c.head.check {
        return Err(damaged("content checksum differs", c.pos));
    }
    Ok(data)
}

/// Reads and decodes the chunk at `pos`. Returns its content and where the next begins.
fn read_chunk(
    file: &mut File,
    pos: u64,
    end: u64,
    start: u64,
    source: &mut dyn Source,
    pool: &Pool,
) -> R<(Vec<u8>, u64)> {
    let loaded = load_chunk(file, pos, end, start)?;
    let next = loaded.head.next;
    Ok((finish_chunk(decode_chunk(loaded, pool)?, source)?, next))
}

// ---- pack

/// Folders of one depth are listed together, on several threads.
fn walk(root: &Path, threads: usize) -> R<Vec<Item>> {
    let mut items = Vec::new();
    let mut todo = vec![(root.to_path_buf(), Vec::new())];
    while !todo.is_empty() {
        for listed in stored::each(threads, std::mem::take(&mut todo), list_folder) {
            let (mut found, mut below) = listed?;
            items.append(&mut found);
            todo.append(&mut below);
        }
        if items.len() as u64 > MOST_ITEMS {
            return Err(format!("limit: more than {MOST_ITEMS} entries"));
        }
    }
    Ok(items)
}

type Folder = (PathBuf, Vec<u8>);

fn list_folder((dir, prefix): Folder) -> R<(Vec<Item>, Vec<Folder>)> {
    let (mut items, mut todo) = (Vec::new(), Vec::new());
    for entry in fs::read_dir(&dir).map_err(at(&dir))? {
        let entry = entry.map_err(at(&dir))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(at(&path))?;
        let mut name = prefix.clone();
        if !name.is_empty() {
            name.push(b'/');
        }
        name.extend(name_bytes(&entry.file_name())?);
        check_name(&name, false)?;
        let mut item =
            Item { kind: Kind::File, name, time: time_of(&meta), size: 0, crc: 0, target: Vec::new() };
        let kind = meta.file_type();
        if kind.is_symlink() {
            item.kind = Kind::Link;
            let target = fs::read_link(&path).map_err(at(&path))?;
            item.target = name_bytes(target.as_os_str())?;
        } else if kind.is_dir() {
            item.kind = Kind::Folder;
            todo.push((path, item.name.clone()));
        } else if kind.is_file() {
            item.size = meta.len();
        } else {
            return Err(format!("{}: neither file, folder nor link; not packed", path.display()));
        }
        items.push(item);
        if items.len() as u64 > MOST_ITEMS {
            return Err(format!("limit: more than {MOST_ITEMS} entries"));
        }
    }
    Ok((items, todo))
}

fn put_number(out: &mut Vec<u8>, mut n: u64) {
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

/// Columns, so that like stands next to like.
fn catalogue(items: &[Item]) -> Vec<u8> {
    let mut c = Vec::new();
    put_number(&mut c, items.len() as u64);
    c.extend(items.iter().map(|i| i.kind as u8));
    for i in items {
        c.extend_from_slice(&i.name);
        c.push(0);
    }
    let mut before = 0i64;
    for i in items {
        let d = i.time.wrapping_sub(before);
        put_number(&mut c, ((d << 1) ^ (d >> 63)) as u64);
        before = i.time;
    }
    for i in items.iter().filter(|i| i.kind == Kind::File) {
        put_number(&mut c, i.size);
    }
    // one checksum of all the files' checksums, not one each: four random bytes a file do not pack
    let each: Vec<u8> = items.iter().filter(|i| i.kind == Kind::File).flat_map(|i| i.crc.to_le_bytes()).collect();
    if small() {
        c.extend_from_slice(&hash_bytes(&each).to_le_bytes());
    } else {
        c.extend_from_slice(&each);
    }
    for i in items.iter().filter(|i| i.kind == Kind::Link) {
        c.extend_from_slice(&i.target);
        c.push(0);
    }
    c
}

struct Bytes<'a>(&'a [u8]);
impl<'a> Bytes<'a> {
    fn take(&mut self, n: usize) -> R<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n).ok_or("damaged archive: the catalogue is too short")?;
        self.0 = b;
        Ok(a)
    }
    fn number(&mut self) -> R<u64> {
        let mut n = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.take(1)?[0];
            n |= u64::from(b & 127) << shift;
            if b < 128 {
                return Ok(n);
            }
        }
        Err("damaged archive: bad number".into())
    }
    fn text(&mut self) -> R<Vec<u8>> {
        let n = self.0.iter().position(|&c| c == 0).ok_or("damaged archive: unfinished name")?;
        let t = self.take(n + 1)?;
        Ok(t[..n].to_vec())
    }
}

/// Every entry's folder is a listed folder that stands before it, and no name occurs twice: so nothing is ever written
/// through a link or a file.
fn parse_catalogue(data: &[u8], strict: bool) -> R<(Vec<Item>, u64, Vec<xform::Split>)> {
    let mut b = Bytes(data);
    let count = b.number()?;
    if count > MOST_ITEMS || count > data.len() as u64 {
        return Err("damaged archive: too many entries".into());
    }
    let mut items = Vec::with_capacity(count as usize);
    for &k in b.take(count as usize)? {
        let kind = match k {
            0 => Kind::Folder,
            1 => Kind::File,
            2 => Kind::Link,
            _ => return Err("damaged archive: unknown kind of entry".into()),
        };
        items.push(Item { kind, name: Vec::new(), time: 0, size: 0, crc: 0, target: Vec::new() });
    }
    for i in &mut items {
        i.name = b.text()?;
    }
    let mut before = 0i64;
    for i in &mut items {
        let z = b.number()?;
        before = before.wrapping_add((z >> 1) as i64 ^ -((z & 1) as i64));
        i.time = before;
    }
    let mut total = 0u64;
    for i in items.iter_mut().filter(|i| i.kind == Kind::File) {
        i.size = b.number()?;
        total = total.checked_add(i.size).ok_or("damaged archive: sizes overflow")?;
    }
    let files_check = if small() {
        u64::from_le_bytes(b.take(8)?.try_into().map_err(|_| "damaged archive")?)
    } else {
        let files = items.iter().filter(|i| i.kind == Kind::File).count();
        hash_bytes(b.take(4 * files)?)
    };
    for i in items.iter_mut().filter(|i| i.kind == Kind::Link) {
        i.target = b.text()?;
    }
    let splits = if b.0.is_empty() {
        Vec::new()
    } else {
        let sizes: Vec<u64> = items.iter().filter(|i| i.kind == Kind::File).map(|i| i.size).collect();
        xform::read_splits(b.0, &sizes).ok_or("damaged archive: bad list of split files")?
    };
    let (mut names, mut folders) = (HashSet::new(), HashSet::new());
    for i in &items {
        check_name(&i.name, strict)?;
        if let Some(cut) = i.name.iter().rposition(|&c| c == b'/')
            && !folders.contains(&i.name[..cut])
        {
            return Err("damaged archive: an entry outside the listed folders".into());
        }
        if !names.insert(&i.name[..]) {
            return Err("damaged archive: a name occurs twice".into());
        }
        if i.kind == Kind::Folder {
            folders.insert(&i.name[..]);
        }
    }
    Ok((items, files_check, splits))
}

#[derive(PartialEq, Debug)]
struct Totals {
    files: u64,
    bytes: u64,
    archive: u64,
}

/// How often the folder is read anew when a file in it changes under the reading.
const TRIES: usize = 3;

fn pack(root: &Path, archive: &Path, level: Level, share: bool, pool: &Pool) -> R<Totals> {
    let (root, archive) = (&fsx::full(root).map_err(at(root))?, &fsx::full(archive).map_err(at(archive))?);
    if !fs::metadata(root).map_err(at(root))?.is_dir() {
        return Err(format!("{}: not a folder", root.display()));
    }
    if fs::symlink_metadata(archive).is_ok() {
        return Err(format!("{}: exists already", archive.display()));
    }
    let parent = archive.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let real_root = fs::canonicalize(root).map_err(at(root))?;
    if fs::canonicalize(parent).map_err(at(parent))?.starts_with(&real_root) {
        return Err("the archive must not lie inside the folder that is packed".into());
    }
    let mut tried = 1;
    loop {
        match pack_once(root, archive, level, share, pool) {
            Err(e) if e.ends_with(CHANGED) && tried < TRIES => {
                eprintln!("note: {e}; reading the folder again");
                tried += 1;
            }
            Err(e) if e.ends_with(CHANGED) => return Err(format!("{e}, {TRIES} times over; no archive was written")),
            done => return done,
        }
    }
}

/// A file beside the archive that did not exist: only such a one is ever removed again.
fn new_temp(archive: &Path) -> R<(PathBuf, File)> {
    let mut n = 0;
    loop {
        let mut name = archive.as_os_str().to_owned();
        name.push(format!(".tmp-{}", std::process::id()));
        if n != 0 {
            name.push(format!("-{n}"));
        }
        let path = PathBuf::from(name);
        match fsx::may_delete(OpenOptions::new().write(true).create_new(true)).open(&path) {
            Ok(f) => return Ok((path, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 100 => n += 1,
            Err(e) => return Err(at(&path)(e)),
        }
    }
}

fn pack_once(root: &Path, archive: &Path, level: Level, share: bool, pool: &Pool) -> R<Totals> {
    let (temp, file) = new_temp(archive)?;
    fsx::on_abort_remove(Some(&temp));
    let doomed = fsx::Doomed::new(&file);
    let done = guarded(|| pack_into(root, &temp, file, level, share, pool)).and_then(|t| {
        if raws::ran_short() {
            return Err(raws::NO_MEMORY.into());
        }
        Ok(t)
    });
    // whatever way the lack of memory showed, say what to do about it
    let done = done.map_err(|e| {
        let lack = raws::ran_short() || e.contains("NoMemory") || e.contains("gave up");
        if lack && !e.starts_with("memory ran out") { format!("{} ({e})", raws::NO_MEMORY) } else { e }
    });
    drop(doomed); // from here on the file is renamed or removed by hand
    let mut keep = false;
    let done = done.and_then(|t| match fsx::rename_new(&temp, archive) {
        Ok(()) => Ok(t),
        Err(fsx::NotRenamed::Taken) => {
            Err(format!("{}: was made while packing; it is left as it is and no archive was written", archive.display()))
        }
        Err(fsx::NotRenamed::Failed(e)) => Err(at(archive)(e)),
        Err(fsx::NotRenamed::Cannot) => {
            keep = true; // the work is done
            Err(format!(
                "this file system cannot give a file its name without risking an overwrite. The finished archive is {}: \
                 rename it yourself",
                temp.display()
            ))
        }
    });
    if done.is_err() && !keep {
        let _ = fs::remove_file(&temp);
    }
    fsx::on_abort_remove(None);
    done
}

/// The stream as it lies in files: where each begins, in stream order.
#[derive(Default)]
struct Files {
    placed: Vec<(u64, PathBuf)>,
    /// When packing: what each file was when it was first read, so that a later change is noticed.
    stamps: Vec<fsx::Stamp>,
    /// Entries of the stream that are no file as such: what is left of a split file, and its decoded runs.
    held: HashMap<usize, Arc<Vec<u8>>>,
    open: Option<(usize, File)>,
}
impl Source for Files {
    fn read(&mut self, mut from: u64, mut to: &mut [u8]) -> R<()> {
        while !to.is_empty() {
            let i = self.placed.partition_point(|x| x.0 <= from).checked_sub(1).ok_or("nothing to copy from")?;
            let (start, path) = &self.placed[i];
            let next = self.placed.get(i + 1).map_or(u64::MAX, |x| x.0);
            if let Some(d) = self.held.get(&i) {
                let at = (from - start) as usize;
                let n = (next - from).min(to.len() as u64) as usize;
                to[..n].copy_from_slice(d.get(at..at + n).ok_or("nothing to copy from")?);
                to = &mut to[n..];
                from += n as u64;
                continue;
            }
            if self.open.as_ref().is_none_or(|o| o.0 != i) {
                let f = File::open(path).map_err(at(path))?;
                self.open = Some((i, f));
            }
            let file = &mut self.open.as_mut().ok_or("no file")?.1;
            let n = (next - from).min(to.len() as u64) as usize;
            file.seek(SeekFrom::Start(from - start)).map_err(at(path))?;
            file.read_exact(&mut to[..n]).map_err(at(path))?;
            // after the reading: the handle then tells of every change up to here
            if let Some(&was) = self.stamps.get(i)
                && fsx::stamp(file).map_err(at(path))? != was
            {
                return Err(format!("{}{CHANGED}", path.display()));
            }
            to = &mut to[n..];
            from += n as u64;
        }
        Ok(())
    }
}

/// A full chunk on its way to be packed.
struct Job {
    data: Vec<u8>,
    refs: Vec<Ref>,
    files: Vec<(usize, usize)>,
    /// Stretches to keep as they are.
    /// The chunk begins with a later part of a database of this shape.
    later: Option<sqlite::Geo>,    keep: Vec<(u64, u64)>,
    /// Stretches that are one whole file each.
    programs: Vec<(usize, usize)>,
    name: String,
}

/// The chunk that is being filled.
struct Packer {
    later: Option<sqlite::Geo>,
    chunk: Vec<u8>,
    /// Stretches of files in it.
    ranges: Vec<(usize, usize)>,
    programs: Vec<(usize, usize)>,
    /// Where it begins in the stream.
    start: u64,
    files: Files,
    pieces: Option<Pieces>,
    /// Cuts the pieces also when nothing is shared between chunks.
    cutter: Pieces,
    level: Level,
    threads: usize,
    copies: u64,
    copied: u64,
    /// Of each chunk: where it begins and which earlier ones it copies from.
    needs: Vec<(u64, Vec<usize>)>,
    out: pipe::Push<Job>,
}
impl Packer {
    fn flush(&mut self, name: &str) -> R<()> {
        if self.chunk.is_empty() {
            return Ok(());
        }
        // what occurs twice in the chunk is the codec's to find, random or not
        // (without its pieces a chunk shares nothing)
        let cut = optional("cutter", || self.cutter.cut(&self.chunk, &self.ranges, self.threads))?.unwrap_or_default();
        let mut by_hash: Vec<(u64, usize, usize)> = cut.iter().map(|&(at, n, hash)| (hash, at, n)).collect();
        by_hash.sort_unstable();
        let again: Vec<(usize, usize)> = by_hash
            .chunk_by(|a, b| a.0 == b.0 && a.2 == b.2)
            .filter(|same| same.len() > 1)
            .flat_map(|same| same.iter().map(|x| (x.1, x.2)))
            .collect();
        let keep = match self.level {
            Level::Store => Vec::new(),
            _ if !STORED.load(std::sync::atomic::Ordering::Relaxed) => Vec::new(),
            level => stored::find(&self.chunk, &self.ranges, &again, level != Level::Fast, self.threads),
        };
        let refs = match &mut self.pieces {
            Some(p) => p.refs(&self.chunk, self.start, &cut, &mut self.files)?,
            None => Vec::new(),
        };
        self.copies += refs.len() as u64;
        self.copied += refs.iter().map(|r| r.len).sum::<u64>();
        let mut from = Vec::new();
        for r in &refs {
            let first = self.needs.partition_point(|c| c.0 <= r.from) - 1;
            let last = self.needs.partition_point(|c| c.0 < r.from + r.len);
            from.extend(first..last);
        }
        from.sort_unstable();
        from.dedup();
        self.needs.push((self.start, from));
        let data = std::mem::take(&mut self.chunk);
        let size = data.len();
        self.start += size as u64;
        let files = std::mem::take(&mut self.ranges);
        let kept = keep.iter().map(|k| k.1 as usize).sum::<usize>();
        let programs = std::mem::take(&mut self.programs);
        let later = self.later.take();
        self.out.push(Job { data, refs, files, later, keep, programs, name: name.into() }, need(size - kept) + 3 * kept)?;
        Ok(())
    }
}

/// The most chunks that cannot be restored when one is damaged.
fn worst_loss(needs: &[(u64, Vec<usize>)]) -> usize {
    let mut worst = 0;
    let mut lost = vec![false; needs.len()];
    for i in 0..needs.len() {
        lost.fill(false);
        lost[i] = true;
        let mut n = 1;
        for j in i + 1..needs.len() {
            if needs[j].1.iter().any(|&k| lost[k]) {
                lost[j] = true;
                n += 1;
            }
        }
        worst = worst.max(n);
    }
    worst
}

/// Part of a file that goes into a chunk.
struct Part {
    file: usize,
    from: u64,
    len: usize,
}

/// A PDF or office file, by its name: much of it is packed streams.
fn is_document(name: &[u8]) -> bool {
    let ext = extension(name).to_ascii_lowercase();
    [&b"pdf"[..], b"doc", b"ppt", b"xls", b"docx", b"pptx", b"xlsx", b"odt", b"ods", b"odp", b"epub"].contains(&&ext[..])
}

/// Which parts of which files make each chunk, with the name the codec is told. From the names and sizes alone.
fn plan(files: &[Item], most_documents: usize) -> Vec<(Vec<Part>, String)> {
    fn end(parts: &mut Vec<Part>, filled: &mut usize, name: &str, chunks: &mut Vec<(Vec<Part>, String)>) {
        if !parts.is_empty() {
            chunks.push((std::mem::take(parts), name.to_string()));
            *filled = 0;
        }
    }
    let mut chunks = Vec::new();
    let (mut parts, mut filled, mut before) = (Vec::new(), 0usize, Vec::new());
    let mut documents = false; // is one in the chunk that is being filled
    // a folder with few of them has no chunk full of them: it is left as it is
    let all: u64 = files.iter().filter(|x| is_document(&x.name)).map(|x| x.size).sum();
    let most_documents = if all > most_documents as u64 { most_documents } else { CHUNK };
    for (file, item) in files.iter().enumerate() {
        let ext = extension(&item.name);
        let document = is_document(&item.name);
        let big = item.size >= BIG;
        if big || (filled as u64 + item.size > CHUNK as u64) || ((documents || document) && filled as u64 + item.size > most_documents as u64) || (ext != before && filled >= if small() { ENOUGH.load(std::sync::atomic::Ordering::Relaxed) } else { SMALL_OFF_ENOUGH }) {
            end(&mut parts, &mut filled, "chunk", &mut chunks);
        }
        before = ext;
        documents = document || (documents && filled != 0);
        // the name matters to the library for ZIP, gzip, PNG and PDF files
        let own = if big { format!("f.{}", String::from_utf8_lossy(&before)) } else { "chunk".into() };
        let mut from = 0;
        loop {
            let len = (item.size - from).min((CHUNK - filled) as u64) as usize;
            parts.push(Part { file, from, len });
            from += len as u64;
            filled += len;
            if filled == CHUNK {
                end(&mut parts, &mut filled, &own, &mut chunks);
            }
            if from == item.size {
                break;
            }
        }
        if big {
            end(&mut parts, &mut filled, &own, &mut chunks);
        }
    }
    end(&mut parts, &mut filled, "chunk", &mut chunks);
    chunks
}

/// Reads `to.len()` bytes at `from`; says what the file was, and their checksum.
fn read_part(path: &Path, size: u64, from: u64, to: &mut [u8]) -> R<(fsx::Stamp, crc32fast::Hasher)> {
    let changed = || format!("{}{CHANGED}", path.display());
    let mut f = File::open(path).map_err(at(path))?;
    let was = fsx::stamp(&f).map_err(at(path))?;
    if was.len != size {
        return Err(changed());
    }
    if from != 0 {
        f.seek(SeekFrom::Start(from)).map_err(at(path))?;
    }
    f.read_exact(to).map_err(|e| if e.kind() == io::ErrorKind::UnexpectedEof { changed() } else { at(path)(e) })?;
    if from + to.len() as u64 == size && f.read(&mut [0]).map_err(at(path))? != 0 {
        return Err(changed());
    }
    if fsx::stamp(&f).map_err(at(path))? != was {
        return Err(changed());
    }
    let mut crc = crc32fast::Hasher::new();
    crc.update(to);
    Ok((was, crc))
}

/// Files whose base64 runs were taken out, and what stands in the stream for them.
#[derive(Default)]
struct Taken {
    splits: Vec<xform::Split>,
    /// Entry of the stream -> its content, and what the file was when it was read.
    held: HashMap<usize, (Arc<Vec<u8>>, fsx::Stamp)>,
    /// Bytes of the split files, and of what stands for them.
    was: u64,
    is: u64,
}

/// Kinds of files that are packed already: not worth reading for base64.
const NO_TEXT: [&[u8]; 22] = [
    b"jpg", b"jpeg", b"png", b"gif", b"webp", b"mp3", b"mp4", b"mkv", b"avi", b"mov", b"zip", b"gz", b"tgz", b"xz", b"zst",
    b"bz2", b"7z", b"rar", b"jar", b"docx", b"xlsx", b"pptx",
];

/// Reads the files that may hold long base64 runs and takes those out: `files` then has what is left of such a file in
/// its place, and behind all files one entry for each run, grouped by kind.
fn take_runs(root: &Path, files: &mut Vec<Item>, threads: usize) -> R<Taken> {
    /// Content of files read together.
    const BATCH: u64 = 64 << 20;
    let mut taken = Taken::default();
    let wanted: Vec<usize> = (0..files.len())
        .filter(|&k| {
            let least = xform::LEAST_RUN as u64;
            files[k].size >= least && files[k].size <= xform::MOST_SPLIT && !NO_TEXT.contains(&&extension(&files[k].name)[..])
        })
        .collect();
    let mut found = Vec::new(); // (what is left, runs, stamp), of the splits in order
    let (mut held, mut runs) = (0u64, 0usize);
    let mut next = 0;
    while next < wanted.len() {
        let (first, mut total) = (next, 0);
        while next < wanted.len() && (next == first || total + files[wanted[next]].size <= BATCH) {
            total += files[wanted[next]].size;
            next += 1;
        }
        let mut jobs = Vec::new();
        for &k in &wanted[first..next] {
            jobs.push((k, join(root, &files[k].name)?, files[k].size));
        }
        let done = stored::each(threads, jobs, |(k, path, size): (usize, PathBuf, u64)| {
            let mut data = Vec::new();
            data.try_reserve_exact(size as usize).map_err(|_| raws::NO_MEMORY.to_string())?;
            data.resize(size as usize, 0);
            let (stamp, crc) = read_part(&path, size, 0, &mut data)?;
            // programs are left whole for their own step
            // and only text is searched: in a program or another binary file a run is at home where it is
            if data.starts_with(b"\x7fELF") || data.starts_with(b"MZ") || data.contains(&0) {
                return Ok(None);
            }
            // a few short runs in a large file are not worth taking it apart for
            let found = optional("split", || xform::split(&data))?.flatten();
            let found = found.filter(|(rest, _)| (data.len() - rest.len()) * 32 >= data.len());
            Ok::<_, String>(found.map(|(rest, runs)| (k, stamp, crc.finalize(), size, rest, runs)))
        });
        for one in done {
            let Some((file, stamp, crc, size, rest, found_runs)) = one? else { continue };
            if held + size > SPLIT_HELD || runs + found_runs.len() > xform::MOST_RUNS {
                continue;
            }
            held += size;
            runs += found_runs.len();
            let blobs = found_runs
                .iter()
                .map(|r| xform::Blob { at: r.at, layout: r.layout.clone(), size: r.data.len() as u64, kind: xform::kind_of(&r.data) })
                .collect();
            taken.splits.push(xform::Split { file, size, crc, runs: blobs });
            found.push((rest, found_runs, stamp));
        }
    }
    // (nothing has been changed yet)
    let Some(order) = optional("order", || xform::order(&taken.splits))? else { return Ok(Taken::default()) };
    let mut decoded: Vec<Vec<Option<Vec<u8>>>> = Vec::new();
    for (split, (rest, runs, stamp)) in taken.splits.iter().zip(found) {
        taken.was += split.size;
        taken.is += rest.len() as u64;
        files[split.file].size = rest.len() as u64;
        taken.held.insert(split.file, (Arc::new(rest), stamp));
        decoded.push(runs.into_iter().map(|r| Some(r.data)).collect());
    }
    for (k, r) in order {
        let data = decoded[k][r].take().ok_or("internal: a run twice")?;
        let stamp = taken.held[&taken.splits[k].file].1;
        let name = format!("b.{}", xform::KINDS[usize::from(taken.splits[k].runs[r].kind)]).into_bytes();
        let size = data.len() as u64;
        taken.is += size;
        taken.held.insert(files.len(), (Arc::new(data), stamp));
        files.push(Item { kind: Kind::File, name, time: 0, size, crc: 0, target: Vec::new() });
    }
    Ok(taken)
}

/// Fills the chunks and hands them on; gives the number of bytes read.
fn read_chunks(root: &Path, files: &mut [Item], taken: &Taken, p: &mut Packer, threads: usize) -> R<u64> {
    /// The most one thread reads at a time.
    const AT_ONCE: usize = 8 << 20;
    let mut bytes = 0u64;
    let mut crc = crc32fast::Hasher::new(); // of the file being read
    let most = if matches!(p.level, Level::Strong | Level::Maximum) { DOCUMENTS_MOST } else { CHUNK };
    // the shape of the database that the last part read belongs to
    let mut shape: Option<(usize, sqlite::Geo)> = None;
    for (parts, name) in plan(files, most) {
        let total = parts.iter().map(|x| x.len).sum::<usize>();
        let mut chunk = vec![0; total];
        let mut paths = Vec::with_capacity(parts.len());
        for part in &parts {
            paths.push(join(root, &files[part.file].name)?);
        }
        let mut jobs = Vec::new();
        let mut rest = &mut chunk[..];
        for (i, part) in parts.iter().enumerate() {
            let mut done = 0;
            loop {
                let n = (part.len - done).min(AT_ONCE);
                let (to, after) = std::mem::take(&mut rest).split_at_mut(n);
                rest = after;
                jobs.push((i, part.from + done as u64, to));
                done += n;
                if done == part.len {
                    break;
                }
            }
        }
        let sizes: Vec<u64> = parts.iter().map(|x| files[x.file].size).collect();
        let read = stored::each(threads, jobs, |(i, from, to): (usize, u64, &mut [u8])| {
            let n = to.len() as u64;
            let got = match taken.held.get(&parts[i].file) {
                Some((content, stamp)) => {
                    to.copy_from_slice(&content[from as usize..from as usize + to.len()]);
                    let mut crc = crc32fast::Hasher::new();
                    crc.update(to);
                    Ok((*stamp, crc))
                }
                None => read_part(&paths[i], sizes[i], from, to),
            };
            (i, from, n, got)
        });
        let mut place = 0;
        for (i, from, n, got) in read {
            let (stamp, part_crc) = got?;
            let file = parts[i].file;
            if from == 0 {
                p.files.placed.push((bytes, paths[i].clone()));
                p.files.stamps.push(stamp);
                if let Some((content, _)) = taken.held.get(&file) {
                    p.files.held.insert(p.files.placed.len() - 1, content.clone());
                }
                crc = crc32fast::Hasher::new();
            } else if p.files.stamps.last() != Some(&stamp) {
                // another part of the same file, read earlier or beside this one, saw another file
                return Err(format!("{}{CHANGED}", paths[i].display()));
            }
            crc.combine(&part_crc);
            if from + n == files[file].size {
                files[file].crc = crc.clone().finalize();
            }
            if from == parts[i].from && parts[i].len != 0 {
                p.ranges.push((place, place + parts[i].len));
                if from == 0 && parts[i].len as u64 == files[file].size && !taken.held.contains_key(&file) {
                    p.programs.push((place, place + parts[i].len));
                }
                place += parts[i].len;
            }
            bytes += n;
        }
        if total != 0 {
            // (a big file is cut at multiples of 192 MiB, which every page size divides)
            p.later = shape.filter(|s| parts[0].from != 0 && s.0 == parts[0].file).map(|s| s.1);
            let last = &parts[parts.len() - 1];
            if last.from == 0 {
                shape = sqlite::geometry(&chunk[total - last.len..]).map(|g| (last.file, g));
            }
            p.chunk = chunk;
            p.flush(&name)?;
        }
    }
    Ok(bytes)
}

fn pack_into(root: &Path, temp: &Path, file: File, level: Level, share: bool, pool: &Pool) -> R<Totals> {
    let (mut files, mut others): (Vec<Item>, Vec<Item>) = walk(root, spread(pool))?.into_iter().partition(|i| i.kind == Kind::File);
    files.sort_by_cached_key(|i| (extension(&i.name), i.name.clone()));
    others.sort_by(|a, b| (a.kind as u8, &a.name).cmp(&(b.kind as u8, &b.name)));
    let real = files.len();
    let unfit = files.iter().chain(&others).filter(|i| check_name(&i.name, true).is_err()).count();
    if unfit != 0 {
        eprintln!("note: {unfit} names cannot be unpacked on Windows without --rename");
    }

    let mut out = Out { file: BufWriter::new(file), hash: Leaves::default() };
    out.put(MAGIC)?;
    out.put(&[level_code(level) | if small() { 0 } else { 0x80 }])?;

    let work = |j: Job| {
        encode_chunk(j.data, &j.refs, &j.files, j.later, &j.keep, &j.programs, &j.name, level, pool)
    };
    let taken = if matches!(level, Level::Balanced | Level::Strong | Level::Maximum) && B64.load(std::sync::atomic::Ordering::Relaxed) {
        take_runs(root, &mut files, spread(pool))?
    } else {
        Taken::default()
    };
    let (drivers, budget) = if pool.size() > 1 { (pool.size().min(DRIVERS), PACK_BUDGET) } else { (1, 0) };
    let (bytes, copies, copied, worst, chunks) = std::thread::scope(|scope| {
        let (push, mut done) = pipe::queue(scope, drivers, budget, &work);
        let out = &mut out;
        // packed chunks are written as they are ready, in order
        let writer = scope.spawn(move || -> R<()> {
            let mut start = 0u64;
            while let Some(parts) = done.next() {
                let mut parts = parts?;
                start += check_chunk(&mut parts, start)?;
                for part in parts {
                    out.put(&part)?;
                }
            }
            Ok(())
        });
        let mut p = Packer {
            later: None,
            chunk: Vec::new(),
            ranges: Vec::new(),
            programs: Vec::new(),
            start: 0,
            files: Files::default(),
            pieces: share.then(Pieces::new),
            cutter: Pieces::cutter(),
            level,
            threads: pool.size(),
            copies: 0,
            copied: 0,
            needs: Vec::new(),
            out: push,
        };
        let read = read_chunks(root, &mut files, &taken, &mut p, spread(pool));
        let result = (p.copies, p.copied, worst_loss(&p.needs), p.needs.len());
        drop(p);
        // a failed writer says more than the reader that it stopped
        writer.join().map_err(|_| String::from("the writer gave up"))??;
        Ok::<_, String>((read?, result.0, result.1, result.2, result.3))
    })?;

    // the decoded runs are no files of their own
    files.truncate(real);
    let count = files.len() as u64;
    let folders = others.iter().position(|i| i.kind != Kind::Folder).unwrap_or(others.len());
    let links = others.split_off(folders);
    let mut items = others;
    items.extend(files);
    items.extend(links);
    let mut list = catalogue(&items);
    if !taken.splits.is_empty() {
        list.extend(xform::write_splits(&taken.splits));
    }
    if list.len() > CHUNK {
        return Err("limit: the list of files is larger than one chunk".into());
    }
    let catalogue_at = out.hash.size;
    let mut parts = encode_chunk(list, &[], &[], None, &[], &[], "chunk", level, pool)?;
    check_chunk(&mut parts, 0)?;
    for part in parts {
        out.put(&part)?;
    }
    let total = out.hash.size + TRAILER;
    out.put(&catalogue_at.to_le_bytes())?;
    out.put(&total.to_le_bytes())?;
    let hash = std::mem::take(&mut out.hash).finish();
    out.file.write_all(&hash.to_le_bytes()).and_then(|()| out.file.write_all(END)).map_err(at(temp))?;
    let file = out.file.into_inner().map_err(|e| format!("writing the archive: {e}"))?;
    file.sync_all().map_err(at(temp))?;
    if copies != 0 {
        eprintln!("shared: {copies} copies of {copied} bytes between chunks");
        eprintln!("note: damage in one chunk can now take up to {worst} of {chunks} chunks with it");
    }
    Ok(Totals { files: count, bytes: bytes + taken.was - taken.is, archive: total })
}

// ---- unpack and test

/// Checks length and checksum of the whole archive; returns it, where its catalogue is and its length.
fn open_archive(archive: &Path) -> R<(File, u64, u64)> {
    let mut file = File::open(archive).map_err(at(archive))?;
    let length = file.metadata().map_err(at(archive))?.len();
    let cut = || "damaged archive: cut off, changed or not an archive of this tool".to_string();
    if length < HEADER + TRAILER {
        return Err(cut());
    }
    let mut head = [0; HEADER as usize];
    file.read_exact(&mut head).map_err(at(archive))?;
    let mut tail = [0; TRAILER as usize];
    file.seek(SeekFrom::Start(length - TRAILER)).map_err(at(archive))?;
    file.read_exact(&mut tail).map_err(at(archive))?;
    let long = |i: usize| u64::from_le_bytes(tail[i..i + 8].try_into().unwrap());
    let read = [MAGIC, MAGIC_8, MAGIC_7].iter().any(|m| head[..8] == m[..]);
    if head[..5] == MAGIC[..5] && !read {
        let was = String::from_utf8_lossy(&head[..6]).into_owned();
        return Err(format!("this archive is of another version of the tool ({was}); this one reads RFOLD7, RFOLD8 and RFOLD9"));
    }
    if !read || &tail[24..] != END || long(8) != length {
        return Err(cut());
    }
    file.seek(SeekFrom::Start(0)).map_err(at(archive))?;
    let mut hash = Leaves::default();
    let mut piece = buffer(32 << 20)?;
    let mut left = length - 16;
    while left != 0 {
        let n = left.min(piece.len() as u64) as usize;
        file.read_exact(&mut piece[..n]).map_err(at(archive))?;
        hash.add(&piece[..n]);
        left -= n as u64;
    }
    if hash.finish() != long(16) {
        return Err("damaged archive: checksum of the archive differs".into());
    }
    let catalogue_at = long(0);
    if catalogue_at < HEADER || catalogue_at >= length - TRAILER {
        return Err(cut());
    }
    // checked last: only a whole archive can say which level made it
    if ![0, 1, 2, 4].contains(&(head[8] & 0x7f)) {
        return Err("this archive was made at a level that this version does not have".into());
    }
    SMALL.store(head[8] & 0x80 == 0, std::sync::atomic::Ordering::Relaxed);
    Ok((file, catalogue_at, length))
}

/// Off with --no-times: then written files and folders keep the time of writing.
static TIMES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
static PHOTOS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
/// Keep what looks random as it is (--no-stored turns it off, for comparison).
static STORED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
/// Off with --no-small: chunks then end at a new extension after SMALL_OFF_ENOUGH, and the catalogue keeps one
/// checksum for each file. The archive says which (bit 7 of the level byte).
static SMALL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
const SMALL_OFF_ENOUGH: usize = 64 << 20;
fn small() -> bool {
    SMALL.load(std::sync::atomic::Ordering::Relaxed)
}
/// Off with --no-spread: folders are listed, made and timed and files read and written by one thread.
/// Off with --no-shape: no line filter in front.
static SHAPE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
static SPREAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
/// Off with --no-base64 and --no-arm: the two steps on whole files.
static B64: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
static ARM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
fn spread(pool: &Pool) -> usize {
    if SPREAD.load(std::sync::atomic::Ordering::Relaxed) { pool.size() } else { 1 }
}
fn times() -> bool {
    TIMES.load(std::sync::atomic::Ordering::Relaxed)
}

fn set_time(file: &File, time: i64, path: &Path) -> R<()> {
    let time = system_time(time).ok_or_else(|| format!("{}: time out of range", path.display()))?;
    file.set_times(fs::FileTimes::new().set_modified(time)).map_err(|e| {
        let refused = e.kind() == std::io::ErrorKind::PermissionDenied;
        let hint = if refused { "; this drive does not let the change time be set: unpack with --no-times" } else { "" };
        format!("{}{hint}", at(path)(e))
    })
}
fn set_folder_time(path: &Path, time: i64) -> R<()> {
    let mut how = OpenOptions::new();
    #[cfg(unix)]
    how.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        how.write(true).custom_flags(0x0200_0000); // FILE_FLAG_BACKUP_SEMANTICS
    }
    set_time(&how.open(path).map_err(at(path))?, time, path)
}

/// To test without writing files, what later chunks copy is kept in a file of its own, removed at the end.
struct Spool {
    path: PathBuf,
    file: File,
    /// (from, to, place in the file): the wanted stretches, joined where they touch, ordered.
    wanted: Vec<(u64, u64, u64)>,
}
impl Spool {
    /// Looks through all chunks for what will be copied; nothing is made if nothing is.
    fn new(archive: &Path, file: &mut File, end: u64) -> R<Option<Self>> {
        let (mut pos, mut start, mut all) = (HEADER, 0u64, Vec::new());
        while pos < end {
            let (head, refs) = read_head(file, pos, end, start)?;
            all.extend(refs.iter().map(|r| (r.from, r.from + r.len)));
            start += head.raw;
            pos = head.next;
        }
        if all.is_empty() {
            return Ok(None);
        }
        all.sort_unstable();
        let mut wanted: Vec<(u64, u64, u64)> = Vec::new();
        for (a, b) in all {
            match wanted.last_mut() {
                Some(w) if a <= w.1 => w.1 = w.1.max(b),
                _ => {
                    let place = wanted.last().map_or(0, |w| w.2 + w.1 - w.0);
                    wanted.push((a, b, place));
                }
            }
        }
        let mut name = archive.as_os_str().to_owned();
        name.push(format!(".test-tmp-{}", std::process::id()));
        let path = PathBuf::from(name);
        let file = OpenOptions::new().read(true).write(true).create_new(true).open(&path).map_err(at(&path))?;
        Ok(Some(Self { path, file, wanted }))
    }
    fn keep(&mut self, start: u64, data: &[u8]) -> R<()> {
        let end = start + data.len() as u64;
        let first = self.wanted.partition_point(|w| w.1 <= start);
        for &(from, to, place) in self.wanted[first..].iter().take_while(|w| w.0 < end) {
            let (a, b) = (from.max(start), to.min(end));
            self.file.seek(SeekFrom::Start(place + a - from)).map_err(at(&self.path))?;
            self.file.write_all(&data[(a - start) as usize..(b - start) as usize]).map_err(at(&self.path))?;
        }
        Ok(())
    }
}
impl Source for Spool {
    fn read(&mut self, from: u64, to: &mut [u8]) -> R<()> {
        let i = self.wanted.partition_point(|w| w.0 <= from);
        let w = self.wanted.get(i.wrapping_sub(1)).filter(|w| from + to.len() as u64 <= w.1);
        let w = w.ok_or("damaged archive: unknown copy")?;
        self.file.seek(SeekFrom::Start(w.2 + from - w.0)).map_err(at(&self.path))?;
        self.file.read_exact(to).map_err(at(&self.path))
    }
}
impl Drop for Spool {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// What a name becomes where Windows has to hold it.
fn fitting(part: &[u8]) -> String {
    let mut s: String = String::from_utf8_lossy(part)
        .chars()
        .map(|c| if (c as u32) < 32 || "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .collect();
    if s.ends_with(['.', ' ']) {
        s.pop();
        s.push('_');
    }
    if !windows_part(s.as_bytes()) {
        s.insert(0, '_');
    }
    s
}

/// The names under which entries are written. With `rename`, those that Windows cannot hold, or that differ only in
/// case, get others, and each change is told.
fn names_to_write(items: &[Item], rename: bool) -> Vec<Vec<u8>> {
    if !rename {
        return items.iter().map(|i| i.name.clone()).collect();
    }
    let mut folders: HashMap<&[u8], Vec<u8>> = HashMap::new();
    let mut used = HashSet::new();
    let mut names = Vec::with_capacity(items.len());
    let mut changed = 0u64;
    for i in items {
        let cut = i.name.iter().rposition(|&c| c == b'/');
        let (mut base, part) = match cut {
            Some(c) => (folders.get(&i.name[..c]).cloned().unwrap_or_default(), &i.name[c + 1..]),
            None => (Vec::new(), &i.name[..]),
        };
        if !base.is_empty() {
            base.push(b'/');
        }
        let fit = fitting(part);
        let (stem, ext) = match fit.rfind('.') {
            Some(d) if d > 0 => fit.split_at(d),
            _ => (&fit[..], ""),
        };
        let mut name = [&base[..], fit.as_bytes()].concat();
        let mut n = 1;
        while !used.insert(String::from_utf8_lossy(&name).to_lowercase()) {
            n += 1;
            name = [&base[..], format!("{stem}~{n}{ext}").as_bytes()].concat();
        }
        if name != i.name {
            eprintln!("renamed: {:?} -> {:?}", String::from_utf8_lossy(&i.name), String::from_utf8_lossy(&name));
            changed += 1;
        }
        if i.kind == Kind::Folder {
            folders.insert(&i.name, name.clone());
        }
        names.push(name);
    }
    if changed != 0 {
        eprintln!("note: {changed} entries renamed");
    }
    names
}

/// Part of one file: these bytes of the chunk, from `from` of the file; `ends` if they are its last.
struct Put {
    path: Option<PathBuf>,
    from: u64,
    part: (usize, usize),
    ends: bool,
    time: Option<i64>,
}

fn put_part(w: &Put, chunk: &[u8]) -> R<crc32fast::Hasher> {
    let data = &chunk[w.part.0..w.part.1];
    let mut crc = crc32fast::Hasher::new();
    crc.update(data);
    if let Some(p) = &w.path {
        let mut how = OpenOptions::new();
        how.write(true);
        if w.from == 0 {
            how.create_new(true);
        }
        let mut f = how.open(p).map_err(at(p))?;
        if w.from != 0 {
            f.seek(SeekFrom::Start(w.from)).map_err(at(p))?;
        }
        f.write_all(data).map_err(at(p))?;
        if let Some(time) = w.time {
            set_time(&f, time, p)?;
        }
    }
    Ok(crc)
}

/// Writes the parts, and gives (from, ends, checksum) of each in the order given. Creating files in one folder is one
/// at a time in the system, so the files of a folder mostly go to one thread; a group is closed at 4 MB or when it is
/// its share of the files, so that large files and large folders are still spread.
fn put_all(wanted: Vec<Put>, chunk: &[u8], threads: usize) -> Vec<(u64, bool, R<crc32fast::Hasher>)> {
    let n = wanted.len();
    let share = (n / (4 * threads)).max(16);
    let mut groups: Vec<(usize, Vec<(usize, Put)>)> = Vec::new();
    let mut open: HashMap<Option<PathBuf>, usize> = HashMap::new();
    for (k, w) in wanted.into_iter().enumerate() {
        let folder = w.path.as_deref().and_then(Path::parent).map(Path::to_path_buf);
        let len = w.part.1 - w.part.0;
        let g = match open.get(&folder) {
            Some(&g) if groups[g].0 < 4 << 20 && groups[g].1.len() < share => g,
            _ => {
                groups.push((0, Vec::new()));
                open.insert(folder, groups.len() - 1);
                groups.len() - 1
            }
        };
        groups[g].0 += len;
        groups[g].1.push((k, w));
    }
    let done = stored::each(threads, groups, |(_, group)| {
        group.into_iter().map(|(k, w)| (k, (w.from, w.ends, put_part(&w, chunk)))).collect::<Vec<_>>()
    });
    let mut all: Vec<_> = done.into_iter().flatten().collect();
    all.sort_by_key(|x| x.0);
    all.into_iter().map(|x| x.1).collect()
}

/// `dest`: where to write, a new empty folder; none to only test.
fn restore(archive: &Path, dest: Option<&Path>, links: bool, rename: bool, pool: &Pool) -> R<Totals> {
    let (mut file, catalogue_at, length) = open_archive(archive)?;
    let end = length - TRAILER;
    let (list, after) = read_chunk(&mut file, catalogue_at, end, 0, &mut Files::default(), pool)?;
    if after != end {
        return Err("damaged archive: something follows the catalogue".into());
    }
    let (items, files_check, splits) = parse_catalogue(&list, cfg!(windows) && !rename)?;
    let mut seen = Vec::new(); // the files' checksums, as restored
    drop(list);
    let has_links = items.iter().any(|i| i.kind == Kind::Link);
    if dest.is_some() && has_links && links && cfg!(windows) {
        return Err("the archive has links, which this tool does not make on Windows; use --no-links".into());
    }
    let names = if dest.is_some() { names_to_write(&items, rename) } else { Vec::new() };
    if let Some(d) = dest {
        // parents first: all folders of one depth, then the next
        let mut depths: Vec<Vec<PathBuf>> = Vec::new();
        for (_, name) in items.iter().zip(&names).filter(|x| x.0.kind == Kind::Folder) {
            let depth = name.iter().filter(|&&c| c == b'/').count();
            depths.resize_with(depths.len().max(depth + 1), Vec::new);
            depths[depth].push(join(d, name)?);
        }
        for folders in depths {
            let made = stored::each(spread(pool), folders, |p| fs::create_dir(&p).map_err(at(&p)));
            made.into_iter().collect::<R<()>>()?;
        }
    }

    let mut spool = if dest.is_none() { Spool::new(archive, &mut file, catalogue_at)? } else { None };
    // what is left of split files and their decoded runs are written aside, and put together at the end
    let side = match splits.is_empty() {
        true => None,
        false => Some(Side::new(dest, archive)?),
    };
    let real: Vec<usize> = (0..items.len()).filter(|&i| items[i].kind == Kind::File).collect();
    let runs = xform::order(&splits);
    let split_of: HashMap<usize, usize> = splits.iter().enumerate().map(|(k, s)| (s.file, k)).collect();
    let mut written = Files::default();
    let (mut chunk, mut used, mut start) = (Vec::new(), 0, 0u64);
    let (mut count, mut bytes) = (0u64, 0u64);
    let work = |c: Loaded| decode_chunk(c, pool);
    let (drivers, budget) = if pool.size() > 1 { (pool.size().min(DRIVERS), IN_FLIGHT) } else { (1, CHUNK) };
    let mut ahead = File::open(archive).map_err(at(archive))?;
    std::thread::scope(|scope| -> R<()> {
    let (mut push, mut decoded) = pipe::queue(scope, drivers, budget, &work);
    push.held_budget = HELD_IN_FLIGHT;
    let reader = scope.spawn(move || -> R<()> {
        let (mut pos, mut start) = (HEADER, 0u64);
        while pos < catalogue_at {
            let loaded = load_chunk(&mut ahead, pos, catalogue_at, start)?;
            (pos, start) = (loaded.head.next, start + loaded.head.raw);
            let size = loaded.head.raw as usize;
            let held = held_by(&loaded).try_into().unwrap_or(usize::MAX);
            push.push_held(loaded, size, held)?;
        }
        Ok(())
    });
    let mut reader = Some(reader);
    // when the chunks are at an end, the reader says why
    let mut ended = move || -> String {
        match reader.take().map(|r| r.join()) {
            Some(Ok(Err(why))) => why,
            _ => "damaged archive: content is missing".into(),
        }
    };
    // Parts of files that lie in the chunk at hand are written together on several threads before the next is decoded.
    let mut wanted: Vec<Put> = Vec::new();
    let mut crc = crc32fast::Hasher::new(); // of the file being written
    let mut put = |wanted: &mut Vec<Put>, chunk: &[u8]| -> R<()> {
        for (from, ends, got) in put_all(std::mem::take(wanted), chunk, spread(pool)) {
            let part = got?;
            if from == 0 {
                crc = crc32fast::Hasher::new();
            }
            crc.combine(&part);
            // the list of files has no checksum of the decoded runs, which come last
            if ends && seen.len() < 4 * real.len() {
                seen.extend_from_slice(&crc.clone().finalize().to_le_bytes());
            }
        }
        Ok(())
    };
    for entry in 0..real.len() + runs.len() {
        let (path, size, stamp) = match (real.get(entry), &side) {
            (Some(&index), _) => {
                let item = &items[index];
                match (split_of.get(&entry), &side) {
                    (Some(&k), Some(side)) => (Some(side.0.join(format!("s{k}"))), item.size, None),
                    _ => (dest.map(|d| join(d, &names[index])).transpose()?, item.size, Some(item.time)),
                }
            }
            (None, Some(side)) => {
                let (k, r) = runs[entry - real.len()];
                (Some(side.0.join(format!("b{k}-{r}"))), splits[k].runs[r].size, None)
            }
            (None, None) => return Err("internal: a run without a place".into()),
        };
        if let Some(p) = &path {
            written.placed.push((bytes, p.clone()));
        }
        let mut from = 0;
        loop {
            if used == chunk.len() && from < size {
                put(&mut wanted, &chunk)?;
                start += chunk.len() as u64;
                chunk = Vec::new(); // free before the next one is decoded
                let source: &mut dyn Source = match &mut spool {
                    Some(s) => s,
                    None => &mut written,
                };
                let next = match decoded.next() {
                    Some(c) => c?,
                    None => return Err(ended()),
                };
                chunk = finish_chunk(next, source)?;
                if let Some(s) = &mut spool {
                    s.keep(start, &chunk)?;
                }
                used = 0;
            }
            let n = (size - from).min((chunk.len() - used) as u64) as usize;
            let ends = from + n as u64 == size;
            let time = stamp.filter(|_| ends && times());
            wanted.push(Put { path: path.clone(), from, part: (used, used + n), ends, time });
            used += n;
            from += n as u64;
            if ends {
                break;
            }
        }
        if entry < real.len() {
            count += 1;
        }
        bytes += size;
    }
    put(&mut wanted, &chunk)?;
    if hash_bytes(&seen) != files_check {
        return Err("damaged archive: the files' checksum differs".into());
    }
    if used != chunk.len() || decoded.next().is_some() {
        return Err("damaged archive: more content than files".into());
    }
    let why = ended();
    if why != "damaged archive: content is missing" {
        return Err(why);
    }
    Ok(())
    })?;

    // the split files, one at a time
    if let Some(side) = &side {
        let read = |name: String, size: u64| -> R<Vec<u8>> {
            let p = side.0.join(name);
            let mut v = buffer(size as usize)?;
            File::open(&p).and_then(|mut f| f.read_exact(&mut v)).map_err(at(&p))?;
            Ok(v)
        };
        for (k, s) in splits.iter().enumerate() {
            let index = real[s.file];
            let rest = read(format!("s{k}"), items[index].size)?;
            let data = (0..s.runs.len()).map(|r| read(format!("b{k}-{r}"), s.runs[r].size)).collect::<R<Vec<_>>>()?;
            let whole = xform::join(&rest, &s.runs, &data, s.size).ok_or("damaged archive: a split file does not come out")?;
            if crc32fast::hash(&whole) != s.crc {
                return Err("damaged archive: checksum of a split file differs".into());
            }
            bytes += s.size;
            bytes -= rest.len() as u64 + data.iter().map(|d| d.len() as u64).sum::<u64>();
            if let Some(d) = dest {
                let p = join(d, &names[index])?;
                let mut f = OpenOptions::new().write(true).create_new(true).open(&p).map_err(at(&p))?;
                f.write_all(&whole).map_err(at(&p))?;
                if times() {
                    set_time(&f, items[index].time, &p)?;
                }
            }
        }
    }

    if let Some(d) = dest {
        // links last: nothing is written after them
        #[cfg(unix)]
        for (i, name) in items.iter().zip(&names).filter(|x| links && x.0.kind == Kind::Link) {
            let p = join(d, name)?;
            std::os::unix::fs::symlink(os_name(&i.target)?, &p).map_err(at(&p))?;
        }
        if times() {
            // a folder's time does not touch the one above it, so any order will do
            let folders: Vec<_> = items.iter().zip(&names).filter(|x| x.0.kind == Kind::Folder).collect();
            let set = stored::each(spread(pool), folders, |(i, name)| set_folder_time(&join(d, name)?, i.time));
            set.into_iter().collect::<R<()>>()?;
        }
    }
    Ok(Totals { files: count, bytes, archive: length })
}

/// A folder of our own for the parts of split files; removed with all it holds when done.
struct Side(PathBuf);
impl Side {
    fn new(dest: Option<&Path>, archive: &Path) -> R<Self> {
        let base = dest.unwrap_or(archive);
        let mut n = 0;
        loop {
            let mut name = base.as_os_str().to_owned();
            name.push(format!(".parts-tmp-{}-{n}", std::process::id()));
            let path = PathBuf::from(name);
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 100 => n += 1,
                Err(e) => return Err(at(&path)(e)),
            }
        }
    }
}
impl Drop for Side {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn unpack(archive: &Path, dest: &Path, links: bool, rename: bool, pool: &Pool) -> R<Totals> {
    // "." and "x/.." have no name of their own: the folder they mean is in use and cannot be replaced
    let named = dest.file_name().is_some();
    let (archive, dest) = (&fsx::full(archive).map_err(at(archive))?, &fsx::full(dest).map_err(at(dest))?);
    let existing = fs::symlink_metadata(dest).ok();
    if let Some(m) = &existing
        && (!m.is_dir() || fs::read_dir(dest).map_err(at(dest))?.next().is_some())
    {
        return Err(format!("{}: exists and is not an empty folder", dest.display()));
    }
    let name = dest.file_name().filter(|_| named).ok_or("the destination needs a name")?;
    let mut n = 0;
    let temp = loop {
        let mut temp_name = name.to_owned();
        temp_name.push(format!(".theevuzip-tmp-{}", std::process::id()));
        if n != 0 {
            temp_name.push(format!("-{n}"));
        }
        let temp = dest.with_file_name(temp_name);
        match fs::create_dir(&temp) {
            Ok(()) => break temp,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 100 => n += 1,
            Err(e) => return Err(at(&temp)(e)),
        }
    };
    let done = guarded(|| restore(archive, Some(&temp), links, rename, pool)).and_then(|t| {
        if existing.is_some() {
            // fails if anything has come into it meanwhile
            fs::remove_dir(dest).map_err(at(dest))?;
        }
        match fsx::rename_new(&temp, dest) {
            Ok(()) => Ok(t),
            Err(fsx::NotRenamed::Failed(e)) => Err(at(dest)(e)),
            Err(_) => Err(format!("{}: was made while unpacking; it is left as it is", dest.display())),
        }
    });
    if done.is_err() {
        // our own folder; links in it are removed, not followed
        let _ = fs::remove_dir_all(&temp);
    }
    done
}

const USAGE: &str = "TheevuZip: pack a folder into one file. Suggested ending: .tvz

theevuzip pack FOLDER ARCHIVE [-1|-2|-3|-4] [--threads N] [--no-share] [--photos|--no-photos] [--raw|--no-raw]
    [--raw-memory MIB]     [--no-stored] [--no-shape] [--no-base64] [--no-arm] [--no-small] [--enough MIB] [--no-spread]
theevuzip unpack ARCHIVE FOLDER [--threads N] [--no-links] [--rename] [--no-times] [--no-spread]
theevuzip test ARCHIVE [--threads N]
(-3 is the default: -4 is the smallest and much the slowest to unpack. JPEG pictures and camera raw photos are coded
apart at -2, -3 and -4; at -1 only with --photos, --raw.
Unproved research code.)";

fn main() -> ExitCode {
    let mut level = Level::Strong;
    let mut threads = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
    let mut links = true;
    let (mut share, mut rename) = (true, false);
    let mut photos = None;
    let mut raw = None;
    let mut words = Vec::new();
    let mut args = std::env::args_os().skip(1);
    let usage = || {
        eprintln!("{USAGE}");
        ExitCode::from(2)
    };
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("-1") => level = Level::Fast,
            Some("-2") => level = Level::Balanced,
            Some("-3") => level = Level::Strong,
            Some("-4") => level = Level::Maximum,
            Some("--no-links") => links = false,
            Some("--no-share") => share = false,
            Some("--photos") => photos = Some(true),
            Some("--raw") => raw = Some(true),
            Some("--no-raw") => raw = Some(false),
            Some("--raw-memory") => match args.next().and_then(|x| x.to_str()?.parse::<usize>().ok()) {
                Some(n @ 0..=65536) => raws::BUDGET.store(n << 20, std::sync::atomic::Ordering::Relaxed),
                _ => return usage(),
            },
            Some("--no-photos") => photos = Some(false),
            Some("--no-shape") => SHAPE.store(false, std::sync::atomic::Ordering::Relaxed),
            Some("--enough") => match args.next().and_then(|x| x.to_str()?.parse::<usize>().ok()) {
                Some(n @ 1..=192) => ENOUGH.store(n << 20, std::sync::atomic::Ordering::Relaxed),
                _ => return usage(),
            },
            Some("--no-base64") => B64.store(false, std::sync::atomic::Ordering::Relaxed),
            Some("--no-arm") => ARM.store(false, std::sync::atomic::Ordering::Relaxed),
            Some("--no-small") => SMALL.store(false, std::sync::atomic::Ordering::Relaxed),
            Some("--no-spread") => SPREAD.store(false, std::sync::atomic::Ordering::Relaxed),
            Some("--no-stored") => STORED.store(false, std::sync::atomic::Ordering::Relaxed),
            Some("--rename") => rename = true,
            Some("--no-times") => TIMES.store(false, std::sync::atomic::Ordering::Relaxed),
            Some("--threads") => match args.next().and_then(|x| x.to_str()?.parse::<u32>().ok()) {
                Some(n @ 1..=256) => threads = n,
                _ => return usage(),
            },
            Some(x) if x.starts_with('-') => return usage(),
            _ => words.push(PathBuf::from(a)),
        }
    }
    // a step that fails is passed over, or ends as an error with its own message: the runtime's report of a panic would
    // only frighten. RUST_BACKTRACE brings it back. Where memory is what failed, one quiet line says so: the program
    // may end before it can say anything else.
    if std::env::var_os("RUST_BACKTRACE").is_none() {
        std::panic::set_hook(Box::new(|what| {
            let text = what.payload().downcast_ref::<String>().map(String::as_str);
            let text = text.or_else(|| what.payload().downcast_ref::<&str>().copied()).unwrap_or("");
            if raws::ran_short() || text.contains("memory") || text.contains("Memory") {
                eprintln!("note: memory ran short");
            }
        }));
    }
    let command = words.first().and_then(|w| w.to_str()).unwrap_or("").to_string();
    if !matches!((command.as_str(), words.len()), ("pack" | "unpack", 3) | ("test", 2)) {
        return usage();
    }
    let Ok(pool) = Pool::new(threads) else {
        eprintln!("error: not enough memory: the threads cannot be started. Nothing was written; try --threads 1");
        return ExitCode::FAILURE;
    };
    PHOTOS.store(photos.unwrap_or(level != Level::Fast), std::sync::atomic::Ordering::Relaxed);
    raws::ON.store(raw.unwrap_or(level != Level::Fast), std::sync::atomic::Ordering::Relaxed);
    let start = Instant::now();
    let done = match command.as_str() {
        "pack" => guarded(|| pack(&words[1], &words[2], level, share, &pool)),
        "unpack" => unpack(&words[1], &words[2], links, rename, &pool),
        _ => fsx::full(&words[1]).map_err(at(&words[1])).and_then(|a| guarded(|| restore(&a, None, links, rename, &pool))),
    };
    match done {
        Ok(t) => {
            let s = start.elapsed().as_secs_f64();
            println!("ok files={} bytes={} archive={} seconds={s:.2}", t.files, t.bytes, t.archive);
            ExitCode::SUCCESS
        }
        Err(e) => {
            // the marks by which Windows paths are taken letter by letter mean nothing to the reader
            eprintln!("error: {}", e.replace(r"\\?\UNC\", r"\\").replace(r"\\?\", ""));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The optional step that is made to fail.
    static FAIL: std::sync::Mutex<&str> = std::sync::Mutex::new("");

    pub(super) fn forced(step: &str) {
        let wanted = *FAIL.lock().unwrap_or_else(|e| e.into_inner());
        assert!(wanted != step, "forced failure of {step}");
    }

    /// Every optional step fails in turn; the folder must still pack and come back. Run it alone, as the step is named
    /// for the whole program: cargo test each_step_may_fail -- --ignored
    #[test]
    #[ignore]
    fn each_step_may_fail() {
        let d = scratch("faults");
        fs::create_dir(d.join("in")).unwrap();
        let table: String = (0..20000).map(|i| format!("{i},{},item {}\n", i * 7 % 1000, i % 50)).collect();
        fs::write(d.join("in/t.csv"), &table).unwrap();
        fs::write(d.join("in/u.csv"), &table).unwrap();
        let run = "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVoh".repeat(200);
        fs::write(d.join("in/p.html"), format!("<img src=\"data:image/png;base64,{run}\">\n").repeat(20)).unwrap();
        let pool = Pool::new(2).unwrap();
        for step in ["", "pictures", "add_raw", "arm", "shape", "split", "order", "cutter"] {
            *FAIL.lock().unwrap() = step;
            let (a, out) = (d.join(format!("a{step}")), d.join(format!("o{step}")));
            pack(&d.join("in"), &a, Level::Strong, true, &pool).unwrap_or_else(|e| panic!("{step}: {e}"));
            unpack(&a, &out, true, false, &pool).unwrap_or_else(|e| panic!("{step}: {e}"));
            for name in ["t.csv", "u.csv", "p.html"] {
                assert_eq!(fs::read(d.join("in").join(name)).unwrap(), fs::read(out.join(name)).unwrap(), "{step} {name}");
            }
        }
        *FAIL.lock().unwrap() = "";
        fs::remove_dir_all(&d).unwrap();
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("theevuzip-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir(&d).unwrap();
        d
    }

    fn item(kind: Kind, name: &str, size: u64, data: &[u8], target: &str) -> Item {
        let crc = crc32fast::hash(data);
        Item { kind, name: name.into(), time: 0, size, crc, target: target.into() }
    }

    /// An archive that is sound in every checksum and says whatever we like.
    fn forge(path: &Path, items: &[Item], content: &[u8], pool: &Pool) {
        let file = File::create(path).unwrap();
        let mut out = Out { file: BufWriter::new(file), hash: Leaves::default() };
        out.put(MAGIC).unwrap();
        out.put(&[level_code(Level::Maximum)]).unwrap();
        if !content.is_empty() {
            write_chunk(&mut out, content, &[], "chunk", Level::Maximum, pool).unwrap();
        }
        let catalogue_at = out.hash.size;
        write_chunk(&mut out, &catalogue(items), &[], "chunk", Level::Maximum, pool).unwrap();
        let total = out.hash.size + TRAILER;
        out.put(&catalogue_at.to_le_bytes()).unwrap();
        out.put(&total.to_le_bytes()).unwrap();
        let hash = std::mem::take(&mut out.hash).finish();
        out.file.write_all(&hash.to_le_bytes()).unwrap();
        out.file.write_all(END).unwrap();
        out.file.flush().unwrap();
    }

    #[test]
    fn hostile_archives() {
        use Kind::{File as F, Folder as D, Link as L};
        let pool = Pool::new(2).unwrap();
        let d = scratch("hostile");
        let x: &[u8] = b"x";
        let f = |n: &str| item(F, n, 1, x, "");
        let dir = |n: &str| item(D, n, 0, b"", "");
        let link = |n: &str, t: &str| item(L, n, 0, b"", t);
        let victim = d.join("victim");
        fs::create_dir(&victim).unwrap();
        let v = victim.to_str().unwrap();
        let mut cases: Vec<(&str, Vec<Item>)> = vec![
            ("dotdot", vec![f("../evil")]),
            ("dotdot inside", vec![dir("a"), f("a/../../evil")]),
            ("absolute", vec![f("/tmp/evil")]),
            ("drive", vec![dir("C:"), f("C:/evil")]),
            ("empty part", vec![dir("a"), f("a//evil")]),
            ("dot", vec![f("./evil")]),
            ("twice", vec![f("a"), f("a")]),
            ("folder and file", vec![dir("a"), f("a")]),
            ("no folder", vec![f("a/b")]),
            ("through a link", vec![link("a", v), f("a/evil")]),
            ("link through a link", vec![link("a", v), link("a/evil", "x")]),
            ("folder through a link", vec![link("a", v), dir("a/evil")]),
            ("file as folder", vec![f("a"), item(F, "a/b", 0, b"", "")]),
            ("too long content", vec![item(F, "a", 2, x, "")]),
            ("too short content", vec![item(F, "a", 0, b"", "")]),
            ("wrong checksum", vec![item(F, "a", 1, b"y", "")]),
            ("huge", vec![item(F, "a", u64::MAX, x, "")]),
        ];
        if cfg!(windows) {
            for n in ["CON", "nul.txt", "a:b", "a\\b", "..\\evil", "lpt9", "com\u{b9}.log", "x.", "x "] {
                cases.push(("windows name", vec![f(n)]));
            }
        }
        for (i, (why, items)) in cases.iter().enumerate() {
            let a = d.join(format!("{i}.rf"));
            let out = d.join(format!("out{i}"));
            forge(&a, items, x, &pool);
            let r = unpack(&a, &out, true, false, &pool);
            assert!(r.is_err(), "{why} was accepted");
            assert!(!out.exists(), "{why} left something");
            assert!(fs::read_dir(&victim).unwrap().next().is_none(), "{why} wrote outside");
        }
        assert!(!d.join("evil").exists() && !d.parent().unwrap().join("evil").exists());
        // and a sound one passes
        let a = d.join("good.rf");
        forge(&a, &[dir("a"), f("a/b")], x, &pool);
        assert_eq!(unpack(&a, &d.join("good"), true, false, &pool).err(), None);
        assert_eq!(fs::read(d.join("good/a/b")).unwrap(), x);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn names() {
        for good in ["a", "a/b", ".x", "console", "com10", "d/h\u{e9}"] {
            assert!(check_name(good.as_bytes(), true).is_ok(), "{good}");
        }
        assert!(check_name(b"...", false).is_ok() && check_name(b"...", true).is_err());
        {
        }
        for bad in ["", "/a", "a/", "..", "a/..", "c:", "c:/x"] {
            assert!(check_name(bad.as_bytes(), false).is_err(), "{bad}");
        }
        for bad in ["con", "Aux.c", "a/NUL", "com1.txt", "a?", "a:b", "a ", "a.", "a\\b", "COM\u{b2}", "conin$"] {
            assert!(check_name(bad.as_bytes(), true).is_err(), "{bad}");
            assert!(check_name(bad.as_bytes(), false).is_ok(), "{bad}");
        }
    }

    /// Damage with the checksum of the whole archive made right again: the checks inside must hold.
    #[test]
    fn damaged_behind_a_right_checksum() {
        let pool = Pool::new(2).unwrap();
        let d = scratch("damage");
        let src = d.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        let text: Vec<u8> = (0..4000).flat_map(|i| format!("line {i} value {}\n", i * 7 % 1000).into_bytes()).collect();
        let other: Vec<u8> = (0..60_000u32).map(|i| (i.wrapping_mul(i) >> 7) as u8).collect();
        fs::write(src.join("sub/a.log"), &text).unwrap();
        fs::write(src.join("b.bin"), &other).unwrap();
        let a = d.join("a.rf");
        assert_eq!(pack(&src, &a, Level::Maximum, true, &pool).err(), None);
        let good = fs::read(&a).unwrap();
        let mut seed = 0x1234_5678_9abc_def1u64;
        let mut random = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let bad = d.join("bad.rf");
        let (mut refused, mut harmless) = (0, 0);
        for round in 0..3000 {
            let mut x = good.clone();
            let n = x.len();
            for _ in 0..1 + random(3) {
                let k = 9 + random(n - TRAILER as usize - 9);
                if round % 2 == 0 { x[k] ^= 1 << random(8) } else { x[k] = random(256) as u8 }
            }
            let mut h = Leaves::default();
            h.add(&x[..n - 16]);
            x[n - 16..n - 8].copy_from_slice(&h.finish().to_le_bytes());
            fs::write(&bad, &x).unwrap();
            let out = d.join("out");
            match unpack(&bad, &out, true, false, &pool) {
                Err(_) => {
                    assert!(!out.exists());
                    refused += 1;
                }
                Ok(_) => {
                    // names and times are only covered by the outer checksum, which was forged here
                    let mut found: Vec<u64> = Vec::new();
                    let mut todo = vec![out.clone()];
                    while let Some(dir) = todo.pop() {
                        for e in fs::read_dir(dir).unwrap() {
                            let p = e.unwrap().path();
                            if p.is_dir() { todo.push(p) } else { found.push(hash_bytes(&fs::read(p).unwrap())) }
                        }
                    }
                    found.sort();
                    let mut want = vec![hash_bytes(&text), hash_bytes(&other)];
                    want.sort();
                    assert_eq!(found, want, "wrong content, round {round}");
                    harmless += 1;
                    fs::remove_dir_all(&out).unwrap();
                }
            }
        }
        println!("refused {refused} harmless {harmless}");
        fs::remove_dir_all(&d).unwrap();
    }

    /// Chunks that copy from earlier ones: built by hand, because real ones need hundreds of megabytes.
    #[test]
    fn copies_between_chunks() {
        let pool = Pool::new(2).unwrap();
        let d = scratch("copies");
        let mut seed = 7u64;
        let noise: Vec<u8> = (0..300_000)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed >> 24) as u8
            })
            .collect();
        // second chunk: fresh, a stretch of the first across two files, fresh, the first again from an odd place
        let first = &noise[..200_000];
        let second = [&noise[200_000..205_000], &first[90_000..130_000], &noise[210_000..211_000], &first[7..50_007]]
            .concat();
        let src = d.join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("a"), &first[..100_000]).unwrap();
        fs::write(src.join("b"), &first[100_000..]).unwrap();
        let mut files = Files::default();
        files.placed = vec![(0, src.join("a")), (100_000, src.join("b"))];
        let mut pieces = Pieces::new();
        let cut = pieces.cut(first, &[(0, 100_000), (100_000, 200_000)], 2);
        assert!(pieces.refs(first, 0, &cut, &mut files).unwrap().is_empty());
        let cut = pieces.cut(&second, &[(0, second.len())], 2);
        let refs = pieces.refs(&second, 200_000, &cut, &mut files).unwrap();
        let copied: u64 = refs.iter().map(|r| r.len).sum();
        assert!(copied > 80_000, "{refs:?}");
        assert_eq!(share::read_refs(&share::write_refs(&refs), second.len() as u64, 200_000), Some(refs.clone()));
        assert_eq!(share::read_refs(&share::write_refs(&refs), second.len() as u64, 1_000), None);
        let rest = share::residual(&second, &refs.iter().map(|r| (r.at, r.len)).collect::<Vec<_>>());
        assert_eq!(share::rebuild(&rest, &refs.iter().map(|r| (r.at, r.len)).collect::<Vec<_>>(), second.len(), |i, to| files.read(refs[i].from, to)).unwrap(), second);

        // a whole archive of two chunks, unpacked and tested; the second chunk may have nothing of its own
        for tail in [&second[..], &first[1000..190_000]] {
            let refs = {
                let mut pieces = Pieces::new();
                let cut = pieces.cut(first, &[(0, 200_000)], 2);
                pieces.refs(first, 0, &cut, &mut files).unwrap();
                let cut = pieces.cut(tail, &[(0, tail.len())], 2);
                pieces.refs(tail, 200_000, &cut, &mut files).unwrap()
            };
            let a = d.join("two.rf");
            let _ = fs::remove_file(&a);
            let mut out = Out { file: BufWriter::new(File::create(&a).unwrap()), hash: Leaves::default() };
            out.put(MAGIC).unwrap();
            out.put(&[level_code(Level::Maximum)]).unwrap();
            write_chunk(&mut out, first, &[], "chunk", Level::Maximum, &pool).unwrap();
            write_chunk(&mut out, tail, &refs, "chunk", Level::Maximum, &pool).unwrap();
            let catalogue_at = out.hash.size;
            let items =
                [item(Kind::File, "x", 200_000, first, ""), item(Kind::File, "y", tail.len() as u64, tail, "")];
            write_chunk(&mut out, &catalogue(&items), &[], "chunk", Level::Maximum, &pool).unwrap();
            let total = out.hash.size + TRAILER;
            out.put(&catalogue_at.to_le_bytes()).unwrap();
            out.put(&total.to_le_bytes()).unwrap();
            let hash = std::mem::take(&mut out.hash).finish();
            out.file.write_all(&hash.to_le_bytes()).unwrap();
            out.file.write_all(END).unwrap();
            drop(out);
            assert_eq!(restore(&a, None, true, false, &pool).err(), None);
            let to = d.join("out");
            assert_eq!(unpack(&a, &to, true, false, &pool).err(), None);
            assert_eq!(fs::read(to.join("x")).unwrap(), first);
            assert_eq!(fs::read(to.join("y")).unwrap(), tail);
            fs::remove_dir_all(&to).unwrap();
        }
        assert_eq!(fs::read_dir(&d).unwrap().count(), 2, "nothing temporary is left");
        fs::remove_dir_all(&d).unwrap();
    }

    /// The packer's guard on a chunk that the unpacker would not take: the 115 bytes of text that the short form of
    /// the codec once made into a chunk without groups.
    #[test]
    fn guard() {
        let pool = Pool::new(1).unwrap();
        let text = b"hello, this is a short readme.\nhello, this is a short readme.\nPlease read the manual before you start the machine.\n";
        let binary = [&text[..], b"\0", &text[..]].concat();
        for level in [Level::Fast, Level::Balanced, Level::Strong, Level::Maximum] {
            let mut short = encode_chunk(text.to_vec(), &[], &[], None, &[], &[], "chunk", level, &pool).unwrap();
            assert_eq!(short[0][1], SHORT);
            assert_eq!(check_chunk(&mut short, 0), Ok(text.len() as u64));
            for k in 0..short[4].len() {
                let mut bad = short.clone();
                bad[4][k] ^= 0x40;
                if let Ok(n) = check_chunk(&mut bad, 0) {
                    assert_eq!(n, text.len() as u64);
                }
            }
            let mut bad = short.clone();
            bad[4].pop();
            let n = bad[4].len() as u64;
            bad[0][30..38].copy_from_slice(&n.to_le_bytes());
            assert!(check_chunk(&mut bad, 0).is_err());
            let mut bad = short.clone();
            bad[0][10] ^= 1;
            assert!(check_chunk(&mut bad, 0).is_err());
            let mut parts = encode_chunk(binary.to_vec(), &[], &[], None, &[], &[], "chunk", level, &pool).unwrap();
            assert_eq!(check_chunk(&mut parts, 0), Ok(binary.len() as u64));
            // no coded content, a payload all the same
            let mut bad = parts.clone();
            bad[0][10..18].fill(0);
            assert!(check_chunk(&mut bad, 0).is_err());
            // no groups
            let mut bad = parts.clone();
            bad[3].clear();
            bad[0][26..30].fill(0);
            assert!(check_chunk(&mut bad, 0).is_err());
            // more payload than the content allows
            let mut bad = parts.clone();
            bad[4].resize(2 << 20, 0);
            let n = bad[4].len() as u64;
            bad[0][30..38].copy_from_slice(&n.to_le_bytes());
            assert!(check_chunk(&mut bad, 0).is_err());
        }
    }

    /// Forged refs and index: blobs that say they stand for gigabytes. Refused before the memory is taken;
    /// honest ones of a folder of a million small files are taken.
    #[test]
    fn bounded_refs_and_index() {
        let pool = Pool::new(2).unwrap();
        let zeros = pack_in_parts(&vec![0u8; 2 << 20], &pool).unwrap();
        assert_eq!(unpack_bounded(&zeros, 2 << 20).unwrap(), vec![0u8; 2 << 20]);
        assert!(unpack_bounded(&zeros, (2 << 20) - 1).is_none());
        let mut r = &zeros[1..];
        share::number(&mut r).unwrap();
        let n = share::number(&mut r).unwrap() as usize;
        for parts in [64usize, 8192] {
            let mut blob = vec![IN_PARTS];
            share::put_number(&mut blob, (parts << 20) as u64);
            for _ in 0..parts {
                share::put_number(&mut blob, n as u64);
                blob.extend_from_slice(&r[..n]);
            }
            assert!(parse_refs(&blob, CHUNK as u64, 1 << 40).is_none());
            assert!(read_index(&blob, 1, MOST_CODED as u64, 3).is_err());
        }
        // one part, and a small blob that is not in parts, saying more than it may
        for blob in [[&[IN_PARTS, 10, 7, 2][..], &[255, 255, 255, 255, 15]].concat(), vec![2, 255, 255, 255, 255, 15, 0]] {
            assert!(unpack_bounded(&blob, MOST_REFS).is_none());
        }
        let count = 1_000_000u64;
        let refs: Vec<Ref> = (0..count).map(|i| Ref { at: i * 160, len: 128, from: (i * 7919 % count) * 160 }).collect();
        let packed = pack_in_parts(&share::write_refs(&refs), &pool).unwrap();
        assert_eq!(parse_refs(&packed, count * 160, count * 160).unwrap().len(), refs.len());
        let items: Vec<Item> = (0..count)
            .map(|i| Item { kind: Kind::File, name: format!("an-ordinary-file-name-{i:07}.txt").into_bytes(), time: 1_700_000_000, size: i % 900, crc: i as u32, target: Vec::new() })
            .collect();
        let list = catalogue(&items);
        let mut chunk = encode_chunk(list.to_vec(), &[], &[], None, &[], &[], "catalogue", Level::Strong, &pool).unwrap();
        check_chunk(&mut chunk, 0).unwrap();
        assert_eq!(parse_catalogue(&list, true).unwrap().0.len(), items.len());
    }

    /// Split files: a sound list gives the file back; a forged one an error, and nothing is left behind.
    #[test]
    fn forged_split_lists() {
        let pool = Pool::new(2).unwrap();
        let d = scratch("splits");
        let data: Vec<u8> = (0..900u32).map(|i| (i.wrapping_mul(2654435761) >> 11) as u8).collect();
        let layout = xform::Layout { escaped: false, first: 76, width: 76, sep: b"\n".to_vec() };
        let rest = b"<>".to_vec();
        let size = rest.len() as u64 + xform::text_len(&layout, 900).unwrap();
        let blob = |at, size| xform::Blob { at, layout: layout.clone(), size, kind: 0 };
        let whole = xform::join(&rest, &[blob(1, 900)], std::slice::from_ref(&data), size).unwrap();
        let split = |file, size, crc, runs| xform::Split { file, size, crc, runs };
        let crc = crc32fast::hash(&whole);
        let cases = [
            ("sound", split(0, size, crc, vec![blob(1, 900)])),
            ("checksum", split(0, size, crc ^ 1, vec![blob(1, 900)])),
            ("place", split(0, size, crc, vec![blob(2, 900)])),
            ("behind the end", split(0, size, crc, vec![blob(3, 900)])),
            ("longer", split(0, size + 1, crc, vec![blob(1, 900)])),
            ("shorter", split(0, size - 1, crc, vec![blob(1, 900)])),
            ("huge", split(0, u64::MAX, crc, vec![blob(1, 900)])),
            ("run size", split(0, size, crc, vec![blob(1, 899)])),
            ("run huge", split(0, size, crc, vec![blob(1, u64::MAX)])),
            ("no such file", split(1, size, crc, vec![blob(1, 900)])),
            ("twice", split(0, size, crc, vec![blob(1, 900), blob(1, 900)])),
        ];
        for (i, (why, s)) in cases.into_iter().enumerate() {
            let a = d.join(format!("{i}.rf"));
            let file = File::create(&a).unwrap();
            let mut out = Out { file: BufWriter::new(file), hash: Leaves::default() };
            out.put(MAGIC).unwrap();
            out.put(&[level_code(Level::Maximum)]).unwrap();
            write_chunk(&mut out, &[&rest[..], &data].concat(), &[], "chunk", Level::Maximum, &pool).unwrap();
            let catalogue_at = out.hash.size;
            let mut list = catalogue(&[item(Kind::File, "a", rest.len() as u64, &rest, "")]);
            list.extend(xform::write_splits(&[s]));
            write_chunk(&mut out, &list, &[], "chunk", Level::Maximum, &pool).unwrap();
            let total = out.hash.size + TRAILER;
            out.put(&catalogue_at.to_le_bytes()).unwrap();
            out.put(&total.to_le_bytes()).unwrap();
            let hash = std::mem::take(&mut out.hash).finish();
            out.file.write_all(&hash.to_le_bytes()).unwrap();
            out.file.write_all(END).unwrap();
            drop(out);
            let to = d.join(format!("out{i}"));
            let r = unpack(&a, &to, true, false, &pool);
            let t = restore(&a, None, true, false, &pool);
            assert_eq!((r.is_ok(), t.is_ok()), (i == 0, i == 0), "{why}: {r:?}");
            if i == 0 {
                assert_eq!(fs::read(to.join("a")).unwrap(), whole);
                fs::remove_dir_all(&to).unwrap();
            }
            fs::remove_file(&a).unwrap();
            assert_eq!(fs::read_dir(&d).unwrap().count(), 0, "{why} left something");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn renaming() {
        use Kind::{File as F, Folder as D};
        let pool = Pool::new(2).unwrap();
        let d = scratch("rename");
        let a = d.join("a.rf");
        let f = |n: &str| item(F, n, 1, b"x", "");
        let dir = |n: &str| item(D, n, 0, b"", "");
        let items = [dir("aux"), dir("q?"), f("A"), f("a"), f("aux/con.c"), f("q?/x:y."), f("q?/x_y_")];
        forge(&a, &items, b"xxxxx", &pool);
        let out = d.join("out");
        assert_eq!(unpack(&a, &out, true, true, &pool).err(), None);
        for p in ["_aux/_con.c", "q_/x_y_", "q_/x_y_~2", "A", "a~2"] {
            assert_eq!(fs::read(out.join(p)).unwrap(), b"x", "{p}");
        }
        // renaming never lets anything out
        for bad in ["../x", "/x", "a/../../x"] {
            let o = d.join("bad-out");
            forge(&a, &[f(bad)], b"x", &pool);
            assert!(unpack(&a, &o, true, true, &pool).is_err(), "{bad}");
            assert!(!o.exists());
        }
        fs::remove_dir_all(&d).unwrap();
    }
}
