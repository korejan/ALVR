#!/usr/bin/env bash
# Runs host tests of the client latency bookkeeping and pts -> frame index table under ASan/UBSan
# and TSan. Needs g++ only; stand-ins replace the engine's pch.h/common.h, which need OpenXR.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
eng="$repo/alvr/openxr-client/alxr-engine-sys/cpp/ALVR-OpenXR-Engine/src/alxr_engine"
build="${CLIENT_LATENCY_TEST_BUILD_DIR:-$(mktemp -d)}"
mkdir -p "$build/src"

# Copies, so that "pch.h" resolves to the stand-in and not to the one next to the sources.
cp "$eng/latency_manager.cpp" "$eng/latency_manager.h" "$eng/timing.h" "$eng/logger.h" \
   "$eng/alvr_common/latency_collector.cpp" "$eng/alvr_common/latency_collector.h" \
   "$eng/alvr_common/packet_types.h" "$eng/alvr_common/bindings.h" "$build/src/"
printf '#include <cstdint>\n#include <cstdlib>\n#include <cmath>\n' > "$build/src/pch.h"
: > "$build/src/common.h"
# The table under test, taken verbatim from the Android-only source.
awk '/^struct FrameIndexMap final/{p=1} p{print} p&&/^};/{exit}' \
    "$eng/decoderplugin_mediacodec.cpp" > "$build/frame_index_map.inc"

lat=("$here/latency_harness.cpp" "$build/src/latency_manager.cpp" "$build/src/latency_collector.cpp")
g++ -std=c++20 -O1 -g -fsanitize=address,undefined -fno-sanitize-recover=undefined -I"$build/src" "${lat[@]}" -o "$build/latency_asan"
g++ -std=c++20 -O1 -g -fsanitize=thread -I"$build/src" "${lat[@]}" -o "$build/latency_tsan"
g++ -std=c++20 -O1 -g -fsanitize=address,undefined -I"$build" "$here/pts_harness.cpp" -o "$build/pts_asan"
g++ -std=c++20 -O1 -g -fsanitize=thread -I"$build" "$here/pts_harness.cpp" -o "$build/pts_tsan"

# g++ 13's ThreadSanitizer cannot start with the address randomisation of Ubuntu 24.04.
fixed=(setarch -R)
"${fixed[@]}" true 2>/dev/null || fixed=(env) # refused in some containers

status=0
"$build/latency_asan" || status=1
TSAN_OPTIONS=halt_on_error=1 "${fixed[@]}" "$build/latency_tsan" threads || { echo "latency threads: FAILED"; status=1; }
"$build/pts_asan" || status=1
TSAN_OPTIONS=halt_on_error=1 "${fixed[@]}" "$build/pts_tsan" > /dev/null || { echo "pts threads: FAILED"; status=1; }
exit $status
