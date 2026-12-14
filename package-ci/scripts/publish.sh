#!/bin/bash
# Publish built .deb packages to apt.bcachefs.org
#
# Signs .debs with debsigs, then includes them in aptly repos and publishes
# to a staging directory. After aptly finishes, rsync with --delay-updates
# copies to the live directory — each file is written to a temp name, then
# renamed into place, so the live tree is never in an inconsistent state.
#
# Usage: publish.sh COMMIT [snapshot|release]
#   SUITE defaults to "snapshot" (use "release" for tagged releases)
#
# Config read from $STATE_DIR/config:
#   GPG_SIGNING_SUBKEY_FINGERPRINT
#   GPG_PUBLISHED_KEYS  (the keys users fetch, by fingerprint, space separated;
#                        defaults to the signing key's - while a new key is
#                        rolled out, the old and the new)
#   APTLY_ROOT
#   PUBLISH_ROOT  (where nginx serves from; defaults to $APTLY_ROOT/public)

set -euo pipefail

COMMIT="$1"
SUITE="${2:-snapshot}"

STATE_DIR="${STATE_DIR:-/home/aptbcachefsorg/package-ci}"
BUILD_DIR="$STATE_DIR/builds/$COMMIT"
SHORT="${COMMIT:0:12}"

# Load config
# shellcheck source=/dev/null
source "$STATE_DIR/config"
: "${GPG_SIGNING_SUBKEY_FINGERPRINT:?not set in config}"
: "${APTLY_ROOT:?not set in config}"
: "${PUBLISH_ROOT:=$APTLY_ROOT/public}"
: "${GPG_PUBLISHED_KEYS:=$GPG_SIGNING_SUBKEY_FINGERPRINT}"

STAGING_ROOT="$APTLY_ROOT/staging"
SNAPSHOT_DATE="$(date -u +%Y%m%d%H%M%S)"

mkdir -p "$STAGING_ROOT"

# Aptly config — publish to staging directory, not directly to live.
# No -force-overwrite: that flag corrupts shared pool files by overwriting
# them in-place, leaving metadata hashes stale.  Instead we remove old
# packages before adding new ones.
APTLY_CONF="$(mktemp)"
trap "rm -f '$APTLY_CONF'" EXIT
cat > "$APTLY_CONF" << EOF
{
    "rootDir": "$APTLY_ROOT",
    "gpgDisableVerify": true,
    "skipContentsPublishing": true,
    "FileSystemPublishEndpoints": {
        "public": {
            "rootDir": "$STAGING_ROOT",
            "linkMethod": "symlink"
        }
    }
}
EOF

aptly() { command aptly -config="$APTLY_CONF" "$@"; }

echo "=== Publishing $SHORT (suite=$SUITE) ==="

SRC_DIR="$BUILD_DIR/source/result"
if [ ! -d "$SRC_DIR" ]; then
    echo "ERROR: no source result dir at $SRC_DIR"
    exit 1
fi

# Last line of defence before users: a snapshot version must never enter the
# release suite.
#
# A tagged build uses the tag verbatim - numbers and dots, after the epoch - and
# only build-source.sh's snapshot branch adds anything to it, so anything more
# in a release publish means the source package was built before this commit
# was known to be a release, and the version is wrong no matter how correct the
# artifacts are. When snapshots were versioned with '~' it was worse than
# wrong: 1.39.0~2026... sorts *below* 1.39.0, so the release published, looked
# successful, and was never offered to anyone already on the previous version.
#
# That is exactly what happened on 2026-08-09. The tag ref landed 9 seconds
# after the version was stamped; the build was correct as a snapshot and got
# reclassified 42 minutes later at publish time. Nobody found out for a day.
#
# Refuse loudly instead. The fix is to rebuild the source package now that the
# tag exists - the binaries are all derived from it, so there is nothing here
# worth salvaging.
if [ "$SUITE" = "release" ]; then
    SRC_VERSION=$(find "$SRC_DIR" -maxdepth 1 -name '*.dsc' -print -quit)
    SRC_VERSION=$(sed -n 's/^Version: //p' "$SRC_VERSION" 2>/dev/null || true)
    if [ -z "$SRC_VERSION" ]; then
        echo "ERROR: could not read a version from any .dsc in $SRC_DIR" >&2
        echo "  refusing to publish to the release suite without checking it" >&2
        exit 1
    fi
    if ! [[ "$SRC_VERSION" =~ ^([0-9]+:)?[0-9]+(\.[0-9]+)*$ ]]; then
        echo "ERROR: refusing to publish a snapshot version to the release suite" >&2
        echo "  version: $SRC_VERSION" >&2
        echo "  commit:  $COMMIT" >&2
        echo "" >&2
        echo "  A release version is its tag: numbers and dots, after the epoch." >&2
        echo "  The source package predates the tag: rebuild it." >&2
        exit 1
    fi
    echo "--- release version check: $SRC_VERSION ---"
fi

sign_debs() {
    local dir="$1"
    find "$dir" -maxdepth 1 \( -name "*.deb" -o -name "*.ddeb" \) | while read -r deb; do
        echo "  signing $(basename "$deb")"
        debsigs --verbose --default-key="$GPG_SIGNING_SUBKEY_FINGERPRINT" --sign=origin "$deb"
    done
}

echo "--- Signing source artifacts ---"
sign_debs "$SRC_DIR"

# Collect which distros have at least one successful arch build
declare -A DISTRO_DONE
for job_dir in "$BUILD_DIR"/*/; do
    job="$(basename "$job_dir")"
    [ "$job" = "source" ] && continue
    [ "$job" = "publish" ] && continue
    status="$(cat "$job_dir/status" 2>/dev/null || echo pending)"
    [ "$status" != "done" ] && continue
    distro="${job%-*}"
    DISTRO_DONE["$distro"]=1
    echo "--- Signing $job ---"
    sign_debs "$job_dir/result"
done

# Include, snapshot, publish per distro
for distro in "${!DISTRO_DONE[@]}"; do
    REPO_NAME="$distro-$SUITE"
    REPO_SUITE="bcachefs-tools-$SUITE"
    SNAPSHOT_NAME="$REPO_NAME-$SNAPSHOT_DATE"
    PUBLISH_PREFIX="filesystem:public:$distro"

    echo "--- $distro: including into $REPO_NAME ---"

    aptly repo show "$REPO_NAME" &>/dev/null || \
        aptly repo create \
            -distribution="$REPO_SUITE" \
            -component=main \
            "$REPO_NAME"

    # Clear old packages before adding — avoids -force-replace/-force-overwrite
    # which can corrupt pool files shared across repos
    aptly repo remove "$REPO_NAME" 'Name (% bcachefs-*)' 2>/dev/null || true

    # Build list to include: source + all arches for this distro.
    # Every arch's build makes the Architecture: all packages too, each copy
    # signed on its own so they differ, and aptly refuses a second, different
    # file for a package it has: those come from the first arch only.
    INCLUDE=("$SRC_DIR")
    have_all=
    for job_dir in "$BUILD_DIR/${distro}"-*/; do
        [ -d "$job_dir/result" ] && \
            [ "$(cat "$job_dir/status" 2>/dev/null)" = "done" ] || continue
        if [ -z "$have_all" ]; then
            INCLUDE+=("$job_dir/result")
            have_all=1
        else
            mapfile -t -O "${#INCLUDE[@]}" INCLUDE < <(
                find "$job_dir/result" -maxdepth 1 \
                    \( -name '*.deb' -o -name '*.ddeb' \) ! -name '*_all.deb')
        fi
    done

    # repo add takes .deb/.dsc files directly (avoids needing signed .changes)
    aptly repo add "$REPO_NAME" "${INCLUDE[@]}"

    echo "--- $distro: snapshot $SNAPSHOT_NAME ---"
    aptly snapshot create "$SNAPSHOT_NAME" from repo "$REPO_NAME"

    echo "--- $distro: publish ---"
    if aptly publish show "$REPO_SUITE" "$PUBLISH_PREFIX" &>/dev/null; then
        aptly publish switch \
            -gpg-key="$GPG_SIGNING_SUBKEY_FINGERPRINT" \
            "$REPO_SUITE" "$PUBLISH_PREFIX" "$SNAPSHOT_NAME"
    else
        aptly publish snapshot \
            -gpg-key="$GPG_SIGNING_SUBKEY_FINGERPRINT" \
            -acquire-by-hash \
            -origin="apt.bcachefs.org" \
            -label="apt.bcachefs.org Packages" \
            "$SNAPSHOT_NAME" \
            "$PUBLISH_PREFIX"
    fi
done

# Sync staging to live directory.  --delay-updates writes each updated file
# to a temp name first, then renames them all into place at the end — the
# live tree is never half-old half-new.
# No --delete: staging only has suites published in this run, other suites
# (e.g. snapshot when publishing release, or vice versa) must be preserved.
echo "--- Syncing staging to live ---"
rsync -rlpt --delay-updates "$STAGING_ROOT/" "$PUBLISH_ROOT/"

# Export the GPG public keys users fetch for apt verification
echo "--- Exporting GPG public keys ---"
# shellcheck disable=SC2086 # a list of fingerprints
gpg --export $GPG_PUBLISHED_KEYS > "$PUBLISH_ROOT/apt.bcachefs.org.pgp"
# shellcheck disable=SC2086
gpg --armor --export $GPG_PUBLISHED_KEYS > "$PUBLISH_ROOT/apt.bcachefs.org.asc"
# what a new user bootstraps from: the bcachefs-archive-keyring package's
# file, at the path it installs it to (DebianRepository/UseThirdParty)
cp "$PUBLISH_ROOT/apt.bcachefs.org.pgp" "$PUBLISH_ROOT/bcachefs-archive-keyring.pgp"

# Generate landing page footer (nginx fancyindex_footer)
echo "--- Generating landing page ---"
mkdir -p "$PUBLISH_ROOT/.footer"
cat > "$PUBLISH_ROOT/.footer/README.html" << 'FOOTER'
<hr>
<h2>Adding this repository</h2>
<pre><code>sudo wget -qO /usr/share/keyrings/bcachefs-archive-keyring.pgp https://apt.bcachefs.org/bcachefs-archive-keyring.pgp
FOOTER

# Inject the real fingerprints
for fpr in $GPG_PUBLISHED_KEYS; do
    echo "# Fingerprint: $fpr" >> "$PUBLISH_ROOT/.footer/README.html"
done

cat >> "$PUBLISH_ROOT/.footer/README.html" << 'FOOTER'

sudo tee /etc/apt/sources.list.d/apt.bcachefs.org.sources > /dev/null &lt;&lt;SOURCES
Types: deb deb-src
URIs: https://apt.bcachefs.org/$(. /etc/os-release && echo ${UBUNTU_CODENAME:-$VERSION_CODENAME})/
Suites: bcachefs-tools-release
Components: main
Architectures: $(dpkg --print-architecture)
Signed-By: /usr/share/keyrings/bcachefs-archive-keyring.pgp
SOURCES

sudo apt update
sudo apt install bcachefs-tools
</code></pre>
<p>bcachefs-tools pulls in <code>bcachefs-archive-keyring</code>, which takes over
the downloaded keyring: when the repository's signing key changes, the new
key arrives as an upgrade of that package. A setup from the older
instructions - the key in <code>/etc/apt/keyrings</code> - is moved over to it
when the package is installed.</p>
<p><strong>Important:</strong> packages are built per distribution — the URI must
name <em>your</em> release codename (the snippet above fills it in from
<code>/etc/os-release</code> — for a derivative such as Mint, the Ubuntu release
it's based on). Repositories exist for the directories listed
above (e.g. <code>trixie</code>, <code>forky</code>, <code>plucky</code>,
<code>questing</code>, <code>resolute</code>); <code>unstable</code> is built
against Debian sid and its dependencies will often not be installable on
stable releases. If you previously configured this repo with
<code>unstable</code> in the URI and you're not on sid, edit
<code>/etc/apt/sources.list.d/apt.bcachefs.org.sources</code> and replace it
with your codename.</p>
<p><strong>Debian 13 (trixie)</strong> needs trixie-backports:
<code>bcachefs-kernel-dkms</code> needs a kernel 6.16 or later, and rustc and
rust-src 1.89 or later, and trixie itself has older ones. Before installing
<code>bcachefs-tools</code>, enable backports, pin the Rust toolchain to it,
and install a kernel and its headers from it:</p>
<pre><code>echo 'deb http://deb.debian.org/debian trixie-backports main' | sudo tee /etc/apt/sources.list.d/trixie-backports.list
sudo tee /etc/apt/preferences.d/rustc-backports.pref > /dev/null &lt;&lt;EOF
Package: src:rustc
Pin: release n=trixie-backports
Pin-Priority: 500
EOF
sudo apt update
sudo apt install -t trixie-backports linux-image-$(dpkg --print-architecture) linux-headers-$(dpkg --print-architecture)
</code></pre>
<p>Without the pin, apt can't install a new <code>bcachefs-kernel-dkms</code>,
and upgrading <code>bcachefs-tools</code> removes the old one.</p>
<p><strong>Note:</strong> For latest <code>git master</code> packages, replace <code>bcachefs-tools-release</code> with <code>bcachefs-tools-snapshot</code>.</p>
<p>Stable channel: <code>Suites: bcachefs-tools-release</code></p>
<p>Snapshot/nightly channel: <code>Suites: bcachefs-tools-snapshot</code></p>
<p>For more information, see the <a href="https://wiki.debian.org/DebianRepository/UseThirdParty">Debian third-party repository guide</a>.</p>
<p>Binary <code>.deb</code> packages are signed with <a href="https://manpages.debian.org/debsigs">debsigs</a>. Source artifacts can be verified using <a href="https://github.com/sigstore/rekor">Rekor</a>.</p>
FOOTER

echo "=== Publish complete: $SHORT ==="
