#!/bin/sh
# Fetches the web UI's third-party files, pinned by sha256, into static/vendor.
set -eu

dest=${1:-$(dirname "$0")/../static/vendor}
mkdir -p "$dest"

sha256() {
  if command -v sha256sum >/dev/null; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

fetch() {
  name=$1 sha=$2 url=$3
  file=$dest/$name
  if [ -f "$file" ] && [ "$(sha256 "$file")" = "$sha" ]; then
    return
  fi
  curl -sSfL -o "$file.part" "$url"
  if [ "$(sha256 "$file.part")" != "$sha" ]; then
    echo "sha256 mismatch for $name from $url" >&2
    rm -f "$file.part"
    exit 1
  fi
  mv "$file.part" "$file"
}

u=https://unpkg.com
fetch htmx-2.0.11.min.js d6fdc75f204e6bdefa99b69bf1e6d4ac69b8a364f77929f45c13476b4000f717 \
  $u/htmx.org@2.0.11/dist/htmx.min.js
fetch prism-1.30.0-core.min.js 6caad316dd991f24f8004e0b9c19c055cb5829ff65e973fbee406f96d81b8e7e \
  $u/prismjs@1.30.0/components/prism-core.min.js
fetch prism-1.30.0-markup.min.js 879fc9d256c352d980e053857fa707330853b8bfb67ce284ea661a24dec5756e \
  $u/prismjs@1.30.0/components/prism-markup.min.js
fetch prism-1.30.0-yaml.min.js 719c8e8b8c344dc9de510c729f65ba840b1502a0a8e7e25e2ad19ee715f65c02 \
  $u/prismjs@1.30.0/components/prism-yaml.min.js
fetch prism-1.30.0-json.min.js 956d86baa5ae7ec4106758f354ac2d140bdcd7fc103dece02f73ed12b8d663e4 \
  $u/prismjs@1.30.0/components/prism-json.min.js
fetch prism-1.30.0.min.css 928e23e6b9fcef82c5f1d1f05b6f7fc5a6e187c60195e59fbf16fc9d071ee057 \
  $u/prismjs@1.30.0/themes/prism.min.css
