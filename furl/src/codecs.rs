//! One codec at a time, without the choice of lanes: packs and restores a whole input in that codec's blocks.
//! Each block is prefixed with nothing; the sizes reported are the codec's payload only (plus what it says in `head`).
use crate::archive::pieces::{Pieces, lanes_for};
use crate::base::{Buffer, SLACK};
use crate::codec::text::lzp;
use crate::codec::{bwt, exe, lz, quick, runs, samples};

pub const NAMES: [&str; 9] = ["runs", "bwt", "text", "table", "quick", "lz", "lzmax", "code", "samples"];

const M: usize = 1 << 20;

/// Returns the packed size. An error says what did not come back.
pub fn round_trip(name: &str, data: &[u8]) -> Result<usize, String> {
    let block = match name {
        "runs" => M / 2,
        "bwt" | "text" | "table" => 8 * M,
        "quick" => quick::MAX_BLOCK,
        "lz" | "lzmax" | "code" => 2 * M,
        "samples" => samples::MAX_BLOCK,
        _ => return Err(format!("unknown codec {name}")),
    };
    let mut total = 0;
    for chunk in data.chunks(block) {
        let n = chunk.len();
        let mut input = Buffer::<u8>::with_size(n + SLACK);
        input.fill(0);
        input[..n].copy_from_slice(chunk);
        let mut back = Buffer::<u8>::with_size(n + SLACK);
        total += unsafe { one(name, &mut input, n, &mut back)? };
        if back[..n] != *chunk {
            return Err(format!("{name}: a block of {n} bytes came back different"));
        }
    }
    Ok(total)
}

unsafe fn one(name: &str, input: &mut Buffer<u8>, n: usize, back: &mut Buffer<u8>) -> Result<usize, String> {
    let bad = |what: &str| Err(format!("{name}: {what} failed on {n} bytes"));
    match name {
        "runs" => {
            let mut ws = runs::Workspace::default();
            let mut out = Buffer::<u8>::with_size(runs::bound(n) + SLACK);
            let size = runs::encode(input.ptr(), n, out.mut_ptr(), &mut ws);
            if size == 0 {
                back[..n].copy_from_slice(&input[..n]);
                return Ok(n);
            }
            if !runs::decode(out.ptr(), size, back.mut_ptr(), n, &mut ws) {
                return bad("decoding");
            }
            Ok(size)
        }
        "bwt" | "text" | "table" => {
            if name == "table" {
                input[..n].reverse();
            }
            // long repeats out
            let mut repeats = lzp::Workspace::default();
            let mut rest = Buffer::<u8>::with_size(lzp::bound(n) + SLACK);
            let shortest = if name == "table" { 64 } else { 192 };
            let mut m = n;
            let mut used = false;
            if name != "bwt" {
                let size = lzp::encode(input.ptr(), n, shortest, rest.mut_ptr(), &mut repeats, false);
                if size + size / 256 < n {
                    (m, used) = (size, true);
                }
            }
            let mut text = Buffer::<u8>::with_size(m + SLACK);
            text.fill(0);
            text[..m].copy_from_slice(if used { &rest[..m] } else { &input[..m] });
            let mut sorted = Buffer::<u8>::with_size(m + SLACK);
            sorted.fill(0);
            let mut starts = [0; bwt::MAX_LANES];
            let starts = &mut starts[..lanes_for(m)];
            let mut sort_space = bwt::Workspace::default();
            bwt::forward(text.ptr(), m, sorted.mut_ptr(), starts, &mut sort_space);
            let mut ws = runs::Workspace::default();
            let mut restored = Buffer::<u8>::with_size(m + SLACK);
            let parts = ((m + M / 4) / (M / 2)).max(1);
            let mut total = 4 * starts.len() + 8;
            for k in 0..parts {
                let (a, b) = (m * k / parts, m * (k + 1) / parts);
                let mut out = Buffer::<u8>::with_size(runs::bound(b - a) + SLACK);
                let size = runs::encode(sorted.ptr().add(a), b - a, out.mut_ptr(), &mut ws);
                if size == 0 || size >= b - a {
                    restored[a..b].copy_from_slice(&sorted[a..b]);
                    total += b - a + 4;
                } else {
                    // parts are restored into memory of their own: the decoder may write only its own bytes
                    let mut part = Buffer::<u8>::with_size(b - a + SLACK);
                    if !runs::decode(out.ptr(), size, part.mut_ptr(), b - a, &mut ws) {
                        return bad("decoding runs");
                    }
                    restored[a..b].copy_from_slice(&part[..b - a]);
                    total += size + 4;
                }
            }
            let mut plain = Buffer::<u8>::with_size(m + SLACK);
            if !bwt::inverse(restored.ptr(), m, starts, plain.mut_ptr(), &mut sort_space) {
                return bad("the inverse transform");
            }
            if used {
                let got = lzp::decode(plain.ptr(), m, back.mut_ptr(), n, &mut repeats);
                if got != Some(n) {
                    return bad("restoring repeats");
                }
            } else {
                back[..n].copy_from_slice(&plain[..n]);
            }
            if name == "table" {
                back[..n].reverse();
                input[..n].reverse();
            }
            Ok(total)
        }
        "quick" => {
            let mut ws = quick::Workspace::default();
            let mut out = Buffer::<u8>::with_size(quick::bound(n) + SLACK);
            let size = quick::encode(input.ptr(), n, out.mut_ptr(), &mut ws);
            if size == 0 {
                back[..n].copy_from_slice(&input[..n]);
                return Ok(n);
            }
            if !quick::decode(out.ptr(), size, back.mut_ptr(), n, &mut ws) {
                return bad("decoding");
            }
            Ok(size)
        }
        "lz" | "lzmax" | "code" => {
            let effort = if name == "lzmax" { lz::Effort::Thorough } else { lz::Effort::Normal };
            let (mut main, mut side) = (Buffer::<u8>::new(), Vec::new());
            if name == "code" {
                let mut regions = Vec::new();
                Pieces::find_code(&input[..n], 0, &mut regions);
                exe::Encoder::default().encode(&input[..n], &regions, &mut main, &mut side);
            } else {
                main.resize(n);
                main.copy_from_slice(&input[..n]);
            }
            let m = main.len();
            let mut stream = Buffer::<u8>::with_size(m + SLACK);
            stream.fill(0);
            stream[..m].copy_from_slice(&main);
            let mut ws = lz::Workspace::default();
            let mut out = Buffer::<u8>::with_size(lz::bound(m) + SLACK);
            let size = lz::encode(stream.ptr(), 0, m, &[], effort, out.mut_ptr(), &mut ws);
            let mut restored = Buffer::<u8>::with_size(m + SLACK);
            if size == 0 {
                restored[..m].copy_from_slice(&main);
            } else {
                let (mut copies, mut open) = (Vec::new(), false);
                if !lz::decode(out.ptr(), size, restored.mut_ptr(), m, 0, &mut copies, &mut open, &mut ws) {
                    return bad("decoding");
                }
            }
            if name == "code" {
                if !exe::Decoder::default().decode(&restored[..m], &side, back.mut_ptr(), n) {
                    return bad("restoring the operands");
                }
            } else {
                back[..n].copy_from_slice(&restored[..n]);
            }
            Ok(if size == 0 { m } else { size } + side.len())
        }
        "samples" => {
            let Some(shape) = samples::guess(&input[..n]) else {
                // not numbers: stored
                back[..n].copy_from_slice(&input[..n]);
                return Ok(n);
            };
            let mut ws = samples::Workspace::default();
            let mut out = Buffer::<u8>::with_size(samples::bound(n) + SLACK);
            let size = samples::encode(input.ptr(), n, &shape, out.mut_ptr(), &mut ws);
            if size == 0 || !samples::decode(out.ptr(), size, back.mut_ptr(), n, &shape, &mut ws) {
                return bad("coding");
            }
            Ok(size + 8)
        }
        _ => bad("finding the codec"),
    }
}
