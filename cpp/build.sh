#!/usr/bin/env bash
set -euo pipefail

CXX="${CXX:-g++}"
OUT="${OUT:-./disk-explorer-cpp}"
CXXFLAGS="${CXXFLAGS:--std=c++20 -O3 -Wall -Wextra -Werror -pthread -D_FILE_OFFSET_BITS=64}"
LDFLAGS="${LDFLAGS:--pthread}"

DIR="$(cd "$(dirname "$0")" && pwd)"
"$CXX" $CXXFLAGS "$DIR"/src/common.cpp "$DIR"/src/scanner.cpp "$DIR"/src/display.cpp "$DIR"/src/export.cpp "$DIR"/src/main.cpp -o "$OUT" $LDFLAGS
