#!/usr/bin/env bash
# Publish module assets to a GitHub release. Complete pairs can be retried.
set -euo pipefail
repo=$1 tag=$2
mkdir -p "$3"
cd "$3"

release=$(gh api "repos/$repo/releases/tags/$tag" --jq .id)
assets=$(gh api --paginate "repos/$repo/releases/$release/assets?per_page=100" \
	--jq '.[] | [.name, .id, .state, .digest] | @tsv')
declare -A ids=() states=() digests=() modules=()
while IFS=$'\t' read -r name id state digest; do
	case $name in
		carryfs-"${tag#v}"-linux-module-*.ko) modules[$name]=1 ;;
		carryfs-"${tag#v}"-linux-module-*.ko.sha256) ;;
		*) continue ;;
	esac
	ids[$name]=$id
	states[$name]=$state
	digests[$name]=$digest
done <<< "$assets"

shopt -s nullglob
for name in carryfs-"${tag#v}"-linux-module-*.ko; do
	modules[$name]=1
done

delete_asset() {
	if [[ -n ${ids[$1]-} ]]; then
		gh api --method DELETE "repos/$repo/releases/assets/${ids[$1]}"
	fi
}

for name in "${!modules[@]}"; do
	checksum=$name.sha256
	if [[ ${states[$name]-} == uploaded ]]; then
		[[ ${states[$checksum]-} != uploaded ]] || continue
		# Hash the published binary, since a rebuild can produce different bytes.
		digest=${digests[$name]#sha256:}
		if [[ ! $digest =~ ^[a-f0-9]{64}$ ]]; then
			echo "Missing SHA-256 digest for published asset $name" >&2
			exit 1
		fi
	else
		[[ -f $name && -f $checksum ]] || continue
		actual=$(sha256sum "$name")
		digest=${actual%% *}
		read -r expected _ < "$checksum"
		if [[ $digest != "$expected" ]]; then
			echo "Checksum mismatch for staged module $name" >&2
			exit 1
		fi
	fi
	# Remove an orphaned checksum before making its replacement binary visible.
	delete_asset "$checksum"
	if [[ ${states[$name]-} != uploaded ]]; then
		delete_asset "$name"
		gh release upload "$tag" "$name" --repo "$repo"
	fi
	printf '%s  %s\n' "$digest" "$name" > "$checksum"
	gh release upload "$tag" "$checksum" --repo "$repo"
done
