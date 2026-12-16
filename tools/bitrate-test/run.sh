#!/usr/bin/env bash
# Runs the server's adaptive bitrate control against simulated links and time. Needs g++ only.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
build="$(mktemp -d)"
trap 'rm -r "$build"' EXIT

# A copy, so that it includes the stand-ins below and not the real headers next to it.
cp "$repo/alvr/server/cpp/alvr_server/Statistics.h" "$build/"
cat > "$build/Settings.h" <<'EOF'
#pragma once
#include <cstdint>
struct Settings { // the defaults, with adaptive bitrate turned on
    uint64_t mEncodeBitrateMBs = 150, m_adaptiveBitrateMaximum = 200;
    int m_refreshRate = 90;
    bool m_enableAdaptiveBitrate = true, m_adaptiveBitrateUseFrametime = false;
    uint64_t m_adaptiveBitrateUpRate = 1, m_adaptiveBitrateDownRate = 3;
    uint64_t m_adaptiveBitrateTarget = 12000, m_adaptiveBitrateTargetMaximum = 30000, m_adaptiveBitrateThreshold = 3000;
    int32_t m_adaptiveBitrateTargetOffset = 0;
    float m_adaptiveBitrateLightLoadThreshold = 0.7f;
    static Settings& Instance() { static Settings s; return s; }
};
EOF
cat > "$build/Utils.h" <<'EOF'
#pragma once
#include <cstdint>
#include <ctime>
inline uint64_t g_nowUs = 1000000000;
inline uint64_t GetSteadyTimeStampUS() { return g_nowUs; }
#define time(x) time_t(g_nowUs / 1000000)
EOF
g++ -std=c++20 -O1 -g -fsanitize=address,undefined -fno-sanitize-recover=undefined \
    -I"$build" "$here/bitrate_harness.cpp" -o "$build/bitrate_harness"
"$build/bitrate_harness"
