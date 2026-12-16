// Tests FrameIndexMap as extracted from decoderplugin_mediacodec.cpp (frame_index_map.inc).
#include <atomic>
#include <cstdint>
#include <cstdio>
#include <mutex>
#include <thread>
#include <cstdlib>
#include <vector>
#include "frame_index_map.inc"

// same conversion as XrImageListener::OnImageAvailable
static std::uint64_t fromImage(std::uint64_t ptsUs) {
    const std::int64_t presentationTimeNs = (std::int64_t)ptsUs * 1000;
    return static_cast<std::uint64_t>(presentationTimeNs * 0.001);
}
static int collide(std::size_t n, std::uint64_t t0, std::uint64_t spacing) {
    FrameIndexMap map{ n };
    map.set(t0, 111);              // frame A queued
    map.set(t0 + spacing, 222);    // frame B queued while A is still in the decoder
    const auto a = map.get_clear(fromImage(t0));
    const auto b = map.get_clear(fromImage(t0 + spacing));
    const bool ok = a == 111 && b == 222;
    std::printf("finding 12: spacing %5llu us: A->%lld B->%lld %s\n", (unsigned long long)spacing, (long long)a, (long long)b, ok ? "ok" : "WRONG");
    return !ok;
}
int main(int argc, char** argv) {
    const std::size_t n = argc > 1 ? std::strtoull(argv[1], nullptr, 10) : 128; // slot count
    const std::uint64_t t0 = 86400123456ull; // a day of uptime in us
    int bad = collide(n, t0, 8192) | collide(n, t0, 12288) | collide(n, t0, 11111);
    {   // every frame of a long run is found once, with 8 frames in flight
        FrameIndexMap map{ n };
        std::uint64_t miss = 0;
        for (std::uint64_t i = 0; i < 200000; ++i) {
            map.set(t0 + i * 8192, i);
            if (i >= 8) {
                miss += map.get(fromImage(t0 + (i - 8) * 8192)) != i - 8;
                miss += map.get_clear(fromImage(t0 + (i - 8) * 8192)) != i - 8;
                miss += map.get_clear(fromImage(t0 + (i - 8) * 8192)) != FrameIndexMap::NullIndex;
            }
        }
        std::printf("finding 12: 200000 frames, 8 in flight: %llu wrong lookups\n", (unsigned long long)miss);
        bad |= miss != 0;
    }
    {   // queue thread, decoder thread and image listener thread
        FrameIndexMap map{ n };
        std::atomic<std::uint64_t> head{ 0 };
        std::atomic<bool> run{ true };
        std::thread dec([&] { while (run) (void)map.get(t0 + head.load() * 11111); });
        std::thread img([&] { while (run) (void)map.get_clear(t0 + head.load() * 11111); });
        for (std::uint64_t i = 1; i < 300000; ++i) { map.set(t0 + i * 11111, i); head = i; }
        run = false; dec.join(); img.join();
    }
    std::printf(bad ? "FAILED\n" : "PASSED\n");
    return bad;
}
