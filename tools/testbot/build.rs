//! The release number from release.toml (CROSSCOM_RELEASE): the bots sign in as that release's
//! game client, which servers check.

include!("../../build/release.rs");

fn main() {
    release();
}
