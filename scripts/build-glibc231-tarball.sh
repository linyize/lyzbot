#!/usr/bin/env bash
# 在 debian:bullseye(glibc 2.31) 容器里构建当前 HEAD 的 lyzbot，并打包成
# Terminal-Bench 适配器可直接喂的本地 tarball（LYZBOT_LOCAL_TGZ）。
# 用法: bash scripts/build-glibc231-tarball.sh
# 产物: ~/.cache/lyzbot-tb2/lyzbot-local-<sha>-glibc231.tar.gz
set -euo pipefail
SRC=${SRC:-$HOME/lyzbot}
OUT=${OUT:-$HOME/.cache/lyzbot-tb2}
PROXY=${PROXY:-http://127.0.0.1:10809}
VER=$(grep -m1 '^version' "$SRC/Cargo.toml" | sed -E 's/.*"([^"]+)".*/\1/')
SHA=$(git -C "$SRC" rev-parse --short HEAD)
TGZ="$OUT/lyzbot-local-$SHA-glibc231.tar.gz"
mkdir -p "$OUT"
STAGE=$(mktemp -d)

echo "== 容器内构建 lyzbot $VER (git $SHA)"
docker run --rm --network host \
  -v "$SRC:/src:ro" \
  -v "$HOME/.cargo/registry:/root/.cargo/registry" \
  -v "$STAGE:/out" \
  debian:bullseye bash -c "
set -e
export http_proxy=$PROXY https_proxy=$PROXY
# bullseye 已 EOL，pool 里旧版本 404 → 换 archive.debian.org 并关 Check-Valid-Until
sed -i -E 's|deb.debian.org|archive.debian.org|g; s|security.debian.org|archive.debian.org|g' /etc/apt/sources.list
apt-get -o Acquire::Check-Valid-Until=false update -qq >/dev/null
apt-get -o Acquire::Check-Valid-Until=false install -y -qq curl gcc libc6-dev ca-certificates git >/dev/null
curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal >/dev/null 2>&1
. /root/.cargo/env
mkdir -p /build && cp -r /src/src /src/web /src/Cargo.toml /src/Cargo.lock /src/build.rs /build/
cp -r /src/.git /build/.git && git config --global --add safe.directory /build
cd /build && cargo build --release --locked 2>&1 | tail -2
cp target/release/lyzbot /out/lyzbot
/out/lyzbot --version
"

echo "== 打包 $TGZ"
D="$STAGE/lyzbot-linux-x64"
mkdir -p "$D"
mv "$STAGE/lyzbot" "$D/lyzbot"
cp -r "$SRC/templates" "$D/templates"
cp -r "$SRC/tools" "$D/tools"
cp -r "$SRC/examples" "$D/examples"
cp "$SRC/README.md" "$SRC/INSTALL.md" "$D/"
echo "$SHA" > "$D/VERSION.txt"
tar czf "$TGZ" -C "$STAGE" lyzbot-linux-x64
rm -rf "$STAGE"
echo "✅ $TGZ ($(du -h "$TGZ" | cut -f1))"
