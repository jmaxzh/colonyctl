//! Rebuilds the hub when the board's built files change, so a release build (which
//! embeds `web/dist`, see `src/api/board.rs`) picks up a board built after an earlier
//! build. `rust-embed` with `allow_missing` declares no dependency on a missing folder.

use std::path::Path;

fn main() {
    let dist = Path::new("../../web/dist");
    if dist.is_dir() {
        println!("cargo:rerun-if-changed=../../web/dist");
    } else {
        // Without `web/dist` yet, watch `web/` so that building the board later makes the
        // next build embed it.
        println!("cargo:rerun-if-changed=../../web");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
