//! NOT PROVED. JPEG packing for the folder tool. The coder is BORROWED: Lepton, Microsoft's Rust port
//! (Apache-2.0, `vendor/lepton_jpeg`, changes listed there). This crate adds the frame, the checks and the scan.
//!
//! Frame: "LPJ1", original length, CRC-32 of the original, CRC-32 of the Lepton stream (u32 little endian
//! each), Lepton stream.
//!
//! The caller must build with `panic = "unwind"` (the default): panics are caught here and become errors.

use lepton_jpeg::{EnabledFeatures, LeptonError, LeptonThreadPool, SingleThreadPool};
use std::io::{Cursor, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};

mod scan;
pub use scan::{Piece, split};

/// Largest JPEG taken, and the largest length `unpack` will give back.
pub const MAX_LEN: usize = 128 << 20;
/// A picture is cut into one separately coded row range for each this many bytes, at most `PARTITIONS`. Each
/// cut starts the model again (about a point of saving at 100 KB a range), so small pictures are not cut. The
/// count follows from the input alone, never from the threads: it is part of the output bytes.
const BYTES_PER_PARTITION: usize = 1 << 20;
const PARTITIONS: u32 = 8;
/// Bound on the coefficient buffers of one picture.
const MAX_COEFFICIENT_BYTES: u64 = 384 << 20;
const MAGIC: &[u8; 4] = b"LPJ1";
const HEAD: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Not a frame of this crate.
    NotPacked,
    /// The original is longer than the caller's limit.
    TooLarge,
    /// The frame or the stream is damaged.
    Damaged,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Error::NotPacked => "not a packed picture",
            Error::TooLarge => "picture longer than the limit",
            Error::Damaged => "packed picture is damaged",
        })
    }
}
impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// Threads for one picture: each job gets its own, and ends with it.
struct Spawn(usize);
impl LeptonThreadPool for Spawn {
    fn max_parallelism(&self) -> usize {
        self.0
    }
    fn run(&self, f: Box<dyn FnOnce() + Send + 'static>) {
        std::thread::spawn(f);
    }
    fn try_run(&self, f: Box<dyn FnOnce() + Send + 'static>) -> std::result::Result<(), LeptonError> {
        std::thread::Builder::new()
            .spawn(f)
            .map(drop)
            .map_err(|e| LeptonError::new(lepton_jpeg::ExitCode::OsError, e.to_string()))
    }
}

fn pool(threads: usize) -> Box<dyn LeptonThreadPool> {
    if threads > 1 {
        Box::new(Spawn(threads))
    } else {
        Box::new(SingleThreadPool::default())
    }
}

fn features(len: usize, threads: usize) -> EnabledFeatures {
    let mut f = EnabledFeatures::compat_lepton_vector_write();
    f.max_partitions = ((len / BYTES_PER_PARTITION) as u32).clamp(1, PARTITIONS);
    f.max_processor_threads = threads.clamp(1, PARTITIONS as usize) as u32;
    f.max_jpeg_file_size = len as u32;
    f.max_jpeg_coefficient_bytes = MAX_COEFFICIENT_BYTES;
    f
}

/// Takes at most `left` bytes.
struct Limited {
    out: Vec<u8>,
    left: usize,
}
impl Write for Limited {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if b.len() > self.left {
            return Err(std::io::Error::other("over the length"));
        }
        self.left -= b.len();
        self.out.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One thread. See `pack_threads`.
pub fn pack(jpeg: &[u8]) -> Option<Vec<u8>> {
    pack_threads(jpeg, 1)
}

/// `Some` only when the frame is smaller than `jpeg` and `unpack` was run on it and gave `jpeg` back.
/// The bytes do not depend on `threads`.
pub fn pack_threads(jpeg: &[u8], threads: usize) -> Option<Vec<u8>> {
    if jpeg.len() > MAX_LEN || !jpeg.starts_with(&[0xff, 0xd8, 0xff]) {
        return None;
    }
    let out = catch_unwind(AssertUnwindSafe(|| {
        let mut w = Cursor::new(Vec::new());
        lepton_jpeg::encode_lepton(&mut Cursor::new(jpeg), &mut w, &features(jpeg.len(), threads), &*pool(threads))
            .ok()?;
        let body = w.into_inner();
        let mut out = Vec::with_capacity(HEAD + body.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(jpeg.len() as u32).to_le_bytes());
        out.extend_from_slice(&crc32fast::hash(jpeg).to_le_bytes());
        out.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
        out.extend_from_slice(&body);
        Some(out)
    }))
    .ok()??;
    if out.len() >= jpeg.len() {
        return None;
    }
    (unpack_threads(&out, jpeg.len(), threads).ok()?.as_slice() == jpeg).then_some(out)
}

/// One thread. See `unpack_threads`.
pub fn unpack(packed: &[u8], limit: usize) -> Result<Vec<u8>> {
    unpack_threads(packed, limit, 1)
}

/// The original bytes, or an error. Never more than `limit` bytes of output.
pub fn unpack_threads(packed: &[u8], limit: usize, threads: usize) -> Result<Vec<u8>> {
    if packed.len() < HEAD || &packed[..4] != MAGIC {
        return Err(Error::NotPacked);
    }
    let word = |i: usize| u32::from_le_bytes(packed[i..i + 4].try_into().unwrap());
    let len = word(4) as usize;
    if len > limit || len > MAX_LEN {
        return Err(Error::TooLarge);
    }
    let body = &packed[HEAD..];
    // pack never gives a frame as long as the original; the last four bytes of a Lepton file are its length
    if body.len() >= len
        || crc32fast::hash(body) != word(12)
        || body.last_chunk::<4>().map(|&c| u32::from_le_bytes(c) as usize) != Some(body.len())
    {
        return Err(Error::Damaged);
    }
    let out = catch_unwind(AssertUnwindSafe(|| {
        let mut w = Limited { out: Vec::new(), left: len };
        w.out.try_reserve_exact(len).ok()?;
        lepton_jpeg::decode_lepton(&mut Cursor::new(body), &mut w, &features(len, threads), &*pool(threads)).ok()?;
        Some(w.out)
    }))
    .ok()
    .flatten()
    .ok_or(Error::Damaged)?;
    if out.len() != len || crc32fast::hash(&out) != word(8) {
        return Err(Error::Damaged);
    }
    Ok(out)
}
