#!/usr/bin/env bash
# build.sh <lignes> <dossier> : bibliothèque NemoChonk de QEngine pour deux cartes
# inégales. <lignes> : lignes de chaque expert, sur 4 096, gardées par la première
# carte (2 048 = moitié-moitié, comme l'original). Demande g++, git, python3 et xz.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
rows=$1
mkdir -p "$2"
out=$(cd "$2" && pwd)
commit=f5d940ad8a86535e42a49d8abb2c9e17c1a83ccd # QEngine 2.7.3

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
qe=$work/qe obj=$work/obj cuda=$work/cuda
git init -q "$qe"
git -C "$qe" fetch -q --depth 1 https://github.com/bpx03/QEngine.git "$commit"
git -C "$qe" checkout -q FETCH_HEAD
git -C "$qe" apply "$here/share.patch"
python3 "$here/cuda.py" "$cuda"
export PATH="$cuda/bin:$PATH"

# Répartition des lignes entre les cartes, contrôlée sans carte.
g++ -std=c++20 -O2 -w -DM5_ER2="$rows" -I "$qe/src" "$qe/tests/mistral5_layout_unit.cpp" -o "$work/layout"
"$work/layout" | tail -n 1

mkdir "$obj"
cd "$qe/src/models/mistral5"
# RTX 30xx et 50xx seulement : une compilation de quinze minutes au lieu d'une heure.
arch=(-gencode "arch=compute_86,code=[sm_86,compute_86]" -gencode "arch=compute_120,code=[sm_120,compute_120]")
nv() { sh ../../../cmake/nvcc_repro.sh nvcc -O3 -std=c++20 "${arch[@]}" --threads 2 -ccbin g++ -DM5_ER2="$rows" -Xcompiler -O2,-fPIC "$@"; }
cc() { g++ -O2 -std=c++20 -fPIC -DM5_ER2="$rows" "$@"; }
jobs=()
cc -c ../../common/load_safetensors.cpp -o "$obj/safetensors.o" & jobs+=($!)
for f in capi capi_srv capi_cache; do cc -c "$f.cpp" -o "$obj/$f.o" & jobs+=($!); done
for f in moe_lane moe_lane_step; do cc -ffp-contract=off -c "$f.cpp" -o "$obj/$f.o" & jobs+=($!); done
nv -w -c exchange_comm.cu -o "$obj/comm.o" & jobs+=($!)
for f in engine_cards2 engine engine_other; do nv -lineinfo -c "$f.cu" -o "$obj/$f.o" & jobs+=($!); done
for job in "${jobs[@]}"; do wait "$job"; done

lib=libqmistral5-$rows.so
nvcc -O3 -std=c++20 "${arch[@]}" -ccbin g++ -shared "$obj"/{engine_cards2,engine,engine_other,comm,moe_lane,moe_lane_step,capi,capi_cache,capi_srv,safetensors}.o \
    -L"$cuda/lib/stubs" -L"$cuda/lib" -lpthread -lcuda -ldl -o "$work/$lib"
cp "$qe/LICENSE" "$work/LICENSE"
tar -C "$work" --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner --mode=u=rwX,go=rX -cf - LICENSE "$lib" | gzip -9n > "$out/$lib.tar.gz"
cd "$out"
sha256sum "$lib.tar.gz" | tee "$lib.tar.gz.sha256"
stat -c '%n : %s octets' "$lib.tar.gz"
