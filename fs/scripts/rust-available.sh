#!/bin/sh
# SPDX-License-Identifier: GPL-2.0
#
# rust-available.sh kernel|vendored: print "y" if bcachefs's Rust can be built
# against the kernel's own Rust / our vendored copy (fs/Makefile.rust.vendor),
# else everything that's missing, "; "-separated - all of it, so whoever reads
# it installs packages once. It ends up in a build error, so it's stripped of
# quotes, backslashes, $ and backticks.
#
# Environment: RUSTC, HOSTRUSTC, BINDGEN, CARGO, CC, KERNEL_SRC, KERNEL_OBJ; for
# kernel, CONFIG_RUSTC_VERSION; for vendored, RUSTC_MIN and optionally
# RUST_LIB_SRC.

RUSTC=${RUSTC:-rustc}
HOSTRUSTC=${HOSTRUSTC:-$RUSTC}
BINDGEN=${BINDGEN:-bindgen}
CARGO=${CARGO:-cargo}
KERNEL_SRC=${KERNEL_SRC:-.}
KERNEL_OBJ=${KERNEL_OBJ:-$KERNEL_SRC}
export RUSTC BINDGEN CC

missing=
miss()
{
	missing="${missing:+$missing; }$1"
}

report()
{
	missing=$(printf '%s' "$missing" | tr -d '"\\$`')
	printf '%s\n' "${missing:-y}"
	exit 0
}

# Both: rustc, bindgen - ours, which cargo built (fs/Makefile.rust) - and a
# host rustc that can compile - --version works on a half-upgraded install that
# fails at its first lazily bound symbol (#1082).
version=$(LC_ALL=C "$RUSTC" --version 2>/dev/null |
	sed -nE '1s/^rustc ([0-9]+\.[0-9]+\.[0-9]+).*/\1/p')
[ -n "$version" ] || miss "no rustc version from '$RUSTC --version'"
if ! command -v "$CARGO" >/dev/null 2>&1; then
	miss "cargo ($CARGO) not found"
elif ! command -v "$BINDGEN" >/dev/null 2>&1; then
	miss "cargo didn't build bindgen ($BINDGEN): its errors are above"
fi
if tmp=$(mktemp -d 2>/dev/null); then
	printf 'fn main() {}\n' | LC_ALL=C "$HOSTRUSTC" -o "$tmp/probe" - >/dev/null 2>"$tmp/err" ||
		miss "$HOSTRUSTC can't compile an empty program: $(grep -m1 . "$tmp/err")"
	rm -rf "$tmp"
fi

# rust-src: RUST_LIB_SRC overrides the sysroot's, as for the kernel's own
# check. Missing, the fix depends on where this rustc came from - a rustup
# toolchain is per user, and DKMS builds as root - so the message says.
sysroot=$("$RUSTC" --print sysroot 2>/dev/null)
lib_src=${RUST_LIB_SRC:-$sysroot/lib/rustlib/src/rust/library}

rust_src_missing()
{
	if [ -n "$RUST_LIB_SRC" ]; then
		fix="RUST_LIB_SRC=$RUST_LIB_SRC has no core/src/lib.rs"
	elif case $sysroot in */toolchains/*) true;; *) false;; esac; then
		user=$(id -un 2>/dev/null)
		fix="it's $user's rustup toolchain ${sysroot##*/}: as $user, rustup component add rust-src --toolchain ${sysroot##*/}"
	else
		fix="install your distribution's rust-src package for the rustc in $sysroot"
	fi
	miss "rustc $version ($sysroot) has no rust-src, which building Rust for the kernel needs: $fix - or set RUST_LIB_SRC to rustc $version's library/ sources"
}

# ...and it has to be this rustc's: another's fails to build core with a wall
# of errors. Compiling it to find out takes seconds; instead, the metadata of
# the core rustc ships records a hash of each source file it was built from
# (md5 by default; sha1 or sha256 if so built), in libcore-*.rmeta, or inside
# the rlib where there's none. Several files, so that releases sharing one
# can't pass; any of them a rust-src lacks is skipped. Skipped altogether
# where rustc has no host core, or grep has no -P.
#
# grep matches within lines, -a or not: a hash with a newline byte in it
# can't match a plain grep. Such a hash is looked for between NULs (-z)
# instead - or, holding a NUL too, in the metadata with both made \001.
core_hash_in()
{
	hash=$1; shift
	pat=$(printf '%s' "$hash" | sed 's/../\\x&/g')
	case " $(printf '%s' "$hash" | sed 's/../& /g')" in
	*" 0a "*" 00 "*|*" 00 "*" 0a "*)
		pat=$(printf '%s' "$pat" | sed -e 's/\\x0a/\\x01/g' -e 's/\\x00/\\x01/g')
		cat "$@" | tr '\n\000' '\001\001' | LC_ALL=C grep -qaP "$pat";;
	*" 0a "*)
		LC_ALL=C grep -qazP "$pat" "$@";;
	*)
		LC_ALL=C grep -qaP "$pat" "$@";;
	esac
}

core_src_matches()
{
	host=$("$RUSTC" -vV 2>/dev/null | sed -n 's/^host: //p')
	set -- "$("$RUSTC" --print sysroot 2>/dev/null)/lib/rustlib/$host/lib"/libcore-*.r*
	[ -n "$host" ] && [ -r "$1" ] || return 0

	for f in lib.rs intrinsics/mod.rs macros/mod.rs; do
		[ -r "$lib_src/core/src/$f" ] || continue
		found=
		for sum in md5sum sha1sum sha256sum; do
			hash=$($sum "$lib_src/core/src/$f" 2>/dev/null | cut -d' ' -f1)
			[ -n "$hash" ] || continue
			core_hash_in "$hash" "$@" 2>/dev/null
			case $? in
			0) found=y; break;;
			2) return 0;;
			esac
		done
		[ -n "$found" ] || return 1
	done
}
[ -n "$version" ] && [ -r "$lib_src/core/src/lib.rs" ] && ! core_src_matches &&
	miss "rust-src in $lib_src isn't rustc $version's: its core/src isn't what this rustc's own core was built from${RUST_LIB_SRC:+ - RUST_LIB_SRC for another rustc?}"

case $1 in
kernel)
	# rust-src first, which both need: the kernel's check fails on it too, in
	# words that don't say what to do.
	if [ -n "$version" ] && [ ! -r "$lib_src/core/src/lib.rs" ]; then
		rust_src_missing
		report kernel
	fi

	# The kernel's own availability check: its reason is the first "***"
	# block of its output.
	check=$KERNEL_SRC/scripts/rust_is_available.sh
	if [ ! -x "$check" ]; then
		miss "no $check (kernel sources lack Rust support)"
		report kernel
	elif ! out=$("$check" 2>&1); then
		why=$(printf '%s\n' "$out" | sed -n 's/^\*\*\* *//p' |
			awk 'NF { sub(/[.;]+ *$/, ""); w = w (w ? "; " : "") $0; next } w { print w; exit }')
		miss "the kernel's scripts/rust_is_available.sh: ${why:-failed}"
		report kernel
	fi

	if [ -n "$version" ] && [ -n "$CONFIG_RUSTC_VERSION" ]; then
		minor=${version#*.}
		[ $((100000 * ${version%%.*} + 100 * ${minor%.*} + ${version##*.})) = "$CONFIG_RUSTC_VERSION" ] ||
			miss "rustc $version does not match the kernel's CONFIG_RUSTC_VERSION ($CONFIG_RUSTC_VERSION)"
	fi

	[ -r "$KERNEL_OBJ/include/generated/rustc_cfg" ] ||
		miss "missing $KERNEL_OBJ/include/generated/rustc_cfg (kernel not configured for Rust)"

	# The prebuilt crates a module's Rust links against: kbuild passes
	# --extern kernel and pin_init (and from 7.2 zerocopy), and the kernel
	# crate needs the macros proc-macro. Packagers trim rust/.
	r=$KERNEL_OBJ/rust
	zc=$(grep -q -- '--extern zerocopy' "$KERNEL_SRC/scripts/Makefile.build" 2>/dev/null && echo zerocopy)
	for crate in core kernel pin_init $zc; do
		[ -r "$r/lib$crate.rmeta" ] || miss "missing the kernel's prebuilt Rust crate $r/lib$crate.rmeta"
	done
	for crate in macros ${zc:+zerocopy_derive}; do
		ls "$r/lib$crate".* >/dev/null 2>&1 || miss "missing the kernel's prebuilt Rust proc-macro $r/lib$crate.*"
	done

	# ...built by this rustc, or E0514. CONFIG_RUSTC_VERSION is the rustc at
	# configure time, not necessarily the one that built rust/; the rmeta
	# header names it by the whole version line, which rustc compares, and
	# builds of one release can differ there (rustup's and a distribution's do).
	built=$(head -c 4096 "$r/libcore.rmeta" 2>/dev/null | LC_ALL=C tr -c '[:print:]' '\n' |
		grep -oE 'rustc [0-9]+\.[0-9]+\.[0-9]+.*' | head -1)
	ours=$(LC_ALL=C "$RUSTC" --version 2>/dev/null | head -1)
	[ -z "$built" ] || [ -z "$version" ] || [ "$built" = "$ours" ] ||
		miss "$ours can't use the kernel's Rust, built by $built"
	;;
vendored)
	if [ -n "$version" ] &&
	   [ "$(printf '%s\n' "$RUSTC_MIN" "$version" | sort -V | head -1)" != "$RUSTC_MIN" ]; then
		miss "rustc $version is older than $RUSTC_MIN"
	fi
	[ -r "$lib_src/core/src/lib.rs" ] || rust_src_missing
	[ -r "$KERNEL_OBJ/include/generated/rustc_cfg" ] ||
		miss "kernel tree has no include/generated/rustc_cfg"

	# What init/Kconfig won't build Rust with, for reasons that hold for
	# ours: nothing makes our bindings follow randomized struct layouts
	# (bindgen - libclang - never sees the gcc plugin's at all), and C's
	# kCFI checks would reject calls into our Rust - the kernel only adds
	# Rust's kCFI flags, and normalizes C's type hashes to match them,
	# with CONFIG_RUST.
	conf=$KERNEL_OBJ/include/config/auto.conf
	grep -q '^CONFIG_RANDSTRUCT=y' "$conf" 2>/dev/null &&
		miss "kernel built with RANDSTRUCT, which Rust can't match struct layouts under"
	grep -qE '^CONFIG_CFI(_CLANG)?=y' "$conf" 2>/dev/null &&
		! grep -q '^CONFIG_RUST=y' "$conf" &&
		miss "kernel built with CFI but not Rust, so it has no kCFI type hashes for Rust"

	# Paranoid FineIBT corrupts Rust built without -Zindirect-branch-cs-prefix
	# (Makefile.rust): rustc 1.91.
	if [ -n "$version" ] && grep -q '^CONFIG_FINEIBT=y' "$conf" 2>/dev/null &&
	   [ "$(printf '%s\n' 1.91.0 "$version" | sort -V | head -1)" != 1.91.0 ]; then
		miss "rustc $version is older than 1.91, which a CONFIG_FINEIBT kernel needs (-Zindirect-branch-cs-prefix)"
	fi
	;;
esac

report "$1"
