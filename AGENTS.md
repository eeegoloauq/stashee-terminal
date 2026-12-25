# stashee-terminal

Native Linux terminal (Rust, GTK4, libadwaita, VTE) keeping related shells in named, tiled workflows. tmux owns persistent sessions. Internals: [docs/internals.md](docs/internals.md).

## Commands

```sh
cargo run -p stashee
cargo build --workspace
just check      # cargo fmt --all --check, clippy -D warnings, cargo test --workspace
just install    # release build and user-level install
```

All four must pass before finishing. No `unwrap()`/`expect()` outside tests; surface errors via toast or `tracing` log.

## Gotchas

- `stashee-core` stays UI-toolkit-independent. No Electron, Tauri, webviews, or custom terminal emulation.
- Binary is `stashee`; tmux is required at runtime. Fedora + GNOME/Wayland is the primary target.
- Stashing is on per workflow by default (`stash = false` for plain shells). Live tmux sessions are source of truth for local stashed panes; saved state holds ordering and SSH targets.
- Voice input is experimental and opt-in.
- `docs/SPEC.md` and `docs/ARCHITECTURE.md` are local private symlinks absent from other clones; update tracked `docs/internals.md` on structural/behavior changes.

## Release & Rollback

`just release VERSION NOTES.md` runs checks, bumps versions, commits, and creates an annotated `v*` tag; push commit and tag separately. Pushing the tag triggers GitHub packages/releases, AUR, and Forgejo republication. No automated rollback or post-release health check: pull bad artifacts, restore last known good package, publish a fixed version (never reuse a tag).

Planned work: `ROADMAP.md`.
