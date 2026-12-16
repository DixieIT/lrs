//! `cargo xtask <task>`: the workspace law.
//!
//!   inspect [--check]   regenerate contracts.inspect; --check fails on any diff
//!   arch                dependency edges from `cargo metadata`
//!   verify              arch + inspect --check

mod arch;
mod inspect;

use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("xtask lives in the workspace root").to_path_buf()
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = root();
    match args.first().map(String::as_str) {
        Some("inspect") => inspect::run(&root, args.iter().any(|a| a == "--check")),
        Some("arch") => arch::run(&root),
        Some("verify") => {
            arch::run(&root)?;
            inspect::run(&root, true)
        }
        _ => anyhow::bail!("usage: cargo xtask inspect [--check] | arch | verify"),
    }
}
