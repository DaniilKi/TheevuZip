# TheevuZip

TheevuZip is a command line program that packs a folder into one smaller file (an archive) and unpacks it again.
It is research code: it is not proved correct and not proven in production use, so keep your original files.

## Download and first use

It needs a 64-bit Intel or AMD processor with AVX2 (most made since about 2014). There is no window to click in:
you type commands.

Get `theevuzip-windows-x64.zip` or `theevuzip-linux-x64.tar.gz` from the
[Releases page](https://github.com/DaniilKi/TheevuZip/releases) and unpack it.

### Windows

1. Put `theevuzip.exe` in the folder that holds the folder you want to pack.
2. Open that place in File Explorer, click the address bar, type `powershell` and press Enter.
3. To pack a folder called `Holiday`:

        .\theevuzip.exe pack Holiday Holiday.tvz

4. To check the archive:

        .\theevuzip.exe test Holiday.tvz

5. To unpack it into a new folder:

        .\theevuzip.exe unpack Holiday.tvz Holiday-back

Put quotes round a name with spaces: `"My files"`.

### Linux

It needs a system with glibc 2.34 or newer (Ubuntu 22.04, Debian 12, Fedora 35 and later).
Open a terminal in the folder where the program is.

    chmod +x theevuzip
    ./theevuzip pack Holiday Holiday.tvz
    ./theevuzip test Holiday.tvz
    ./theevuzip unpack Holiday.tvz Holiday-back

It packs folders only. It does not write over files: `pack` stops if the archive name is taken, and `unpack` needs
a new name or an empty folder.

Three switches for special cases, all for `unpack`: `--rename` changes names that Windows cannot hold and lists
them; `--no-links` leaves out symbolic links, which Windows needs for archives that hold any; `--no-times` does not
set change times, which the Linux program needs when it unpacks onto a Windows drive under WSL (`/mnt/c`).

## New in this version

Five kinds of file are now opened or coded in a better way. Each figure compares this version with the one before
these additions, at level `-3` unless noted, on test files of our own choosing (development tests, December 2026).
Your files will give other figures.

| files | archive | notes |
|---|---|---|
| PNG pictures (80) | about 10% smaller | pixels are kept in a better form and the PNG is rebuilt exactly |
| XLSX workbooks: large data tables from government sites | about 55% smaller | |
| XLSX workbooks: a set of test workbooks, the 81 over 20 KB | about 16% smaller | about 14 to 15% over all 373 of the set |
| small XLSX workbooks | nearly no gain | and they pack more slowly |
| PDF files (270, three sets) | about 8 to 10% smaller | unpacking takes up to about 1.3 times as long |
| Jupyter notebooks (48) | about 7% smaller | about 16% at `-4` |
| camera raw photos | about 17% smaller | against the older archive format |

What it costs:

- Packing a folder of PNG pictures takes about 2 times the processor time at `-3` and 3.5 times at `-4`, and at
  `-4` up to about 2 GB of memory.
- A few files come out larger. Of the 270 PDF files, 4 grew by more than 0.5%: the worst by 17.5% at `-2`, 2.9% at
  `-3`. Of 84 notebooks that nobody had tuned for, 2 grew, by 4.2% and 2.6%. A very small folder of one PDF and one
  table came out about 25% larger.
- Memory: with 16 threads we saw up to 2.3 GB while packing at `-3` and 4.1 GB at `-4`, and up to about 2 GB while
  unpacking; with 8 threads up to about 2.6 GB while packing. The program also reserves more address space than it
  uses: with 8 threads or more, a limit under 5 GB (`ulimit -v`) can stop it. `--threads 2` or `-1` needs less.
- A folder with many PNG pictures, notebooks and workbooks together can come out larger at `-3` than at `-2` (8% in one
  test of 44 MB), and larger than the same files packed apart. For such a folder try `-2` too.

## The four levels

Add `-1`, `-2`, `-3` or `-4` after `pack`. A higher number works harder. Without one you get `-3`.

| level | use it when | archive | pack | unpack | most memory seen, pack / unpack |
|---|---|---|---|---|---|
| `-1` | speed matters | 533 MB | 4.8 s | 2.7 s | 0.7 / 0.6 GB |
| `-2` | a middle way | 451 MB | 18 s | 7.4 s | 2.2 / 1.2 GB |
| `-3` | usual | 420 MB | 34 s | 7.8 s | 2.3 / 1.3 GB |
| `-4` | size matters most; unpacking is much slower | 410 MB | 62 s | 45 s | 4.1 / 2.0 GB |

Measured with this program on 11 folders, 1,189 MB in all, from folder to archive and back, on a Ryzen 7 5700X with all
16 threads, Linux under Windows (WSL2), 27 December 2026. Sizes and times are added up, memory is the largest seen.
One of the times at `-1` was taken while something else ran. The same folders with other tools, every result compared
with the originals:

| tool | archive | pack | unpack | most memory seen, pack / unpack |
|---|---|---|---|---|
| zstd -3 | 551 MB | 2.2 s | 3.1 s | 0.2 / 0.1 GB |
| zstd -9 | 526 MB | 6.7 s | 3.4 s | 0.5 / 0.1 GB |
| zstd -19 | 494 MB | 270 s | 3.4 s | 0.6 / 0.1 GB |
| zstd -22 | 492 MB | 528 s | 3.3 s | 1.0 / 0.1 GB |
| 7-Zip -mx=9 | 475 MB | 181 s | 9.6 s | 1.6 / 0.3 GB |

zstd 1.5.7 packed a tar of the folder, with the time of tar counted; 7-Zip 26.06. zstd -19 and -22 and 7-Zip ran once,
the others three to five times (median).

The folders, each cut off at 150 MB: C headers, Python library, documentation, shared libraries, translations and
kernel modules of an Ubuntu system; US government documents (govdocs1); JPEG photos (COCO); a Java runtime; Blender;
Go. We used all of them while developing, so they lean towards TheevuZip, most of all the photos and the documents,
where it opens what other tools leave closed. There was no folder of JSON, databases or video, where it does worse or
no tool gains much. `tools/figures.sh` makes the same comparison on your own folders.

With 8 GB of memory or less, close other programs before packing much data, or use `-1`.

## What it is good at, and where others do better

- Folders that mix many kinds of files.
- JPEG pictures and camera raw files (CR2, NEF, lossless DNG) are packed in a special way at `-2`, `-3` and `-4`
  and come back byte for byte. In our test at `-3` a photo folder came out 15% smaller than with other tools, and
  unpacking it took 2.3 s instead of 0.3 s. Raw files unpack about three times as slowly as without it. Add
  `--no-photos --no-raw` to skip it.

Where rivals won in our development tests (December 2026, Ryzen 7 5700X, one thread unless noted). The first five
rows are tests of the compression code at `-1` on 30 single files, in memory, on a busy machine: sizes are exact,
speeds are rough.

| on what | who did better | by how much |
|---|---|---|
| unpacking speed, any files | zstd -1, LZ4 -1 | unpack about 4 and 9 times faster; their output is 29% and 80% larger |
| one file of C++ headers | zstd -6 | 21% smaller and unpacks about 11 times faster |
| JSON text | zstd -5 and -6 | up to 7.6% smaller and 2 to 6 times faster to unpack |
| one file from a Java runtime | zstd -4 to -6 | about 4% smaller, as fast to pack and unpack |
| XML, and a book in Polish | zstd -4 to -6 | about 3% smaller |
| the 11 folders above, against `-1` | zstd -9 | 1.3% smaller; it packs and unpacks more slowly |
| the 11 folders above, against `-1` | zstd -3 | packs about 2 times faster; 3% larger |
| folders of translations, Go and Python, against `-3` | 7-Zip -mx=9 | 3.9%, 2.3% and 0.3% smaller; packs 8 to 14 times more slowly |
| the 11 folders above, unpacking, against `-3` | zstd, any level | about 2.4 times faster, with a tenth of the memory |
| a 12 MB folder of C headers (one run, all threads) | zstd -9 | 2% smaller than our `-1` |

Also:

- Video and files that are already packed hardly shrink with any tool. Others do that a little faster.
- zstd, 7-Zip and the like are old, widely used and well tested. This program is not.

## Safety

- **Keep your original files.** The code is not proved correct. It rests on round trips and damaged-copy tests on a
  few folders, on one machine, on Linux (WSL) and Windows 11.
- A damaged archive is noticed and nothing is unpacked. There is no repair. The checks catch accidents, not
  deliberate forgery. Do not unpack archives from people you do not trust.
- A file that changes while it is packed is noticed by its size, times and identity; the folder is then read again,
  three times in all. Some changes cannot be noticed. Close programs that use the folder.
- Kept: file contents, names, folders, symbolic links and change times. Not kept: permissions, owners, other
  attributes and hard links.
- A run that is cut short (Ctrl+C, power off, out of memory) can leave `ARCHIVE.tmp-NUMBER`,
  `FOLDER.theevuzip-tmp-NUMBER` or `ARCHIVE.test-tmp-NUMBER`. Delete it when the program is not running.
- You cannot add files to an archive. The largest file tried was 4.4 GB; folders far above a few
  gigabytes were not tried.
- On Windows, an archive that holds both a long name and its short form (such as `LONGFI~1.TXT`) can fail to unpack
  with "The file exists". The archive is sound and can be unpacked on Linux.
- On Windows, Windows Search itself can reset the change time of new `.eml` files in indexed folders after they are
  unpacked. The contents are unchanged.
- Archives are written in format RFOLD8. Archives in the older format RFOLD7 are read too; still older ones are not.

## Building

With Rust (built here with version 1.101.0):

    cargo build --release
    cargo test --release --workspace

On Windows, the GNU toolchain needs a full MinGW-w64 (for its `dlltool` and `as`), and the Microsoft toolchain
needs the C++ build tools.

`cargo test --profile quick` runs the same tests in a less optimised build, which compiles faster.
`tools/figures.sh` (Linux) compares TheevuZip with zstd, 7-Zip and brotli on your own folders.

The program is `target/release/theevuzip` (`theevuzip.exe` on Windows). All crates are in `vendor/`, `furl/vendor/` and
`photo-module/vendor/`, so no network is needed. If the variable `RUSTFLAGS` is set, it replaces the processor
settings in `.cargo/config.toml` and the build fails. `tools/roundtrip.sh FOLDER` packs and unpacks a folder of yours at every level and compares.

## How it works

1. All files are ordered by kind and name, joined into one stream and cut into chunks.
2. Stretches that repeat from earlier chunks are stored once.
3. Each part of a chunk goes to the method that suits it: text, tables, programs, samples or other data.
4. The low levels use quick matching of repeats with Huffman codes.
5. Much text goes through block sorting (the Burrows-Wheeler transform).
6. The high levels search longer for repeats and use arithmetic coding; `-4` also predicts bytes from context.
7. Data already packed with deflate (ZIP, gzip, PNG, PDF) can be opened, packed better and rebuilt exactly.
8. JPEG pictures and camera raw files are coded apart. PNG pictures that were opened may be coded as pictures, and
   the XML tables of XLSX workbooks as columns of values.
9. Data that no method can shrink is stored as it is.
10. Checksums cover the content, and the number of threads does not change the archive.

## Licence

TheevuZip's own code is under the MIT licence, see [LICENSE](LICENSE). The vendored crates and the other
borrowed parts keep their own licences, see [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).

## Credits

- The compression code is based on Furl by rockenrooster (MIT licence), changed.
- JPEG packing is Microsoft's Rust port of Dropbox's Lepton (Apache-2.0), changed.
- Small text files may be packed with Brotli (the Brotli Authors and Dropbox).
- PNG pictures may be kept in the lossless picture format of WebP (RFC 9649), coded with libwebp-rs, a port of
  Google's libwebp, and restored with image-webp.
- The coder of sorted blocks is a Rust port of part of libbsc by Ilya Grebnov (Apache-2.0).
- The rebuilding of deflate data follows the algorithms of zlib (Jean-loup Gailly and Mark Adler) and its
  descendants.
- Published ideas used: LZ77, Huffman coding, arithmetic coding, the Burrows-Wheeler transform, context mixing.

Full texts are in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
