#!/usr/bin/env bash
# Ce qu'une commande trouve dans la sandbox. Codex, les tests d'après tour et les
# crons lancent `bash -lc` : /etc/profile y remplace le PATH de l'image.
#   docker run --rm -i enginex-devbox:ci bash -l < scripts/test-devbox.sh
set -eu
for c in apply_patch cargo rustc go node npm uv python3 rg gh git jq; do
  command -v "$c" > /dev/null || { echo "$c introuvable dans $PATH"; exit 1; }
done
cargo --version && go version
cd "$(mktemp -d)"
printf 'un\ndeux\n' > a.txt
apply_patch <<'PATCH'
*** Begin Patch
*** Update File: a.txt
@@
 un
-deux
+trois
*** End Patch
PATCH
[ "$(cat a.txt)" = "$(printf 'un\ntrois')" ] || { echo "a.txt mal modifié"; exit 1; }
echo "commandes de la sandbox : OK"
