#!/bin/sh
# Writes release-manifest.json for a release to stdout (docs/design/cluster.md#releases).
#
#   scripts/release-manifest.sh <tag> <channel> <dist> <seiji>
#
# <tag>      the release tag, v<version>
# <channel>  stable or canary
# <dist>     the directory with the release's .tar.gz files
# <seiji>    a seiji binary of this tag that runs here: `seiji release schema` gives the schema
#
# Run from a checkout of the tag: the commit is the tag's, and updates_from and host come from
# release/requirements.json. The repository is $GITHUB_REPOSITORY (owner/name).
set -eu

tag=$1 channel=$2 dist=$3 seiji=$4
: "${GITHUB_REPOSITORY:?set GITHUB_REPOSITORY to owner/name}"
case $channel in stable | canary) ;; *) echo "channel must be stable or canary, not $channel" >&2; exit 1 ;; esac

commit=$(git rev-parse "refs/tags/$tag^{commit}")
schema=$("$seiji" release schema)

artifacts='[]'
for path in "$dist"/*.tar.gz; do
	file=${path##*/}
	case $file in
	"seiji-tern-plugin-$tag.tar.gz") name=seiji-tern-plugin target=any ;;
	"seiji-sim-$tag-"*) name=seiji-sim target=${file#"seiji-sim-$tag-"} target=${target%.tar.gz} ;;
	"seiji-$tag-"*) name=seiji target=${file#"seiji-$tag-"} target=${target%.tar.gz} ;;
	*) echo "unknown release file $file" >&2; exit 1 ;;
	esac
	bytes=$(wc -c <"$path" | tr -d ' ')
	sha256=$(shasum -a 256 "$path" | cut -d ' ' -f 1)
	artifacts=$(printf '%s' "$artifacts" | jq -c \
		--arg name "$name" --arg target "$target" --argjson bytes "$bytes" --arg sha256 "$sha256" \
		--arg url "https://github.com/$GITHUB_REPOSITORY/releases/download/$tag/$file" \
		'. + [{name: $name, target: $target, url: $url, bytes: $bytes, sha256: $sha256}]')
done
[ "$artifacts" != '[]' ] || { echo "no .tar.gz in $dist" >&2; exit 1; }

jq -n --arg version "${tag#v}" --arg commit "$commit" --arg channel "$channel" \
	--argjson schema "$schema" --argjson artifacts "$artifacts" --slurpfile req release/requirements.json \
	'{version: $version, commit: $commit, channel: $channel, schema: $schema,
	  updates_from: $req[0].updates_from, host: $req[0].host, artifacts: $artifacts}'
