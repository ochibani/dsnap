#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
OBS="$ROOT/packaging/obs"
OBS_PROFILES="$ROOT/packaging/obs-profiles"

if [[ "${GITHUB_REF_TYPE:-}" == "tag" ]]; then
  VERSION="${GITHUB_REF_NAME#v}"
  REF="$GITHUB_REF_NAME"
else
  VERSION=$(sed -n 's/^version = "\([^"]*\)".*/\1/p' "$ROOT/Cargo.toml" | head -n1)
  REF="HEAD"
fi

[[ -n "$VERSION" ]] || {
  echo "Could not determine version" >&2
  exit 1
}

# Arch pkgver must not contain a hyphen; keep a trailing revision in pkgrel.
ARCH_PKGVER="${VERSION%%-*}"
ARCH_PKGREL=1
if [[ "$VERSION" == *-* ]]; then
  ARCH_PKGREL="${VERSION##*-}"
fi

CARGO="${CARGO:-cargo}"
if ! command -v "$CARGO" >/dev/null 2>&1 && [[ -x "$HOME/.cargo/bin/cargo" ]]; then
  CARGO="$HOME/.cargo/bin/cargo"
fi

mkdir -p "$OBS" "$OBS_PROFILES"

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

printf 'Prefer: rust\n' > "$OBS/_config"

# Clean upstream source archives used by the Arch PKGBUILDs and Debian
# packaging. The upstream version must not include the tag/PKGBUILD revision
# suffix (for example v0.1.0-1 -> 0.1.0).
# Exclude packaging/obs so generated OBS artifacts never recurse into the source.
mkdir -p "$TMP/src/distro-snapper-$ARCH_PKGVER"
git -C "$ROOT" archive "$REF" \
  | tar -x -C "$TMP/src/distro-snapper-$ARCH_PKGVER"
rm -rf "$TMP/src/distro-snapper-$ARCH_PKGVER/packaging/obs"
rm -rf "$TMP/src/distro-snapper-$ARCH_PKGVER/packaging/obs-profiles"
tar -czf "$OBS/distro-snapper-$ARCH_PKGVER.tar.gz" \
  -C "$TMP/src" \
  "distro-snapper-$ARCH_PKGVER"

# Source archive for the profiles package. It is data-only, so it does not
# need the vendored Cargo sources.
mkdir -p "$TMP/profiles-src/distro-snapper-profiles-$ARCH_PKGVER"
git -C "$ROOT" archive "$REF" \
  | tar -x -C "$TMP/profiles-src/distro-snapper-profiles-$ARCH_PKGVER"
rm -rf "$TMP/profiles-src/distro-snapper-profiles-$ARCH_PKGVER/packaging/obs"
rm -rf "$TMP/profiles-src/distro-snapper-profiles-$ARCH_PKGVER/packaging/obs-profiles"
tar -czf "$OBS_PROFILES/distro-snapper-profiles-$ARCH_PKGVER.tar.gz" \
  -C "$TMP/profiles-src" \
  "distro-snapper-profiles-$ARCH_PKGVER"
cp "$OBS_PROFILES/distro-snapper-profiles-$ARCH_PKGVER.tar.gz" \
  "$OBS_PROFILES/distro-snapper-profiles_$ARCH_PKGVER.orig.tar.gz"

# Vendored Cargo sources for offline OBS builds.
(
  cd "$ROOT"
  PYO3_USE_ABI3_FORWARD_COMPATIBILITY=1 \
    "$CARGO" vendor --locked "$TMP/vendor"
)

# Debian's dh_clean removes *.orig files from the unpacked source tree, but
# Cargo's checksum manifests still reference them. Drop those files and their
# checksum entries before archiving the vendor tree.
find "$TMP/vendor" -type f -name Cargo.toml.orig -delete
python3 - "$TMP/vendor" <<'PY'
import json
import pathlib
import sys

root = pathlib.Path(sys.argv[1])
for checksum in root.glob("*/.cargo-checksum.json"):
    data = json.loads(checksum.read_text())
    files = data.get("files", {})
    for name in [
        name
        for name in files
        if pathlib.PurePosixPath(name).name == "Cargo.toml.orig"
    ]:
        del files[name]
    checksum.write_text(json.dumps(data, separators=(",", ":")))
PY

tar -cJf "$OBS/cargo-vendor-$ARCH_PKGVER.tar.xz" -C "$TMP" vendor

# Debian orig archive carries the same vendored sources so it can build offline.
mkdir -p "$TMP/deb"
tar -xzf "$OBS/distro-snapper-$ARCH_PKGVER.tar.gz" -C "$TMP/deb"

DEB_SRC="$TMP/deb/distro-snapper-$ARCH_PKGVER"
mkdir -p "$DEB_SRC/vendor"
cp -a "$TMP/vendor/." "$DEB_SRC/vendor/"

mkdir -p "$DEB_SRC/.cargo"
cat > "$DEB_SRC/.cargo/config.toml" <<'CONFIG'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
CONFIG

tar -czf "$OBS/distro-snapper_$ARCH_PKGVER.orig.tar.gz" \
  -C "$TMP/deb" \
  "distro-snapper-$ARCH_PKGVER"

# Keep exactly one archive of each kind in the OBS package.
find "$OBS" -maxdepth 1 -type f -name 'distro-snapper-*.tar.gz' \
  ! -name "distro-snapper-$ARCH_PKGVER.tar.gz" -delete

find "$OBS" -maxdepth 1 -type f -name 'cargo-vendor-*.tar.xz' \
  ! -name "cargo-vendor-$ARCH_PKGVER.tar.xz" -delete

find "$OBS" -maxdepth 1 -type f -name 'distro-snapper_*.orig.tar.gz' \
  ! -name "distro-snapper_$ARCH_PKGVER.orig.tar.gz" -delete

find "$OBS_PROFILES" -maxdepth 1 -type f -name 'distro-snapper-profiles-*.tar.gz' \
  ! -name "distro-snapper-profiles-$ARCH_PKGVER.tar.gz" -delete

find "$OBS_PROFILES" -maxdepth 1 -type f -name 'distro-snapper-profiles_*.orig.tar.gz' \
  ! -name "distro-snapper-profiles_$ARCH_PKGVER.orig.tar.gz" -delete

# The canonical PKGBUILD is OBS-safe and lives at the package root.
if [[ "${SYNC_PKGBUILD:-1}" == "1" ]]; then
  cp "$ROOT/packaging/PKGBUILD" "$OBS/PKGBUILD"
  cp "$ROOT/packaging/profiles/PKGBUILD" "$OBS_PROFILES/PKGBUILD"
fi

# New release: reset Arch pkgver/pkgrel.
if [[ "${GITHUB_REF_TYPE:-}" == "tag" ]]; then
  for pkgbuild in "$OBS/PKGBUILD" "$OBS_PROFILES/PKGBUILD"; do
    [[ -f "$pkgbuild" ]] || continue
    sed -i "s/^pkgver=.*/pkgver=$ARCH_PKGVER/" "$pkgbuild"
    sed -i "s/^pkgrel=.*/pkgrel=$ARCH_PKGREL/" "$pkgbuild"
  done
fi

# Debian files use OBS debtransform names at the package root.
for f in changelog control copyright rules; do
  cp "$ROOT/packaging/debian/$f" "$OBS/debian.$f"
  cp "$ROOT/packaging/profiles/debian/$f" "$OBS_PROFILES/debian.$f"
done

# Preserve the Debian revision on content-only updates; reset it on release
# tags. A tag such as v0.1.0-2 sets both the Arch pkgrel and Debian revision.
REV="$ARCH_PKGREL"
if [[ "${GITHUB_REF_TYPE:-}" != "tag" && -f "$OBS/distro-snapper.dsc" ]]; then
  current=$(sed -n 's/^Version: *[^ -]*-\([0-9]\+\).*/\1/p' "$OBS/distro-snapper.dsc" | head -n1)
  [[ -n "$current" ]] && REV="$current"
fi

cat > "$OBS/distro-snapper.dsc" <<EOF
Format: 3.0 (quilt)
Source: distro-snapper
Version: $ARCH_PKGVER-$REV
Binary: distro-snapper
Maintainer: Chibani <11yzyv86j@relay.firefox.com>
Architecture: any
Homepage: https://github.com/ochibani/dsnap
Standards-Version: 4.7.0
Build-Depends: debhelper-compat (= 13), cargo, rustc, python3, pkg-config, libssl-dev, libcurl4-openssl-dev, libpython3-dev, file
DEBTRANSFORM-TAR: distro-snapper_$ARCH_PKGVER.orig.tar.gz
EOF

PROFILES_REV="$ARCH_PKGREL"
if [[ "${GITHUB_REF_TYPE:-}" != "tag" && -f "$OBS_PROFILES/distro-snapper-profiles.dsc" ]]; then
  current=$(sed -n 's/^Version: *[^ -]*-\([0-9]\+\).*/\1/p' "$OBS_PROFILES/distro-snapper-profiles.dsc" | head -n1)
  [[ -n "$current" ]] && PROFILES_REV="$current"
fi

cat > "$OBS_PROFILES/distro-snapper-profiles.dsc" <<EOF
Format: 3.0 (quilt)
Source: distro-snapper-profiles
Version: $ARCH_PKGVER-$PROFILES_REV
Binary: distro-snapper-profiles
Maintainer: Chibani <11yzyv86j@relay.firefox.com>
Architecture: all
Homepage: https://github.com/ochibani/dsnap
Standards-Version: 4.7.0
Build-Depends: debhelper-compat (= 13)
DEBTRANSFORM-TAR: distro-snapper-profiles_$ARCH_PKGVER.orig.tar.gz
EOF

