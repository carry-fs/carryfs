#!/usr/bin/env bash
# Build the native module from the source tree SRC for every kernel this
# distribution offers, including its testing pocket, and write each one to
# OUT as the release assets that install.sh fetches:
#
#   carryfs-VERSION-linux-module-SYSTEM-KERNEL.ko and .ko.sha256
#
# SYSTEM is ubuntu-VERSION_ID or arch, as in install.sh. Run it as root in an
# ubuntu or archlinux container:
#
#   scripts/kernel-modules.sh SRC OUT [RELEASE_URL]
#
# With RELEASE_URL, the release's download URL, kernels that already have
# a published module are skipped. A kernel that fails to build does not stop
# the others; the script then exits nonzero.
set -euo pipefail

fail() {
	echo "kernel-modules: $*" >&2
	exit 1
}

[[ $# -ge 2 ]] || fail "usage: $0 SRC OUT [RELEASE_URL]"
src=$(readlink -f "$1")
mkdir -p "$2"
out=$(readlink -f "$2")
release_url=${3:-}
failed=
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$src/Cargo.toml" | head -n 1)
[[ -n $version ]] || fail "cannot read the version from $src/Cargo.toml"
# shellcheck source=/dev/null
. /etc/os-release

# Whether KERNEL is new enough for the driver, which targets Linux 7.0.
supported() {
	[[ ${1%%.*} -ge 7 ]]
}

published() {
	[[ -n $release_url ]] && curl -fsL -o /dev/null "$release_url/$1.sha256"
}

# Build for KERNEL from the headers in KDIR, unless already published.
build() {
	local kernel=$1 kdir=$2 name tree vermagic
	[[ $kernel =~ ^[A-Za-z0-9._-]+$ ]] || fail "kernel $kernel has characters a release asset name cannot keep"
	name=carryfs-$version-linux-module-$system-$kernel.ko
	[[ ! -e $out/$name ]] || return 0
	if published "$name"; then
		echo "kernel-modules: $name is published"
		return
	fi
	# A fresh tree per kernel, so no object from another kernel's build is reused.
	tree=$(mktemp -d)
	cp -a "$src/." "$tree"
	if ! "$tree/scripts/kernel-build.sh" "$kdir"; then
		failed="$failed $kernel"
		rm -rf "$tree"
		return
	fi
	vermagic=$(modinfo -F vermagic "$tree/linux/carryfs.ko")
	[[ ${vermagic%% *} == "$kernel" ]] || fail "built for ${vermagic%% *}, wanted $kernel"
	cp "$tree/linux/carryfs.ko" "$out/$name"
	rm -rf "$tree"
	(cd "$out" && sha256sum "$name" > "$name.sha256")
	echo "kernel-modules: built $name"
}

case $ID in
	ubuntu)
		system=ubuntu-$VERSION_ID
		# Kernels reach -proposed before users get them.
		sed -i "s/^Suites: \(.*$VERSION_CODENAME-updates\)/Suites: \1 $VERSION_CODENAME-proposed/" \
			/etc/apt/sources.list.d/ubuntu.sources
		apt-get update -q
		apt-get install -y -q --no-install-recommends ca-certificates curl make gcc libc6-dev kmod
		for kernel in $(apt-cache search --names-only '^linux-headers-[0-9].*-generic$' |
			awk '{ sub(/^linux-headers-/, "", $1); print $1 }' | sort -V); do
			supported "$kernel" || continue
			# Only kernels built with Rust support ship their Rust libraries.
			apt-cache show "linux-lib-rust-$kernel" >/dev/null 2>&1 || continue
			apt-get install -y -q --no-install-recommends "linux-headers-$kernel" "linux-lib-rust-$kernel"
			kdir=/usr/src/linux-headers-$kernel
			# Backported (HWE) headers link rust to a linux-hwe-*-lib-rust directory
			# that no package installs; the libraries are in linux-lib-rust.
			if [[ ! -e $kdir/rust ]]; then
				ln -sfn "../linux-lib-rust-$kernel/rust" "$kdir/rust"
			fi
			# The rustc that built the kernel, which Ubuntu versions as rustc-1.NN.
			rust=$(sed -n 's/^CONFIG_RUSTC_VERSION_TEXT="\{0,1\}rustc \([0-9]*\.[0-9]*\).*/\1/p' \
				"$kdir/include/config/auto.conf")
			apt-get install -y -q --no-install-recommends "rustc-$rust"
			build "$kernel" "$kdir"
		done
		;;
	arch)
		system=arch
		# Kernels reach core-testing before users get them.
		printf '\n[core-testing]\nInclude = /etc/pacman.d/mirrorlist\n' >> /etc/pacman.conf
		pacman -Syu --noconfirm --needed base-devel pahole curl kmod
		for repository in core core-testing; do
			# One linux-headers at a time: each install replaces the last.
			package=$(pacman -Si "$repository/linux-headers" 2>/dev/null | awk '/^Version/ { print $3 }') || true
			[[ -n $package ]] || continue
			pacman -S --noconfirm "$repository/linux-headers"
			kdir=$(ls -d /usr/lib/modules/*/build)
			kernel=$(basename "$(dirname "$kdir")")
			supported "$kernel" || continue
			# The exact rust build that built the kernel, e.g. "(Arch Linux rust 1:1.100.0-1)".
			# The repositories keep only the newest rust; the archive keeps every build.
			rust=$(sed -n '/^CONFIG_RUSTC_VERSION_TEXT=/s/.*(Arch Linux rust \([^)]*\)).*/\1/p' \
				"$kdir/include/config/auto.conf")
			[[ -n $rust ]] || fail "$kdir does not record its rust build"
			pacman -U --noconfirm "https://archive.archlinux.org/packages/r/rust/rust-$rust-x86_64.pkg.tar.zst"
			build "$kernel" "$kdir"
		done
		;;
	*) fail "unsupported distribution $ID" ;;
esac
[[ -z $failed ]] || fail "failed to build for:$failed"
