#!/usr/bin/env bash
# truth.sh <first|second|third>: compares the answers with those of the official tools
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"; cw="$here/../target/debug/callwake"; export CALLWAKE_NO_UPDATE_CHECK=1
T="$RUNNER_TEMP/tools"; mkdir -p "$T/bin" "$T/sample"; export PATH="$T/bin:$PATH"
get() { curl -fsSL --retry 3 -o "$2" "$1"; }
mac=0; [ "$(uname)" = Darwin ] && mac=1
[ -n "${JAVA_HOME_21_X64:-}${JAVA_HOME_21_arm64:-}" ] && { export JAVA_HOME="${JAVA_HOME_21_X64:-$JAVA_HOME_21_arm64}"; export PATH="$JAVA_HOME/bin:$PATH"; }
cd "$T/sample"
runs=60; trace=
case "$1" in
  elixir) names=elixir; runs=300; trace=--trace; touch a.ex
    for dir in /home/linuxbrew/.linuxbrew/bin; do [ -x $dir/brew ] && export PATH="$dir:$PATH"; done; brew install elixir 2>&1 | tail -1 ;;
  first) names="typescript python go cpp vue svelte rust"
    sudo npm install -g typescript@5.9.3 typescript-language-server @vtsls/language-server pyright basedpyright vue-tsc@3.4.5 vue@3.5.49 @vue/language-server@3.4.5 @vue/typescript-plugin@3.4.5 svelte@5.64.0 svelte-check@4.8.2 svelte-language-server typescript-svelte-plugin 2>&1 | tail -2
    command -v go > /dev/null || brew install go 2>&1 | tail -1; go install golang.org/x/tools/gopls@latest; touch a.cpp ;;
  second) names="java kotlin csharp scala"
    touch a.java a.kt a.cs
    (mkdir "$T/wrapper" && cd "$T/wrapper" && touch settings.gradle && gradle -q wrapper --gradle-version 9.8.2 && ./gradlew --version | head -3)
    case "$(uname -sm)" in Darwin*) kind=aarch64-apple-darwin ;; *) kind=x86_64-pc-linux ;; esac
    get "https://github.com/coursier/coursier/releases/download/v2.1.27/cs-$kind.gz" "$T/cs.gz" && gunzip -c "$T/cs.gz" > "$T/bin/cs" && chmod +x "$T/bin/cs"
    cs install --install-dir "$T/bin" metals:1.6.9 scala-cli 2>&1 | tail -2; bash "$here/kotlin.sh" "$T" ;;
  third) names="lua luau php powershell bash zig elixir gleam dart"
    touch a.lua a.php a.ps1 a.sh a.ex; mkdir game && printf '{ "name": "a", "tree": {} }\n' > game/default.project.json && touch game/a.luau
    for dir in /home/linuxbrew/.linuxbrew/bin; do [ -x $dir/brew ] && export PATH="$dir:$PATH"; done
    brew install zig zls elixir gleam dart-sdk 2>&1 | tail -2; command -v php > /dev/null || brew install php 2>&1 | tail -1
    get https://github.com/phpstan/phpstan/releases/download/2.4.1/phpstan.phar "$T/bin/phpstan.phar"
    [ $mac = 1 ] && kind=macos || kind=ubuntu
    get "https://github.com/luau-lang/luau/releases/download/0.751/luau-$kind.zip" "$T/luau.zip" && unzip -qo "$T/luau.zip" -d "$T/bin" && chmod +x "$T"/bin/luau*
    sudo npm install -g bash-language-server 2>&1 | tail -1 ;;
esac
"$cw" setup -y --no-clients . < /dev/null 2>&1 | tail -30 | cut -c1-200
paths=(); for d in "$T/bin" ~/.callwake/tools/*/bin ~/.callwake/tools/* ~/go/bin ~/.dotnet/tools $(find ~/.callwake/tools -name PowerShellEditorServices -type d 2>/dev/null); do [ -d "$d" ] && paths+=(--path "$d"); done
failed=0
for name in $names; do
  suite=cases,regressions
  echo "=== $name"
  node "$here/../scripts/truth-harness.mjs" --bin "$cw" --only $name --suite $suite --runs $runs $trace --rounds 3 --workers 3 "${paths[@]}" --json "$T/$name.json" < /dev/null > "$T/$name.txt" 2>&1
  grep -v "false clean   0  missed   0 .*partial, stale or unavailable   0" "$T/$name.txt" | cut -c1-400 | head -40
  [ -n "$trace" ] && { grep -n " project " "$T/$name.txt" | grep -m3 "working code.*\(undefined\|1 error\)" | cut -d: -f1 | head -1 > "$T/first"; n=$(cat "$T/first"); [ -n "$n" ] && { p=$(sed -n "${n}p" "$T/$name.txt" | grep -o "project [0-9]*"); head -$((n + 20)) "$T/$name.txt" | grep "$p," | tail -24; }; }
  python3 -c "
import json,sys
answers = json.load(open(sys.argv[1]))
found = answers['results']
for r in answers['regressions']:
    if not r['pass']: print('   # regression', r['ecosystem'], r['regression'], json.dumps(r)[:900])
for r in found:
    for e in r.get('examples', [])[:8]: print('   #',e['class'],e['channel'],e['text'][:500])
sys.exit(0 if found and all(r['pass'] for r in found + answers['regressions']) else 1)" "$T/$name.json" && echo "--- $name pass" || { echo "--- $name FAIL"; failed=1; }
done
exit $failed
