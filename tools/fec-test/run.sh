#!/usr/bin/env bash
# Build and run the FEC test harness (server FECSend -> simulated network -> client FECQueue)
# with AddressSanitizer and UBSan. Needs gcc/g++ only.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
nanors="$repo/alvr/server/cpp/ALVR-common/nanors"
client="$repo/alvr/openxr-client/alxr-engine-sys/cpp/ALVR-OpenXR-Engine/src/alxr_engine/alvr_common"
build="${FEC_TEST_BUILD_DIR:-$(mktemp -d)}"
mkdir -p "$build"

# The server functions under test, taken verbatim from the server source.
awk '/^void ClientConnection::FECSend/{p=1} p{print} p&&/^}/{exit}' \
    "$repo/alvr/server/cpp/alvr_server/ClientConnection.cpp" > "$build/fecsend_body.inc"
awk '/^void ClientConnection::SendVideo/{p=1} p{print} p&&/^}/{exit}' \
    "$repo/alvr/server/cpp/alvr_server/ClientConnection.cpp" > "$build/sendvideo_body.inc"

gcc -O2 -c "$nanors/rs_auto.c" -I"$nanors/deps/obl" -I"$nanors" -o "$build/rs_auto.o"
g++ -std=c++20 -O1 -g -fsanitize=address,undefined -fno-sanitize-recover=undefined \
    -I"$build" -I"$client" -I"$nanors" \
    "$here/fec_harness.cpp" "$client/fec.cpp" "$build/rs_auto.o" -o "$build/fec_harness"

# Long random streams through the same code plus the client's loss counters.
eng="$(dirname "$client")"
mkdir -p "$build/src"
cp "$eng/latency_manager.cpp" "$eng/latency_manager.h" "$eng/timing.h" "$eng/logger.h" \
   "$client/latency_collector.cpp" "$client/latency_collector.h" "$client/packet_types.h" \
   "$client/bindings.h" "$client/fec.h" "$client/fec.cpp" "$build/src/"
printf '#include <cstdint>\n#include <cstdlib>\n#include <cmath>\n' > "$build/src/pch.h"
: > "$build/src/common.h"
g++ -std=c++20 -O2 -g -fsanitize=address,undefined -fno-sanitize-recover=undefined \
    -I"$build" -I"$build/src" -I"$nanors" \
    "$here/stream_check.cpp" "$build/src/fec.cpp" "$build/src/latency_manager.cpp" \
    "$build/src/latency_collector.cpp" "$build/rs_auto.o" -o "$build/stream_check"

status=0
"$build/fec_harness" || status=1
"$build/stream_check" || status=1
for n in {1..12}; do
    if ! timeout 60 "$build/fec_harness" bad "$n" 2> "$build/bad$n.log"; then
        echo "bad $n: FAILED ($(grep -m1 -E 'ERROR: AddressSanitizer|runtime error|Sanitizer' "$build/bad$n.log" | cut -c1-110 || true))"
        status=1
    fi
done
if ! timeout 60 "$build/fec_harness" empty 2> "$build/empty.log"; then
    echo "empty frame: FAILED ($(grep -m1 -E 'ERROR: AddressSanitizer|runtime error|Sanitizer' "$build/empty.log" | cut -c1-110 || true))"
    status=1
fi
exit $status
