#!/usr/bin/env bash
# Write the Debian changelog cargo-deb packages, gzipped, for the workspace
# version. Run it before `cargo deb -p m6`.
#
# The changelog must name the version cargo-deb builds, which is the workspace
# version, so the file is written here rather than committed: a committed file
# hardcodes one version and drifts on the next release. The file lands at
# target/m6-deb/changelog.gz, the path m6/Cargo.toml declares as an asset, or at
# the path given as the one argument.
#
# This is a shell script, not a workspace binary, because the version-flag gate
# (m6-core/tests/version_flag.rs) runs every workspace binary and asserts it
# answers --version and --version-full. A build tool is not a product binary,
# so it lives beside the other build tools in tools/.
set -euo pipefail

cd "$(dirname "$0")/.."

out=${1:-target/m6-deb/changelog.gz}

# The workspace version, from the one [workspace.package] version line in the
# root manifest. cargo metadata would answer the same question, but this needs
# only sed and runs on a machine that never installed jq.
version=$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)"/\1/p' Cargo.toml)
if [ -z "$version" ]; then
    echo "gen-deb-changelog: no workspace version in Cargo.toml" >&2
    exit 1
fi

mkdir -p "$(dirname "$out")"
{
    printf 'm6 (%s) unstable; urgency=medium\n\n' "$version"
    printf '  * The Debian package: the eight applications, their systemd template units,\n'
    printf '    the m6 group and one system user per serving daemon, the shared /etc/m6\n'
    printf '    and /run/m6 directories and the example configs under /usr/share/m6.\n'
    printf '    The version is the workspace version with no Debian revision.\n\n'
    printf ' -- Matthew P. Grosvenor <mgrosvenor@users.noreply.github.com>  %s\n' "$(date -R)"
} | gzip -9 -n -f > "$out"
