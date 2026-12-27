//! For measuring only: `FURL_WITHOUT=name,name` turns upgrades off while packing, so that each can be judged in the
//! whole stack. What is written says itself how to unpack it, so unpacking never asks. Without the variable nothing
//! changes. Names: pictures, lines, literals, columns, cuts, classes, finer, sorted, second, blocks, pages.

use std::sync::OnceLock;

pub const NAMES: [&str; 11] = ["pictures", "lines", "literals", "columns", "cuts", "classes", "finer", "sorted", "second", "blocks", "pages"];

/// True if the upgrade is switched off. An unknown name stops the run: a misspelt one would measure nothing.
pub fn without(name: &str) -> bool {
    static OFF: OnceLock<Vec<String>> = OnceLock::new();
    let off = OFF.get_or_init(|| {
        let list = std::env::var("FURL_WITHOUT").unwrap_or_default();
        let off: Vec<String> = list.split(',').filter(|n| !n.is_empty()).map(str::to_owned).collect();
        assert!(off.iter().all(|n| NAMES.contains(&n.as_str())), "FURL_WITHOUT: unknown name in {list}");
        off
    });
    off.iter().any(|n| n == name)
}
