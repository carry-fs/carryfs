#!/usr/bin/env bash
# Build the native module from SRC for distribution kernels, including testing
# pockets and recent archived Arch kernels on initial releases. Write the
# assets that install.sh fetches to OUT:
#
#   carryfs-VERSION-linux-module-SYSTEM-KERNEL.ko and .ko.sha256
#
# SYSTEM is ubuntu-VERSION_ID or arch, as in install.sh. Run it as root in an
# ubuntu or archlinux container:
#
#   scripts/kernel-modules.sh SRC OUT [RELEASE_URL]
#
# With RELEASE_URL, skip binaries that are already published. The publisher
# can regenerate their checksums. Try the remaining kernels after a failure
# and exit nonzero if any failed.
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
	[[ -n $release_url ]] && curl -fsLI -o /dev/null "$release_url/$1"
}

kernel_failed() {
	echo "kernel-modules: $1: $2" >&2
	failed="$failed $1"
}

prepare_ubuntu() {
	local kernel=$1 kdir=$2 rust
	apt-get install -y -q --no-install-recommends "linux-headers-$kernel" "linux-lib-rust-$kernel" || return 1
	# HWE headers may link to a directory the Rust library package does not use.
	if [[ ! -e $kdir/rust ]]; then
		ln -sfn "../linux-lib-rust-$kernel/rust" "$kdir/rust" || return 1
	fi
	rust=$(sed -n 's/^CONFIG_RUSTC_VERSION_TEXT="\{0,1\}rustc \([0-9]*\.[0-9]*\).*/\1/p' \
		"$kdir/include/config/auto.conf") || return 1
	[[ -n $rust ]] || return 1
	apt-get install -y -q --no-install-recommends "rustc-$rust"
}

prepare_arch() {
	local kdir=$2 rust package dependencies dependency name
	local archive=https://archive.archlinux.org/packages
	local toolchain
	# The exact rust build that built the kernel is in the Arch package archive.
	rust=$(sed -n '/^CONFIG_RUSTC_VERSION_TEXT=/s/.*(Arch Linux rust \([^)]*\)).*/\1/p' \
		"$kdir/include/config/auto.conf") || return 1
	[[ -n $rust ]] || return 1
	package=rust-$rust-x86_64.pkg.tar.zst
	toolchain=("$archive/r/rust/$package")
	if pacman --config "$arch_config" -U --needed --noconfirm "${toolchain[@]}" && rustc --version; then
		return
	fi
	# Recover the compiler's matching LLVM packages from its build metadata when
	# the current packages cannot satisfy an older Rust build.
	dependencies=$(bsdtar -xqOf "/var/cache/pacman/pkg/$package" .BUILDINFO |
		sed -nE 's/^installed = ((compiler-rt|lld|llvm-libs)-[0-9][^[:space:]]*-x86_64)$/\1/p') || return 1
	for dependency in $dependencies; do
		name=${dependency%%-[0-9]*}
		toolchain+=("$archive/${name:0:1}/$name/$dependency.pkg.tar.zst")
	done
	if [[ ${#toolchain[@]} != 4 ]]; then
		echo "kernel-modules: incomplete LLVM package metadata in $package" >&2
		return 1
	fi
	pacman --config "$arch_config" -U --needed --noconfirm "${toolchain[@]}" && rustc --version
}

build() {
	local kernel=$1 kdir=$2 name tree vermagic
	[[ $kernel =~ ^[A-Za-z0-9._-]+$ ]] || fail "kernel $kernel has characters a release asset name cannot keep"
	name=carryfs-$version-linux-module-$system-$kernel.ko
	if [[ -f $out/$name && -f $out/$name.sha256 ]]; then return; fi
	if published "$name"; then
		echo "kernel-modules: $name is published"
		return
	fi
	if ! "prepare_$ID" "$kernel" "$kdir"; then
		kernel_failed "$kernel" "could not prepare build dependencies"
		return
	fi
	# A fresh tree per kernel, so no object from another kernel's build is reused.
	tree=$(mktemp -d)
	cp -a "$src/." "$tree"
	if ! "$tree/scripts/kernel-build.sh" "$kdir"; then
		kernel_failed "$kernel" "module build failed"
		rm -rf "$tree"
		return
	fi
	if ! vermagic=$(modinfo -F vermagic "$tree/linux/carryfs.ko") || [[ ${vermagic%% *} != "$kernel" ]]; then
		kernel_failed "$kernel" "unexpected module vermagic: $vermagic"
		rm -rf "$tree"
		return
	fi
	cp "$tree/linux/carryfs.ko" "$out/$name"
	rm -rf "$tree"
	(cd "$out" && sha256sum "$name" > "$name.sha256")
	echo "kernel-modules: built $name"
}

build_arch() {
	local action=$1 package=$2 kdir kernel
	local headers
	# One linux-headers package at a time: each install replaces the last.
	if ! pacman --config "$arch_config" "$action" --noconfirm "$package"; then
		kernel_failed "$package" "could not install headers"
		return
	fi
	headers=(/usr/lib/modules/*/build)
	if [[ ${#headers[@]} != 1 || ! -d ${headers[0]} ]]; then
		kernel_failed "$package" "expected one kernel header directory"
		return
	fi
	kdir=${headers[0]}
	kernel=${kdir%/build}
	kernel=${kernel##*/}
	if supported "$kernel"; then
		build "$kernel" "$kdir"
	fi
}

case $ID in
	ubuntu)
		system=ubuntu-$VERSION_ID
		# Kernels reach -proposed before users get them.
		sed -i "s/^Suites: \(.*$VERSION_CODENAME-updates\)/Suites: \1 $VERSION_CODENAME-proposed/" \
			/etc/apt/sources.list.d/ubuntu.sources
		apt-get update -q
		apt-get install -y -q --no-install-recommends ca-certificates curl make gcc libc6-dev kmod
		kernels=$(apt-cache search --names-only '^linux-headers-[0-9].*-generic$' |
			awk '{ sub(/^linux-headers-/, "", $1); print $1 }' | sort -V)
		for kernel in $kernels; do
			supported "$kernel" || continue
			# Only kernels built with Rust support ship their Rust libraries.
			apt-cache show "linux-lib-rust-$kernel" >/dev/null 2>&1 || continue
			build "$kernel" "/usr/src/linux-headers-$kernel"
		done
		;;
	arch)
		system=arch
		# Kernels reach core-testing before users get them.
		printf '\n[core-testing]\nInclude = /etc/pacman.d/mirrorlist\n' >> /etc/pacman.conf
		pacman -Syu --noconfirm --needed base-devel pahole curl kmod
		# Retry slow archive transfers while leaving package verification to pacman.
		arch_config=$(mktemp)
		trap 'rm -f "$arch_config"' EXIT
		sed '/^\[options\]$/a XferCommand = /usr/bin/curl --fail --location --retry 3 --connect-timeout 15 --speed-limit 1024 --speed-time 20 --output %o %u' \
			/etc/pacman.conf > "$arch_config"
		declare -A current_arch_versions=()
		for repository in core core-testing; do
			package=$(pacman -Si "$repository/linux-headers" 2>/dev/null | awk '/^Version/ { print $3 }') || true
			[[ -n $package ]] || continue
			current_arch_versions[$package]=1
			build_arch -S "$repository/linux-headers"
		done
		if [[ -z $release_url ]]; then
			archive=https://archive.archlinux.org/packages/l/linux-headers
			archived_versions=$(curl -fsSL --retry 3 "$archive/" |
				sed -nE 's/.*href="linux-headers-([0-9]+(\.[0-9]+){1,2}\.arch[0-9]+-[0-9]+)-x86_64\.pkg\.tar\.zst".*/\1/p' |
				sort -Vru)
			[[ -n $archived_versions ]] || fail "no x86-64 linux-headers packages in the Arch archive"
			archived_count=0
			for package in $archived_versions; do
				supported "$package" || break
				[[ -z ${current_arch_versions[$package]-} ]] || continue
				build_arch -U "$archive/linux-headers-$package-x86_64.pkg.tar.zst"
				archived_count=$((archived_count + 1))
				[[ $archived_count -lt 13 ]] || break
			done
		fi
		;;
	*) fail "unsupported distribution $ID" ;;
esac
[[ -z $failed ]] || fail "failed to build for:$failed"
