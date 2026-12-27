//! Compiles the bundled Material Symbols SVG icons into a GResource
//! embedded in the `stashee` binary.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest_dir = match std::env::var_os("CARGO_MANIFEST_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => panic!("CARGO_MANIFEST_DIR is not set"),
    };
    let out_dir = match std::env::var_os("OUT_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => panic!("OUT_DIR is not set"),
    };

    let data_dir = manifest_dir.join("data");
    let icons_dir = data_dir.join("icons");
    let xml = data_dir.join("resources.gresource.xml");
    let target = out_dir.join("stashee.gresource");

    println!("cargo:rerun-if-changed={}", xml.display());
    println!(
        "cargo:rerun-if-changed={}",
        icons_dir.join("scalable/actions").display()
    );

    let status = match Command::new("glib-compile-resources")
        .arg("--sourcedir")
        .arg(&icons_dir)
        .arg("--target")
        .arg(&target)
        .arg(&xml)
        .status()
    {
        Ok(status) => status,
        Err(err) => panic!("failed to run glib-compile-resources: {err}"),
    };
    if !status.success() {
        panic!("glib-compile-resources exited with {status}");
    }
}
