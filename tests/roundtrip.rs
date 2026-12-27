//! Runs the built program: pack, test, unpack and compare at every level, and refuse a damaged archive.
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn run(args: &[&OsStr]) -> bool {
    Command::new(env!("CARGO_BIN_EXE_theevuzip")).args(args).output().expect("the program runs").status.success()
}

/// Bytes that look random and are the same every time.
fn noise(n: usize) -> Vec<u8> {
    let mut x = 0x2545_f491_4f6c_dd1du64;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn files() -> Vec<(PathBuf, Vec<u8>)> {
    let text: String = (0..6000).map(|i| format!("{i},row number {},{}\n", i % 97, (i * 31) % 1009)).collect();
    let table: Vec<u8> = (0..50_000u32).flat_map(|i| (i * 7).to_le_bytes()).collect();
    vec![
        (PathBuf::from("table.csv"), text.clone().into_bytes()),
        (PathBuf::from("copy of table.csv"), text.into_bytes()),
        (PathBuf::from("numbers.bin"), table),
        (PathBuf::from("noise.dat"), noise(300_000)),
        (PathBuf::from("empty"), Vec::new()),
        (Path::new("inner").join("deeper").join("note \u{e9}.txt"), b"a short note\n".repeat(40)),
    ]
}

#[test]
fn every_level_round_trips_and_damage_is_refused() {
    let dir = std::env::temp_dir().join(format!("theevuzip-roundtrip-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let source = dir.join("source");
    for (name, content) in files() {
        let path = source.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    for level in ["-1", "-2", "-3", "-4"] {
        let archive = dir.join(format!("a{level}.tvz"));
        let out = dir.join(format!("out{level}"));
        assert!(run(&["pack".as_ref(), source.as_ref(), archive.as_ref(), level.as_ref()]), "pack {level}");
        assert!(run(&["test".as_ref(), archive.as_ref()]), "test {level}");
        assert!(run(&["unpack".as_ref(), archive.as_ref(), out.as_ref()]), "unpack {level}");
        for (name, content) in files() {
            assert!(fs::read(out.join(&name)).unwrap() == content, "{level}: {} differs", name.display());
        }
        // the same bytes with one thread
        let one = dir.join(format!("one{level}.tvz"));
        let args: [&OsStr; 6] =
            ["pack".as_ref(), source.as_ref(), one.as_ref(), level.as_ref(), "--threads".as_ref(), "1".as_ref()];
        assert!(run(&args), "pack {level} on one thread");
        assert!(fs::read(&archive).unwrap() == fs::read(&one).unwrap(), "{level}: thread count changes the archive");

        let mut bytes = fs::read(&archive).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        let bad = dir.join(format!("bad{level}.tvz"));
        fs::write(&bad, bytes).unwrap();
        assert!(!run(&["test".as_ref(), bad.as_ref()]), "{level}: a damaged archive passed");
    }
    fs::remove_dir_all(&dir).unwrap();
}
