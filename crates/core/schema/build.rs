use std::{env, fs, path::PathBuf};

use nanocode_compression::deflate::{
    Deflate, DeflateConfig, DeflateFlush, DeflateStatus, Strategy,
};

const LEVEL_BEST: i32 = 9;
const MEM_LEVEL_MAX: i32 = 9;
const RAW_WINDOW_BITS: i32 = -15;
const SOURCE: &str = "src/regex/unicode-properties.bin";

fn main() {
    println!("cargo:rerun-if-changed={SOURCE}");
    if env::var_os("CARGO_FEATURE_UNICODE_REGEX").is_none() {
        return;
    }
    let ranges = fs::read(SOURCE).unwrap_or_else(|error| panic!("{SOURCE}: {error}"));
    let mut deflate = Deflate::new(DeflateConfig {
        level: LEVEL_BEST,
        window_bits: RAW_WINDOW_BITS,
        mem_level: MEM_LEVEL_MAX,
        strategy: Strategy::Default,
    })
    .unwrap_or_else(|error| panic!("{SOURCE} does not start deflating: {}", error.as_str()));
    let mut packed = Vec::new();
    let mut chunk = vec![0; ranges.len()];
    loop {
        let fed = usize::try_from(deflate.total_in()).expect("the input fits in memory");
        let before = deflate.total_out();
        let status = deflate
            .deflate(&ranges[fed..], &mut chunk, DeflateFlush::Finish)
            .unwrap_or_else(|error| panic!("{SOURCE} does not deflate: {}", error.as_str()));
        let produced =
            usize::try_from(deflate.total_out() - before).expect("one chunk fits in memory");
        packed.extend_from_slice(&chunk[..produced]);
        if status == DeflateStatus::StreamEnd {
            break;
        }
        assert!(
            produced > 0 || deflate.total_in() > fed as u64,
            "{SOURCE} deflates without progress"
        );
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"))
        .join("unicode-properties.bin.deflate");
    fs::write(&out, packed).unwrap_or_else(|error| panic!("{}: {error}", out.display()));
}
