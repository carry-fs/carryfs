#!/usr/bin/env bash
# Runs on a disposable Ubuntu 26.04 VM that scripts/gcp.sh creates. It replaces
# the kernel, installs packages and reboots, so do not run it anywhere else.
# Usage: gcp-job.sh REVISION fstests SHARD/SHARDS [GROUP or TEST...]
#        gcp-job.sh REVISION kasan SHARD/SHARDS [GROUP or TEST...]
#        gcp-job.sh REVISION fuzz SECONDS_PER_TARGET
#        gcp-job.sh REVISION bench BASE_REVISION ROUNDS
# Expects carryfs.bundle, and optionally corpus.tar, in the current directory.
# Writes results/, and results/exit-status last.
set -euo pipefail
args=("$@")
revision=$1 job=$2
shift 2
top=$PWD
results=$top/results
mkdir -p "$results"
trap 'echo $? >"$results/exit-status"' EXIT
exec >>"$results/job.log" 2>&1
echo "== $(date -u +%FT%TZ) $job on $(uname -r)"
export HOME=/root DEBIAN_FRONTEND=noninteractive
export PATH=$HOME/.cargo/bin:$PATH

install() {
	local apt=(apt-get -o DPkg::Lock::Timeout=300 install -y --no-install-recommends) try
	# Some mirror servers send so slowly that no timeout of apt's fires. A new
	# attempt picks another server and resumes the download. The pause outlasts
	# short outages.
	for try in {1..15}; do
		timeout 120 "${apt[@]}" --download-only "$@" && break
		sleep 20
	done
	"${apt[@]}" "$@"
}

rust() {
	curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain "$1"
}

checkout() {
	# Background updates hold the package lock and disturb measurements.
	cloud-init status --wait || true
	systemctl disable --now unattended-upgrades apt-daily.timer apt-daily-upgrade.timer
	# A stalled mirror connection once held a job for its whole life.
	printf 'Acquire::Retries "5";\nAcquire::http::Timeout "20";\n' \
		>/etc/apt/apt.conf.d/90-carryfs
	# The mirror for Google's zones has stalled and failed; the main one has not.
	sed -i 's/[a-z0-9-]*\.gce\.archive\.ubuntu/archive.ubuntu/' /etc/apt/sources.list.d/ubuntu.sources
	apt-get update
	install build-essential ca-certificates curl git python3
	git clone "$top/carryfs.bundle" "$top/carryfs"
	git -C "$top/carryfs" checkout --detach "$revision"
}

# Ubuntu's GCP kernel has no Rust libraries, so the driver needs the generic
# kernel. Take the newest release of the series that the driver targets.
generic_kernel() {
	kernel=$(apt-cache search --names-only '^linux-lib-rust-7\.0\..*-generic$' |
		awk '{print $1}' | sed 's/^linux-lib-rust-//' | sort -V | tail -1)
	install "linux-image-$kernel" "linux-modules-$kernel" "linux-headers-$kernel" \
		"linux-lib-rust-$kernel" dwarves kmod
	rustc=$(sed -n 's/^CONFIG_RUSTC_VERSION_TEXT="\{0,1\}rustc \([0-9]*\.[0-9]*\).*/\1/p' \
		"/usr/src/linux-headers-$kernel/include/config/auto.conf")
	install "rustc-$rustc"
}

# Build Ubuntu's source with checks for memory misuse, lock order and leaks.
# fstests fails a test when any of them reports something.
debug_kernel() {
	install bindgen bison clang cpio dwarves flex kmod libelf-dev libssl-dev \
		linux-source-7.0.0 lld llvm rust-1.93-src rustc-1.93 zstd
	tar -C "$top" -xf /usr/src/linux-source-7.0.0.tar.bz2
	cd "$top/linux-source-7.0.0"
	cat >debug.config <<-'CONFIG'
		CONFIG_LOCALVERSION="-carryfs-debug"
		CONFIG_RUST=y
		# CONFIG_WERROR is not set
		# CONFIG_IGH_ECAT is not set
		CONFIG_KASAN=y
		CONFIG_KASAN_VMALLOC=y
		CONFIG_PROVE_LOCKING=y
		CONFIG_DEBUG_ATOMIC_SLEEP=y
		CONFIG_DEBUG_KMEMLEAK=y
		CONFIG_DEBUG_LIST=y
		CONFIG_DEBUG_VM=y
		CONFIG_BLK_DEV_LOOP=y
		CONFIG_BLK_DEV_NVME=y
		CONFIG_SCSI_VIRTIO=y
		CONFIG_SCSI_DEBUG=m
		CONFIG_VIRTIO_NET=y
		CONFIG_GVE=y
		CONFIG_BLK_DEV_DM=y
		CONFIG_DM_CRYPT=y
		CONFIG_DM_DELAY=y
		CONFIG_DM_FLAKEY=y
		CONFIG_DM_LOG_WRITES=y
		CONFIG_DM_SNAPSHOT=y
		CONFIG_DM_THIN_PROVISIONING=y
		CONFIG_DM_ZERO=y
		CONFIG_FUSE_FS=y
		CONFIG_OVERLAY_FS=y
		CONFIG_FAIL_MAKE_REQUEST=y
		CONFIG_FAULT_INJECTION=y
		CONFIG_FAULT_INJECTION_DEBUG_FS=y
	CONFIG
	# Rust and KASAN together need Clang. The module build reads this too.
	export LLVM=1
	local rust=(RUSTC=rustc-1.93 HOSTRUSTC=rustc-1.93 RUST_LIB_SRC="$(echo /usr/src/rustc-1.93*/library)")
	make "${rust[@]}" defconfig
	scripts/kconfig/merge_config.sh -m .config debug.config
	make "${rust[@]}" olddefconfig
	local option
	for option in RUST KASAN PROVE_LOCKING DEBUG_KMEMLEAK; do
		grep "^CONFIG_$option=y" .config
	done
	make "${rust[@]}" -j"$(nproc)" bzImage modules
	make "${rust[@]}" modules_install install
	kernel=$(make -s "${rust[@]}" kernelrelease)
	# KASAN doubles the stack, and its red zones enlarge every frame.
	export MAX_FRAME=8192
}

# Start this script again on the installed kernel, now and after every crash.
reboot_to_kernel() {
	cat >/etc/systemd/system/carryfs-resume.service <<-UNIT
		[Unit]
		After=network-online.target
		[Service]
		WorkingDirectory=$top
		IgnoreSIGPIPE=no
		ExecStart=/bin/bash $top/gcp-job.sh ${args[*]}
		[Install]
		WantedBy=multi-user.target
	UNIT
	systemctl enable carryfs-resume.service
	echo 'kernel.panic = 10' >/etc/sysctl.d/90-carryfs.conf
	rm -f /boot/vmlinuz-*-gcp /etc/default/grub.d/40-force-partuuid.cfg
	update-grub
	touch "$top/prepared"
	trap - EXIT
	sync
	systemctl reboot
	sleep infinity
}

prepare_fstests() {
	checkout
	install acl attr automake bc dbench dmsetup e2fsprogs fio gawk indent libacl1-dev \
		libaio-dev libattr1-dev libcap-dev libgdbm-compat-dev libgdbm-dev libtool \
		libtool-bin liburing-dev lvm2 pkg-config psmisc quota sqlite3 \
		thin-provisioning-tools uuid-dev uuid-runtime xfslibs-dev xfsprogs
	if [[ $job == kasan ]]; then debug_kernel; else generic_kernel; fi
	cd "$top/carryfs"
	scripts/kernel-build.sh "/lib/modules/$kernel/build"
	rust stable
	cargo build --release --locked -p carryfs-core -p carryfs-fuse
	# The commit that CI pins its log replay tool to.
	git init "$top/fstests"
	git -C "$top/fstests" fetch --depth 1 https://github.com/kdave/xfstests \
		22348afe338c0f6d540c0d7ef0db749eaa51b218
	git -C "$top/fstests" checkout --detach FETCH_HEAD
	make -C "$top/fstests" -j"$(nproc)"
	useradd -m fsgqa
	useradd fsgqa2
	useradd 123456-fsgqa --badname
	chmod a+x /home/runner
}

# Usage: run_fstests SHARD/SHARDS [GROUP or TEST...]
run_fstests() {
	local shard=${1%/*} shards=${1#*/} fstests=$top/fstests out=$results/fstests
	shift
	[[ $# -gt 0 ]] || set -- auto
	mkdir -p "$out/failed"
	if [[ $1 == */* ]]; then
		printf '%s\n' "$@"
	else
		awk -v group="$1" '/^[0-9]/ { for (i = 2; i <= NF; i++) if ($i == group) print "generic/" $1 }' \
			"$fstests/tests/generic/group.list"
	fi | awk -v n="$shards" -v k="$shard" 'NR % n == k % n' >"$out/tests"

	insmod "$top/carryfs/linux/carryfs.ko"
	mount -t tmpfs -o size=8G tmpfs /mnt
	export CARRYFS_FSTESTS_DIR=/mnt
	# A crash or a hang costs the rest of its batch, whose tests count as missing.
	split -l 10 -d -a 3 "$out/tests" "$top/batch-"
	local batch name status
	for batch in "$top"/batch-*; do
		name=${batch##*/}
		if [[ -f $out/$name.log ]]; then
			[[ -f $out/$name.done || -f $out/$name.dmesg ]] ||
				journalctl -k -b -1 --no-pager | tail -400 >"$out/$name.dmesg"
			continue
		fi
		mapfile -t tests <"$batch"
		echo "$(date -u +%T) $name: ${tests[*]}"
		: >"$out/$name.log"
		sync -f "$out"
		status=0
		timeout 2700 bash "$top/carryfs/linux/tests/fstests/run.sh" "$fstests" "${tests[@]}" \
			>>"$out/$name.log" 2>&1 </dev/null || status=$?
		for test in $(sed -n 's/^Failures: //p' "$out/$name.log"); do
			for part in out.bad dmesg kmemleak full; do
				[[ ! -f $fstests/results/$test.$part ]] ||
					tail -c 200000 "$fstests/results/$test.$part" >"$out/failed/${test//\//-}.$part"
			done
		done
		if [[ $status == 124 ]]; then
			echo w >/proc/sysrq-trigger
			sleep 2
			dmesg | tail -1000 >"$out/$name.dmesg"
			sync -f "$out"
			echo b >/proc/sysrq-trigger
			sleep infinity
		fi
		touch "$out/$name.done"
	done

	# 003, 192, 392, 622: access times are not stored. 417: no extended attributes.
	# 563: writeback does not preserve cgroup I/O ownership. 683, 684, 696:
	# setuid and setgid are not stored. 705: no FIEMAP. 730: cached data stays
	# readable after the device is gone.
	printf 'generic/%s\n' 003 192 392 417 563 622 683 684 696 705 730 >"$out/known"
	local list
	for list in Ran 'Not run' Failures; do
		sed -n "s/^$list: //p" "$out"/batch-*.log | tr ' ' '\n' | sed '/^$/d' | sort -u >"$out/$list"
	done
	sort -u "$out/tests" | comm -23 - "$out/Ran" >"$out/missing"
	comm -13 "$out/known" "$out/Failures" >"$out/unexpected"
	echo "tests $(wc -l <"$out/tests"), not run $(wc -l <"$out/Not run"), failed $(wc -l <"$out/Failures")"
	echo "unexpected failures: $(paste -sd' ' "$out/unexpected")"
	echo "missing results: $(paste -sd' ' "$out/missing")"
	[[ ! -s $out/unexpected && ! -s $out/missing ]]
}

run_fuzz() {
	checkout
	rust nightly
	cargo install cargo-fuzz --locked
	cd "$top/carryfs"
	# The launcher copies results/ while the job runs, so the corpus and any
	# crash outlive a preempted VM.
	mkdir -p "$results"/{corpus,artifacts,logs} build
	ln -s "$results/corpus" fuzz/corpus
	ln -s "$results/artifacts" fuzz/artifacts
	ln -s "$results/logs" build/check-fuzz
	[[ ! -f $top/corpus.tar ]] || tar -xf "$top/corpus.tar" -C fuzz/corpus
	FUZZ_SECONDS=$1 FUZZ_FORK=$(nproc) bash scripts/check-fuzz.sh
}

# Usage: prepare_bench BASE_REVISION
prepare_bench() {
	checkout
	install exfatprogs fuse3 gdisk util-linux
	generic_kernel
	rust stable
	git -C "$top/carryfs" worktree add --detach "$top/base" "$1"
	local arm
	for arm in base carryfs; do
		cd "$top/$arm"
		scripts/kernel-build.sh "/lib/modules/$kernel/build"
		cargo fetch --locked
		python3 "$top/carryfs/benchmarks/run.py" build --source "$top/$arm" --out "$top/bin-$arm"
	done
}

# Alternate the two builds in every round, so that drift hits both. ext4 and
# exFAT are the same in both, so their differences show the noise.
run_bench() {
	local rounds=$2 disk=/dev/disk/by-id/google-local-nvme-ssd-0 part fs list=()
	if [[ ! -b $(realpath "$disk")p4 ]]; then
		sgdisk --zap-all "$disk"
		for part in 1 2 3 4; do sgdisk -n "$part:0:+20G" "$disk"; done
		partprobe "$disk"
		udevadm settle
	fi
	part=0
	for fs in carryfs carryfs-kernel ext4 exfat; do
		part=$((part + 1))
		list+=("{\"fs\": \"$fs\", \"device\": \"$(realpath "$disk")p$part\", \"mount\": \"/mnt/$fs\"}")
	done
	echo "{\"rounds\": 1, \"mount_mode\": \"root\", \"native_ro\": false, \"latency\": false,
		\"disks\": [{\"name\": \"local-ssd\", \"filesystems\": [$(IFS=,; echo "${list[*]}")]}]}" >"$top/bench.json"
	cd "$top/carryfs"
	local round arm arms
	for ((round = 1; round <= rounds; round++)); do
		arms=(base carryfs)
		((round % 2)) || arms=(carryfs base)
		for arm in "${arms[@]}"; do
			insmod "$top/$arm/linux/carryfs.ko"
			python3 benchmarks/run.py run --config "$top/bench.json" --format-devices --governor keep \
				--systems carryfs carryfs-kernel ext4 exfat --bin-dir "$top/bin-$arm/release" \
				--out "$results/bench/$arm-$round"
			rmmod carryfs
		done
	done
	python3 benchmarks/paired.py "$results/bench" | tee "$results/bench/summary.md"
}

case $job in
bench)
	if [[ ! -f $top/prepared ]]; then
		prepare_bench "$1"
		reboot_to_kernel
	fi
	run_bench "$@"
	;;
fstests | kasan)
	if [[ ! -f $top/prepared ]]; then
		prepare_fstests
		reboot_to_kernel
	fi
	run_fstests "$@"
	;;
fuzz) run_fuzz "$@" ;;
*)
	echo "unknown job: $job" >&2
	exit 2
	;;
esac
