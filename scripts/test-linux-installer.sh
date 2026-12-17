#!/usr/bin/env bash
# Offline ownership, menu and failure checks. Real signatures are exercised by release smoke tests.
set -euo pipefail
bash -n install.sh
root=$(mktemp -d)
trap 'rm -rf -- "$root"' EXIT
export HOME="$root/user space" LANG=C LC_ALL=C
export XDG_DATA_HOME="$HOME/.local/share"
unset RINTAWA_HOME
base=$HOME/.local
app=$base/lib/rintawa
link=$base/bin/rintawa
profile=$XDG_DATA_HOME/rintawa
menu=$XDG_DATA_HOME/applications/rintawa.desktop

# Keep all filesystem and menu logic real. Stub only the network and the signed payload.
fixture() (
    source ./install.sh
    default=$prefix
    fetch_indexes() {
        manifest=$work/manifest
        echo '{"bytes":100,"commit":"abcdef00"}' > "$manifest"
        size=100 build=7 commit=abcdef00
    }
    prepare_pair() {
        mkdir "$pair"
        touch "$pair"/{rintawa,rintawa-launcher,release.json,signature.ed25519}
    }
    bootstrap() {
        printf '%s %s\n' "$kit" "$headless" > "$prepared/selection"
        echo icon > "$work/icon.png"
    }
    options "$@"
    exec 3<&0
    trap cleanup EXIT
    choose_installation
    if [[ $action == uninstall ]]; then uninstall; return; fi
    work=$(mktemp -d "$root/work-XXXXXXXX")
    fetch_indexes
    install_program
)

fixture --dry-run > /dev/null
fixture <<< q > /dev/null
[[ ! -e $profile && ! -e $app ]]
fixture <<< y > /dev/null
[[ -L $link && $link -ef $app/rintawa ]]
grep -Fq "Exec=\"$app/rintawa-launcher\" --home \"$profile\"" "$menu"
grep -Fxq 'true false' "$profile/selection"
echo custom > "$profile/selection"
echo changed > "$menu"
fixture --yes >/dev/null
(
    flock -s 7
    if fixture --uninstall --yes > "$root/lease" 2>&1; then exit 1; fi
    grep -q 'Close Rintawa' "$root/lease"
) 7>"$app/.rintawa-running.lock"
fixture <<< $'3\ny' > /dev/null
[[ ! -L $link && ! -e $app && $(cat "$menu") == changed ]]
fixture --yes > /dev/null
[[ $(cat "$profile/selection") == custom ]]
fixture --yes --uninstall > /dev/null

mkdir "$app"
ln -s "$root/development" "$link"
fixture <<< $'1\n1\n2\ny' > "$root/plan"
grep -q 'Local Rintawa detected' "$root/plan"
grep -q 'Managed elsewhere' "$root/plan"
grep -Fxq 'false false' "$XDG_DATA_HOME/rintawa-dev/selection"
[[ -f $base/opt/rintawa-dev/lib/rintawa/standalone.json && ! -L $base/opt/rintawa-dev/bin/rintawa ]]
fixture <<< $'3\ny' > "$root/again"
grep -q 'Update Core and launcher' "$root/again"
[[ -d $app && -L $link && ! -e $base/opt/rintawa-dev/lib/rintawa ]]
if fixture --uninstall --yes >/dev/null 2>&1; then exit 1; fi
fixture --new --headless --yes >/dev/null
grep -Fxq 'false true' "$XDG_DATA_HOME/rintawa-dev-2/selection"

# A late menu conflict must also unwind the icon, links and staged Home.
export XDG_DATA_HOME="$root/conflict"
mkdir "$XDG_DATA_HOME"
touch "$XDG_DATA_HOME/applications"
set +e
fixture --new --yes > "$root/conflict.log" 2>&1
rc=$?
set -e
[[ $rc != 0 && ! -e $XDG_DATA_HOME/rintawa-dev-3 && ! -L $base/opt/rintawa-dev-3/bin/rintawa ]]
[[ -z $(find "$XDG_DATA_HOME" -name '*.png' -print -quit) ]]

(
    source ./install.sh
    work=$root
    head -c 64 /dev/zero > "$root/invalid"
    if (verify "$kit_public" "$root/plan" "$root/invalid") 2>/dev/null; then exit 1; fi
)
echo 'Linux installer checks passed'
