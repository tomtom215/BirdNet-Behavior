# Releasing BirdNet-Behavior

This document is the release runbook. Follow it to cut a new version. Nothing
reads it mechanically, so when a workflow changes, read the section that names it.

## TL;DR — what a maintainer does

```bash
# 0. Refresh the lockfile and re-check advisories against the result.
#    Dependabot only proposes bumps for *declared* dependencies; the lockfile
#    is what actually ships, and it drifts silently. (Measured once: 150
#    packages behind, including rustls, hyper, aws-lc-rs and webpki-roots.)
#    NOTE: plain `cargo update`, NOT `cargo update --workspace` — the latter
#    restricts the relock to workspace members, so it refreshes no third-party
#    dependency, which is the entire point of this step. (It reports
#    "0 packages" only when the workspace versions have not moved; run right
#    after a version bump it relocks each member, which is step 1's job, not
#    this one. Observed with cargo 1.98.1.)
#    Read what it moved, and re-run the whole gate on the result, not just the
#    advisories: on 2026-10-20 `cargo update --dry-run` moved `ort` and `ort-sys`
#    from 2.0.0-rc.14 to 2.0.0-rc.15 (the inference engine itself, a release
#    candidate whose requirement is `^2.0.0-rc.14`, so every refresh takes the
#    newest candidate) and `tokio` from 1.53.3 to 1.54.0. The CI job `Inference
#    against the real model` is the one that tells you the new ort still runs the
#    model, and a refresh like this is easier to bisect on a pull request of its
#    own than inside the version bump.
cargo update
cargo deny check advisories        # or: cargo audit
cargo test --workspace --all-features
# 1. Bump the version + roll the changelog (on a branch, via PR).
#    Cargo.toml workspace.package.version = X.Y.Z
#    Cargo.toml [workspace.dependencies]: `version` of the eight `birdnet-*` entries
#                (release validate runs `cargo package --workspace` and fails if
#                they disagree with the crates' version)
#    CITATION.cff:  version + date-released   (release validate enforces this)
#    crates/birdnet-web/openapi.json: info.version  (release validate enforces this)
#    CHANGELOG.md: [Unreleased] -> ## [X.Y.Z] - YYYY-MM-DD  (+ fresh [Unreleased])
# 2. Get CI green on main.
# 3. Rehearse via the dry run — see below. It is the only workflow that builds the
#    aarch64-apple-darwin target (no pull-request job does); v0.18.0's first tag failed
#    there, after the rest of the release had passed.
# 4. Tag and push:
git checkout main && git pull origin main
git tag -a vX.Y.Z -m "Release vX.Y.Z"
git push origin vX.Y.Z
#    Tag and push — do NOT create the Release in the GitHub web UI. Publishing
#    a draft there creates the tag as a side effect, which triggers this same
#    workflow against a Release that already exists and already has a body.
#    That is how v0.16.0 shipped: the auto-generated notes were left in place
#    and the CHANGELOG body that should have replaced them was rejected.
# 5. Watch Actions, then verify the published artifacts (see "Verifying").
```

That single tag push drives everything else.

## Publishing to crates.io (the maintainer, not a workflow)

Nothing publishes to crates.io automatically, and the project has never been
published; the nine names (`birdnet-behavior` and the eight `birdnet-*` library
crates) were unclaimed on 2026-10-15. What is ready: every crate packages
(`cargo package --workspace`, run by the `crates are publishable` job and by
`validate`), every package is under 3 MB compressed (the largest is `birdnet-web`, 2.6 MiB;
`cargo package` reports it, and crates.io's limit is 10 MiB), the internal
dependencies carry versions, every tarball carries `LICENSE`, `LICENSE-UPSTREAM` and `NOTICE` and the
workspace `homepage` (`scripts/check-crate-licences.py` reads the tarballs in both
of those places), and `cargo package --workspace --no-default-features` also
*builds* all nine from their tarballs (it was run once; the bundled-DuckDB build
was not).

The licence files in the eight library crates are symlinks to the ones at the
repository root, so there is one copy to edit; `cargo package` archives the file a
link points at. A checkout that drops symlinks (`core.symlinks=false`, a zip
download) would package a 13-byte text file instead, which is why the check reads
the tarballs and not the tree.

To publish, after the tag is pushed and the release is verified, from the tagged
commit, with a crates.io token in `CARGO_REGISTRY_TOKEN`:

```bash
cargo publish --workspace --locked   # dependency order is worked out by cargo
```

**Not in one go: crates.io rate-limits *new* crates** to a burst of five and then
one more every ten minutes (`PublishNew` in `rust-lang/crates.io`'s
`src/rate_limiter.rs`: burst 5, refill 10 minutes; read there on 2026-10-20), and
these are nine new names. The sixth upload of a single `--workspace` run is
therefore refused (HTTP 429; not tried here, since nothing has been published).
Publish in two batches along the dependency layers, which `cargo metadata` gives as
five crates that depend on no other workspace crate and four that depend on them:

```bash
# batch 1: uses the whole burst
cargo publish --locked -p birdnet-core -p birdnet-db -p birdnet-behavioral \
    -p birdnet-timeseries -p birdnet-scheduler
# batch 2: wait until four tokens have refilled (about 40 minutes after batch 1)
cargo publish --locked -p birdnet-integrations -p birdnet-migrate -p birdnet-web \
    -p birdnet-behavior
```

Within a batch `cargo` publishes in dependency order. A crate that is refused is
simply not on the registry: name the missing ones with `-p` and run again once the
limit has refilled, rather than re-running a command that names crates already
uploaded (a published version cannot be uploaded twice).

Publishing cannot be undone (a version can only be yanked), so look first at what
it would do (`cargo publish --workspace --dry-run`) and at these:

- **The licence is CC BY-NC-SA 4.0**, which forbids commercial use. crates.io
  accepts the SPDX identifier; whether a non-commercial licence belongs on a
  registry that most consumers read as open source is yours to decide.
- **The library crates are internal.** Their READMEs say so and `STABILITY.md`
  promises nothing about their API; they are published only so the binary can be.
- **`cargo install birdnet-behavior --locked`, say so wherever it is documented.**
  `cargo install` ignores the `Cargo.lock` shipped in a crate unless `--locked` is
  passed, and `ort = "2.0.0-rc.14"` is the requirement `^2.0.0-rc.14`: a release candidate
  that accepts every later candidate (and 2.0.0 itself). Without `--locked` an
  install resolves to the newest `ort` of the day, which this project has not run,
  while the tarball's `Cargo.lock` names the one it has. The same is true of every
  other dependency, but `ort` is the one whose requirement reaches across
  pre-releases of the inference engine.
- **`cargo install birdnet-behavior` builds the bundled DuckDB** (minutes of C++)
  and downloads ONNX Runtime. A package build does not render the in-app manual
  (`build.rs` skips it: a build script may not write into the registry source), so
  `/help` shows its "docs unavailable" panel until `BNB_HELP_DIR` points at a
  rendered copy such as a release archive's `help/`. It also does not embed the
  `behavioral` DuckDB extension (the release workflow fetches it and sets
  `BIRDNET_BUNDLED_EXTENSION_FILE`; a package build has no such file), so
  behavioral queries `INSTALL behavioral FROM community` into `duckdb-extensions/`
  beside the database on first start (time-series queries need no extension).
  `README.md` says this to the reader; `--doctor` still describes the extension as
  "embedded in release binaries" on such a build.
- **docs.rs** builds the two crates whose default features pull in the bundled
  engine without it (`no-default-features` in their `[package.metadata.docs.rs]`);
  that was reasoned from docs.rs's offline builds, not tried (one part was read:
  `ort-sys`'s build script returns early when `DOCS_RS` is set, in
  `build/main.rs`). Those two crates, and `birdnet-behavioral` and
  `birdnet-timeseries`, whose `analytics` feature is off by default, therefore
  show a reduced API there. Each library crate's
  `documentation` is `https://docs.rs/<name>`, the binary's is the operator manual,
  and all nine share the manual as `homepage`.
- **`birdnet-core`'s tarball contains the bird-name table** (`data/l18n/`:
  `species_names.tsv`, `SOURCES.tsv` and a README; no other tarball does, the binary
  gets it through the `birdnet-core` dependency). Its provenance and the open
  question about some of the names are in that README and in `docs/HANDOFF.md`.

## When ONNX Runtime, DuckDB or htmx moves

`THIRD_PARTY_LICENSES.txt` carries the licence texts the binary's third-party
code requires, and release archives and the image ship it with `NOTICE`. It is
generated (`python3 scripts/gen-third-party-licenses.py`, after
`cargo fetch --locked`) from `Cargo.lock` and from the directories in
`third_party/`, which are named for the version they belong to. The `third-party
licence notices` job and the release `validate` job fail when the committed file
is stale, when any package's licence text cannot be found, or when the
ONNX Runtime, DuckDB or htmx the build links is not the version a
`third_party/` directory is for. `third_party/README.md` says how to replace one.
A new or removed dependency needs only a regeneration.

## When DuckDB or an extension moves

The `duckdb` pin in the root `Cargo.toml` decides which engine ships, and the
`behavioral` extension embedded in the binary must be the build made for it
(DuckDB's `icu` extension is no longer used or embedded).
`crates/birdnet-behavioral/extension_pins.rs` is the one place that names
those builds: it pins the sha256 of each, `build.rs` refuses to embed any other, and
`tools/ci/fetch-duckdb-extension.sh` (which CI, the release, the upgrade test and the
`Dockerfile` all call) fetches exactly those files from this repository's
`duckdb-extensions` release. DuckDB's registries are not used by a build: they keep only
the newest file. `third_party/duckdb-<version>/` and its
README table follow the engine too (`scripts/gen-third-party-licenses.py` derives the
version from the crate's middle component, `20001` being 2.0.1). Update them together:

1. Change the `duckdb` pin.
2. Ask the engine its own name: `SELECT version()` must print the release (`v2.0.1`),
   with no `-dev` suffix (`the_engine_names_itself_as_a_release` checks the exact
   string; `libduckdb-sys` 1.20001.0 sets `DUCKDB_VERSION` natively in
   `pragma_version.cpp`).
3. Download each `behavioral` build and check it is genuine, with unsigned extensions
   disallowed (the default). Because DuckDB trusts the community keys only for a build
   installed from the community repository, install it with a private
   `extension_directory` — `INSTALL behavioral FROM community; LOAD behavioral` — and
   compare the sha256 of the installed file with the download's. Replace the rows in
   `extension_pins.rs` and upload the files to the `duckdb-extensions` release before
   merging; its header gives the steps and says which platforms could and could not be
   checked.
4. `cargo test -p birdnet-behavioral --all-features --lib extension_pins`, then
   a build with `BIRDNET_BUNDLED_EXTENSION_FILE` set to the new file and
   `BIRDNET_REQUIRE_LIVE_EXTENSION=1`. A file the table does not name stops the build.

Release and Docker builds fail when the extension cannot be fetched; the Docker
build takes `--build-arg BEHAVIORAL_EXTENSION_OPTIONAL=1` to build without it.

## What each workflow emits

Pushing a `vX.Y.Z` tag triggers **three** workflows in parallel (two for a
pre-release tag: `docs.yml` matches stable `v[0-9]+.[0-9]+.[0-9]+` tags only).
Both `docker.yml` and `docs.yml` deliberately trigger on `push: tags:` rather
than `release: types: [published]`: `release.yml` creates the GitHub Release
using `github.token` (`GITHUB_TOKEN`), and GitHub Actions suppresses downstream
`release` workflow runs from actions taken with `GITHUB_TOKEN` (guarded by
`scripts/check-ci-config.py`):

### `release.yml` — binaries, SBOM, attestation, GitHub Release

```
validate ─┬─► ci (fmt, clippy, test, doc, msrv; read-only CI caches) ──────────────────┐
          ├─► manual (render & compress /help once) ─┬─► build-x86_64 ─┬─► upgrade ────┼─► github-release ─► verify-release
          │                                          │                 ├─► package ────┘   (tag push only)   (tag push only)
          │                                          └─► build (arm64) ┘
          └─► upgrade-sources ─────────────────────────────────────────► upgrade
```

`ci`, `manual` + `build-x86_64` + `build` run in parallel once `validate` passes,
and `upgrade` starts as soon as `build-x86_64` finishes rather than waiting on
`aarch64` or macOS. `package` (SLSA attestation) requires `ci` + all builds, and
`github-release` needs `ci`, `package`, **and every `upgrade` row**, so a release
that fails quality checks or cannot be updated to is never attested or published.

| Job | Emits |
|-----|-------|
| `validate` | Confirms the tag is valid semver (see "Tag form" below the table) and that four files agree with it: `Cargo.toml` `workspace.package.version`, `CITATION.cff` `version` (the step also tells you to bump `date-released`), `crates/birdnet-web/openapi.json` `info.version`, and a non-empty `## [X.Y.Z] - YYYY-MM-DD` section in `CHANGELOG.md` (the heading must carry its date). On a tag push it also requires the tag to be **annotated** (`git tag -a`; a lightweight tag is refused) and its commit to be in the default branch's history. Detects `-pre` suffixes and marks the release as a pre-release. It also checks, before any build starts, that `Cargo.lock` is in step with the manifests (`cargo update --workspace --locked`), that every crate packages for crates.io (`cargo package --workspace --locked --no-verify`) with `LICENSE`, `LICENSE-UPSTREAM` and `NOTICE` in each tarball, and that `THIRD_PARTY_LICENSES.txt` is current. Also reports the `CHANGELOG` section's size and warns, without failing, when it is large enough to be truncated in the Release body. |
| `manual` | Renders the operator manual once with `mdbook` (pinned to match `mdbook-driver` in `Cargo.lock`), link-checks it with `scripts/check-book-links.py`, downscales/compresses its PNG screenshots once (`mogrify` + `pngquant`), and passes the tree to every build target (including macOS) so all tarballs ship identical compact `/help` docs. |
| `ci` | Full quality gate running in parallel with the release builds (reusing `main`'s CI caches read-only): `fmt`, `clippy -D warnings`, `test` (`cargo nextest` + doctests), Rustdoc (`-D warnings`, private intra-doc links), and an MSRV (Rust 1.99) check. |
| `build-x86_64` & `build` | A release binary per target (`x86_64-unknown-linux-gnu` in `build-x86_64` so `upgrade` can start immediately; `aarch64-unknown-linux-gnu` and `aarch64-apple-darwin` in `build`), built with **`--features analytics`** (DuckDB statically linked in and on by default, in `<database>.duckdb` beside the SQLite file; `--analytics-db ""` turns it off). Stripped, staged with the pre-rendered `help/` manual, and archived as `.tar.gz`. |
| `package` | Combined `SHA256SUMS`; a CycloneDX 1.5 SBOM (JSON + XML); and a **SLSA build-provenance attestation** over the archives, the SBOMs, `install.sh`, `uninstall.sh` and `SHA256SUMS`, signed via GitHub OIDC (only after `ci` and all builds succeed). |
| `upgrade-sources` | Picks the four newest published releases older than this one (`scripts/upgrade-sources.sh`: not drafts, not pre-releases, and only those that carry `install.sh`, `SHA256SUMS` and an x86_64 archive) as the rows of `upgrade`. Fails if there is none. |
| `upgrade` | One row per release picked (`Upgrade from vA.B.C`, `fail-fast: false` so every row reports): starts as soon as `build-x86_64` completes; installs each published release under real systemd, records detections, updates in place to **this build's** x86_64 archive, then rolls back with the command the update printed (`installer/test/upgrade-e2e.sh`). 0.17.0 was published without this check and broke stations that updated in place. |
| `github-release` | Needs `ci`, `package`, and every `upgrade` row. Assembles and size-checks the release body from the extracted `CHANGELOG` section plus install, Docker, verify and (for a stable release) documentation notes (linking `/vX.Y.Z/`, truncated at a `###` boundary under GitHub's 125,000-character limit). Creates the GitHub Release as a **draft** (`--draft --verify-tag`) idempotently, uploads all archives, `SHA256SUMS`, `install.sh`, `uninstall.sh` and SBOMs with `--clobber`, and then publishes atomically with `gh release edit --draft=false` so `/releases/latest` and release notifications never observe a release with missing assets or placeholder notes. |
| `verify-release` | Reads the published Release back and refuses to call it done unless it is usable: not a draft, body not still the pre-upload placeholder, and every file the published `SHA256SUMS` names downloadable **unauthenticated** from the public URL and matching its checksum, and each of them (and `SHA256SUMS`) carrying a valid build-provenance attestation from this repository (`gh attestation verify`). Driven by the manifest, not a hard-coded list, so a new build target is covered as soon as it joins the matrix. |

**Tag form.** A release tag is `vX.Y.Z`, or `vX.Y.Z-<suffix>` for a pre-release.
`validate`'s regex also accepts SemVer *build metadata* (`1.2.3-rc.1+b5`), but the
image workflow's gate (`scripts/check-release-tag.sh`) does not, and a Docker tag
cannot contain `+`: such a tag would publish a GitHub Release with archives and no
image. (Read from the two regular expressions, which accept and refuse it as
described, and from the tag filters, which as GitHub defines them let a `+` reach
`release.yml` only after a `-suffix`; no such tag was pushed.) Do not put build
metadata in a release tag.

**Build targets** (three — there is no armv7 and no musl):

| Target | Platform | Built |
|--------|----------|-------|
| `aarch64-unknown-linux-gnu` | Raspberry Pi 4 / 5 / 400, ARM64 Linux | cross, on the x86_64 runner via the native GCC 13 aarch64 toolchain |
| `x86_64-unknown-linux-gnu` | Standard 64-bit Linux | native |
| `aarch64-apple-darwin` | macOS on Apple Silicon | native, on the `macos-15` runner (`macos-14` was retired on 2026-11-02) |

We build on Ubuntu 24.04 (GCC 13, **glibc 2.39**) because pyke's prebuilt
ONNX Runtime needs glibc ≥ 2.38 and a GCC ≥ 13 libstdc++. We do **not**
use `cargo-zigbuild`: Zig's `-lstdc++` does not provide the full GNU
cxx11-ABI symbol set the pyke archives reference. Consequence: the
binaries require **glibc ≥ 2.39 at runtime** (Pi OS Trixie / Debian 13 /
Ubuntu 24.04). Pi OS **Bookworm** (glibc 2.36) is unsupported by the
native binary — those users should run the Docker image.

`armv7-unknown-linux-gnueabihf` is intentionally omitted: `ort` ships no
prebuilt ONNX Runtime for armv7. Pi 3 / Pi Zero 2 W users should run the
64-bit Pi OS and use the aarch64 binary.

### `docker.yml` — multi-arch container images

Builds a **single image** (DuckDB analytics compiled in, matching the
binaries — no separate `-analytics` tag) for **linux/amd64** and
**linux/arm64**, each natively on a matching runner (no QEMU), pushes by
digest, then merges to one multi-arch manifest tagged
`X.Y.Z` / `X.Y` / `X` / `latest` (and `edge` on `main`, `sha-<rev>` always).
The manifest is **signed with keyless cosign** (GitHub OIDC → Fulcio +
Rekor), with buildx `provenance` and `sbom` attestations attached.

A tag push first passes `scripts/check-release-tag.sh` (an exact `vX.Y.Z` or
`vX.Y.Z-pre.N`, a `Cargo.toml` that agrees, a commit on the default branch), because
this workflow runs beside `release.yml`, not after it, and its tag glob also matches
`v1.2.3foo`. `latest` is never applied to a pre-release tag. A manual run
(`workflow_dispatch`) **builds only** unless you tick *Push*, because a push from a
branch is signed with that branch's identity and verifies against the documented
recipe.

### `docs.yml` — the versioned manual on GitHub Pages

Rebuilds the whole site on every run with `scripts/build-versioned-docs.sh`: the
root is the latest stable release's manual, which is also kept at `/vX.Y.Z/`;
earlier versioned releases are rebuilt beside it, each from its own tag; and
`/dev/` is `origin/main` (a pull request's run builds the pull request's own tree
instead, to gate it, and deploys nothing). Every tree is link-checked. Only
`/dev/` pages carry "Suggest an edit": a release cannot be edited, and a link to a
page later renamed on `main` would fail the link check for an unrelated reason. A
stable release's GitHub Release body links its own `/vX.Y.Z/`. Nothing to do by
hand — see "What is NOT automated" for what this means for a docs fix.

What "a manual per release" does and does not promise today:

- **It does not wait for the release.** `docs.yml` is triggered by the stable tag
  push itself, not by `release.yml`. Two things are refused first, by
  `scripts/check-release-tag.sh` (the gate `docker.yml` also applies): a tag on a
  commit that is not on `main`, and a tag whose `Cargo.toml` names another version.
  What is *not* refused is a tag that `validate` rejects for another reason (an
  unannotated tag, a missing changelog heading) or whose build, upgrade or publish
  jobs later fail: that tag still moves the site root to its manual. To take it
  back, delete the tag and run *Docs* from the Actions tab: the site is rebuilt
  from the tags that exist.
- **The built site is loaded in a browser before it deploys.**
  `scripts/check-docs-site.mjs` checks the version switcher on the root, on every
  version and on `/dev/`, each page's banner, switching between versions, the 404
  page for an unknown version, search results, and the phone menu bar. It was
  watched failing against the switcher assets from before it existed.
- **It is rebuilt, not archived.** Every run re-renders every release from its
  tag with today's tooling: the mdBook version pinned in `docs.yml`, the version
  switcher and accessibility assets, and `check-book-links.py` from the checkout.
  A page's words are the tag's; how it renders, and whether it passes the link
  check, are today's. A tooling change that an old tag's pages fail makes *every*
  deploy fail, and a tag cannot be edited: fix the tooling, or raise
  `FIRST_VERSIONED_RELEASE` in the script to drop that version from the site.
- **Pre-releases have no manual.** A `vX.Y.Z-rc.N` tag neither triggers
  `docs.yml` nor is rendered by it, and its Release body carries no docs link.
  Nothing before `v0.17.1` is versioned (those binaries' own `/help` is their
  manual).
- **A mistake in a released manual stays there.** It is fixed in `/dev/` at once
  and at the root with the next release; correcting `/vX.Y.Z/` itself means a new
  patch release.

## The shared model release (`models-v3.0.1`)

The BirdNET+ V3.0.1 Global 12K models (FP16 ~174 MB, pruned FP16 ~72 MB, labels
CSV ~8 MB) and BirdNET+ Geomodel V4.0 Global 17K occurrence filters (FP16
~19 MB, INT8 ~9.9 MB, labels ~852 KB) are **not** attached to each app release.
They are mirrored into one stable, arch-independent GitHub release —
`models-v3.0.1` — that stations fetch from first once mirrored
(`birdnet-behavior --install-model birdnet-v3`, which `install.sh`, the macOS
installer and the Docker entrypoint all run), falling back to Zenodo record
24362980 and [`birdnet-team/geomodel`](https://github.com/birdnet-team/geomodel)
v4.0 when a mirror asset is absent or unreachable. The models are identical
across app versions, so they are uploaded **once**, not re-pushed per patch
(which also keeps each app release lean and provenance focused on the binaries).
(The earlier `models-v3.0-preview3` release stays published for stations still
pinned to V3.0 preview 3.)

Publish or refresh `models-v3.0.1` with the **`publish-model.yml`** workflow
(Actions → *Publish model release* → *Run workflow*, `classifier: birdnet-v3`).
Its `birdnet-v3` job reads every URL, asset name, and SHA-256 directly from
`crates/birdnet-integrations/src/model_catalog.rs` through
`installer/catalogue-field.sh`, downloads all six model/label assets plus the
upstream Apache-2.0 license and acceptable-use notices from Zenodo (`24362980`)
and `birdnet-team/geomodel` (`v4.0`), verifies every SHA-256 against the
catalogue, writes `SHA256SUMS`, attaches a SLSA build-provenance attestation,
and creates or updates the release idempotently (marked non-latest so it never
shadows the app release's *Latest* badge).

When onboarding a new model release tag (such as `models-v3.0.1`):

1. Keep `mirror_urls: &[]` / `labels_mirror_urls: &[]` in `model_catalog.rs`
   until the GitHub release exists (so installs never waste retries on 404s).
2. Dispatch `publish-model.yml` (`classifier: birdnet-v3`, blank `tag` defaults
   to `models-v3.0.1`) and verify the uploaded assets match the catalogue
   digests and sizes.
3. Populate `mirror_urls` and `labels_mirror_urls` for `birdnet-v3`,
   `birdnet-v3-pruned`, `birdnet-v3-geomodel`, and `birdnet-v3-geomodel-int8`
   in `model_catalog.rs` so stations try the GitHub mirror before Zenodo.

Run it again only when a model file or its pinned checksums change: change the
entry in the catalogue first (digest, size, URLs, and the test that pins them),
then dispatch the workflow.

Every model has an ordered list of origins and they degrade the same way: the
binary tries each origin in turn, resumes a transfer that dropped, gives up on
one that sends nothing for the stall timeout, and makes three rounds 30 and 90 s
apart (`BIRDNET_MODEL_RETRY_WAITS`). What happens when every round fails
depends on the file:

| Asset | Origins, in order | If every origin fails |
|---|---|---|
| Classifier + labels | this release, then Zenodo (V3.0) or Hugging Face (V2.4) | the install **finishes** and exits **75**, saying last and loudly that the station is not detecting and how to install the model; the container starts anyway and says the same |
| Occurrence filter (+ labels) | this release, then `birdnet-team/geomodel` (V3.0) or `raw.githubusercontent.com` (V2.4) | the install **continues** with a warning; occurrence filtering is off, `--doctor` says so, and the next `update`, `repair` or container start tries again |

## The V2.4 mirror (`models-v2.4`)

BirdNET V2.4 and its range filter v2 are installed by the binary
(`birdnet-behavior --install-model birdnet-v24`, `birdnet-v24-range-v2`), which
fetches each from this project's `models-v2.4` release first and from the
upstream file pinned in `crates/birdnet-integrations/src/model_catalog.rs`
second: Hugging Face for the model, `raw.githubusercontent.com` for the range
filter. The **`publish-model.yml`** workflow with `classifier` set to
`birdnet-v24` copies both into that release. It downloads from the pinned
upstream URLs, **fails unless sha256 and byte count match the catalogue**,
writes `SHA256SUMS`, attaches a SLSA attestation and creates or updates the
release (non-latest). The labels are not mirrored: the binary carries
BirdNET-Pi's English names for V2.4's classes.

It was run once, on 2026-10-20, from a feature branch; its assets were read on
2026-11-25 and match the catalogue. Re-run the workflow from `main` once the
branch that carries the `classifier` input has merged, so the attestation names
`main`, and again only when a pinned digest in the catalogue changes.

## Perch v2's release: `models-perch-v2`

`--install-model perch-v2` fetches the ONNX conversion from this project's
`models-perch-v2` release first (published 2026-11-26 by the `perch-v2` choice
of "Publish model release"), then from `huggingface.co/justinchuby/Perch-onnx`
at a pinned revision; its labels are compiled into the binary. Both origins are
held to the catalogue's sha256 and size. What the release holds, and what is
established about the licences, is in `docs/book/admin/classifiers.md` ("Where
the files come from"). Run the job again only if the pinned file changes.

## Rehearsing a release (dry run)

`release.yml` has a `workflow_dispatch` entry. Triggering it from the
Actions tab runs `validate → ci → build → package` exactly as a real
release — including the **DuckDB analytics cross-build** and the SBOM — and the
`upgrade-sources` and `upgrade` jobs too, so every `Upgrade from vA.B.C` row runs
against the build it just made. It **skips the SLSA attestation (a published claim),
`github-release` and `verify-release`, so nothing is published**. Use it to prove a
release will build cleanly, and can be updated to, before tagging (especially after
dependency bumps or toolchain changes).

- Leave the `version` input blank to rehearse the current
  `Cargo.toml` version, or set it (e.g. `0.2.0`) to rehearse a specific
  one. `validate` still checks `Cargo.toml`, `CITATION.cff`, `openapi.json`
  and `CHANGELOG.md`, so a dry run catches a forgotten bump in any of the
  four, or a missing changelog entry, too.

## Pre-release checklist

Copy-paste this into the release PR or issue and tick it off:

```text
[ ] workspace.package.version in Cargo.toml bumped to X.Y.Z
[ ] CITATION.cff: version bumped to X.Y.Z and date-released set to the
    release date  (gated by release validate — the tag fails without it)
[ ] crates/birdnet-web/openapi.json: info.version bumped to X.Y.Z  (gated by release validate)
    (a test asserts it tracks CARGO_PKG_VERSION, so a missed bump fails
     the suite rather than shipping a spec that lies about its version)
[ ] docs/book/reference/api.md: the sample /api/v2/health response
[ ] Cargo.lock refreshed (cargo update — NOT --workspace, see the TL;DR)
[ ] Cargo.lock's own workspace entries moved to X.Y.Z. `cargo update --workspace`
    does exactly this and nothing else — useful for a patch release that should
    not carry a dependency refresh. Confirm the diff is only the member version
    lines before committing.
[ ] CHANGELOG.md: [Unreleased] rolled into ## [X.Y.Z] - YYYY-MM-DD
[ ] CHANGELOG.md: the new section is under about 119,000 bytes (`validate` warns above
    120,000). Over that, `github-release` keeps whole `###` sections that fit and
    drops the rest behind a link: simulated on 2026-10-21 with the then-136,654-byte
    Unreleased section, it kept `### Added`, `### Changed` and `### Fixed`
    (116,868 bytes) and cut `### Security`, the section a reader most needs.
    Trim, or order the sections so the one that must be read comes first.
[ ] CHANGELOG.md: fresh empty [Unreleased] section added
[ ] CHANGELOG.md: link references at the foot updated
[ ] Local gate: cargo fmt --check --all
[ ] Local gate: cargo clippy --workspace --all-targets -- -D warnings
[ ] Local gate: cargo test --workspace
[ ] Local gate: RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items
[ ] Version-bump PR merged to main; CI green on the merge commit
[ ] Dry run (workflow_dispatch on release.yml) is green, including every
    `Upgrade from vA.B.C` row: each installs a published release under real
    systemd, records detections, updates in place to this build, and rolls
    back with the command the update printed. The release does not publish
    without them.
[ ] git tag -a vX.Y.Z -m "Release vX.Y.Z" && git push origin vX.Y.Z
[ ] `verify-release` green (it downloads and checksum-verifies every published
    asset over the public URL; a red one means the Release is not installable)
[ ] Post-publish verification done (Docker, attestation, SBOM)
```

## Verifying a published release

```bash
# Checksums
sha256sum -c SHA256SUMS --ignore-missing

# SLSA build provenance on a binary archive, and on the scripts and the
# checksum manifest (releases after the one that introduced this check)
gh attestation verify \
  --repo tomtom215/BirdNet-Behavior \
  birdnet-behavior-X.Y.Z-aarch64-unknown-linux-gnu.tar.gz
gh attestation verify --repo tomtom215/BirdNet-Behavior install.sh

# Docker image signature (keyless cosign)
cosign verify \
  --certificate-identity-regexp '^https://github.com/tomtom215/BirdNet-Behavior/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  ghcr.io/tomtom215/birdnet-behavior:X.Y.Z
```

## Pre-releases

Tags of the form `vX.Y.Z-<suffix>` (e.g. `v0.2.0-rc.1`) are detected by
`validate`, which marks the GitHub Release as a pre-release. Docker still
publishes versioned tags for them but does **not** move `latest`.

## What is NOT automated

These are deliberate manual / out-of-scope steps — know them so a release
isn't half-done:

- **Version bump + changelog roll.** `validate` *checks* that
  `Cargo.toml`, `CITATION.cff`, `openapi.json` and `CHANGELOG.md` match
  the tag, but you make the edits (see the checklist). There is no auto-bump.
- **Tag creation/push.** The pipeline is tag-triggered; creating and
  pushing the tag is the manual "go" action.
- **Nothing for the docs.** The manual is versioned and needs no release step
  of its own: pushing a stable tag triggers `docs.yml`, which rebuilds the whole
  site with `scripts/build-versioned-docs.sh` — the root becomes the new
  release's manual, it is also kept at `/vX.Y.Z/`, earlier releases (from
  `v0.17.1`, the first versioned one) stay at theirs, and `main` is at `/dev/`
  (built from `origin/main`, also on a tag run). Each version is rendered from its
  own tag and link-checked. A docs fix merged after a release reaches `/dev/` at
  once and the root at the next release; to correct a released manual, cut a patch
  release. The in-app `/help/*` tree is always the manual for the binary serving
  it, so it needs no versioning. What this does and does not guarantee is listed
  under `docs.yml` above — chiefly that it runs whether or not the release
  succeeds.
- **Crates.io publishing.** No workflow publishes to crates.io; it is the
  maintainer's manual step, in two batches, described under "Publishing to
  crates.io" above. `validate` and `crates are publishable` only prove that the
  nine crates would package, with their licence files.
- **The shared model release.** `publish-model.yml` is a manual, one-shot
  workflow run per *model* version, not per app release — see "The shared model
  release" above. A normal app release never touches it.

## Troubleshooting

- **`validate` fails: "version does not match tag".**
  `workspace.package.version` must equal the tag minus the leading `v`.
  Fix the commit, re-tag.
- **`validate` fails: "no CHANGELOG entry" / "empty release notes".**
  Add a non-empty `## [X.Y.Z]` heading to `CHANGELOG.md` and re-push.
- **`build` fails on the aarch64 analytics link.** The bundled libduckdb
  is a large C++ static archive; the cross build links it on the 16 GB
  x86_64 runner. If it regresses, rehearse with the dry run and, if
  needed, fall back to building aarch64 natively on `ubuntu-24.04-arm`
  (as `docker.yml` does) — at the cost of relaxing LTO to fit the 8 GB
  arm runner.
- **The release already exists and needs regenerating.** Delete the
  GitHub Release (keep the tag), then re-run the workflow from the
  Actions tab. `github-release` is idempotent and re-creates it.
- **Docs didn't update after merging a docs change.** A merged change
  appears under `/dev/`, not at the root — the root is the latest release. If
  `/dev/` is stale too, check the `docs.yml` run on `main`; Pages must be
  enabled (Settings → Pages → Source: GitHub Actions) once for the repo.
