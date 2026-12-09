#!/usr/bin/env bash
set -euo pipefail

version=0.9.3
target=x86_64-unknown-linux-musl
sha256=3ad1e94ea1e63d69d1961f4fb15ccbbe9575d906111f96d2cb4dce6df48f71b4
directory=$(mktemp -d)
trap 'rm -rf "$directory"' EXIT
package="cargo-about-$version-$target"
curl --proto '=https' --tlsv1.2 -fLsS -o "$directory/about.tar.gz" \
  "https://github.com/EmbarkStudios/cargo-about/releases/download/$version/$package.tar.gz"
echo "$sha256  $directory/about.tar.gz" | sha256sum --check
tar -xf "$directory/about.tar.gz" -C "$directory" --strip-components=1 "$package/cargo-about"
"$directory/cargo-about" generate --locked --fail about.hbs --output-file "$1"
