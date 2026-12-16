//! Lays out the functions nanocode's own sessions run first in .text, in dist builds on x86_64 Linux.
//!
//! text.order (written by scripts/text-order, which says how and why) names them with their per-build hashes as
//! '*', hottest first. This turns it into a linker script that collects their sections into .text.hot ahead of
//! .text, and links it into every binary that links this crate: a cargo:rustc-link-lib of a library reaches each
//! final link, and lld (or GNU ld) reads an input that is not an object as a linker script. NANOCODE_TEXT_ORDER=0
//! turns it off; BOLT builds (scripts/build-cli.sh links them with --emit-relocs) lay text out themselves.
//!
//! The script also marks where .text.hot starts and ends, and sets cfg nanocode_text_order, under which
//! entry::split_cold_segments runs before main: it keeps the kernel's fault-around from mapping whole 64 KiB windows
//! of the cold text and read-only data around the few functions and constants a session touches there.

use std::{env, fmt::Write as _, fs, path::Path};

const SCRIPT: &str = "nanocode-text.ld";
const PROFILES: [&str; 1] = ["dist"];

fn main() {
    println!("cargo:rerun-if-changed=text.order");
    println!("cargo:rerun-if-env-changed=NANOCODE_TEXT_ORDER");
    println!("cargo::rustc-check-cfg=cfg(nanocode_text_order)");
    let var = |key: &str| env::var(key).unwrap_or_default();
    if var("CARGO_CFG_TARGET_OS") != "linux"
        || var("CARGO_CFG_TARGET_ENV") != "gnu"
        || var("CARGO_CFG_TARGET_ARCH") != "x86_64"
        || var("NANOCODE_TEXT_ORDER") == "0"
        || var("CARGO_ENCODED_RUSTFLAGS").contains("emit-relocs")
    {
        return;
    }
    let out = var("OUT_DIR");
    // OUT_DIR is <target>/[<triple>/]<profile>/build/<package>[/<hash>]/out: the profile names the directory
    // that holds the nearest build directory.
    let profile = Path::new(&out)
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == "build"))
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if !PROFILES.contains(&profile) {
        return;
    }
    let order = fs::read_to_string(Path::new(&var("CARGO_MANIFEST_DIR")).join("text.order"))
        .expect("crates/core/sys/text.order");
    let mut script =
        String::from("SECTIONS {\n  .text.hot : {\n    HIDDEN(__nanocode_text_hot_start = .);\n");
    for name in order
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let _ = writeln!(script, "    *(.text.{name} .text.unlikely.{name})");
    }
    script.push_str("    HIDDEN(__nanocode_text_hot_end = .);\n  }\n} INSERT BEFORE .text;\n");
    fs::write(Path::new(&out).join(SCRIPT), script).expect("write the text order linker script");
    println!("cargo:rustc-link-search=native={out}");
    println!("cargo:rustc-link-lib=dylib:+verbatim={SCRIPT}");
    println!("cargo:rustc-cfg=nanocode_text_order");
}
