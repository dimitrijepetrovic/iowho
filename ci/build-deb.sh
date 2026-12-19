#!/bin/sh
# Build the iowho .deb into build/ from the committed tree.
#
#   ci/build-deb.sh            # snapshot version: <Cargo version>+git<commit time UTC>.<short sha>[.b<BUILD_NUMBER>]
#   VERSION=1.2.3 ci/build-deb.sh
#
# A binary package assembled with dpkg-deb rather than a Debian source package:
# dh-cargo wants every crate vendored as a Debian package, which this project's
# dependency tree is not. The binary is built with the pinned toolchain
# (rust-toolchain.toml) on the release the package targets, dependencies come
# from Cargo.lock (--locked), and dpkg-shlibdeps derives Depends from what the
# binary actually links. lintian runs at the end and fails the build on errors.
set -eu

cd "$(dirname "$0")/.."
root=$(pwd)
out=$root/build
pkg=iowho

cargo_version=$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -n1)
if [ -z "${VERSION:-}" ]; then
    # The commit time comes first, so later commits always sort higher for
    # apt. Jenkins' BUILD_NUMBER is appended because Nexus refuses to replace a
    # published version: rebuilding the same commit then publishes a new,
    # higher version (dpkg compares the digits numerically, so .b10 > .b9).
    ts=$(TZ=UTC git log -1 --date=format-local:%Y%m%d%H%M%S --format=%cd HEAD)
    sha=$(git rev-parse --short=7 HEAD)
    VERSION="${cargo_version}+git${ts}.${sha}${BUILD_NUMBER:+.b$BUILD_NUMBER}"
fi
arch=$(dpkg --print-architecture)
# From Cargo.toml's authors, not the commit: a merge made in the Gogs web UI is
# authored with the account's local address, which lintian rejects
# (bogus-mail-host). MAINTAINER=... overrides it.
maintainer=${MAINTAINER:-$(sed -n 's/^authors *= *\[ *"\([^"]*\)".*/\1/p' Cargo.toml | head -n1)}
[ -n "$maintainer" ] || { echo "no maintainer: set authors in Cargo.toml or MAINTAINER" >&2; exit 1; }
date_rfc=$(TZ=UTC git log -1 --date=format-local:'%a, %d %b %Y %H:%M:%S +0000' --format=%cd HEAD)
year=$(TZ=UTC git log -1 --date=format-local:%Y --format=%cd HEAD)
echo "building $pkg $VERSION ($arch)"

cargo build --release --locked

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
d=$stage/$pkg
install -D -m 0755 "${CARGO_TARGET_DIR:-target}/release/iowho" "$d/usr/sbin/iowho"
strip --strip-unneeded --remove-section=.comment --remove-section=.note "$d/usr/sbin/iowho"
install -D -m 0644 README.md "$d/usr/share/doc/$pkg/README.md"
gzip -9n "$d/usr/share/doc/$pkg/README.md"

cat >"$d/usr/share/doc/$pkg/copyright" <<EOF
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: $pkg

Files: *
Copyright: $year $maintainer
License: MIT or Apache-2.0

License: MIT
EOF
# DEP-5 wants the full text indented by one space, with blank lines as " .".
sed -e '1,/^Copyright/d' LICENSE-MIT | sed -e '1{/^$/d}' -e 's/^$/./' -e 's/^/ /' \
    >>"$d/usr/share/doc/$pkg/copyright"
cat >>"$d/usr/share/doc/$pkg/copyright" <<EOF

License: Apache-2.0
 On Debian systems, the full text of the Apache License, Version 2.0 can be
 found in /usr/share/common-licenses/Apache-2.0.
EOF

# Native package (no Debian revision), so policy names it changelog, not changelog.Debian.
changelog=$d/usr/share/doc/$pkg/changelog
cat >"$changelog" <<EOF
$pkg ($VERSION) unstable; urgency=medium

  * Snapshot build of commit $(git rev-parse HEAD).

 -- $maintainer  $date_rfc
EOF
gzip -9n "$changelog"

# dpkg-shlibdeps insists on a debian/control in the working directory.
mkdir -p "$stage/src/debian"
printf 'Source: %s\n\nPackage: %s\nArchitecture: any\n' "$pkg" "$pkg" >"$stage/src/debian/control"
depends=$(cd "$stage/src" && dpkg-shlibdeps -O "$d/usr/sbin/iowho" | sed -n 's/^shlibs:Depends=//p')
echo "Depends: $depends"

installed_size=$(du -sk --exclude=DEBIAN "$d" | cut -f1)
mkdir -p "$d/DEBIAN"
(cd "$d" && find usr -type f -print0 | sort -z | xargs -0 md5sum) >"$d/DEBIAN/md5sums"
cat >"$d/DEBIAN/control" <<EOF
Package: $pkg
Version: $VERSION
Architecture: $arch
Maintainer: $maintainer
Installed-Size: $installed_size
Depends: $depends
Section: admin
Priority: optional
Description: per-process disk I/O monitor that shows which drives are hit
 iowho is a top-like monitor of per-process disk I/O, with the options and
 keys of iotop. It also shows which drives each process is reading from and
 writing to, from the block-layer and writeback tracepoints, and can be
 restricted to one or more drives, partitions or mounted paths.
EOF

mkdir -p "$out"
deb=$out/${pkg}_${VERSION}_${arch}.deb
dpkg-deb --root-owner-group -Zxz --build "$d" "$deb"
dpkg-deb --info "$deb"
dpkg-deb --contents "$deb"

# Errors fail the build; warnings are printed. There is no man page (--help is the reference).
lintian --fail-on error --suppress-tags no-manual-page "$deb"
echo "built $deb"
