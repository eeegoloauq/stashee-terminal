//! The version is duplicated outside Cargo.toml (scripts/release.sh
//! keeps the copies in step); a release built from mismatched files
//! ships the wrong version to COPR or GNOME Software.

#![allow(clippy::unwrap_used)]

use std::path::Path;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn repo_file(path: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::read_to_string(root.join(path)).unwrap()
}

#[test]
fn copr_spec_version_matches_cargo() {
    let spec = repo_file("packaging/copr/stashee.spec");
    let version = spec
        .lines()
        .find_map(|line| line.strip_prefix("Version:"))
        .map(str::trim);
    assert_eq!(version, Some(VERSION));
}

#[test]
fn newest_metainfo_release_matches_cargo() {
    let metainfo = repo_file("crates/stashee/data/dev.stashee.Terminal.metainfo.xml");
    let newest = metainfo
        .split("<release version=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next());
    assert_eq!(newest, Some(VERSION));
}

#[test]
fn bundled_icons_exist_and_are_registered() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let gresource =
        std::fs::read_to_string(manifest_dir.join("data/resources.gresource.xml")).unwrap();
    let icons_dir = manifest_dir.join("data/icons");

    let mut checked = 0;
    for line in gresource.lines() {
        let Some(rest) = line.split(">scalable/actions/").nth(1) else {
            continue;
        };
        let Some(file) = rest.split("</file>").next() else {
            continue;
        };
        let path = icons_dir.join("scalable/actions").join(file);
        assert!(path.is_file(), "missing bundled icon: {}", path.display());
        checked += 1;
    }
    assert!(
        checked >= 17,
        "expected at least 17 bundled icons, found {checked}"
    );
}
