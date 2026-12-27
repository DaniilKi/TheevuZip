//! Finds whole JPEG files inside other files (ppt, doc, pdf, stored zip members) by walking their markers.

/// A stretch of the input. The pieces of `split` follow each other and cover the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Piece {
    pub start: usize,
    pub end: usize,
    /// A whole JPEG, baseline or progressive: worth handing to `pack`.
    pub jpeg: bool,
    pub progressive: bool,
}

/// Shorter pictures are left in the rest.
const MIN: usize = 256;

/// Cuts `data` into JPEGs and the rest.
pub fn split(data: &[u8]) -> Vec<Piece> {
    let other = |start, end| Piece { start, end, jpeg: false, progressive: false };
    let mut out = Vec::new();
    let (mut done, mut i) = (0, 0);
    // hostile input could start a long walk at many places: the work is bounded
    let mut budget = 4 * data.len() + (1 << 20);
    while i + 3 <= data.len() && budget > 0 {
        let Some(at) = data[i..].iter().position(|&b| b == 0xff) else { break };
        i += at;
        if data.get(i + 1) != Some(&0xd8) || data.get(i + 2) != Some(&0xff) {
            i += 1;
            continue;
        }
        let (found, walked) = walk(&data[i..], budget);
        budget = budget.saturating_sub(walked);
        match found {
            Some((len, progressive)) if len >= MIN => {
                if i > done {
                    out.push(other(done, i));
                }
                out.push(Piece { start: i, end: i + len, jpeg: true, progressive });
                i += len;
                done = i;
            }
            _ => i += 2,
        }
    }
    if done < data.len() {
        out.push(other(done, data.len()));
    }
    out
}

/// `d` starts with FF D8. Length through the end marker and whether progressive, and the bytes looked at.
fn walk(d: &[u8], budget: usize) -> (Option<(usize, bool)>, usize) {
    let end = d.len().min(budget).min(crate::MAX_LEN);
    let d = &d[..end];
    let mut p = 2;
    let (mut frame, mut scan) = (None, false);
    loop {
        if d.get(p) != Some(&0xff) {
            return (None, p.min(end));
        }
        while d.get(p + 1) == Some(&0xff) {
            p += 1;
        }
        let Some(&m) = d.get(p + 1) else { return (None, end) };
        match m {
            0xd9 => return (frame.filter(|_| scan).map(|pr| (p + 2, pr)), p + 2),
            0x01 | 0xd0..=0xd7 => p += 2,
            0x00 | 0xd8 => return (None, p),
            _ => {
                let Some(l) = d.get(p + 2..p + 4) else { return (None, end) };
                let l = usize::from(u16::from_be_bytes([l[0], l[1]]));
                if l < 2 {
                    return (None, p);
                }
                match m {
                    0xc0..=0xc2 => frame = Some(m == 0xc2),
                    // other frame kinds (C4 is a Huffman table, C8 and CC are no frames): not for Lepton
                    0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => return (None, p),
                    _ => {}
                }
                p += 2 + l;
                if m == 0xda {
                    scan = true;
                    // coded data runs up to the next marker that is not a restart or a stuffed FF
                    loop {
                        let Some(at) = d.get(p..).and_then(|r| r.iter().position(|&b| b == 0xff)) else {
                            return (None, end);
                        };
                        p += at;
                        match d.get(p + 1) {
                            Some(0x00 | 0xd0..=0xd7) => p += 2,
                            Some(0xff) => p += 1,
                            Some(_) => break,
                            None => return (None, end),
                        }
                    }
                }
            }
        }
    }
}
