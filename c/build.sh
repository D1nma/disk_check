#!/usr/bin/env bash
set -euo pipefail

CC="${CC:-gcc}"
OUT="${OUT:-./disk-explorer-c}"
CFLAGS="${CFLAGS:--std=c11 -O3 -Wall -Wextra -Werror -pthread -D_FILE_OFFSET_BITS=64}"
LDFLAGS="${LDFLAGS:--pthread}"

DIR="$(cd "$(dirname "$0")" && pwd)"
"$CC" $CFLAGS "$DIR"/src/common.c "$DIR"/src/scanner.c "$DIR"/src/display.c "$DIR"/src/export.c "$DIR"/src/main.c -o "$OUT" $LDFLAGS
