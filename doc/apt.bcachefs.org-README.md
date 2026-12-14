To add this repository to your computer, do:
```bash
sudo wget -qO /usr/share/keyrings/bcachefs-archive-keyring.pgp https://apt.bcachefs.org/bcachefs-archive-keyring.pgp
# Fingerprint: EA483B991020C72A8A5035ADA0620B5E0E01C1DD
# Fingerprint: 68C3CC14755B2B98D83AA6C7B9880B260030E5AE
sudo tee /etc/apt/sources.list.d/apt.bcachefs.org.sources > /dev/null <<EOF
Types: deb deb-src
URIs: https://apt.bcachefs.org/$(. /etc/os-release && echo ${UBUNTU_CODENAME:-$VERSION_CODENAME})/
Suites: bcachefs-tools-release
Components: main
Architectures: $(dpkg --print-architecture)
Signed-By: /usr/share/keyrings/bcachefs-archive-keyring.pgp
EOF
sudo apt update
sudo apt install bcachefs-tools
```

bcachefs-tools pulls in `bcachefs-archive-keyring`, which takes over the
downloaded keyring: when the repository's signing key changes, the new key
arrives as an upgrade of that package. A setup from the older instructions -
the key in `/etc/apt/keyrings` - is moved over to it when the package is
installed.

> **_NOTE:_**
Packages are built per distribution: the URI must name your release's
codename, which the snippet above fills in from `/etc/os-release` - for a
derivative such as Mint, the Ubuntu release it's based on. The releases
there are repositories for are the directories at https://apt.bcachefs.org/.
`unstable` is built against Debian sid, and its dependencies often aren't
installable on a stable release - if you set this repository up with
`unstable` in the URI and you're not on sid, replace it with your codename
in `/etc/apt/sources.list.d/apt.bcachefs.org.sources`.

> **_NOTE:_**
Debian 13 (trixie) needs trixie-backports: `bcachefs-kernel-dkms` needs a
kernel 6.16 or later, and rustc and rust-src 1.89 or later, and trixie itself
has older ones. Before installing `bcachefs-tools`, enable backports, pin the
Rust toolchain to it, and install a kernel and its headers from it:
```bash
echo 'deb http://deb.debian.org/debian trixie-backports main' | sudo tee /etc/apt/sources.list.d/trixie-backports.list
sudo tee /etc/apt/preferences.d/rustc-backports.pref > /dev/null <<EOF
Package: src:rustc
Pin: release n=trixie-backports
Pin-Priority: 500
EOF
sudo apt update
sudo apt install -t trixie-backports linux-image-$(dpkg --print-architecture) linux-headers-$(dpkg --print-architecture)
```
Without the pin, apt can't install a new `bcachefs-kernel-dkms`, and
upgrading `bcachefs-tools` removes the old one.

> **_NOTE:_**
This will give you packages for the latest release of `bcachefs-tools`.
If you need packages for the latest `git master` commit,
replace `bcachefs-tools-release` with `bcachefs-tools-snapshot`.

Stable channel:
`Suites: bcachefs-tools-release`

Snapshot/nightly channel:
`Suites: bcachefs-tools-snapshot`

If you want to ensure that the packages from this repository are always preferred, do:
```bash
sudo mkdir -p /etc/apt/preferences.d
sudo tee /etc/apt/preferences.d/apt.bcachefs.org.pref > /dev/null <<EOF
Package: *
Pin: origin apt.bcachefs.org
Pin-Priority: 1000
EOF
```

> **_NOTE:_**
Note that yes, you should always prefer `Pin: origin <hostname>`,
over `Pin: release o=<origin>`, because pinning by origin
will *actually* pin by the full hostname of APT repository,
whereas any repository can claim anything in it's `Origin: ` field,
and thus pinning by origin label is inherently insecure!


For more information, see:
https://wiki.debian.org/DebianRepository/UseThirdParty

Source, Debian tarballs, dsc files and binary `.deb` packages can be verified using https://github.com/sigstore/rekor.

Binary `.deb` packages are signed with debsigs.
