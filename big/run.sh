#!/usr/bin/env bash
# run.sh <language>: writes the project, and runs all commands of callwake on it
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
export BIG="$RUNNER_TEMP/big" CWBIN="$here/../target/debug/callwake" CALLWAKE_NO_UPDATE_CHECK=1
mkdir -p "$BIG" ~/.config/callwake
BIG="$(cd "$BIG" && pwd -P)"; export BIG
printf '[security]\ntrusted_workspaces = ["%s"]\n' "$BIG" > ~/.config/callwake/config.toml
if [ "$1" = swiftindex ]; then
  python3 "$here/gen.py" swift; server="$(xcrun --find sourcekit-lsp 2>/dev/null || which sourcekit-lsp || echo "$(dirname "$(readlink -f "$(which swift)")")/sourcekit-lsp")"
  for v in none background ours argument; do cp -R "$BIG/swift" "$BIG/swift-$v"; (sleep 150; pkill -f "swiftindex.mjs $BIG/swift-$v") & node "$here/swiftindex.mjs" "$BIG/swift-$v" "$server" $v 2>&1 | cut -c1-420 | head -150; done; exit 0
fi
if [ "$1" = swiftprobe ]; then
  python3 "$here/gen.py" swift; cd "$BIG/swift"; server="$(which sourcekit-lsp || true)"; [ -n "$server" ] || server="$(xcrun --find sourcekit-lsp 2>/dev/null)" || server="$(dirname "$(readlink -f "$(which swift)")")/sourcekit-lsp"
  [ -n "$server" ] || server="$(dirname "$(readlink -f "$(which swift)")")/sourcekit-lsp"
  (sleep 420; pkill -f swiftprobe.mjs) & time node "$here/swiftprobe.mjs" "$BIG/swift" "$server" 2>&1 | cut -c1-900
  echo "=== with registrations"; git checkout -q .; git clean -fdq; (sleep 300; pkill -f swiftprobe.mjs) & node "$here/swiftprobe.mjs" "$BIG/swift" "$server" dynamic 2>&1 | cut -c1-600 | head -60
  git checkout -q .; git clean -fdq; echo "=== the compiler"; rm -rf .build; time swift build --build-tests 2>&1 | tail -3
  sed -i.bak 's/_ net: Int)/_ net: Int, _ rate: Int)/' Sources/Shop/Core/Money.swift; time swift build --build-tests 2>&1 | grep -c "error:"; exit 0
fi
case "$1" in truth-*) exec bash "$here/truth.sh" "${1#truth-}" ;; esac
if [ "$1" = packages ]; then python3 "$here/packages.py"; exit $?; fi
case "$1" in
  others) names="lua luau php bash powershell vue svelte ruby" ;;
  more) names="zig elixir gleam dart" ;;
  scala|scalaloop) names="scala" ;;
  old1) names="typescript javascript python go rust" ;;
  old2) names="cpp c java csharp kotlin" ;;
  *) names="" ;;
esac
if [ -n "$names" ]; then
  if [ "$1" = old1 ]; then command -v go > /dev/null || brew install go 2>&1 | tail -1; pip3 install --break-system-packages --quiet pytest 2>&1 | tail -1; export PATH="$HOME/go/bin:$PATH"; fi
  if [ "$1" = old2 ]; then export JAVA_HOME="${JAVA_HOME_21_X64:-${JAVA_HOME_21_arm64:-}}"; export PATH="$JAVA_HOME/bin:$HOME/.dotnet/tools:$PATH"; java -version 2>&1 | head -1; dotnet --version; bash "$here/kotlin.sh" "$RUNNER_TEMP/kt"; export PATH="$RUNNER_TEMP/kt/bin:$PATH"; fi
  for dir in /home/linuxbrew/.linuxbrew/bin; do [ -x $dir/brew ] && [ "$1" = more ] && export PATH="$dir:$PATH"; done
  [ "$1" = more ] && { brew install zig zls elixir gleam dart-sdk 2>&1 | tail -3; zig version; elixir --version | tail -1; gleam --version; dart --version; }
  if [ "$1" = scala ] || [ "$1" = scalaloop ]; then
    mkdir -p "$RUNNER_TEMP/cs"; case "$(uname -sm)" in Darwin*) kind=aarch64-apple-darwin ;; *) kind=x86_64-pc-linux ;; esac
    curl -fsSL "https://github.com/coursier/coursier/releases/download/v2.1.27/cs-$kind.gz" | gunzip > "$RUNNER_TEMP/cs/cs"; chmod +x "$RUNNER_TEMP/cs/cs"
    export PATH="$RUNNER_TEMP/cs:$PATH"; java -version 2>&1 | head -1; cs install --install-dir "$RUNNER_TEMP/cs" metals:1.6.9 sbt 2>&1 | tail -2; ls "$RUNNER_TEMP/cs"
  fi
  python3 "$here/gen.py" $names; cd "$BIG"
  for name in vue svelte; do [ -d "$name" ] && (cd "$name" && npm install --no-save --no-package-lock --silent vue@3.5.49 svelte@5.64.0 typescript@5.9.3 2>&1 | tail -2; echo node_modules >> .git/info/exclude); done
  [ -d ruby ] && (cd ruby && sudo bundle install --quiet 2>&1 | tail -2; git status --short; git -c user.name=x -c user.email=x@example.test commit -qam "lock file of this system")
  [ -d dart ] && (cd dart && dart pub get 2>&1 | tail -1)
  printf '[security]\ntrusted_workspaces = ["%s"]\n\n[languages.gleam]\nextensions = ["gleam"]\ncommand = ["gleam", "lsp"]\nmanifests = ["gleam.toml"]\nline_comment = "//"\nreports_before_answers = true\n' "$BIG" > ~/.config/callwake/config.toml
  time "$CWBIN" setup -y --trust --no-clients . < /dev/null 2>&1 | tail -60 | cut -c1-200; echo "--- again"; "$CWBIN" setup --dry-run --no-clients . < /dev/null 2>&1 | tail -20 | cut -c1-200
  "$CWBIN" doctor | head -60; failed=0
  [ -d zig ] && (cd zig && time zig build 2>&1 | tail -3; git status --short | head -3)
  if [ "$1" = scalaloop ]; then python3 "$here/scalaloop.py" scala 45; exit $?; fi
  for name in $names; do
    python3 "$here/commands.py" "$name" -v > "$RUNNER_TEMP/$name.txt" 2>&1 || failed=1
    echo "=== $name"; grep -v "^  ok " "$RUNNER_TEMP/$name.txt" | cut -c1-900; grep -E "^  ok +[0-9]{5,} ms" "$RUNNER_TEMP/$name.txt" | sed 's/^  ok/  slow/' | cut -c1-120
    "$CWBIN" stop > /dev/null
  done
  [ $failed = 0 ] || tail -80 "${XDG_CACHE_HOME:-$HOME/.cache}/callwake/logs/callwake.log" | cut -c1-400
  exit $failed
fi
python3 "$here/gen.py" "$1"
"$CWBIN" doctor | head -60
cd "$BIG/$1"
case "$1" in
  swift) time swift build 2>&1 | tail -3; rm -rf .build ;;
  sorbet) ruby bin/main.rb; srb tc 2>&1 | tail -5; git status --short ;;
esac
python3 "$here/commands.py" "$1" -v; code=$?
if [ "$1" = sorbet ]; then
  echo "=== errors that were there before"
  rm sorbet/rbi/minitest.rbi; sleep 1
  for what in "check ." "check lib/shop/core/money.rb --dependents" "check test/core/money_test.rb" "rename lib/shop/core/money.rb add_tax add_vat" "check ." undo "check ."; do
    echo "--- $what"; "$CWBIN" $what > "$RUNNER_TEMP/out.tmp"; c=$?; grep -v "^  lib\|^\[error\]" "$RUNNER_TEMP/out.tmp" | cut -c1-200; case $what in rename*) cut -c1-300 "$RUNNER_TEMP/out.tmp";; esac; echo "exit $c, $(grep -c '^\[error\]' "$RUNNER_TEMP/out.tmp") errors"
  done
  git checkout -q .; sleep 1
  echo "=== what Sorbet leaves out"
  "$CWBIN" check test/core/money_test.rb; echo "exit $?"
  printf -- '--ignore=/test/\n' >> sorbet/config; sleep 1
  "$CWBIN" check test/core/money_test.rb; echo "exit $?"
  "$CWBIN" check .; echo "exit $?"
  "$CWBIN" rename lib/shop/core/money.rb add_tax add_vat | tail -2; echo "exit $?"
  "$CWBIN" undo | head -1; git status --short
fi
if [ "$1" = swift ]; then
  say() { echo "--- $*"; "$CWBIN" "$@" | cut -c1-260 | tail -8; echo "exit ${PIPESTATUS[0]}"; }
  money=Sources/Shop/Core/Money.swift; f35=Sources/Shop/Features/F3/Feature035.swift
  echo "=== tests"; time say tests $money --run
  sed -i.bak 's#net / 5#net / 4#' $money; say tests $money --run; git checkout -q $money; rm $money.bak
  echo "=== special files"
  mkdir scripts; printf 'let a: Int = "x"\nmissing()\n' > scripts/tool.swift; say check scripts/tool.swift; say check .; rm -r scripts
  say check Package.swift; sed -i.bak 's/name: "Shop",/nam: "Shop",/' Package.swift; say check Package.swift; git checkout -q Package.swift; rm Package.swift.bak
  printf 'func extra(_ a: Int) -> Int {\n    return addTax(a)\n}\n' > Sources/Shop/Core/Extra.swift; sed -i.bak 's/doubled(36)/extra(36)/' Sources/Shop/Features/F3/Feature036.swift; rm Sources/Shop/Features/F3/*.bak
  say check Sources/Shop/Core/Extra.swift; say check Sources/Shop/Features/F3/Feature036.swift; rm Sources/Shop/Core/Extra.swift; say check Sources/Shop/Features/F3/Feature036.swift; git checkout -q .
  if [ "$(uname)" = Darwin ]; then
    echo "=== the compiler crashes"; sed -i.bak 's/(amount + 35)/("x")/' $f35; rm $f35.bak; say check $f35; pkill -9 -f SourceKitService
    for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14; do "$CWBIN" check $f35 | tail -1 | cut -c1-200; sleep 1; done; say check $f35; git checkout -q .
  fi
  say check .; git status --short
fi
"$CWBIN" status; "$CWBIN" stop
echo "=== compared with the compiler"; (cd "$here/.." && node scripts/truth-harness.mjs --bin "$CWBIN" --only "$1" --suite cases --runs 60 --workers 2 --json "$RUNNER_TEMP/truth.json" < /dev/null 2>&1 | cut -c1-300) || code=1
python3 -c "
import json,sys
for r in json.load(open(sys.argv[1]))['results']:
    print('pass' if r['pass'] else 'FAIL')
    for e in r['examples'][:8]: print('   #',e['class'],e['channel'],e['text'][:400])" "$RUNNER_TEMP/truth.json"
grep -q '"pass": *true' "$RUNNER_TEMP/truth.json" || code=1
[ $code = 0 ] || tail -60 "${XDG_CACHE_HOME:-$HOME/.cache}/callwake/logs/callwake.log" | cut -c1-600
exit $code
