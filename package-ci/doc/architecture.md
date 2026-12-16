# package-ci

Builds bcachefs-tools' Debian and Ubuntu packages for every push to master and
every v* tag, and publishes them to apt.bcachefs.org - snapshots to the
`bcachefs-tools-snapshot` suite, releases to `bcachefs-tools-release`. It runs
as `aptbcachefsorg` on angband (evilpiepirate.org); arm64 builds on farm1.
How it works is in the source's file comments: `src/main.rs` for the loop and
its state, then `source.rs`, `binary.rs`, `builder.rs` and `publish.rs`.

| | amd64 | ppc64el | arm64 |
|---|---|---|---|
| unstable | angband | angband, cross | farm1 |
| forky | angband | angband, cross | farm1 |
| trixie | angband | angband, cross | farm1 |
| resolute | angband | - | farm1 |

A build is a source package, made from the commit with its crates vendored;
a binary build per distro and arch - sbuild, then piuparts: install, upgrade
from the live release suite, purge; and publish, once every binary build has
finished, of the distros with at least one that succeeded. Both kinds of build
run in `builder/Containerfile`'s image, so a host needs only podman.

## Where things are

- `/home/aptbcachefsorg/package-ci/`: `desired` and `desired-release` (the
  hook writes them), `config` (the signing key, aptly's root,
  `KEEP_VERSIONS`), `orchestrator.pid`, and `builds/<id>/<job>/` - `status`,
  `log`, `result/`.
- https://apt.bcachefs.org/ci.html and ci-releases.html: the newest builds,
  linking to their logs.
- The sbuild chroots: the `package-ci-sbuild` podman volume, remade weekly;
  `podman volume rm package-ci-sbuild` remakes them now. `podman rmi
  package-ci-builder` updates the image's packages.
- `journalctl -u bcachefs-package-ci`: the orchestrator's own log.

## Retrying

- A failed job: delete its `status` file; the next pass runs it again.
- A whole build: `rm -rf builds/<id>`.
- Another commit: write it to `desired`.
- Now rather than within the minute: `kill -USR1 $(cat orchestrator.pid)`.

A rebuild of a release can't replace what's published: the version is the
tag's, and publish keeps a package it already has. Replacing a release needs a
new tag.

## Deploying

See [deploy.md](deploy.md); a new host's setup is `scripts/setup-epp.sh`.
