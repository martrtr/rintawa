#!/usr/bin/env bash
# Upload immutable archives before updating either platform index.
set -euo pipefail

feed=${1:?feed directory required}
channel=${GITHUB_REF_NAME:?}
case "$channel" in dev|main) ;; *) exit 1 ;; esac
tag="updates-$channel"
repository="repos/$GITHUB_REPOSITORY"
base="$GITHUB_SERVER_URL/$GITHUB_REPOSITORY/releases/download/$tag"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

is_current() {
    local head
    head=$(gh api "$repository/commits/$channel" --jq .sha) || exit 1
    if [[ "$head" != "$GITHUB_SHA" ]]; then
        echo "Skipping superseded build $GITHUB_SHA"
        exit 0
    fi
}

is_current
if ! gh release view "$tag" >/dev/null; then
    gh release create "$tag" --target "$GITHUB_SHA" --prerelease --latest=false \
        --title "Rintawa · $channel" \
        --notes "Rolling signed builds for $channel. Each platform index identifies the exact commit and archive digest. The tag marks the start of the channel."
fi

indexes=("$feed/$channel/linux-x86_64.json" "$feed/$channel/windows-x86_64.json")
gh release view "$tag" --json assets --jq '.assets[].name' > "$work/assets"
for index in "${indexes[@]}"; do
    name=$(basename "$index")
    if grep -Fxq "$name" "$work/assets"; then
        gh release download "$tag" --pattern "$name" --dir "$work"
        jq -e --argjson number "$GITHUB_RUN_NUMBER" --arg sha "$GITHUB_SHA" \
            '.identity.build < $number or (.identity.build == $number and .identity.commit == $sha)' \
            "$work/$name" >/dev/null
    fi
    hash=$(jq -er '.digest | capture("^sha256:(?<hash>[a-f0-9]{64})$").hash' "$index")
    if ! grep -Fxq "$hash.rtw" "$work/assets"; then
        gh release upload "$tag" "$feed/archives/$hash.rtw"
    fi
    # Verify the public download, including the Range behavior Packages needs.
    url="$base/$hash.rtw"
    curl --fail --silent --show-error --location --retry 3 "$url" -o "$work/$hash.rtw"
    echo "$hash  $work/$hash.rtw" | sha256sum --check
    status=$(curl --fail --silent --show-error --location --retry 3 --range 1-1024 \
        --output "$work/range" --write-out '%{http_code}' "$url")
    test "$status" = 206
    cmp "$work/range" <(head -c 1025 "$work/$hash.rtw" | tail -c 1024)
done

is_current
for index in "${indexes[@]}"; do
    name=$(basename "$index")
    if ! gh release upload "$tag" --clobber "$index"; then
        # --clobber removes the old name first. Restore it on transfer failure.
        if [[ -f "$work/$name" ]]; then gh release upload "$tag" "$work/$name"; fi
        exit 1
    fi
    curl --fail --silent --show-error --location --retry 3 "$base/$name" | cmp "$index" -
done

# Keep the last four pairs for clients with a cached index. Only manage
# generated, content-addressed archives in this channel's rolling release.
gh release view "$tag" --json assets --jq \
    '[.assets[] | select(.name | test("^[0-9a-f]{64}[.]rtw$"))] | sort_by(.createdAt) | reverse | .[8:][] | .name' |
while read -r asset; do
    if [[ ! -f "$feed/archives/$asset" ]]; then
        gh release delete-asset "$tag" "$asset" --yes
    fi
done
