#!/bin/sh
set -eu
DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
cp "$DIR/../../contrib/install.sh" "$DIR/../public/install.sh"
