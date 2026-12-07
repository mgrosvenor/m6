//! The `m6` Debian package.
//!
//! This crate is a packaging crate and has no code. It is the workspace member
//! that cargo-deb reads to build the one `.deb` that ships the eight m6
//! application binaries, their systemd template units, the `m6` group, one
//! system user per serving daemon, the shared `/etc/m6` and `/run/m6`
//! directories, and example configs under `/usr/share/m6/examples`.
//!
//! The installed layout, the install and upgrade steps, and the reasons for
//! one package rather than one per application are in `docs/m6-install.md`.
