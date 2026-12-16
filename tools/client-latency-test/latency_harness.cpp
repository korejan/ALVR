// Drives the real latency_manager.cpp / latency_collector.cpp.
#include "latency_manager.h"
#include "packet_types.h"
#include "timing.h"
#include <cstdio>
#include <cstring>
#include <thread>
#include <atomic>
#include <chrono>
#include <vector>

static TimeSync g_last{};
static std::atomic<unsigned> g_count{0};
static void onTimeSync(const TimeSync* ts) { g_last = *ts; ++g_count; }
static void onErr() {}
static void init() {
    LatencyManager::Instance().Init({ .sendFn = nullptr, .timeSyncSendFn = onTimeSync, .videoErrorReportSendFn = onErr });
}
static VideoFrame hdr(std::uint32_t seq, std::uint64_t frame, std::uint64_t videoFrame = 0) {
    VideoFrame h{}; h.packetCounter = seq; h.trackingFrameIndex = frame; h.videoFrameIndex = videoFrame ? videoFrame : frame; return h;
}
static void sleep_ms(int ms) { std::this_thread::sleep_for(std::chrono::milliseconds(ms)); }

static int test_transport() {
    init();
    auto& lm = LatencyManager::Instance();
    lm.OnPreVideoPacketRecieved(hdr(1, 100));           // first packet of frame 100
    sleep_ms(2);
    lm.OnPreVideoPacketRecieved(hdr(2, 100));
    lm.OnPostVideoPacketRecieved(hdr(2, 100), { true, false }); // frame 100 complete
    sleep_ms(1);
    lm.OnPreVideoPacketRecieved(hdr(4, 101));           // first packet of frame 101
    lm.OnPreVideoPacketRecieved(hdr(3, 100));           // late parity packet of frame 100
    lm.SubmitAndSync(100);
    const auto first = g_last;
    std::printf("finding 6: averageTransportLatency = %u us (expect ~2000)\n", first.averageTransportLatency);
    // Too low: a stamp of frame 100 is missing or was moved, which counts as 0.
    int bad = first.averageTransportLatency < 1000 || first.averageTransportLatency > 1000000;

    sleep_ms(1);
    LatencyCollector::Instance().decoderInput(100);
    sleep_ms(1);
    LatencyCollector::Instance().decoderOutput(100);
    sleep_ms(1);
    LatencyCollector::Instance().rendered2(100);
    lm.SubmitAndSync(100);
    const auto shown = g_last;
    lm.SubmitAndSync(100);                              // same frame shown again
    const auto again = g_last;
    std::printf("finding 7: new frame  : transport=%u decode=%llu idle=%u send=%u\n", shown.averageTransportLatency,
        (unsigned long long)shown.averageDecodeLatency, shown.idleTime, shown.averageSendLatency);
    std::printf("finding 7: re-shown   : transport=%u decode=%llu idle=%u send=%u mode=%u\n", again.averageTransportLatency,
        (unsigned long long)again.averageDecodeLatency, again.idleTime, again.averageSendLatency, again.mode);
    bad |= 2 * (again.averageTransportLatency != shown.averageTransportLatency ||
                again.averageDecodeLatency != shown.averageDecodeLatency || again.idleTime != shown.idleTime);
    return bad;
}

// A video frame can have the tracking index of an earlier one: it is measured from its own start.
static int test_repeated_index() {
    init();
    auto& lm = LatencyManager::Instance();
    int bad = 0;
    std::uint32_t videoFrame = 0;
    for (const std::uint64_t index : { 100, 101, 100, 100 }) {
        ++videoFrame;
        const auto start = GetSteadyTimestampUs();
        lm.OnPreVideoPacketRecieved(hdr(2 * videoFrame, index, videoFrame));
        sleep_ms(2);
        lm.OnPreVideoPacketRecieved(hdr(1, 100, 1)); // a late packet of the first frame
        lm.OnPreVideoPacketRecieved(hdr(2 * videoFrame + 1, index, videoFrame));
        lm.OnPostVideoPacketRecieved(hdr(2 * videoFrame + 1, index, videoFrame), { true, false });
        const auto elapsed = GetSteadyTimestampUs() - start;
        lm.SubmitAndSync(index);
        const auto transport = g_last.averageTransportLatency;
        const bool ok = transport >= 2000 && transport <= elapsed;
        std::printf("tracking index %llu: transport=%u us (expect ~2000) %s\n", (unsigned long long)index, transport, ok ? "ok" : "WRONG");
        bad |= !ok;
        sleep_ms(50);
    }
    // The next frame with this index has only begun to arrive: the last one is still shown.
    const auto shown = g_last.averageTransportLatency;
    lm.OnPreVideoPacketRecieved(hdr(2 * videoFrame + 2, 100, videoFrame + 1));
    lm.SubmitAndSync(100);
    const bool ok = g_last.averageTransportLatency == shown;
    std::printf("while the next one arrives: transport=%u us (expect %u) %s\n", g_last.averageTransportLatency, shown, ok ? "ok" : "WRONG");
    return bad | !ok;
}

static long long lost(const std::vector<std::uint32_t>& seqs) {
    init();
    for (const auto s : seqs)
        LatencyManager::Instance().OnPreVideoPacketRecieved(hdr(s, 1));
    return (long long)LatencyCollector::Instance().getPacketsLostTotal();
}
static int test_seq() {
    struct { const char* name; std::vector<std::uint32_t> seqs; long long expect; } cases[] = {
        { "in order 5,6,7,8      ", { 5,6,7,8 }, 0 },
        { "real gap 5,6,9,10     ", { 5,6,9,10 }, 2 },
        { "swap 5,7,6,8          ", { 5,7,6,8 }, 0 },
        { "late twice 5,7,6,6,8  ", { 5,7,6,6,8 }, 0 },
        { "gap + duplicate 5,6,6,9", { 5,6,6,9 }, 2 },
        { "gap, one late 5,9,7,10", { 5,9,7,10 }, 2 },
        { "older than first 5,9,3,10", { 5,9,3,10 }, 3 },
        { "late across wrap      ", { 0xfffffffeu, 1u, 0xffffffffu, 0u, 2u }, 0 },
        { "late beyond window    ", { 1u, 6000u, 5u, 6001u }, 5998 },
        { "duplicate 5,6,6,7     ", { 5,6,6,7 }, 0 },
        { "jump of 2^31          ", { 1, 0x80000002u, 0x80000003u }, 0 },
        { "wrap ffffffff,0,1     ", { 0xfffffffeu, 0xffffffffu, 0u, 1u }, 0 },
        { "gap after zero 0,3    ", { 0u, 3u }, 2 },
        { "gap after wrap ff..,0,3", { 0xffffffffu, 0u, 3u }, 2 },
    };
    int bad = 0;
    for (auto& c : cases) {
        const auto n = lost(c.seqs);
        std::printf("finding 10 seq: %s lost=%lld expect=%lld %s\n", c.name, n, c.expect, n == c.expect ? "ok" : "WRONG");
        bad |= n != c.expect;
    }
    return bad;
}

// The gap left by packets the client dropped (Skip) is not a loss; the rest is counted as usual.
static int test_skips() {
    constexpr std::uint64_t Skip = ~0ull;
    struct { const char* name; std::vector<std::uint64_t> seqs; long long expect; } cases[] = {
        { "plain               ", { 99,100, Skip, 151,152 }, 0 },
        { "duplicate first     ", { 99,100, Skip, 100,151,152 }, 0 },
        { "late packet first   ", { 99,100,102, Skip, 101,151,152 }, 0 },
        { "late packet after it", { 99,100,102, Skip, 151,101,152 }, 0 },
        { "dropped one repeated", { 99,100, Skip, 151,120,152 }, 0 },
        { "loss before and after", { 98,100, Skip, 151,153 }, 2 },
        { "nothing was missing ", { 99,100, Skip, 101,103 }, 1 },
        { "more than the window", { 99,100, Skip, 9000,8999,9002 }, 1 },
        { "across the wrap     ", { 0xfffffff0u, Skip, 0xfffffff0u, 5,7 }, 1 },
        { "before any packet   ", { Skip, 50,52 }, 1 },
    };
    int bad = 0;
    for (auto& c : cases) {
        init();
        for (const auto s : c.seqs) {
            if (s == Skip) LatencyManager::Instance().OnVideoPacketsSkipped();
            else LatencyManager::Instance().OnPreVideoPacketRecieved(hdr((std::uint32_t)s, 1));
        }
        const auto n = (long long)LatencyCollector::Instance().getPacketsLostTotal();
        std::printf("skip: %s lost=%lld expect=%lld %s\n", c.name, n, c.expect, n == c.expect ? "ok" : "WRONG");
        bad |= n != c.expect;
    }
    return bad;
}

// A late packet is taken off the second its loss was counted in, not the current one.
static int test_seconds() {
    init();
    auto& lm = LatencyManager::Instance();
    auto& lc = LatencyCollector::Instance();
    const auto recv = [&](std::uint32_t s) { lm.OnPreVideoPacketRecieved(hdr(s, 1)); };
    // Stay clear of a steady-clock second's end, so one second's packets can't straddle a rollover.
    const auto awayFromRollover = [] {
        while (GetSteadyTimestampMs() % 1000 > 700)
            sleep_ms(20);
    };
    awayFromRollover();
    recv(5); recv(7);            // second A: 6 missing
    sleep_ms(1050);
    awayFromRollover();
    recv(9);                     // second B: 8 missing
    const auto aBefore = lc.getPacketsLostInSecond();
    recv(6);                     // 6 arrives late
    const auto aAfter = lc.getPacketsLostInSecond();
    sleep_ms(1050);
    recv(11);                    // second C: 10 missing, which rolls second B over
    const auto secondB = lc.getPacketsLostInSecond();
    const auto total = lc.getPacketsLostTotal();
    const bool ok = aBefore == 1 && aAfter == 0 && secondB == 1 && total == 2;
    std::printf("late packet across seconds: second A %llu->%llu (expect 1->0), second B %llu (expect 1), total %llu (expect 2) %s\n",
        (unsigned long long)aBefore, (unsigned long long)aAfter, (unsigned long long)secondB, (unsigned long long)total, ok ? "ok" : "WRONG");
    return !ok;
}

// A figure is only reported when both of its timestamps were taken for the frame. The steady
// clock counts from boot, so a figure measured from a missing (zero) timestamp is uptime-sized.
static int test_missing_stamps() {
    init();
    auto& lm = LatencyManager::Instance();
    auto& lc = LatencyCollector::Instance();
    const auto frame = [&](std::uint32_t seq, std::uint64_t f) {
        lm.OnPreVideoPacketRecieved(hdr(seq, f));
        lm.OnPostVideoPacketRecieved(hdr(seq, f), { true, false });
        sleep_ms(1);
    };
    const std::uint32_t limit = 1000000; // 1 s, far above anything measured here

    lc.tracking(300);
    frame(1, 300);                 // decoded, but the decoder output was not matched to the frame
    lc.rendered2(300);
    lm.SubmitAndSync(300);
    const auto noDecoder = g_last;

    lc.tracking(301);
    frame(2, 301);
    lc.decoderOutput(301);         // output without an input time
    lc.rendered2(301);
    lm.SubmitAndSync(301);
    const auto noInput = g_last;

    frame(3, 302);                 // a frame for a pose this client has no record of
    LatencyManager::Instance().OnTimeSyncRecieved(TimeSync{ .mode = 3, .trackingRecvFrameIndex = 302 });
    lm.SubmitAndSync(302);
    const auto noTracking = g_last;

    const bool ok = noDecoder.idleTime == 0 && noDecoder.averageDecodeLatency == 0 &&
        noInput.averageDecodeLatency == 0 && noInput.idleTime < limit &&
        noTracking.averageSendLatency == 0 && noTracking.averageTotalLatency == 0 &&
        noTracking.averageTransportLatency < limit;
    std::printf("missing timestamps: no decoder output: idle=%u decode=%llu | no decoder input: decode=%llu | no tracking: send=%u total=%u (expect all 0) %s\n",
        noDecoder.idleTime, (unsigned long long)noDecoder.averageDecodeLatency, (unsigned long long)noInput.averageDecodeLatency,
        noTracking.averageSendLatency, noTracking.averageTotalLatency, ok ? "ok" : "WRONG");
    return !ok;
}

// Same thread roles as the engine: video receive, decoder, render, input, plus a reconnect reset.
static void test_threads() {
    init();
    std::atomic<bool> run{ true };
    std::atomic<std::uint64_t> frame{ 1 };
    std::thread video([&] {
        std::uint32_t seq = 1;
        while (run) {
            const auto f = frame.load();
            auto& lm = LatencyManager::Instance();
            lm.OnPreVideoPacketRecieved(hdr(seq, f));
            if (seq % 14 == 2)
                lm.OnPreVideoPacketRecieved(hdr(seq - 1, f)); // the skipped packet arrives late
            seq += (seq % 7 == 0) ? 2 : 1; // regular loss
            lm.OnPostVideoPacketRecieved(hdr(seq, f), { true, seq % 5 == 0 });
        }
    });
    std::thread decoder([&] {
        while (run) {
            const auto f = frame.load();
            LatencyCollector::Instance().decoderInput(f);
            LatencyCollector::Instance().decoderOutput(f);
        }
    });
    std::thread render([&] {
        while (run) {
            const auto f = frame.load();
            LatencyCollector::Instance().rendered2(f);
            LatencyManager::Instance().SubmitAndSync(f);
            LatencyManager::Instance().SubmitAndSync(f > 2000 ? f - 2000 : f); // older than the window
            (void)LatencyCollector::Instance().getTrackingPredictionLatency();
        }
    });
    std::thread input([&] {
        while (run) LatencyCollector::Instance().tracking(frame.fetch_add(1));
    });
    for (int i = 0; i < 20; ++i) {
        sleep_ms(50);
        LatencyCollector::Instance().resetAll();
    }
    run = false;
    video.join(); decoder.join(); render.join(); input.join();
    std::printf("finding 10 threads: done, %u time syncs\n", g_count.load());
}

int main(int argc, char** argv) {
    if (argc > 1 && !std::strcmp(argv[1], "threads")) { test_threads(); return 0; }
    int bad = test_transport();
    bad |= 4 * test_seq();
    bad |= 8 * test_seconds();
    bad |= 16 * test_missing_stamps();
    bad |= 32 * test_skips();
    bad |= 64 * test_repeated_index();
    std::printf(bad ? "FAILED (%d)\n" : "PASSED\n", bad);
    return bad ? 1 : 0;
}
