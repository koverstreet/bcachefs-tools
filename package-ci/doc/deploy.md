# Deploying package-ci

```sh
cd package-ci
nix run github:serokell/deploy-rs -- .#angband.package-ci
```

`flake.nix` builds one closure - the orchestrator, the scripts, the systemd
unit and an activation script - and deploy-rs installs it on angband as a
root-owned profile and runs the activation. angband isn't NixOS, so there's no
`systemd.services`; the activation script installs the unit and the git hook
itself. Once angband is NixOS, a module replaces all of it.

What activation does, and why:

- **The unit runs the profile's binary**, `/nix/var/nix/profiles/per-user/root/package-ci/bin/bcachefs-package-ci`:
  deploy-rs flips that symlink, so the unit changes only when we change it.
  The path is deploy-rs's convention - only a profile named `system` lives
  directly under `profiles/` - and a wrong one doesn't fail the deploy, it
  fails the service with 203/EXEC; so activation checks the binary is there
  before it restarts anything.
- **The hook is a symlink into the closure**, so it moves with the binary.
- **A hand-installed unit or hook is kept** as `.pre-nix`, once: something
  that's a store symlink, or carries the `# Managed by nix` line, is ours.
- **It restarts the daemon only into something new** - a changed unit, a
  changed binary, or no daemon running - since a restart kills the builds in
  flight.

To rehearse activation, run the activate script with `PACKAGE_CI_PREFIX`
pointing at a scratch root and `PACKAGE_CI_DRY_RUN=1`; `--dry-activate` copies
the closure and stops there.

farm-nixos can deploy this node too, by merging the flake's nodes into its
own:

```nix
bcachefs-package-ci.url = "git+https://evilpiepirate.org/git/bcachefs-tools.git?dir=package-ci";
deploy.nodes = (lib.mapAttrs ... farms) // bcachefs-package-ci.deploy.nodes;
```

Outside the closure, and so able to drift:

- `/usr/local/bin/publish-poo`, which the hook runs to rebuild the Principles
  of Operation;
- `$STATE_DIR/config`, the GPG keyring, aptly's root and the build state;
- the host's podman, git, aptly, debsigs, gpg and curl (`scripts/setup-epp.sh`).
