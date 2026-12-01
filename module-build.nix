/*
  Copyright (c) 2003-2025 Eelco Dolstra and the Nixpkgs/NixOS contributors

  Permission is hereby granted, free of charge, to any person obtaining
  a copy of this software and associated documentation files (the
  "Software"), to deal in the Software without restriction, including
  without limitation the rights to use, copy, modify, merge, publish,
  distribute, sublicense, and/or sell copies of the Software, and to
  permit persons to whom the Software is furnished to do so, subject to
  the following conditions:

  The above copyright notice and this permission notice shall be
  included in all copies or substantial portions of the Software.

  THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
  EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
  MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
  NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE
  LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
  OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION
  WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
*/

bcachefs-tools:
{
  lib,
  stdenv,
  kernelModuleMakeFlags,
  kernel,
  rustPlatform,
  llvmPackages,
  # The rustc to build with, its cargo and its rust-src: another than
  # nixpkgs' - flake.nix's msrv check - builds bcachefs's Rust from the
  # vendored stack, the kernel's having been built with nixpkgs'.
  moduleRustc ? rustPlatform.rust.rustc,
  moduleCargo ? rustPlatform.rust.cargo,
  moduleRustLibSrc ? rustPlatform.rustLibSrc,
}:

stdenv.mkDerivation {
  pname = "bcachefs";
  version = "${kernel.version}-${bcachefs-tools.version}";

  __structuredAttrs = true;
  strictDeps = true;

  src = bcachefs-tools.dkms;

  # The kernel only brings rustc when it was built with Rust; a kernel without
  # it builds bcachefs's Rust from the vendored stack, which needs it all the
  # same. cargo builds our crates and bindgen's CLI, from the sources the dkms
  # tree has vendored; that bindgen finds libclang by LIBCLANG_PATH.
  nativeBuildInputs = kernel.moduleBuildDependencies ++ [
    moduleRustc
    moduleCargo
  ];

  env.LIBCLANG_PATH = "${lib.getLib llvmPackages.libclang}/lib";

  enableParallelBuilding = true;

  makeFlags = kernelModuleMakeFlags ++ [
    "KDIR=${kernel.dev}/lib/modules/${kernel.modDirVersion}/build"
    "INSTALL_MOD_PATH=${placeholder "out"}"
    # by name, not by PATH, where the kernel's rustc may come first
    "RUSTC=${lib.getExe' moduleRustc "rustc"}"
    "CARGO=${lib.getExe' moduleCargo "cargo"}"
    "RUST_LIB_SRC=${moduleRustLibSrc}"
  ];

  installPhase = ''
    runHook preInstall
    make -C ${kernel.dev}/lib/modules/${kernel.modDirVersion}/build M=$(pwd) modules_install "''${makeFlags[@]}" "''${installFlags[@]}"
    runHook postInstall
  '';

  passthru = {
    inherit (bcachefs-tools.passthru) tests;
  };

  meta = {
    description = "out-of-tree bcachefs kernel module";

    inherit (bcachefs-tools.meta)
      license
      maintainers
      ;
  };
}
