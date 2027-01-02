# probe.sh: only for finding out how servers behave here
cd "$(dirname "$0")/../probe" && sudo npm install -g @vtsls/language-server typescript-language-server typescript@5.9.3 2>&1 | tail -1
W="$RUNNER_TEMP/ts"; mkdir -p "$W"
echo "== vtsls"; timeout 300 node tswatch.mjs "$W" vtsls --stdio 2>&1 | cut -c1-500; echo "== typescript-language-server"; timeout 300 node tswatch.mjs "$W" typescript-language-server --stdio 2>&1 | cut -c1-500
