#!/usr/bin/env bash
# Remove incomplete cached libduckdb-sys source unpack directories.
#
# libduckdb-sys 1.20000.1 unpacks duckdb.tar.gz into
# `target/[<triple>/]duckdb-sources/<hash>/` and checks for a 0-byte `.complete`
# marker before atomically renaming a staging directory into place. When
# Swatinem/rust-cache restores a partial cache directory without `.complete`,
# `fs::rename(staging, source_dir)` fails with ENOTEMPTY (`DirectoryNotEmpty`).
#
# Pruning directories that lack `.complete` (plus any leftover `.duckdb-unpack-*`
# staging dirs) keeps complete cached unpacks intact while preventing build
# script panics on partial cache restores.

set -euo pipefail

shopt -s nullglob
for root in target/duckdb-sources target/*/duckdb-sources; do
    [ -d "${root}" ] || continue
    for dir in "${root}"/* "${root}"/.duckdb-unpack-*; do
        [ -d "${dir}" ] || continue
        case "$(basename "${dir}")" in
            .duckdb-unpack-*)
                rm -rf "${dir}"
                ;;
            *)
                if [ ! -f "${dir}/.complete" ]; then
                    rm -rf "${dir}"
                fi
                ;;
        esac
    done
done
