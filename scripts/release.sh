#!/usr/bin/env bash
#
# release.sh prepare VERSION - the release commit and its signed tag
# release.sh tarball VERSION - the tag's tarballs, signed and uploaded
#
# The version is in three places: Cargo.toml (what the program and the DKMS
# module report), debian/changelog (what the package is) and the tag. prepare
# sets all three, from Changelog.mdwn's notes for VERSION, which have to be
# written first. Nothing is pushed: push the branch and the tag, then run
# tarball.

set -o errexit -o nounset -o pipefail

trap 'rc=$?; echo >&2 "release.sh: FAILED at line $LINENO: \`$BASH_COMMAND\` (exit $rc)"; exit $rc' ERR

die() {
    echo >&2 "release.sh: $*"
    exit 1
}

[ $# = 2 ] || die "usage: release.sh prepare|tarball VERSION"
cmd=$1
version=${2#v}

[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "$version isn't a version: MAJOR.MINOR.PATCH"

cd "$(git rev-parse --show-toplevel)"

prepare() {
    git rev-parse -q --verify "refs/tags/v$version" >/dev/null && die "v$version is already tagged"
    grep -q "^## v$version " Changelog.mdwn ||
        die "Changelog.mdwn has no '## v$version' section: write the release notes first"
    git diff --quiet HEAD -- . ':!Changelog.mdwn' ||
        die "uncommitted changes, besides Changelog.mdwn"

    sed -i '/^\[package\]/,/^\[/s/^version = ".*"/version = "'"$version"'"/' Cargo.toml
    grep -q "^version = \"$version\"" Cargo.toml || die "couldn't set Cargo.toml's version"
    cargo update --workspace --offline --quiet

    # The epoch stays what it was: 1:, since the version went backwards once.
    epoch=$(sed -n '1s/^[^ ]* (\([0-9]*\):.*/\1:/p' debian/changelog)
    {
        printf 'bcachefs-tools (%s%s) unstable; urgency=medium\n\n' "$epoch" "$version"
        printf '  * New upstream release; see Changelog.mdwn.\n\n'
        printf ' -- %s <%s>  %s\n\n' "$(git config user.name)" "$(git config user.email)" "$(date -R)"
        cat debian/changelog
    } > debian/changelog.new
    mv debian/changelog.new debian/changelog

    git commit -q -m "v$version" -- Cargo.toml Cargo.lock debian/changelog Changelog.mdwn
    git tag -s "v$version" -m "v$version"

    echo "Tagged v$version. Push the branch and the tag, then: release.sh tarball $version"
}

# Built in a worktree of the tag, so nothing untracked here is touched.
tarball() {
    git rev-parse -q --verify "refs/tags/v$version" >/dev/null || die "no tag v$version"

    out=$PWD
    tmp=$(mktemp -d)
    trap 'git worktree remove --force "$tmp/src" 2>/dev/null; rm -rf "$tmp"' EXIT
    git worktree add -q --detach "$tmp/src" "v$version"
    cd "$tmp/src"

    name=bcachefs-tools-$version
    vendored=bcachefs-tools-vendored-$version
    cargo license > COPYING.rust-dependencies

    git ls-files | tar --create --file "$out/$name.tar" -T - --transform="s_^_$name/_"
    tar --append --file "$out/$name.tar" --transform="s_^_$name/_" COPYING.rust-dependencies

    # The source replacement config it prints covers every vendored source -
    # crates.io and any git dependencies - so it's never out of date. It's added
    # to the tracked config, not put in its place: that one's [env] is
    # RUSTC_BOOTSTRAP for our crates, without which they don't build.
    cargo-vendor-filterer >> .cargo/config.toml

    cp "$out/$name.tar" "$out/$vendored.tar"
    tar --append --file "$out/$vendored.tar" --transform="s_^_$name/_" .cargo vendor

    cd "$out"
    for t in "$name" "$vendored"; do
        zstd -q -z --ultra "$t.tar"
        gpg --armor --detach-sign "$t.tar"
        mv "$t.tar.asc" "$t.tar.sign"
        gpg --armor --sign "$t.tar"
        scp "$t.tar.zst" "$t.tar.asc" "$t.tar.sign" evilpiepirate.org:/var/www/htdocs/bcachefs-tools/
    done
}

case $cmd in
prepare)	prepare ;;
tarball)	tarball ;;
*)		die "usage: release.sh prepare|tarball VERSION" ;;
esac
