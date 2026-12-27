//! A small text file packed alone: brotli's coder as one more way, kept where it comes out smaller than ours. Its
//! built-in dictionary and its few bytes of overhead count for much there, and for little beyond `MOST`.
//!
//! It exists only sealed (`driver::pack_sealed`, `driver::shorter_lone`): a `Packed` always has groups. It is `FPK`, format 2, the size (seven bits a byte), the content's sum and the stream: 15
//! bytes at most in front of the stream. There is no table and no filter, so nothing else needs a sum: the size bounds
//! the output, the stream has to end at its last byte and give exactly that size, and the sum is over all of it.
//!
//! The encoder is the crate `brotli`, the decoder `brotli-decompressor`, which is built without its feature `unsafe`
//! and then forbids unsafe code, as does its allocator trait's crate.
use alloc_no_stdlib::{Allocator, SliceWrapper, SliceWrapperMut};
use brotli_decompressor::{BrotliDecompressStream, BrotliResult, BrotliState};

use crate::Level;
use crate::base::{Fault, Res};

/// Longer files are never tried, and a sealed or made-up one that says it is longer is refused.
pub const MOST: usize = 256 << 10;
/// The brotli window of `MOST` bytes: a stream that asks for a larger one is refused.
const WINDOW_BITS: u32 = 18;
/// No single reservation of the decoder is longer: the format's largest tables are about 1 MiB.
const MOST_CELL: usize = 4 << 20;
/// What the decoder takes at most besides the input and the result.
pub(super) const WORK: u64 = 16 << 20;
/// The longest stream that is made or taken for a file of `size` bytes.
pub(super) const fn most_stream(size: usize) -> usize {
    size + 1024
}

/// Whether `data` is tried: small, and no zero byte, which text does not have and programs and pictures nearly always do.
/// From the bytes alone.
pub(super) fn fits(data: &[u8]) -> bool {
    !data.is_empty() && data.len() <= MOST && !data.contains(&0)
}

/// Bytes in front of the stream in the sealed form, `FPK` included.
pub(super) fn header(size: usize) -> usize {
    let bits = usize::BITS - (size | 1).leading_zeros();
    3 + 1 + bits.div_ceil(7) as usize + 8
}

pub(super) fn pack(data: &[u8], level: Level) -> Res<Vec<u8>> {
    let quality = match level {
        Level::Fast => 5,
        _ => 6,
    };
    // (never 16: up to there the encoder crate takes its chain matchers, which are over ten times slower than the others)
    let lgwin = (17..WINDOW_BITS).find(|&w| data.len() <= (1 << w) - 16).unwrap_or(WINDOW_BITS);
    let params = brotli::enc::BrotliEncoderParams {
        quality,
        lgwin: lgwin as i32,
        size_hint: data.len(),
        ..Default::default()
    };
    let mut out = Vec::new();
    out.try_reserve(data.len() + 1024).map_err(|_| Fault::NoMemory)?;
    let (mut from, mut to) = ([0u8; 4096], [0u8; 4096]);
    // `BrotliCompress`, but with memory that is refused by unwinding with `NoMemory`, which `attempt` turns into an error
    brotli::BrotliCompressCustomAlloc(&mut &data[..], &mut out, &mut from, &mut to, &params, Trying)
        .map_err(|_| Fault::NoMemory)?;
    out.shrink_to_fit();
    Ok(out)
}

/// About what the packer makes of `data`, by a quick brotli on this thread: for choosing between forms of one thing.
pub(super) fn estimate(data: &[u8]) -> Res<usize> {
    let params = brotli::enc::BrotliEncoderParams { quality: 5, lgwin: 22, size_hint: data.len(), ..Default::default() };
    let mut out = Count(0);
    let (mut from, mut to) = ([0u8; 4096], [0u8; 4096]);
    brotli::BrotliCompressCustomAlloc(&mut &data[..], &mut out, &mut from, &mut to, &params, Trying)
        .map_err(|_| Fault::NoMemory)?;
    Ok(out.0)
}

struct Count(usize);
impl std::io::Write for Count {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0 += data.len();
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The sealed form: see the head of the file.
pub(super) fn seal(stream: &[u8], size: usize, sum: u64) -> Res<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(header(size) + stream.len()).map_err(|_| Fault::NoMemory)?;
    out.extend_from_slice(b"FPK\x02");
    let mut left = size;
    while left >= 128 {
        out.push(left as u8 | 128);
        left >>= 7;
    }
    out.push(left as u8);
    out.extend_from_slice(&sum.to_le_bytes());
    out.extend_from_slice(stream);
    Ok(out)
}

/// The encoder cannot be told that there is no memory, so it is left by unwinding.
#[derive(Clone, Copy)]
struct Trying;
impl<T: Clone + Default> Allocator<T> for Trying {
    type AllocatedMemory = Cell<T>;
    fn alloc_cell(&mut self, len: usize) -> Cell<T> {
        let mut v = Vec::new();
        if v.try_reserve_exact(len).is_err() {
            crate::base::memory::no_memory();
        }
        v.resize(len, T::default());
        Cell(v)
    }
    fn free_cell(&mut self, _cell: Cell<T>) {}
}
impl brotli::enc::BrotliAlloc for Trying {}

/// The window of a stream, in bits, from its first byte. None for the large windows outside the standard.
fn window_bits(first: u8) -> Option<u32> {
    if first & 1 == 0 {
        return Some(16);
    }
    let n = u32::from(first >> 1 & 7);
    if n != 0 {
        return Some(17 + n);
    }
    match u32::from(first >> 4 & 7) {
        0 => Some(17),
        1 => None,
        n => Some(8 + n),
    }
}

/// Memory for the decoder that it can be refused: it takes an empty cell for an error of its own.
#[derive(Clone, Copy)]
struct Careful;
struct Cell<T>(Vec<T>);
impl<T> Default for Cell<T> {
    fn default() -> Self {
        Cell(Vec::new())
    }
}
impl<T> SliceWrapper<T> for Cell<T> {
    fn slice(&self) -> &[T] {
        &self.0
    }
}
impl<T> SliceWrapperMut<T> for Cell<T> {
    fn slice_mut(&mut self) -> &mut [T] {
        &mut self.0
    }
}
impl<T: Clone + Default> Allocator<T> for Careful {
    type AllocatedMemory = Cell<T>;
    fn alloc_cell(&mut self, len: usize) -> Cell<T> {
        let mut v = Vec::new();
        if len.saturating_mul(size_of::<T>()) <= MOST_CELL && v.try_reserve_exact(len).is_ok() {
            v.resize(len, T::default());
        }
        Cell(v)
    }
    fn free_cell(&mut self, _cell: Cell<T>) {}
}

/// What `stream` holds, if that is no more than `most` bytes and `MOST`, and the stream ends where its last byte does.
/// The caller checks the length and the sum.
pub(super) fn unpack(stream: &[u8], most: u64) -> Res<Vec<u8>> {
    let first = *stream.first().ok_or(Fault::Damaged)?;
    if window_bits(first).is_none_or(|w| w > WINDOW_BITS) {
        return Err(Fault::Damaged);
    }
    let most = usize::try_from(most).unwrap_or(MOST).min(MOST);
    let mut out = Vec::new();
    out.try_reserve_exact(most).map_err(|_| Fault::NoMemory)?;
    out.resize(most, 0);
    let mut state = BrotliState::new_strict(Careful, Careful, Careful);
    let (mut left, mut at, mut room, mut written, mut total) = (stream.len(), 0, out.len(), 0, 0);
    let result = BrotliDecompressStream(
        &mut left, &mut at, stream, &mut room, &mut written, &mut out, &mut total, &mut state,
    );
    if !matches!(result, BrotliResult::ResultSuccess) || left != 0 {
        return Err(Fault::Damaged);
    }
    out.truncate(written);
    Ok(out)
}
