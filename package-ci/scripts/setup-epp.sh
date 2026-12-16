#!/bin/bash
# A new host's setup, as root, once: what a deploy can't do. The binary, the
# hook and the systemd unit come from the deploy (../doc/deploy.md); the
# builds need podman and nothing else of the host.

set -euo pipefail

apt-get update
apt-get install -y podman uidmap qemu-user aptly debsigs gnupg curl git

grep -q aptbcachefsorg /etc/subuid || usermod --add-subuids 100000-165535 aptbcachefsorg
grep -q aptbcachefsorg /etc/subgid || usermod --add-subgids 100000-165535 aptbcachefsorg
# the unit's XDG_RUNTIME_DIR and D-Bus are its session's, which exists with
# no one logged in only when it lingers
loginctl enable-linger aptbcachefsorg

install -d -o aptbcachefsorg -g aptbcachefsorg /home/aptbcachefsorg/package-ci

cat <<EOF
Next:
  1. sudo -u aptbcachefsorg gpg --full-generate-key
  2. /home/aptbcachefsorg/package-ci/config: GPG_SIGNING_SUBKEY_FINGERPRINT=, APTLY_ROOT=
  3. cd package-ci && nix run github:serokell/deploy-rs -- .#angband.package-ci
EOF
