#!/bin/bash
# Check that a build's packages install on the distro they were built for,
# with apt.bcachefs.org set up as its instructions say, before publish offers
# them.
#
# Two checks, each in a fresh container of the distro's base image (not the
# build's cached image, which has the build-deps):
#
#  - install: apt resolves installing bcachefs-tools, bcachefs-kernel-dkms and
#    bcachefs-archive-keyring from RESULT_DIR together.
#  - upgrade: with the suite's current release installed from the live
#    repository, `apt-get install bcachefs-tools` takes the new packages and
#    removes no bcachefs package. Native builds only; skipped, saying why, when
#    the suite doesn't exist yet (InRelease 404), has no installable release
#    older than this build, or the build has no keyring package to verify it.
#    Any other failure to reach the live suite fails the check.
#
# Both only resolve dependencies: DKMS builds nothing (/etc/dkms/no-autoinstall).
# A distro's setup beyond its default archives (SETUP, before apt-get update;
# EXTRA, joining every install) is what doc/apt.bcachefs.org-README.md tells
# its users to do.
#
# Usage: check-install.sh DISTRO ARCH BASE_IMAGE RESULT_DIR [SUITE]
#   SUITE: release|snapshot, the live suite the upgrade check starts from;
#          defaults to release
#   PREV_DIR (environment): a directory of .debs the upgrade check starts from
#          instead of the live suite, for testing this script

set -euo pipefail

DISTRO="$1"
ARCH="$2"
BASE_IMAGE="$3"
RESULT_DIR="$4"
SUITE="${5:-release}"

find_deb() {
    local f
    f=$(find "$RESULT_DIR" -maxdepth 1 -name "$1_*_$2.deb" -print -quit)
    [ -n "$f" ] && basename "$f"
}

deb_of() {
    if ! find_deb "$1" "$2"; then
        echo "ERROR: no $1 package for $2 in $RESULT_DIR" >&2
        exit 1
    fi
}

TOOLS=$(deb_of bcachefs-tools "$ARCH")
DKMS=$(deb_of bcachefs-kernel-dkms "$ARCH")
# Releases before 1.40.0 have no keyring package.
KEYRING=$(find_deb bcachefs-archive-keyring all) || true
NEW_DEBS="/result/$TOOLS /result/$DKMS${KEYRING:+ /result/$KEYRING}"

SETUP=:
EXTRA=
case "$DISTRO" in
    trixie)
        SETUP="
            echo 'deb http://deb.debian.org/debian trixie-backports main' \
                > /etc/apt/sources.list.d/trixie-backports.list
        "
        EXTRA="linux-headers-$ARCH/trixie-backports"
        ;;
esac

PREV_MOUNT=()
if [ -n "${PREV_DIR:-}" ]; then
    PREV_MOUNT=(--volume "$PREV_DIR:/prev:ro")
fi

# The live suite: on the host that publishes it, its tree, mounted - a
# container there can't reach the host's own address (podman's pasta gives
# the container that address); elsewhere, over https. The published pool is
# symlinks into aptly's, so both are mounted where they are on the host.
LIVE_URI="https://apt.bcachefs.org/$DISTRO/"
LIVE_MOUNT=()
CONFIG="${STATE_DIR:-/home/aptbcachefsorg/package-ci}/config"
if [ -f "$CONFIG" ]; then
    # shellcheck source=/dev/null
    source "$CONFIG"
    LIVE_ROOT="${PUBLISH_ROOT:-$APTLY_ROOT/public}"
    LIVE_URI="file:$LIVE_ROOT/$DISTRO/"
    LIVE_MOUNT=(--volume "$APTLY_ROOT:$APTLY_ROOT:ro" --volume "$LIVE_ROOT:$LIVE_ROOT:ro")
fi

in_container() {
    podman run --rm \
        --volume "$RESULT_DIR:/result:ro" "${PREV_MOUNT[@]}" "${LIVE_MOUNT[@]}" \
        --env DEBIAN_FRONTEND=noninteractive \
        "$BASE_IMAGE" bash -euc "$1"
}

NATIVE=$(podman run --rm "$BASE_IMAGE" dpkg --print-architecture)
VERSION=$(in_container "dpkg-deb -f /result/$TOOLS Version")

echo "=== Install check: $DISTRO $ARCH $VERSION ==="
if [ "$ARCH" = "$NATIVE" ]; then
    in_container "
        $SETUP
        apt-get update -q
        apt-get install --simulate $NEW_DEBS $EXTRA
    "
else
    # apt over a foreign architecture fails on toolchain packages that aren't
    # Multi-Arch (binutils:$ARCH); dose-debcheck asks only "installable?".
    in_container "
        dpkg --add-architecture $ARCH
        $SETUP
        apt-get update -q -o Acquire::GzipIndexes=false
        apt-get install -y -q --no-install-recommends dose-distcheck apt-utils
        mkdir /new
        cp $NEW_DEBS /new/
        (cd /new && apt-ftparchive packages . > Packages)
        bg=()
        for f in /var/lib/apt/lists/*_binary-${ARCH}_Packages; do
            bg+=(--bg \"\$f\")
        done
        dose-debcheck --deb-native-arch=$ARCH --explain --failures \
            --fg /new/Packages \"\${bg[@]}\"
    "
    echo "=== Upgrade check: skipped, $ARCH is cross-built on $NATIVE ==="
    exit 0
fi

echo "=== Upgrade check: $DISTRO $ARCH, live bcachefs-tools-$SUITE to $VERSION ==="
LIVE="https://apt.bcachefs.org/$DISTRO/dists/bcachefs-tools-$SUITE/InRelease"
if [ -z "${PREV_DIR:-}" ]; then
    if [ -z "$KEYRING" ]; then
        echo "skipped: no keyring package to verify the live suite with"
        exit 0
    fi
    if [ -n "${LIVE_ROOT:-}" ]; then
        LIVE="$LIVE_ROOT/$DISTRO/dists/bcachefs-tools-$SUITE/InRelease"
        status=$([ -f "$LIVE" ] && echo 200 || echo 404)
    else
        status=$(curl -sS -o /dev/null -w '%{http_code}' "$LIVE")
    fi
    case "$status" in
        200) ;;
        404)
            echo "skipped: no live suite yet ($LIVE: 404)"
            exit 0
            ;;
        *)
            echo "ERROR: $LIVE: HTTP $status" >&2
            exit 1
            ;;
    esac
fi
in_container "
    $SETUP
    mkdir -p /etc/dkms
    touch /etc/dkms/no-autoinstall
    apt-get update -q
    apt-get install -y -q --no-install-recommends ca-certificates apt-utils
    if [ -d /prev ]; then
        mkdir /prevrepo
        cp /prev/*.deb /prevrepo/
        (cd /prevrepo && apt-ftparchive packages . > Packages)
        echo 'deb [trusted=yes] file:/prevrepo ./' > /etc/apt/sources.list.d/prev.list
    else
        # Not dpkg -i: the live tools Depend on their own version's keyring.
        dpkg-deb -x /result/$KEYRING /keyring
        cat > /etc/apt/sources.list.d/apt.bcachefs.org.sources <<EOF
Types: deb
URIs: $LIVE_URI
Suites: bcachefs-tools-$SUITE
Components: main
Signed-By: /keyring/usr/share/keyrings/bcachefs-archive-keyring.pgp
EOF
    fi
    apt-get update -q -o APT::Update::Error-Mode=any

    prev=\$(apt-cache policy bcachefs-tools | sed -n 's/^ *Candidate: //p')
    if [ -z \"\$prev\" ] || [ \"\$prev\" = '(none)' ]; then
        echo 'skipped: the live suite has no bcachefs-tools for $ARCH'
        exit 0
    fi
    if dpkg --compare-versions '$VERSION' le \"\$prev\"; then
        echo \"skipped: the live suite's \$prev is not older than $VERSION\"
        exit 0
    fi
    if ! apt-get install -y -q --no-install-recommends \
            bcachefs-tools=\"\$prev\" bcachefs-kernel-dkms=\"\$prev\" $EXTRA; then
        echo \"skipped: the live suite's \$prev does not install here\"
        exit 0
    fi
    dpkg-query -W -f '\${Status} \${Version}\n' bcachefs-kernel-dkms |
        grep -qxF \"install ok installed \$prev\"

    mkdir /new
    cp $NEW_DEBS /new/
    (cd /new && apt-ftparchive packages . > Packages)
    echo 'deb [trusted=yes] file:/new ./' > /etc/apt/sources.list.d/new.list
    apt-get update -q -o APT::Update::Error-Mode=any

    rc=0
    apt-get install --simulate bcachefs-tools > /tmp/sim 2>&1 || rc=\$?
    cat /tmp/sim
    # The tools/dkms Pre-Depends cycle makes apt's simulated ordering print
    # this one, with or without a nonzero status; any other error fails.
    if grep '^E: ' /tmp/sim | grep -v '^E: Conf Broken bcachefs-' ||
            { [ \"\$rc\" != 0 ] && ! grep -q '^E: Conf Broken bcachefs-' /tmp/sim; }; then
        echo \"ERROR: simulating the upgrade failed (apt status \$rc)\" >&2
        exit 1
    fi
    if grep '^Remv bcachefs-' /tmp/sim; then
        echo 'ERROR: upgrading bcachefs-tools removes the packages above' >&2
        exit 1
    fi
    for p in bcachefs-tools bcachefs-kernel-dkms; do
        if ! grep -qF \"Inst \$p [\$prev] ($VERSION \" /tmp/sim; then
            echo \"ERROR: upgrading bcachefs-tools does not take \$p $VERSION\" >&2
            exit 1
        fi
    done
"
