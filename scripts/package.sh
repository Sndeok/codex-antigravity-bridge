#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
plugin_target="${1:-$(rustc -vV | awk '/^host: / {print $2}')}"
plugin_cli="${PLUGIN_CLI:-cpr-plugin}"
if ! command -v "$plugin_cli" >/dev/null 2>&1; then
  echo '未找到 cpr-plugin CLI，请先安装：' >&2
  echo '  cargo install --locked --git https://github.com/zyycn/codex-proxy-rs.git --rev 75d0d0e0f8792007d00459648dfd17655aa8a8c5 codex-proxy-plugin-cli --root .tools' >&2
  exit 1
fi

build_target="$plugin_target"
rustflags="${RUSTFLAGS:-}"

case "$plugin_target" in
  x86_64-unknown-linux-gnu)
    # 使用 musl 全静态编译，消除 glibc 版本依赖，同时以 linux/x86_64 目标打包
    build_target="x86_64-unknown-linux-musl"
    rustflags="${rustflags:+$rustflags }-C target-feature=+crt-static"
    ;;
  aarch64-unknown-linux-gnu)
    build_target="aarch64-unknown-linux-musl"
    rustflags="${rustflags:+$rustflags }-C target-feature=+crt-static"
    ;;
  aarch64-apple-darwin)
    ;;
  *)
    echo "不支持的插件目标平台：$plugin_target" >&2
    exit 1
    ;;
esac

RUSTFLAGS="$rustflags" cargo build --release --target "$build_target" --manifest-path backend/Cargo.toml
"$plugin_cli" package \
  --manifest plugin.json \
  --binary "backend/target/$build_target/release/codex-antigravity-bridge" \
  --target "$plugin_target" \
  --output-dir dist
