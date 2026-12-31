#!/usr/bin/env bash
# Run a long check on a disposable Google Cloud VM. This costs money.
#
#   scripts/gcp.sh fstests SHARD/SHARDS [GROUP or TEST...]   default group: auto
#   scripts/gcp.sh kasan SHARD/SHARDS [GROUP or TEST...]     on a debug kernel
#   scripts/gcp.sh fuzz [SECONDS_PER_TARGET]                 default: 3600
#   scripts/gcp.sh bench BASE_REVISION [ROUNDS]              HEAD against BASE
#   scripts/gcp.sh wait NAME                                 follow a VM again
#
# CARRYFS_GCP_PROJECT is required. ZONE, MACHINE and MAX_HOURS override the
# defaults. DRY_RUN=1 prints the command that would create the VM.
#
# It tests the committed HEAD. Results go to build/gcp/NAME and are copied every
# few minutes. The VM is deleted when the job ends, and Google deletes it after
# MAX_HOURS even if this script dies.
set -euo pipefail
cd "$(dirname "$0")/.."
# Bash reads a script while it runs. The braces make it read all of this first,
# because following a job takes hours and the file may change meanwhile.
{
provisioning=SPOT disk=pd-balanced

project=${CARRYFS_GCP_PROJECT:?set it to the project to bill}
zone=${ZONE:-us-central1-a}
job=${1:-}
shift || true
at=(--project "$project" --zone "$zone")

# Ubuntu images refuse root logins. Accounts that gcloud creates have sudo.
remote() { gcloud compute ssh "runner@$name" "${at[@]}" --quiet --command "$1" -- -o ServerAliveInterval=30; }

# tar exits 1 when a file changes under it, which a running job makes likely.
# Benchmarks keep sparse volume images of many GiB beside their results.
copy_results() {
	remote "sudo tar -C /home/runner/job/results --exclude='*.img' -cf - . || [ \$? = 1 ]" >"$out.tar" && tar -xf "$out.tar" -C "$out"
}

follow() {
	local out=build/gcp/$name misses=0
	mkdir -p "$out"
	until [[ -f $out/exit-status ]]; do
		sleep "${POLL_SECONDS:-180}"
		if copy_results; then
			misses=0
		elif ((++misses >= 6)); then
			rm -f "$out.tar"
			echo "$name stopped answering, perhaps preempted; partial results are in $out" >&2
			echo "check that it is gone: gcloud compute instances list --project $project" >&2
			return 1
		fi
	done
	# The job may have ended while the last copy was being read.
	copy_results
	rm -f "$out.tar"
	gcloud compute instances delete "$name" "${at[@]}" --quiet
	if [[ -d $out/corpus ]]; then
		mkdir -p fuzz/corpus
		cp -r "$out/corpus/." fuzz/corpus/
	fi
	tail -5 "$out/job.log"
	echo "results: $out"
	return "$(<"$out/exit-status")"
}

case $job in
wait)
	name=$1
	follow
	exit
	;;
fstests | kasan)
	[[ ${1:-} =~ ^[0-9]+/[0-9]+$ ]] || set -- 1/1 "$@"
	machine=${MACHINE:-c3d-standard-4} hours=${MAX_HOURS:-10}
	name=${1/\//of}
	;;
fuzz)
	[[ $# -gt 0 ]] || set -- 3600
	machine=${MACHINE:-c3d-standard-8} hours=${MAX_HOURS:-$((5 * $1 / 3600 + 1))}
	name=${1}s
	;;
bench)
	base=$(git rev-parse "$1")
	git merge-base --is-ancestor "$base" HEAD || { echo "$1 is not an ancestor of HEAD" >&2; exit 1; }
	set -- "$base" "${2:-6}"
	# Not a Spot machine: preemption would waste the finished rounds.
	provisioning=STANDARD disk=hyperdisk-balanced
	machine=${MACHINE:-c4-standard-4-lssd} hours=${MAX_HOURS:-6}
	name=${base:0:7}
	;;
*)
	sed -n '2,/^set/{/^set/d;s/^# \{0,1\}//;p}' "$0" >&2
	exit 2
	;;
esac

[[ -z $(git status --porcelain) ]] || echo "warning: uncommitted changes are not tested" >&2
revision=$(git rev-parse HEAD)
name=carryfs-$job-$name-$(date -u +%m%d-%H%M%S)
create=(gcloud compute instances create "$name" "${at[@]}" --machine-type "$machine"
	--provisioning-model $provisioning --max-run-duration "${hours}h" --instance-termination-action DELETE
	--image-family ubuntu-2604-lts-amd64 --image-project ubuntu-os-cloud
	--boot-disk-size 50GB --boot-disk-type $disk
	--no-service-account --no-scopes)
if [[ -n ${DRY_RUN:-} ]]; then
	printf '%q ' "${create[@]}"
	echo
	exit
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git bundle create --quiet "$work/carryfs.bundle" HEAD
cp scripts/gcp-job.sh "$work/"
[[ $job != fuzz || ! -d fuzz/corpus ]] || tar -C fuzz/corpus -cf "$work/corpus.tar" .

"${create[@]}"
# Until the job starts, a failure here would leave an idle VM running.
trap 'rm -rf "$work"; gcloud compute instances delete "$name" "${at[@]}" --quiet' EXIT
for try in {1..20}; do
	remote 'mkdir -p job' && break
	[[ $try -lt 20 ]] || { echo "$name does not accept SSH" >&2; exit 1; }
	sleep 10
done
gcloud compute scp "${at[@]}" --quiet "$work"/* "runner@$name:job/"
# A systemd unit, so a dropped connection does not stop the job.
printf -v command '%q ' bash gcp-job.sh "$revision" "$job" "$@"
remote "sudo mkdir -p job/results && sudo systemd-run --unit carryfs-job --working-directory /home/runner/job $command"
trap 'rm -rf "$work"' EXIT
echo "$name is running $job; to follow it again: scripts/gcp.sh wait $name"
follow
exit $?
}
