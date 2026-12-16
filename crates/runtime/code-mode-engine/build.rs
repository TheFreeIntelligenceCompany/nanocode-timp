use std::{env, fs, path::PathBuf};

#[expect(
    dead_code,
    reason = "the build script makes only the per-cell setup's image"
)]
#[path = "src/setup.rs"]
mod setup;

#[expect(dead_code, reason = "the build script only packs the image")]
#[path = "src/image.rs"]
mod image;

fn main() {
    for source in [
        "src/image.rs",
        "src/setup.rs",
        "src/bootstrap.js",
        "src/code-tools.mjs",
        "src/code-values.mjs",
        "src/web.js",
        "src/node",
    ] {
        println!("cargo:rerun-if-changed={source}");
    }
    if env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32") {
        let packed = image::pack(djs_embed::base_image())
            .unwrap_or_else(|error| panic!("the djs base image did not pack: {error}"));
        let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("djs-base.deflate");
        fs::write(&out, packed).unwrap_or_else(|error| panic!("{}: {error}", out.display()));
        return;
    }
    let snapshot = setup::per_cell()
        .and_then(|builder| builder.build().map_err(|error| error.to_string()))
        .unwrap_or_else(|error| panic!("the Code Mode bootstrap snapshot did not build: {error}"));
    let packed = image::pack(&snapshot.to_bytes())
        .unwrap_or_else(|error| panic!("the Code Mode bootstrap snapshot did not pack: {error}"));
    let out =
        PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("code-mode.snap.deflate");
    fs::write(&out, packed).unwrap_or_else(|error| panic!("{}: {error}", out.display()));
}
