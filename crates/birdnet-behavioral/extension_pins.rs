//! Which DuckDB extension builds this workspace is willing to embed.
//!
//! The extensions are native code: `build.rs` bakes them into the binary with
//! `include_bytes!` and the runtime `LOAD`s them from a temp file into a
//! connection opened with `allow_unsigned_extensions` (an ad-hoc-path `LOAD`
//! bypasses DuckDB's own signature check; see `connection/mod.rs`). They used to
//! be fetched by an unchecked `curl` in four places — the release workflow, the
//! Dockerfile, CI and the upgrade test — and `build.rs` only checked that the
//! footer *parsed* and targeted the right engine, not that the bytes were the
//! ones intended. Whatever the CDN served that day was compiled into the
//! release and the image, with nothing recorded, and a failed download shipped a
//! build without ICU (the 0.13.1 fault: every dashboard empty for days).
//!
//! The models are pinned by sha256 and refused on mismatch; this is the same
//! discipline for the one other thing the project downloads and executes. The
//! build refuses to embed an extension whose digest is not in [`PINS`], and
//! refuses one whose digest differs from its pin.
//!
//! # Where builds get the files
//!
//! From the assets of this repository's `duckdb-extensions` release, through
//! `tools/ci/fetch-duckdb-extension.sh`, which reads the table below. Not from
//! DuckDB's registries: those serve only the newest build of an extension under
//! each `<engine version>/<platform>/` path, so when `behavioral` v0.12.0 replaced
//! v0.11.0 there on 2026-12-14, the pinned file was gone and `main` stopped
//! building with no commit to blame. The assets, decompressed, are the registry's
//! own signed files. Never replace or delete one: older commits still fetch it.
//!
//! # Updating
//!
//! When the bundled DuckDB version moves (the `duckdb` pin in the root
//! `Cargo.toml`), or a newer build is wanted. A new file in the registry is not
//! by itself a reason to do anything:
//!
//! 1. Download the new `.gz` for each platform in the table, and `gunzip -k` it:
//!    `https://community-extensions.duckdb.org/<engine version>/<platform>/behavioral.duckdb_extension.gz`.
//!    Not the `duckdb-behavioral` repository's release archives: the v0.12.0
//!    `linux_amd64` one is another build, unsigned.
//! 2. Check it is genuine: load it into a DuckDB of the *same version* with
//!    unsigned extensions disallowed (the default). The signature is verified
//!    against the keys built into that DuckDB, so this is the one step that is
//!    not just trusting the CDN. The `duckdb` crate this workspace links is such
//!    a DuckDB: `Connection::open_in_memory_with_flags(Config::default())`, then
//!    `LOAD '/path/to/<name>.duckdb_extension'` (the file must be called
//!    `<name>.duckdb_extension`, because DuckDB derives the entry point from the
//!    name). Only a build for the machine's own platform can be loaded; for the
//!    others the pin is trust-on-first-use, and says so below.
//! 3. Take `sha256sum` of the *decompressed* file, and the footer fields
//!    (`build.rs` prints them as `embedding <name> <version> (<abi> ABI, version
//!    target <target>, <platform>)`), and edit [`PINS`].
//! 4. Rename each `.gz` to
//!    `<name>-<extension version>-<platform>-<first 12 digits of the sha256>.duckdb_extension.gz`
//!    in an empty directory, and check the directory against the table:
//!    `DUCKDB_EXTENSION_MIRROR=file://<directory> tools/ci/fetch-duckdb-extension.sh --check`
//!    (a pin that did not move reports "could not fetch" unless its file is there too).
//! 5. Upload them **before** merging: `gh release upload duckdb-extensions <files>`,
//!    without `--clobber`. If an extension's dependencies or licence changed, upload
//!    the new licence texts under a new name as well.
//! 6. `tools/ci/fetch-duckdb-extension.sh --check` must now fetch every pin. CI runs
//!    the same command, so a pin whose file was not uploaded fails its pull request.
//!
//! # What was verified when these were pinned (2026-10-28, DuckDB v2.0.0)
//!
//! * `linux_amd64` `icu` (core-signed): loaded by the DuckDB 2.0.0 this workspace
//!   links, with unsigned extensions disallowed, which verifies the signature; a
//!   copy with one bit changed was refused. (Run from a throwaway test in this
//!   crate against freshly downloaded files whose digests equal the rows below.)
//! * `linux_amd64` `behavioral` v0.10.1 (community-signed): **not** checkable by a
//!   path `LOAD` on 2.0.0 — this engine and the official 2.0.0 Python wheel both
//!   refuse the genuine file as "signature … missing or invalid", because the
//!   community keys are trusted only for a build installed from the community
//!   repository. Checked instead by `INSTALL behavioral FROM community; LOAD
//!   behavioral` in the official wheel (`duckdb` 2.0.0, git revision `d54cbbe3df`)
//!   with a private extension directory: it loaded, and the installed file's
//!   sha256 equals the digest below and the file downloaded from the CDN.
//! * `linux_arm64` and `osx_arm64`: **not** loadable here (wrong platform), so
//!   their digests are what the registry served that day — trust on first use.
//!   They are still pinned, because a later change is then a visible failure.
//!
//! # Moved to `behavioral` v0.11.0 (2026-11-05)
//!
//! The community registry began serving v0.11.0 under the same `v2.0.0` path, and
//! CI's "Tests (x86_64)" job then refused the unpinned file, as this module is
//! meant to make it do. Checked as for v0.10.1: `INSTALL behavioral FROM community;
//! LOAD behavioral` in the official `duckdb` 2.0.0 wheel (git revision `d54cbbe3df`)
//! with a private extension directory loaded it, and the installed `linux_amd64`
//! file's sha256 equals the digest below and the file downloaded from the CDN. Its
//! footer reads `C_STRUCT / v0.11.0 / v1.2.0` on all three platforms the registry
//! serves: the same ABI and target as v0.10.1. The `linux_arm64` digest could not
//! be checked here (wrong platform) and is what the registry served that day: trust
//! on first use. The `osx_arm64` build of `behavioral` is not embedded and has no pin.
//!
//! The engine this was checked against reported `v2.0.0` only because
//! `.cargo/config.toml` set its version macros.
//!
//! # Moved to DuckDB v2.0.1 (2026-12-11)
//!
//! `libduckdb-sys` 1.20001.0 compiles DuckDB 2.0.1 (`8d78114e90`) and reports
//! `v2.0.1` natively in `pragma_version.cpp` (no `.cargo/config.toml` macro
//! override required). Verified on `linux_amd64`:
//! * `icu` v2.0.1 (core-signed): loaded into this workspace's DuckDB 2.0.1 with
//!   unsigned extensions disallowed (`CURRENT_DATE` evaluated); a copy with one
//!   bit flipped was refused for invalid signature.
//! * `behavioral` v0.11.0 (community-signed, `C_STRUCT / v1.2.0`): installed
//!   and loaded via `INSTALL behavioral FROM community; LOAD behavioral` into a
//!   private `extension_directory` with unsigned extensions disallowed; the
//!   installed file (`629,198` bytes) was byte-identical to the CDN download.
//! * `linux_arm64` (`behavioral`, `icu`) and `osx_arm64` (`icu`): wrong
//!   platform for local signature load; footers checked (`C_STRUCT / v0.11.0 /
//!   v1.2.0` and `CPP / v2.0.1 / v2.0.1`), digests pinned trust-on-first-use.
//!
//! # Moved to `behavioral` v0.12.0 (2026-12-14)
//!
//! The registry began serving v0.12.0 under the `v2.0.1` path, and every build
//! that embeds then refused it until these rows changed. Both Linux platforms
//! were verified natively with unsigned extensions disallowed in DuckDB 2.0.1:
//! * `linux_amd64` `behavioral` v0.12.0: installed and loaded via
//!   `INSTALL behavioral FROM community; LOAD behavioral`; installed bytes match
//!   the digest below.
//! * `linux_arm64` `behavioral` v0.12.0 and `icu` v2.0.1: installed and loaded
//!   natively on a Raspberry Pi 4B (`aarch64`) in DuckDB 2.0.1 with unsigned
//!   extensions disallowed (`behavioral_version() = '0.12.0'`, 1,810 registered
//!   overloads; `icu` 1-bit tamper refused); installed bytes match the digests
//!   below. Both `behavioral` footers read `C_STRUCT / v0.12.0 / v1.2.0`.
//! * Before the move, every query builder gave byte-identical output on the
//!   pinned v0.11.0 and on v0.12.0, on both synthetic detections (20,000 to
//!   500,000 rows, x86_64) and a live Raspberry Pi station's 4,448-row
//!   `analytics.duckdb` (`aarch64`).
//!
//! # Removed `icu` extension pins (2026-12-14)
//!
//! DuckDB's `icu` extension (~17–20 MB uncompressed, C++ ABI-locked to every
//! DuckDB patch release) was only loaded so `birdnet-timeseries` could write
//! `CURRENT_DATE` / `CURRENT_TIMESTAMP` in SQL. Those queries now anchor on
//! station-local `DATE` / `TIMESTAMP` literals from `birdnet-db::clock`
//! (matching SQLite's `localtime`), and `AnalyticsDb::open` disables DuckDB's
//! implicit `autoload_known_extensions` and `autoinstall_known_extensions`.
//! Only `behavioral` (stable `C_STRUCT v1.2.0` ABI) remains pinned and embedded.

/// One extension build the workspace may embed.
pub struct Pin {
    /// DuckDB's name for it: `behavioral`.
    pub name: &'static str,
    /// The extension's own version from its footer, e.g. `v0.10.1`.
    pub extension_version: &'static str,
    /// The version the engine checks: a DuckDB version for `CPP` extensions, a
    /// C API version for `C_STRUCT` ones (see `build.rs`).
    pub version_target: &'static str,
    /// Target platform, e.g. `linux_amd64`.
    pub platform: &'static str,
    /// Lower-case hex SHA-256 of the *decompressed* extension file.
    pub sha256: &'static str,
}

/// The builds this workspace will embed, each an asset of the `duckdb-extensions`
/// release; see the module header for how to add or replace one.
/// `tools/ci/fetch-duckdb-extension.sh` reads this table as text, one field a line.
pub const PINS: &[Pin] = &[
    Pin {
        name: "behavioral",
        extension_version: "v0.12.0",
        version_target: "v1.2.0",
        platform: "linux_amd64",
        sha256: "cfe1ba209e520f481371388f138a2cfec93bb55f66736d7e5a10ff1e105284fa",
    },
    Pin {
        name: "behavioral",
        extension_version: "v0.12.0",
        version_target: "v1.2.0",
        platform: "linux_arm64",
        sha256: "a8ae2f5a66da64fe7ec15f0355e3c4f75ad839d1a44d7bbb3e9958965359c87d",
    },
];

/// What [`check`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The bytes are exactly the pinned build.
    Pinned,
    /// A build is pinned for this name, version and platform, and these are not
    /// its bytes.
    Mismatch {
        /// The digest the pin names.
        expected: &'static str,
    },
    /// No pin names this build at all.
    Unpinned,
}

/// Whether an extension whose footer says `(name, extension_version,
/// version_target, platform)` and whose decompressed bytes hash to `sha256` is
/// one of the builds in [`PINS`].
#[must_use]
pub fn check(
    name: &str,
    extension_version: &str,
    version_target: &str,
    platform: &str,
    sha256: &str,
) -> Verdict {
    PINS.iter()
        .find(|p| {
            p.name == name
                && p.extension_version == extension_version
                && p.version_target == version_target
                && p.platform == platform
        })
        .map_or(Verdict::Unpinned, |p| {
            if p.sha256 == sha256 {
                Verdict::Pinned
            } else {
                Verdict::Mismatch { expected: p.sha256 }
            }
        })
}

#[cfg(test)]
mod tests {
    use super::{PINS, Verdict, check};

    /// A build the table names is accepted.
    #[test]
    fn every_pin_accepts_its_own_bytes() {
        for p in PINS {
            assert_eq!(
                check(
                    p.name,
                    p.extension_version,
                    p.version_target,
                    p.platform,
                    p.sha256
                ),
                Verdict::Pinned,
                "{} {} {}",
                p.name,
                p.extension_version,
                p.platform
            );
        }
    }

    /// The counterpart, and the point of the table: the same build with other
    /// bytes is a mismatch that names the digest it wanted, not "unpinned" and
    /// not accepted.
    #[test]
    fn the_same_build_with_other_bytes_is_refused() {
        let other = "0".repeat(64);
        for p in PINS {
            assert_eq!(
                check(
                    p.name,
                    p.extension_version,
                    p.version_target,
                    p.platform,
                    &other
                ),
                Verdict::Mismatch { expected: p.sha256 },
                "{} {}",
                p.name,
                p.platform
            );
        }
    }

    /// A build no pin names is neither accepted nor called a mismatch: a new
    /// extension version, platform or name is a different decision from a
    /// changed file, and the build script words them differently.
    #[test]
    fn a_build_nothing_names_is_unpinned() {
        let p = &PINS[0];
        let any = p.sha256;
        assert_eq!(
            check("behavioral", "v9.9.9", p.version_target, p.platform, any),
            Verdict::Unpinned
        );
        assert_eq!(
            check("behavioral", p.extension_version, "v9.9.9", p.platform, any),
            Verdict::Unpinned
        );
        assert_eq!(
            check(
                "behavioral",
                p.extension_version,
                p.version_target,
                "windows_amd64",
                any
            ),
            Verdict::Unpinned
        );
        assert_eq!(
            check(
                "not_an_extension",
                p.extension_version,
                p.version_target,
                p.platform,
                any
            ),
            Verdict::Unpinned
        );
    }

    /// Hand-edited tables rot in small ways: a digest pasted with a trailing
    /// newline, in upper case, or from the compressed file would otherwise only
    /// show up as a mismatch on the first build that tried to use it.
    #[test]
    fn the_table_is_well_formed() {
        for p in PINS {
            assert_eq!(
                p.sha256.len(),
                64,
                "{} {}: not a sha256",
                p.name,
                p.platform
            );
            assert!(
                p.sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "{} {}: digest must be lower-case hex",
                p.name,
                p.platform
            );
            assert!(
                p.extension_version.starts_with('v'),
                "{} {}",
                p.name,
                p.platform
            );
            assert!(
                p.version_target.starts_with('v'),
                "{} {}",
                p.name,
                p.platform
            );
        }
        let mut keys: Vec<_> = PINS
            .iter()
            .map(|p| (p.name, p.extension_version, p.version_target, p.platform))
            .collect();
        let before = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), before, "two pins name the same build");
        let mut digests: Vec<_> = PINS.iter().map(|p| p.sha256).collect();
        digests.sort_unstable();
        digests.dedup();
        assert_eq!(
            digests.len(),
            before,
            "two builds share a digest: a pasted row"
        );
    }
}
