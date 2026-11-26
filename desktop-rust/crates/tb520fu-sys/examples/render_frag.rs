// SPDX-License-Identifier: MIT
//! Dev tool: render the managed Niri fragment to stdout for `niri validate` pre-checks.
//! `cargo run -p tb520fu-sys --example render_frag > /tmp/frag.kdl`
fn main() {
    let p = tb520fu_sys::niri_cfg::NiriManagedPrefs::default();
    print!("{}", tb520fu_sys::niri_cfg::render_fragment_kdl(&p));
}