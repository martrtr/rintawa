#!/usr/bin/env bash
# Per-user Linux installer. Keep stdin available for the rest of a piped script.
set -euo pipefail
umask 077
unset CDPATH UNZIP UNZIPOPT ZIPINFO ZIPINFOOPT

# Pinned Ed25519 public keys (SubjectPublicKeyInfo, DER in Base64).
app_public='MCowBQYDK2VwAyEAvQ74KUzgrdh23ITSHIkOVUsOKLcKUu9rP/5IiyXsaCI='
kit_public='MCowBQYDK2VwAyEAdVd3R0RZkT/g6we0mbSqZIeY0aymxN9e368sM3RhZow='
platform=linux-x86_64
programs=(rintawa rintawa-launcher)
prefix=$HOME/.local
data=${XDG_DATA_HOME:-$HOME/.local/share}
home=${RINTAWA_HOME:-$data/rintawa}
channel=dev
action=install
yes=false dry=false links=true desktop=true kit=true headless=false
work='' stage='' scratch=''
created=()
lang=${LC_ALL:-${LC_MESSAGES:-${LANG:-}}}
cyan='' dim='' reset=''
if [[ -t 1 && ! -v NO_COLOR && ${TERM:-} != dumb ]]; then
    cyan=$'\e[1;36m' dim=$'\e[2m' reset=$'\e[0m'
fi

tr_msg() { if [[ $lang == ru* ]]; then printf '%s' "$2"; else printf '%s' "$1"; fi; }
fail() { printf '\n  Rintawa · %s\n' "$*" >&2; exit 1; }
exists() { [[ -e $1 || -L $1 ]]; }
cancel() { printf '\n  %s\n' "$(tr_msg 'Cancelled.' 'Отменено.')"; exit 0; }
prompt() {
    printf '\n  %s›%s %s ' "$cyan" "$reset" "$1"
    IFS= read -r answer <&3 || cancel
    answer=${answer,,}
}
confirm() {
    if ! $yes; then
        prompt "$1 [y/N]"
        case $answer in y|yes|д|да) ;; *) cancel ;; esac
    fi
}
cleanup() {
    local item
    for item in "${created[@]}"; do rm -f -- "$item"; done
    for item in "$stage" "$scratch" "$work"; do
        if [[ -n $item ]]; then rm -rf -- "$item"; fi
    done
}

options() {
    while (($#)); do
        case $1 in
            --prefix|--home|--channel)
                [[ -n ${2:-} ]] || fail "Missing argument for $1"
                case $1 in
                    --prefix) prefix=$2 ;;
                    --home) home=$2 ;;
                    --channel) channel=$2 ;;
                esac
                shift ;;
            --new|--update|--uninstall)
                [[ $action == install ]] || fail 'Choose one action.'
                action=${1#--} ;;
            --no-recommended) kit=false ;;
            --headless) headless=true kit=false ;;
            --no-links) links=false ;;
            --no-desktop) desktop=false ;;
            --standalone) ;;
            --dry-run) dry=true ;;
            -y|--yes) yes=true ;;
            -h|--help)
                cat <<'HELP'
curl -fsSL https://raw.githubusercontent.com/martrtr/rintawa/dev/install.sh | bash -s -- [options]

  --new                     Install a separate copy with its own Home
  --update | --uninstall    Manage a standalone installation and keep Home
  --prefix PATH             Program prefix (default ~/.local)
  --home PATH               Data directory (default RINTAWA_HOME or XDG)
  --channel dev|main        Release channel (default dev)
  --no-recommended          Terminal only, without rtwKit
  --headless                Bare server
  --no-links | --no-desktop Skip CLI links or menu entry
  --dry-run                 Show a plan without installing
  -y, --yes                 Approve the requested action without a terminal
HELP
                exit 0 ;;
            *) fail "Unknown option: $1" ;;
        esac
        shift
    done
    [[ $channel == dev || $channel == main ]] || fail 'Expected dev or main'
    [[ $prefix$data$home != *[[:cntrl:]]* ]] || fail 'Invalid path'
    prefix=$(realpath -m -- "$prefix")
    data=$(realpath -m -- "$data")
    home=$(realpath -m -- "$home")
}

paths() {
    app=$prefix/lib/rintawa
    marker=$app/standalone.json
    bindir=$prefix/bin
    name=rintawa
    if [[ $prefix != "$default" ]]; then
        name=rintawa-$(printf %s "$prefix" | sha256sum | cut -c1-10)
    fi
    shortcut=$data/applications/$name.desktop
    icon=$data/icons/hicolor/256x256/apps/$name.png
}

managed() {
    [[ -d $1 && ! -L $1 && -O $1 && -f $1/standalone.json && ! -L $1/standalone.json &&
       -O $1/standalone.json ]] &&
        jq -e '.format == 1 and (.links | type == "boolean")' "$1/standalone.json" >/dev/null 2>&1
}

separate() {
    local id=rintawa-$channel n=1
    while exists "$default/opt/$id" || exists "$data/$id"; do
        ((++n))
        id=rintawa-$channel-$n
    done
    prefix=$default/opt/$id
    home=$data/$id
    paths
}

# A developer checkout, a distro package and a standalone installation can coexist.
# Never run, replace or delete a foreign program just because its name matches.
choose_installation() {
    local item i choice
    local -a copies=()
    paths
    if [[ $action == new ]]; then separate; return; fi
    if [[ $action != install ]]; then
        managed "$app" || fail "$(tr_msg 'No managed installation at' 'Нет управляемой установки в') $app"
        return
    fi
    if managed "$app"; then
        copies+=("$prefix")
    fi
    if [[ $prefix == "$default" ]]; then
        for item in "$default"/opt/rintawa-"$channel"*; do
            [[ -d $item && ! -L $item ]] && managed "$item/lib/rintawa" && copies+=("$item")
        done
    fi
    if ! exists "$app" && { ! $links || { ! exists "$bindir/rintawa" && ! exists "$bindir/rintawa-launcher"; }; } &&
        ((${#copies[@]} == 0)); then return; fi

    printf '\n  %s%s%s\n' "$cyan" "$(tr_msg 'Local Rintawa detected' 'Обнаружена локальная версия Rintawa')" "$reset"
    if ! managed "$app"; then
        if exists "$app"; then printf '  %s\n' "$app"; fi
        for item in "${programs[@]}"; do
            if exists "$bindir/$item"; then printf '  %s → %s\n' "$bindir/$item" "$(realpath -m "$bindir/$item")"; fi
        done
        if exists "$app" || exists "$bindir/rintawa" || exists "$bindir/rintawa-launcher"; then
            printf '  %s\n' "$(tr_msg 'Managed elsewhere. Its files and CLI will stay in place.' 'Установка из другого источника. Её файлы и CLI останутся на месте.')"
        fi
    fi
    if $yes && ! $dry; then
        if managed "$app"; then printf '  --update  ·  --new  ·  --uninstall\n'; exit 0; fi
        fail "$(tr_msg 'Use --new for an isolated copy.' 'Используйте --new для отдельного экземпляра.')"
    fi
    separate
    printf '\n  1   %s\n      %s\n      %s\n' "$(tr_msg 'Install a separate copy' 'Установить отдельный экземпляр')" "$prefix" "$home"
    i=2
    for item in "${copies[@]}"; do
        printf '\n      %s\n  %d   %s\n  %d   %s\n' "$item" "$i" "$(tr_msg 'Update Core and launcher' 'Обновить ядро и лаунчер')" \
            "$((i+1))" "$(tr_msg 'Uninstall, keep Home' 'Удалить программу, сохранить Home')"
        ((i+=2))
    done
    if $dry; then exit 0; fi
    while true; do
        prompt "$(tr_msg 'Choose a number · Q quit' 'Выберите номер · Q выйти')"
        case $answer in
            1) return ;;
            q|й|'') cancel ;;
            [1-9]|[1-9][0-9])
                choice=$answer
                if ((choice < i)); then
                    prefix=${copies[(choice-2)/2]}
                    paths
                    if ((choice%2)); then action=uninstall; else action=update; fi
                    return
                fi ;;
        esac
    done
}

dependencies() {
    local tool manager hint='' libc
    local -a missing=()
    [[ $(uname -sm) == 'Linux x86_64' ]] || fail 'Requires Linux x86_64'
    for tool in jq unzip curl openssl flock; do
        command -v "$tool" >/dev/null || missing+=("${tool/flock/util-linux}")
    done
    if ((${#missing[@]})); then
        for manager in pacman apt dnf zypper; do
            if command -v "$manager" >/dev/null; then
                case $manager in
                    pacman) hint='pacman -S --needed' ;;
                    *) hint="$manager install" ;;
                esac
                break
            fi
        done
        fail "$(tr_msg 'Missing dependencies' 'Нужны пакеты') · $hint ${missing[*]}"
    fi
    libc=$(getconf GNU_LIBC_VERSION) || fail 'Requires glibc 2.34+'
    [[ $libc =~ ^glibc\ ([0-9]+)\.([0-9]+) ]] || fail 'Requires glibc 2.34+'
    ((BASH_REMATCH[1] > 2 || (BASH_REMATCH[1] == 2 && BASH_REMATCH[2] >= 34))) || fail 'Requires glibc 2.34+'
    [[ $(openssl version) =~ ^OpenSSL\ ([3-9]|[1-9][0-9]+)\. ]] || fail 'Requires OpenSSL 3+'
}

download() {
    local url=$1 dest=$2 max=$3 progress=-sS
    if ((max > 1048576)) && [[ -t 2 ]]; then progress='-#'; fi
    curl -q -fL "$progress" --proto '=https' --proto-redir '=https' --max-redirs 4 \
        --retry 2 --connect-timeout 12 --max-time 300 --max-filesize "$max" -o "$dest" "$url" ||
        fail "$(tr_msg 'Download failed' 'Ошибка загрузки') · $url"
    [[ -s $dest && $(stat -c %s "$dest") -le $max ]] || fail 'Unexpected size'
}

checksum() { printf 'sha256:'; sha256sum < "$1" | cut -c1-64; }

archive() {
    local digest bytes
    digest=$(jq -er .digest "$2")
    bytes=$(jq -er .bytes "$2")
    [[ $digest =~ ^sha256:[a-f0-9]{64}$ && $bytes =~ ^[1-9][0-9]{0,8}$ ]] || fail 'Invalid archive index'
    download "$1/${digest#*:}.${3##*.}" "$3" "$bytes"
    [[ $(stat -c %s "$3") == "$bytes" && $(checksum "$3") == "$digest" ]] || fail 'Archive checksum mismatch'
}

verify() {
    printf '%s' "$1" | base64 -d > "$work/public.der"
    [[ $(stat -c %s "$3") == 64 ]] || fail 'Invalid signature length'
    openssl pkeyutl -verify -rawin -pubin -keyform DER \
        -inkey "$work/public.der" -sigfile "$3" -in "$2" >/dev/null ||
        fail "$(tr_msg 'Invalid Ed25519 signature' 'Неверная подпись Ed25519')"
}

member() {
    # Bound decompression, including untrusted metadata before signature verification.
    unzip -p "$1" "$2" | head -c "$(($4+1))" > "$3"
    [[ -s $3 && $(stat -c %s "$3") -le $4 ]] || fail "Invalid ZIP member: $2"
}

fetch_indexes() {
    app_url=https://github.com/martrtr/rintawa/releases/download/updates-$channel
    kit_url=https://github.com/martrtr/rtwKit/releases/download/recommended-$channel
    index=$work/app.json
    manifest=$work/kit.json
    printf '  %s\n' "$(tr_msg 'Checking releases…' 'Проверяем доступные сборки…')"
    download "$app_url/$platform.json" "$index" 131072
    jq -e --arg channel "$channel" --arg platform "$platform" '
        .identity.channel == $channel and .identity.platform == $platform and
        (.identity.commit | test("^[a-f0-9]{40}$")) and
        (.identity.build | type == "number" and floor == . and . > 0) and
        (.bytes | type == "number" and . > 0 and . <= 566231040)' "$index" >/dev/null || fail 'Invalid release'
    build=$(jq -r .identity.build "$index")
    commit=$(jq -r '.identity.commit[:8]' "$index")
    size=$(jq -r .bytes "$index")
}

fetch_kit() {
    download "$kit_url/$platform.json" "$work/envelope" 131072
    jq -er .manifest "$work/envelope" | base64 -d > "$manifest"
    jq -er .signature "$work/envelope" | base64 -d > "$work/signature"
    verify "$kit_public" "$manifest" "$work/signature"
    jq -e --arg channel "$channel" --arg platform "$platform" '
        .format == 1 and .platform == $platform and .channel == $channel and
        (.bytes | type == "number" and . > 0 and . <= 268435456)' "$manifest" >/dev/null || fail 'Invalid kit'
}

prepare_pair() {
    local zip=$work/app.rtw release=$pair/release.json role file key
    archive "$app_url" "$index" "$zip"
    mkdir "$pair"
    member "$zip" release.json "$release" 4096
    member "$zip" signature.ed25519 "$pair/signature.ed25519" 64
    { printf 'rintawa.application@1\n'; cat "$release"; } > "$work/message"
    verify "$app_public" "$work/message" "$pair/signature.ed25519"
    jq -e --slurpfile idx "$index" '.identity == $idx[0].identity' "$release" >/dev/null || fail 'Wrong release'
    key=$(tail -c 32 "$work/public.der" | od -An -v -tu1 | jq -Rs 'scan("[0-9]+") | tonumber' | jq -sc .)
    for role in core launcher; do
        file=rintawa
        if [[ $role == launcher ]]; then file=rintawa-launcher; fi
        member "$zip" "bin/$file" "$pair/$file" 536870912
        [[ $(checksum "$pair/$file") == "$(jq -r ".$role" "$release")" ]] || fail "Invalid $role digest"
        chmod 755 "$pair/$file"
        timeout 15 "$pair/$file" --build-info | jq -e --arg file "$file" --argjson key "$key" \
            --slurpfile release "$release" '. == [$file, {key:$key,identity:$release[0].identity}]' \
            >/dev/null || fail "Unexpected $file build"
    done
}

cli() { timeout 120 "$pair/rintawa" --home "$prepared" "$@" </dev/null; }

bootstrap() {
    local zip=$work/kit.zip file digest id active result instance component grant kind
    local -A instances=() pins=()
    if ! $kit; then
        if $headless; then cli launcher select headless; else cli launcher select terminal; fi
        return
    fi
    archive "$kit_url" "$manifest" "$zip"
    member "$zip" icon.png "$work/icon.png" 1048576
    jq -r '.packages[] | [.file,.digest,(.id // "-"),has("runtime")] | @tsv' "$manifest" > "$work/packages"
    while IFS=$'\t' read -r file digest id active; do
        [[ $file =~ ^[a-zA-Z0-9-]+\.rtw$ ]] || fail 'Invalid RTW name'
        member "$zip" "$file" "$work/$file" 134217728
        [[ $(checksum "$work/$file") == "$digest" ]] || fail "Invalid $file digest"
        if [[ -t 1 ]]; then printf '      %-36s\r' "$file"; fi
        # Templates have no activation subject. Install them on demand.
        [[ $id != - ]] || continue
        if [[ $active == false ]]; then
            cli package-install "$work/$file" >/dev/null
            continue
        fi
        result=$(cli install "$work/$file")
        grep -Fqx "digest = $digest" <<< "$result" || fail "Wrong digest: $file"
        grep -Fqx "subject = $id" <<< "$result" || fail "Wrong package: $file"
        instance=$(sed -n 's/^instance = //p' <<< "$result")
        [[ -n $instance ]] || fail "Missing instance: $file"
        instances[$file]=$instance pins[$file]=$digest
        jq --arg file "$file" '.packages[] | select(.file == $file)' "$manifest" > "$work/package"
        jq -r '.runtime | to_entries[] |  .key as $c | .value[] | [$c,.] | @tsv' \
            "$work/package" > "$work/grants"
        while IFS=$'\t' read -r component grant; do
            cli grant-runtime "$instance" "$component" "$grant" >/dev/null
        done < "$work/grants"
        jq -r --arg instance "$instance" '
            (.preferences // {}) | to_entries[] | .key as $part | .value | to_entries[] |
            "\n[[preferences]]\nscope-id = \"host\"\ninstance-id = \($instance|tojson)\ncomponent-id = \($part|tojson)\nkey = \(.key|tojson)\nvalue = \(.value|tojson)"' \
            "$work/package" >> "$prepared/profiles/baseline.toml"
    done < "$work/packages"
    for kind in updater frontend; do
        IFS=$'\t' read -r file component <<< "$(jq -r ".$kind | @tsv" "$manifest")"
        instance=${instances[$file]}
        if [[ $kind == updater ]]; then
            cli native grant "$instance" "$component" rintawa.application.replace --digest "${pins[$file]}" >/dev/null
        else
            cli launcher approve "$instance" "$component" --trust-native-code --digest "${pins[$file]}" >/dev/null
            cli launcher select "$instance/$component" >/dev/null
        fi
    done
    cli run --once >/dev/null
}

lock_installation() {
    local lock
    for lock in "$app/.rintawa-"{update,running}.lock; do
        [[ ! -L $lock && ( ! -e $lock || -f $lock ) ]] || fail "Unexpected lock: $lock"
    done
    exec 8<>"$app/.rintawa-update.lock" 9<>"$app/.rintawa-running.lock"
    if ! flock -n 8 || ! flock -n 9; then
        fail "$(tr_msg 'Close Rintawa first.' 'Сначала закройте Rintawa.')"
    fi
    managed "$app" || fail 'Installation changed'
    if exists "$app/.rintawa-pending"; then
        fail "$(tr_msg 'Start the launcher to finish the pending update.' 'Запустите лаунчер для завершения обновления.')"
    fi
}

uninstall() {
    local item
    printf '  %s\n  %s\n' "$app" "$(tr_msg 'All Homes will be preserved.' 'Все Home будут сохранены.')"
    if $dry; then return; fi
    confirm "$(tr_msg 'Remove the program?' 'Удалить программу?')"
    lock_installation
    for item in "$shortcut" "$icon" "$data/applications/rintawa.desktop" "$data/icons/hicolor/256x256/apps/rintawa.png"; do
        if [[ -f $item && ! -L $item ]] && jq -e --arg path "$item" --arg hash "$(checksum "$item")" \
            '.[$path] == $hash' "$marker" >/dev/null; then rm -- "$item"; fi
    done
    for item in "${programs[@]}"; do
        if jq -e .links "$marker" >/dev/null && [[ -L $bindir/$item && $(readlink "$bindir/$item") == "$app/$item" ]]; then
            rm -- "$bindir/$item"
        fi
        rm -f -- "$app/$item"
    done
    rm -- "$app/.rintawa-"{running,update}.lock "$marker"
    rmdir --ignore-fail-on-non-empty -- "$app"
    printf '  %s\n' "$(tr_msg 'Removed. Home is unchanged.' 'Программа удалена. Home сохранён.')"
}

installed_build() {
    local file
    for file in "${programs[@]}"; do
        [[ -f $app/$file && -O $app/$file && ! -L $app/$file ]] || fail "Unexpected file: $file"
        timeout 15 "$app/$file" --build-info > "$work/$file.json"
    done
    jq -ser 'select(length == 2 and .[0][0]=="rintawa" and .[1][0]=="rintawa-launcher"
        and .[0][1]==.[1][1]) | .[0][1].identity.build | numbers' \
        "$work/rintawa.json" "$work/rintawa-launcher.json"
}

update() {
    local current pending=$app/.rintawa-pending
    current=$(installed_build) || fail 'Cannot verify installed build'
    printf '  %s\n  Core + Launcher   #%s → #%s  ·  %s  ·  %s\n' "$app" "$current" "$build" "$channel" "$commit"
    if ((build <= current)); then
        printf '  %s\n' "$(tr_msg 'No newer build available.' 'Новых сборок нет.')"
        return
    fi
    if $dry; then return; fi
    confirm "$(tr_msg 'Update both programs?' 'Обновить ядро и лаунчер?')"
    lock_installation
    [[ $(installed_build) == "$current" ]] || fail 'Installation changed'
    stage=$(mktemp -d "$app/.rintawa-stage-XXXXXXXX")
    pair=$stage/pair
    prepare_pair
    jq -e --slurpfile old "$work/rintawa.json" '.[1].key == $old[0][1].key' \
        <("$pair/rintawa" --build-info) >/dev/null || fail 'Signing key mismatch'
    # Publish the same recovery record as the supervisor, Core first, launcher last.
    sync -f "$pair"
    mv -T -- "$pair" "$pending"
    sync -f "$app"
    mv -fT -- "$pending/rintawa" "$app/rintawa"
    sync -f "$app"
    mv -fT -- "$pending/rintawa-launcher" "$app/rintawa-launcher"
    sync -f "$app"
    mv -T -- "$pending" "$stage/complete"
    sync -f "$app"
    printf '  %s #%s\n' "$(tr_msg 'Updated to' 'Установлена сборка')" "$build"
}

checkbox() {
    local mark='[ ]'
    if "$2"; then mark="${cyan}[✓]$reset"; fi
    printf '  %s   %s  %s\n' "$1" "$mark" "$3"
}

plan() {
    local total dist item conflict
    fresh=true
    if [[ -d $home && -n $(find "$home" -mindepth 1 -maxdepth 1 -print -quit) ]]; then
        fresh=false kit=false
    fi
    dist=$(sed -n 's/^PRETTY_NAME="\{0,1\}\([^"]*\)"\{0,1\}$/\1/p' /etc/os-release 2>/dev/null || :)
    while true; do
        total=$size
        if $kit; then
            if [[ ! -f $manifest ]]; then fetch_kit; fi
            total=$((size + $(jq -r .bytes "$manifest")))
        fi
        printf '\n  %s✦  Rintawa%s   %s  ·  #%s  ·  %s\n' "$cyan" "$reset" "$channel" "$build" "$commit"
        printf '  %s────────────────────────────────────────────────────%s\n' "$dim" "$reset"
        printf '  %s · x86_64 · %d.%d MiB\n  Core + Launcher  →  %s\n  Home             →  %s\n\n' \
            "${dist:-Linux}" "$((total/1048576))" "$((total*10/1048576%10))" "$app" "$home"
        if ! $fresh; then
            printf '  %s\n' "$(tr_msg 'Keeping existing Home and launch settings.' 'Сохраняем Home и настройки запуска.')"
        elif ! $headless; then
            checkbox 1 "$kit" "$(tr_msg 'Get recommended extensions' 'Получить рекомендованные расширения')"
        else
            printf '  Headless\n'
        fi
        if $kit; then
            printf '           rtwKit · %s · Web UI · Settings · Packages\n' "$(jq -r '.commit[:8]' "$manifest")"
            printf '           %s\n           %s\n' "$(tr_msg 'Trust the native browser component, local server,' 'Разрешить нативный компонент браузера, локальный сервер,')" \
                "$(tr_msg 'credential settings and network for signed updates.' 'управление ключами и сеть для подписанных обновлений.')"
            if ! command -v xdg-open >/dev/null; then printf '  Web UI → xdg-open (xdg-utils)\n'; fi
        fi
        checkbox 2 "$links" "CLI → $bindir"
        if $kit; then checkbox 3 "$desktop" "$(tr_msg 'Add to applications menu' 'Добавить в меню приложений')"; fi
        conflict=false
        for item in "$bindir/rintawa" "$bindir/rintawa-launcher" "$shortcut" "$icon"; do
            if [[ $item == "$bindir/"* ]]; then $links || continue; elif ! $kit || ! $desktop; then continue; fi
            if exists "$item"; then
                printf '  %s → %s\n' "$(tr_msg 'Already exists' 'Уже существует')" "$item"
                conflict=true
            fi
        done
        if $dry; then return; fi
        if $yes; then
            if $conflict; then fail 'Use --new, --no-links or --no-desktop.'; fi
            return
        fi
        prompt "$(tr_msg 'Number to toggle · Y install · Q quit' 'Цифра меняет выбор · Y установить · Q выйти')"
        case $answer in
            1) if $fresh && ! $headless; then if $kit; then kit=false; else kit=true; fi; fi ;;
            2) if $links; then links=false; else links=true; fi ;;
            3) if $desktop; then desktop=false; else desktop=true; fi ;;
            y|yes|д|да) if ! $conflict; then return; fi ;;
            q|й|n|'') cancel ;;
        esac
    done
}

desktop_quote() {
    # Desktop Entry string escaping is applied after Exec argument escaping.
    printf '"'
    printf '%s' "$1" | sed 's/["$`\\]/\\&/g;s/\\/\\\\/g;s/%/%%/g'
    printf '"'
}

publish() {
    local file src temp title=Rintawa menu_hash='' icon_hash=''
    if $links; then
        mkdir -p -- "$bindir"
        for file in "${programs[@]}"; do
            ln -sT -- "$app/$file" "$bindir/$file"
            created+=("$bindir/$file")
        done
    fi
    if $kit && $desktop; then
        if [[ $prefix != "$default" ]]; then title="Rintawa (${prefix##*/})"; fi
        mkdir -p -- "${shortcut%/*}" "${icon%/*}"
        cat > "$work/entry" <<ENTRY
[Desktop Entry]
Type=Application
Name=$title
Exec=$(desktop_quote "$app/rintawa-launcher") --home $(desktop_quote "$home")
Icon=$name
Terminal=false
Categories=Game;RolePlaying;
ENTRY
        for file in "$icon" "$shortcut"; do
            if [[ $file == "$icon" ]]; then src=icon.png; else src=entry; fi
            # Create in the destination filesystem and link exclusively, even for dangling symlinks.
            temp=$(mktemp "${file%/*}/.rintawa-XXXXXXXX")
            created+=("$temp")
            cat "$work/$src" > "$temp"
            ln -T -- "$temp" "$file"
            created+=("$file")
            rm -- "$temp"
        done
        menu_hash=$(checksum "$work/entry")
        icon_hash=$(checksum "$work/icon.png")
    fi
    jq -n --argjson links "$links" --arg menu "$shortcut" --arg icon "$icon" \
        --arg menu_hash "$menu_hash" --arg icon_hash "$icon_hash" \
        '{format:1,links:$links} + if $menu_hash == "" then {} else {($menu):$menu_hash,($icon):$icon_hash} end' \
        > "$pair/standalone.json"
    if exists "$app"; then fail 'Installation changed'; fi
    mv -T -- "$pair" "$app"
    if $fresh && ! mv -T -- "$prepared" "$home"; then
        mv -T -- "$app" "$pair"
        fail 'Home changed during installation'
    fi
    created=()
}

install_program() {
    [[ $app != "$home" && $app != "$home/"* && $home != "$app/"* ]] || fail 'Keep Home and program separate'
    [[ ! -e $home || -d $home ]] || fail "Invalid Home: $home"
    plan
    if $dry; then return; fi
    printf '\n  %s1/3%s  %s\n' "$cyan" "$reset" "$(tr_msg 'Verify Core + Launcher' 'Проверка ядра и лаунчера')"
    mkdir -p -- "$prefix/lib"
    stage=$(mktemp -d "$prefix/lib/.rintawa-XXXXXXXX")
    pair=$stage/pair
    prepare_pair
    rm -- "$pair/release.json" "$pair/signature.ed25519"
    printf '  %s2/3%s  %s\n' "$cyan" "$reset" "$(tr_msg 'Prepare Home' 'Подготовка Home')"
    if $fresh; then
        mkdir -p -- "${home%/*}"
        scratch=$(mktemp -d "${home%/*}/.rintawa-XXXXXXXX")
        prepared=$scratch/home
        mkdir "$prepared"
        bootstrap
    fi
    publish
    printf '  %s3/3%s  %s\n\n  %s → %q --home %q\n' "$cyan" "$reset" \
        "$(tr_msg 'Ready' 'Готово')" "$(tr_msg 'Launch' 'Запуск')" "$app/rintawa-launcher" "$home"
    printf '  CLI → %q --home %q\n' "$app/rintawa" "$home"
    if $links && [[ $prefix == "$default" && :$PATH: != *":$bindir:"* ]]; then
        if [[ ${SHELL:-} == */fish ]]; then printf '  PATH → fish_add_path %q\n' "$bindir"
        else printf '  PATH → export PATH=%q:"%s"\n' "$bindir" "\$PATH"; fi
    fi
}

main() {
    options "$@"
    ((EUID != 0)) || fail "$(tr_msg 'Run without sudo.' 'Запускайте без sudo.')"
    default=$(realpath -m "$HOME/.local")
    if ! $yes && ! $dry; then
        { exec 3</dev/tty; } 2>/dev/null || fail 'No terminal. Use --dry-run or --yes.'
    fi
    trap cleanup EXIT
    trap 'exit 130' INT TERM HUP
    dependencies
    choose_installation
    if [[ $action == uninstall ]]; then uninstall; return; fi
    work=$(mktemp -d)
    fetch_indexes
    if [[ $action == update ]]; then update; else install_program; fi
}

if [[ ${BASH_SOURCE[0]:-} == "$0" || -z ${BASH_SOURCE[0]:-} ]]; then
    main "$@"
fi
