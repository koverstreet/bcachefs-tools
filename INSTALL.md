Getting started
---------------

Build dependencies:

 * libblkid
 * libclang
 * liblz4
 * liburcu
 * libzstd
 * pkg-config
 * zlib1g

In addition a recent Rust toolchain is required (rustc, cargo), either by using
[rustup](https://rustup.rs/) or make sure to use a distribution where a recent
enough rustc is available. Please check `rust-version` in `Cargo.toml` to see
the minimum supported Rust version (MSRV).

``` shell
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path
```

Debian Trixie or later: install the userspace build dependencies with the
following command. On Ubuntu and other Debian derivatives, use releases or
backports with equivalent dependencies. Bookworm's stock liburcu 0.13.2 lacks
the RCU polling API used by the bundled headers, so its packages alone are not
sufficient to build current master.

``` shell
apt install -y pkg-config libblkid-dev \
    liblz4-dev liburcu-dev libzstd-dev \
    zlib1g-dev udev git build-essential \
    libclang-dev debhelper systemd-dev
```

The kernel module and DKMS build also require the kernel's headers, libclang,
and Rust: rustc (>= 1.89) and its rust-src, whichever way the module is built.
If the kernel was built with Rust and your rustc matches the one it was built
with, the module can use the kernel's own Rust support; otherwise it builds
bcachefs's vendored copy. The build makes its own bindgen, at the version
Cargo.lock pins - a bindgen you have installed isn't used.

DKMS builds as root, so these have to be root's toolchain: the distribution's
rust and rust-src packages, or with rustup, `rustup component add rust-src` run
as root. A rustup toolchain in your own home directory isn't the one DKMS
sees.

Installing the userspace dependencies does not by itself establish that the
distribution kernel is supported.

Fedora: install build dependencies either with `dnf builddep bcachefs-tools` or with:
```shell
dnf install -y @c-development \
    libblkid-devel libzstd-devel zlib-devel userspace-rcu-devel \
    lz4-devel \
    findutils systemd-devel clang-devel llvm-devel rust cargo
```

openSUSE: install build dependencies with:
```shell
zypper in -y libblkid-devel liburcu-devel \
    libzstd-devel zlib-devel liblz4-devel \
    findutils udev systemd-devel llvm-devel
```

Arch: install bcachefs-tools-git from the AUR.
Or to build from source, install build dependencies with
```shell
pacman -S base-devel liburcu zstd llvm clang rust rust-src
```

Then, just `make && make install`

Building a kernel with bcachefs support
---------------------------------------

bcachefs is currently maintained out of mainline, so building a kernel with
bcachefs support means adding it to your kernel source tree. The
`install-to-kernel.sh` script does this — it copies the bcachefs source to
`<kernel>/fs/bcachefs/` and wires it into the kernel's `fs/Kconfig` and
`fs/Makefile`:

```shell
scripts/install-to-kernel.sh /path/to/linux
```

Then enable `CONFIG_BCACHEFS_FS` (under File systems in `make menuconfig`) and
build your kernel as usual. Re-running the script refreshes the bcachefs source
from this checkout.

If you'd rather not build a kernel at all, install the `bcachefs-kernel-dkms`
package: DKMS builds (or downloads a prebuilt, signed) module for your running
kernel automatically.

Nixos setup with flakes
-----------------------

To use snapshot version of bcachefs & bcachefs-tools, add the following to your `flake.nix`:
```nix
inputs = {
  nixpkgs = {
    url = "github:nixos/nixpkgs";
  };
  ...
  bcachefs-tools = {
    url = "github:koverstreet/bcachefs-tools";
    # Optional but recommended to limit the size of your system closure.
    inputs.nixpkgs.follows = "nixpkgs";
  };
...
outputs =
   {
     self,
     nixpkgs,
     ...
     bcachefs-tools,
     ...
   }@attrs: {
     nixosConfigurations."YourPC" = nixpkgs.lib.nixosSystem {
       ...
       modules = [
         ...
         bcachefs-tools.nixosModules.default
         ...
       ];
     };
```
Note that this not only pulls in the latest bcachefs-tools, but also replaces
your system's bcachefs kernel module with the snapshot version.
