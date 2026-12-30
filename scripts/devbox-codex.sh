#!/usr/bin/env bash
# Version de Codex dans la devbox publiée (étiquette de l'image, sans la télécharger).
set -euo pipefail
img=${1:-r0m1k3/enginex-devbox}
api=https://ghcr.io/v2/$img
tok=$(curl -fsS --retry 3 "https://ghcr.io/token?scope=repository:$img:pull" | jq -r .token)
get() { curl -fsSL --retry 3 -H "Authorization: Bearer $tok" -H "Accept: $1" "$api/$2"; }
types='application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json'
m=$(get "$types" manifests/latest)
d=$(jq -r '[.manifests[]? | select(.platform.architecture == "amd64")][0].digest // empty' <<< "$m")
if [ -n "$d" ]; then m=$(get "$types" "manifests/$d"); fi
get '*/*' "blobs/$(jq -r .config.digest <<< "$m")" | jq -r '.config.Labels["org.enginex.codex-version"] // empty'
