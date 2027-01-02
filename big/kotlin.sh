# kotlin.sh <directory>: puts the official language server for Kotlin there, with its checksum compared, and a `kotlin-lsp` in its bin
T="$1"; mkdir -p "$T/kotlin-server" "$T/bin"
at=https://download.jetbrains.com/language-server/kotlin-server/271.6135.0
case "$(uname -sm)" in
  "Darwin arm64") file=kotlin-server-0.0.272-mac-aarch64.vsix ;;
  *) file=kotlin-server-271.6135.0.tar.gz ;;
esac
curl -fsSL --retry 3 -o "$T/$file" "$at/$file"; curl -fsSL --retry 3 -o "$T/$file.sha256" "$at/$file.sha256"
want=$(cut -d' ' -f1 "$T/$file.sha256"); got=$( (sha256sum "$T/$file" 2>/dev/null || shasum -a 256 "$T/$file") | cut -d' ' -f1)
[ "$want" = "$got" ] || { echo "kotlin-lsp: wrong checksum"; exit 1; }
case "$file" in *.vsix) unzip -qo "$T/$file" -d "$T/kotlin-server" ;; *) tar -xzf "$T/$file" -C "$T/kotlin-server" ;; esac
rm "$T/$file"
find "$T/kotlin-server" -maxdepth 4 \( -name "*.sh" -o -name "intellij-server*" -o -name "kotlin-lsp*" \) | head
start=$(find "$T/kotlin-server" -name "kotlin-lsp.sh" | head -1); [ -n "$start" ] || start=$(find "$T/kotlin-server" -path "*bin/intellij-server" | head -1)
chmod +x "$start"; find "$T/kotlin-server" -path "*/bin/*" -type f -exec chmod +x {} +
printf '#!/bin/sh\nexec "%s" "$@"\n' "$start" > "$T/bin/kotlin-lsp"; chmod +x "$T/bin/kotlin-lsp"; echo "kotlin-lsp -> $start"
