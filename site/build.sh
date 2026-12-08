#!/bin/sh
set -eu

# Assemble the landing page and mdBook in the same directory Pages uploads.
cd "$(dirname "$0")"

VERSION=0.5.3
MDBOOK="mdbook"
if ! command -v "$MDBOOK" >/dev/null 2>&1 || [ "$("$MDBOOK" --version)" != "mdbook v$VERSION" ]; then
    MDBOOK=".bin/mdbook-$VERSION"
    if [ ! -x "$MDBOOK" ]; then
        case "$(uname -m)-$(uname -s)" in
            arm64-Darwin)  triple=aarch64-apple-darwin ;;
            x86_64-Darwin) triple=x86_64-apple-darwin ;;
            x86_64-Linux)  triple=x86_64-unknown-linux-gnu ;;
            aarch64-Linux) triple=aarch64-unknown-linux-musl ;;
            *) echo "Install mdBook v$VERSION to build on this platform." >&2; exit 1 ;;
        esac

        mkdir -p .bin
        tmp=$(mktemp -d .bin/install.XXXXXX)
        trap 'rm -rf "$tmp"' EXIT
        curl -fsSL "https://github.com/rust-lang/mdBook/releases/download/v$VERSION/mdbook-v$VERSION-$triple.tar.gz" \
            -o "$tmp/mdbook.tar.gz"
        tar xzf "$tmp/mdbook.tar.gz" -C "$tmp" mdbook
        mv "$tmp/mdbook" "$MDBOOK"
    fi
fi
echo "Using $("$MDBOOK" --version)"

OUT=_build
rm -rf "$OUT"
mkdir -p "$OUT"
cp index.html style.css docs/theme/brand.css docs/theme/favicon.svg "$OUT/"
"$MDBOOK" build docs --dest-dir "$OUT/docs"
