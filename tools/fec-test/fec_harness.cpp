// Server's real FECSend -> loss, reordering, duplication, bad headers -> client's real FECQueue.
// Args: none = well-formed scenarios T1-T17, "bad <n>" = malformed case n, "empty" = empty frame.
#include <cstdio>
#include <cstdint>
#include <cstring>
#include <cstdarg>
#include <vector>
#include <random>
#include <algorithm>
#include <memory>
#include <functional>
#include <string>
#include <cassert>
#include <atomic>
#include <chrono>
#include "fec.h"          // client FECQueue (pulls packet_types.h, rs_auto.h)

static uint64_t GetSystemTimestampUs() { static uint64_t now = 0; return ++now; } // other for each frame
#include "server_shim.h"  // the server's real FECSend / SendVideo

struct Result { int completed = 0; int failures = 0; bool dataOk = true; };

// Feeds packets of several frames to one FECQueue, as decoder_thread does.
static int g_now = 0; // ms
struct Client {
    FECQueue q{ []() noexcept { return FECQueue::Clock::time_point{ std::chrono::milliseconds(g_now) }; } };
    std::vector<std::vector<uint8_t>> done;  // completed frames in order
    std::vector<uint64_t> doneIdx;
    int failures = 0;
    void feed(const Pkt& p) {
        bool fecFailure = false;
        q.addVideoPacket(p.h, {p.payload.data(), p.payload.size()}, fecFailure);
        if (q.reconstruct()) {
            done.emplace_back(q.getFrameBuffer(), q.getFrameBuffer() + q.getFrameByteSize());
            doneIdx.push_back(p.h.videoFrameIndex);
        }
        if (fecFailure) ++failures;
    }
};

static std::mt19937 rng(12345);
static std::vector<uint8_t> randFrame(uint32_t len) { std::vector<uint8_t> v(len); for (auto& b : v) b = (uint8_t)rng(); return v; }

struct Sent { std::vector<uint8_t> data; std::vector<Pkt> pkts; };
static Sent sendFrame(ClientConnection& s, uint32_t len, uint64_t idx) {
    Sent r; r.data = randFrame(len); g_out = &r.pkts;
    std::vector<uint8_t> copy = r.data;           // FECSend may read buf only
    s.FECSend(copy.data(), len, idx * 1000, idx);
    return r;
}


// Malformed-header cases between two good frames: no crash, the next good frame is delivered, and
// the bad frame is either repaired by FEC (byte-exact) or lost and reported once.
static int runMalformed(int n) {
    ClientConnection s; Client c;
    Sent f1 = sendFrame(s, 208000, 1), f2 = sendFrame(s, 208000, 2), f3 = sendFrame(s, 208000, 3);
    for (auto& p : f1.pkts) c.feed(p);
    std::vector<Pkt> m = f2.pkts;
    const char* name = "";
    bool repairable = true;
    switch (n) {
    case 1: name = "frameByteSize = 0"; for (auto& p : m) p.h.frameByteSize = 0; repairable = false; break;
    case 2: name = "fecIndex far out of range"; m[10].h.fecIndex = 100000; break;
    case 3: name = "payload longer than 1400 bytes"; m[10].payload.resize(3000); break;
    case 4: name = "fecPercentage = 0 (no parity)"; for (auto& p : m) p.h.fecPercentage = 0; repairable = false; break;
    case 5: name = "frameByteSize changes inside a frame"; m[10].h.frameByteSize = 5000; m[11].h.frameByteSize = 4000000; break;
    case 6: name = "frameByteSize = 4 GiB"; for (auto& p : m) p.h.frameByteSize = 0xFFFFFFFFu; repairable = false; break;
    case 7: name = "fecPercentage = 65535"; for (auto& p : m) p.h.fecPercentage = 65535; repairable = false; break;
    case 8: name = "fecIndex just past the last shard"; m[10].h.fecIndex = m.back().h.fecIndex + 1; break;
    case 9: name = "fecIndex out of range on the first packet of a frame"; m[0].h.fecIndex = 100000; break;
    case 10: name = "data packet cut short"; m[10].payload.resize(100); break;
    case 11: // the parity packet that would repair a lost data packet (149 data packets, then parity)
        name = "parity packet cut short"; m[149 + 1].payload.resize(100); m.erase(m.begin() + 10); repairable = false; break;
    case 12: name = "fecIndex in the padding on the first packet of a frame"; m[0].h.fecIndex = 150; break;
    default: printf("unknown case\n"); return 2;
    }
    for (auto& p : m) c.feed(p);
    for (auto& p : f3.pkts) c.feed(p);
    const bool gotF3 = !c.doneIdx.empty() && c.doneIdx.back() == 3 && c.done.back() == f3.data;
    bool f2Bad = false;   // a delivered frame 2 must be byte-exact
    for (size_t i = 0; i < c.doneIdx.size(); ++i) if (c.doneIdx[i] == 2 && c.done[i] != f2.data) f2Bad = true;
    const auto expectedFrames = repairable ? std::vector<uint64_t>{1, 2, 3} : std::vector<uint64_t>{1, 3};
    const bool expected = c.doneIdx == expectedFrames && c.failures == (repairable ? 0 : 1);
    printf("bad %d (%s): survived, delivered=%zu, failure reports=%d%s, next good frame %s%s\n", n, name, c.done.size(),
           c.failures, expected ? "" : " (UNEXPECTED)",
           gotF3 ? "delivered" : "NOT delivered", f2Bad ? ", CORRUPT frame delivered" : "");
    return (gotF3 && !f2Bad && expected) ? 0 : 1;
}

// An encoder can hand over an empty frame (e.g. a packet holding only filtered-out NAL units).
// It must be skipped with FEC on and off, and the next frame must still go out.
static int runEmpty() {
    int bad = 0;
    for (bool fec : {true, false}) {
        Settings::Instance().m_enableFec = fec;
        ClientConnection s; std::vector<Pkt> out; g_out = &out;
        uint8_t dummy = 0;
        s.SendVideo(&dummy, 0, 1000);
        const size_t afterEmpty = out.size();
        std::vector<uint8_t> frame = randFrame(5000);
        s.SendVideo(frame.data(), 5000, 2000);
        const bool ok = afterEmpty == 0 && !out.empty() && out[0].h.frameByteSize == 5000;
        printf("empty frame fec=%d: packets for empty frame=%zu, packets for next frame=%zu%s\n", fec, afterEmpty, out.size() - afterEmpty, ok ? "" : " FAIL");
        if (!ok) ++bad;
    }
    Settings::Instance().m_enableFec = true;
    return bad;
}

int main(int argc, char** argv) {
    reed_solomon_init();
    if (argc == 3 && std::string(argv[1]) == "bad") return runMalformed(atoi(argv[2]));
    if (argc == 2 && std::string(argv[1]) == "empty") return runEmpty();
    int bad = 0;

    // T1: no loss, wide size sweep, several FEC percentages. Also check layout invariants.
    {
        int n = 0;
        for (int fec : {1, 5, 10, 15, 20, 25, 50}) {
            ClientConnection s; s.m_fecPercentage = fec; Client c; uint64_t idx = 1;
            std::vector<uint32_t> sizes = {1, 2, 1399, 1400, 1401, 2800, 2801, 25200, 25201, 26600, 100000, 208000, 208333, 214200, 214201, 226800, 226801, 500000, 1000000, 2500000};
            for (int i = 0; i < 300; ++i) sizes.push_back(1 + rng() % 600000);
            for (uint32_t len : sizes) {
                Sent f = sendFrame(s, len, idx);
                size_t before = c.done.size();
                for (auto& p : f.pkts) c.feed(p);
                ++n;
                if (c.done.size() != before + 1 || c.done.back() != f.data) { printf("T1 FAIL fec=%d len=%u completed=%zu\n", fec, len, c.done.size() - before); ++bad; }
                ++idx;
            }
            if (c.failures) { printf("T1 FAIL fec=%d spurious failures=%d\n", fec, c.failures); ++bad; }
        }
        printf("T1 no-loss: %d frames checked\n", n);
    }

    // T2: every single-packet loss position, a few sizes.
    {
        int n = 0, fail = 0;
        for (int fec : {5, 10}) for (uint32_t len : {1u, 1400u, 1401u, 30000u, 208000u, 220000u, 226801u}) {
            ClientConnection s; s.m_fecPercentage = fec;
            Sent probe = sendFrame(s, len, 1);
            for (size_t drop = 0; drop < probe.pkts.size(); ++drop) {
                ClientConnection s2; s2.m_fecPercentage = fec; Client c;
                Sent f = sendFrame(s2, len, 1);
                for (size_t i = 0; i < f.pkts.size(); ++i) if (i != drop) c.feed(f.pkts[i]);
                Sent g = sendFrame(s2, 5000, 2); for (auto& p : g.pkts) c.feed(p);   // next frame flushes state
                ++n;
                bool ok = c.done.size() == 2 && c.done[0] == f.data && c.failures == 0;
                if (!ok) { ++fail; if (fail <= 5) printf("T2 FAIL fec=%d len=%u drop=%zu/%zu done=%zu failures=%d\n", fec, len, drop, f.pkts.size(), c.done.size(), c.failures); }
            }
        }
        printf("T2 single-loss: %d cases, %d not recovered\n", n, fail); bad += fail;
    }

    // T3: burst tolerance: consecutive B packets lost at random offset, len=208000.
    for (int fec : {5, 10}) {
        ClientConnection s0; s0.m_fecPercentage = fec; Sent probe = sendFrame(s0, 208000, 1);
        printf("T3 fec=%d frame=208000B packets=%zu: burst B -> %% frames recovered:", fec, probe.pkts.size());
        for (int B : {1, 5, 9, 10, 18, 19, 27, 36, 60, 110}) {
            int ok = 0, N = 400;
            for (int t = 0; t < N; ++t) {
                ClientConnection s; s.m_fecPercentage = fec; Client c; Sent f = sendFrame(s, 208000, 1);
                size_t off = rng() % (f.pkts.size() - B + 1);
                for (size_t i = 0; i < f.pkts.size(); ++i) if (i < off || i >= off + B) c.feed(f.pkts[i]);
                if (c.done.size() == 1) { if (c.done[0] == f.data) ++ok; else { printf(" CORRUPT"); ++bad; } }
            }
            printf(" %d:%d%%", B, ok * 100 / N);
        }
        printf("\n");
    }

    // T4: independent random loss.
    for (int fec : {5, 10}) {
        printf("T4 fec=%d random loss p -> %% frames failed:", fec);
        for (double p : {0.001, 0.005, 0.01, 0.02, 0.05}) {
            int failed = 0, N = 2000; std::bernoulli_distribution d(p);
            for (int t = 0; t < N; ++t) {
                ClientConnection s; s.m_fecPercentage = fec; Client c; Sent f = sendFrame(s, 208000, 1);
                for (auto& pk : f.pkts) if (!d(rng)) c.feed(pk);
                if (c.done.size() != 1) ++failed; else if (c.done[0] != f.data) { printf(" CORRUPT"); ++bad; }
            }
            printf(" %.1f%%:%.1f%%", p * 100, failed * 100.0 / N);
        }
        printf("\n");
    }

    // T5: a data packet of frame 1 arrives after the first packet of frame 2 (frame 1 incomplete).
    {
        ClientConnection s; Client c; Sent f1 = sendFrame(s, 208000, 1), f2 = sendFrame(s, 208000, 2), f3 = sendFrame(s, 208000, 3);
        size_t late = 100;
        for (size_t i = 0; i < f1.pkts.size(); ++i) if (i != late) c.feed(f1.pkts[i]);
        c.feed(f2.pkts[0]); c.feed(f1.pkts[late]);
        for (size_t i = 1; i < f2.pkts.size(); ++i) c.feed(f2.pkts[i]);
        for (auto& p : f3.pkts) c.feed(p);
        printf("T5 late data packet of frame1 after frame2 started (nothing lost): frames delivered=%zu of 3 [", c.done.size());
        for (auto i : c.doneIdx) printf("%llu ", (unsigned long long)i);
        printf("] failures reported=%d\n", c.failures);
        if (c.done.size() != 3 || c.failures != 0) { printf("T5 FAIL\n"); ++bad; }
    }
    // T5b: a late PARITY packet of frame 1 (frame 1 already complete) arriving after frame 2 started.
    {
        ClientConnection s; Client c; Sent f1 = sendFrame(s, 208000, 1), f2 = sendFrame(s, 208000, 2), f3 = sendFrame(s, 208000, 3);
        size_t late = f1.pkts.size() - 1;
        for (size_t i = 0; i < f1.pkts.size(); ++i) if (i != late) c.feed(f1.pkts[i]);
        for (size_t i = 0; i < 50; ++i) c.feed(f2.pkts[i]);
        c.feed(f1.pkts[late]);
        for (size_t i = 50; i < f2.pkts.size(); ++i) c.feed(f2.pkts[i]);
        for (auto& p : f3.pkts) c.feed(p);
        printf("T5b late parity packet of completed frame1 in the middle of frame2 (nothing lost): frames delivered=%zu of 3 [", c.done.size());
        for (auto i : c.doneIdx) printf("%llu ", (unsigned long long)i);
        printf("] failures reported=%d\n", c.failures);
        if (c.done.size() != 3 || c.failures != 0) { printf("T5b FAIL\n"); ++bad; }
    }
    // T6: duplicated packets.
    {
        ClientConnection s; Client c; Sent f1 = sendFrame(s, 208000, 1), f2 = sendFrame(s, 208000, 2);
        for (auto& p : f1.pkts) { c.feed(p); c.feed(p); }
        for (auto& p : f2.pkts) { c.feed(p); c.feed(p); }
        bool ok = c.done.size() == 2 && c.done[0] == f1.data && c.done[1] == f2.data && c.failures == 0;
        printf("T6 every packet duplicated: %s (delivered=%zu failures=%d)\n", ok ? "ok" : "FAIL", c.done.size(), c.failures); if (!ok) ++bad;
    }
    // T7: whole frame lost.
    {
        ClientConnection s; Client c; Sent f1 = sendFrame(s, 208000, 1), f2 = sendFrame(s, 208000, 2), f3 = sendFrame(s, 208000, 3);
        for (auto& p : f1.pkts) c.feed(p);
        for (auto& p : f3.pkts) c.feed(p);
        printf("T7 frame 2 entirely lost: delivered=%zu failures reported=%d (want 2 delivered, 1 failure)\n", c.done.size(), c.failures);
        if (c.done.size() != 2 || c.failures != 1) { printf("T7 FAIL\n"); ++bad; }
    }
    // T8: only parity + partial data survive at start (first seen packet is parity).
    {
        ClientConnection s; Client c; Sent f1 = sendFrame(s, 208000, 1), f2 = sendFrame(s, 208000, 2), f3 = sendFrame(s, 208000, 3);
        for (auto& p : f1.pkts) c.feed(p);
        for (size_t i = f2.pkts.size() - 3; i < f2.pkts.size(); ++i) c.feed(f2.pkts[i]);   // only last parity packets of frame 2
        for (auto& p : f3.pkts) c.feed(p);
        printf("T8 frame 2 only tail parity received: delivered=%zu failures reported=%d (want 2 delivered, 1 failure)\n", c.done.size(), c.failures);
        if (c.done.size() != 2 || c.failures != 1) { printf("T8 FAIL\n"); ++bad; }
    }
    // T9: fec percentage switches between frames (5 -> 10) with loss.
    {
        ClientConnection s; Client c; Sent f1 = sendFrame(s, 220000, 1); s.m_fecPercentage = 10; Sent f2 = sendFrame(s, 220000, 2);
        for (size_t i = 0; i < f1.pkts.size(); ++i) if (i != 7) c.feed(f1.pkts[i]);
        for (size_t i = 0; i < f2.pkts.size(); ++i) if (i != 7 && i != 30) c.feed(f2.pkts[i]);
        bool ok = c.done.size() == 2 && c.done[0] == f1.data && c.done[1] == f2.data;
        printf("T9 fec 5->10 between frames with loss: %s\n", ok ? "ok" : "FAIL"); if (!ok) ++bad;
    }
    // T10: the frame counter jumps, back to 1 or ahead after an outage: every frame arrives.
    for (int first : {1, 100100}) {
        ClientConnection s; Client c; std::vector<std::vector<uint8_t>> want; std::vector<uint64_t> wantIdx;
        for (int i : {100000, first, first + 1, first + 2}) {
            Sent f = sendFrame(s, 30000, i); want.push_back(f.data); wantIdx.push_back(i);
            for (auto& p : f.pkts) c.feed(p);
        }
        bool ok = c.done == want && c.doneIdx == wantIdx && c.failures == 0;
        printf("T10 frame counter goes on at %d: %s (delivered=%zu of 4 failures=%d)\n", first, ok ? "ok" : "FAIL", c.done.size(), c.failures); if (!ok) ++bad;
    }
    // T11: as T7, and the lost frame starts exactly where the packet counter wraps to 0.
    {
        ClientConnection s; Client c; const size_t count = sendFrame(s, 208000, 0).pkts.size();
        s.videoPacketCounter = 0u - (uint32_t)count;
        Sent f1 = sendFrame(s, 208000, 1), f2 = sendFrame(s, 208000, 2), f3 = sendFrame(s, 208000, 3);
        for (auto& p : f1.pkts) c.feed(p);
        for (auto& p : f3.pkts) c.feed(p);
        bool ok = f2.pkts[0].h.packetCounter == 0 && c.done.size() == 2 && c.failures == 1;
        printf("T11 lost frame starts at packet counter 0: %s (delivered=%zu failures=%d)\n", ok ? "ok" : "FAIL", c.done.size(), c.failures); if (!ok) ++bad;
    }
    // T12: a packet with too high a frame index hides the stream for at most half a second, also
    // with late packets in between or a second such packet.
    struct Also { const char* name; bool withLate, lower, again; };
    for (int ahead : {1, 2, 16, 49, 50, 51, 100, 256}) for (auto [also, withLate, lower, again] : { Also{ "" }, { ", late packets", true }, { ", then a lower one", false, true }, { ", copies meanwhile", false, false, true } }) {
        if (lower && ahead < 100) continue;
        ClientConnection s; Client c; std::vector<Sent> f(1); int corrupt = 0;
        for (int i = 1; i <= 100; ++i) {
            g_now = 10 * i;
            f.push_back(sendFrame(s, 30000, i));
            if (i == 10 || (again && (i == 20 || i == 40))) { Pkt wrong = f[10].pkts[5]; wrong.h.videoFrameIndex += ahead; c.feed(wrong); }
            if (i == 20 && lower) { Pkt wrong = f[i].pkts[5]; wrong.h.videoFrameIndex += ahead - 15; c.feed(wrong); }
            for (auto& p : f[i].pkts) c.feed(p);
            if (withLate && i > 10 && i % 10 == 0) c.feed(f[i - 10].pkts.back());
        }
        for (size_t n = 0; n < c.done.size(); ++n) {
            const uint64_t index = c.doneIdx[n];
            corrupt += index >= f.size() || c.done[n] != f[index].data;
        }
        bool ok = c.done.size() >= size_t(100 - std::min(ahead, lower ? 73 : 52)) && c.doneIdx.back() == 100 && corrupt == 0;
        printf("T12 a frame index %d too high%s: %s (delivered=%zu of 100, corrupt=%d)\n", ahead, also, ok ? "ok" : "FAIL", c.done.size(), corrupt); if (!ok) ++bad;
    }
    // T13: old frames that arrive again, however many, do not disturb the current frame.
    for (size_t late : {1, 16, 17, 32, 33, 40, 256, 0}) for (size_t frames : {31, 32, 33, 200}) {
        ClientConnection s; Client c; std::vector<Sent> f; const size_t count = late + 10; bool same = true;
        for (size_t i = 0; i < count; ++i) {
            f.push_back(sendFrame(s, 10000, i + 1));
            for (size_t k = 0; k < f[i].pkts.size(); ++k) {
                if (k == 4 && late && i >= late) {
                    const size_t first = i - late, end = std::min(i, first + frames);
                    for (size_t old = first; old < end; ++old)
                        for (auto& p : f[old].pkts) c.feed(p);
                }
                if (k == 4 && !late && i >= 2)
                    for (size_t n = 0; n < frames; ++n) c.feed(f[i - 1 - n % 2].pkts[n % 8]);
                c.feed(f[i].pkts[k]);
            }
            same = same && c.done.size() == i + 1 && c.doneIdx[i] == i + 1 && c.done[i] == f[i].data;
        }
        bool ok = same && c.failures == 0;
        if (!ok || frames == 200) printf("T13 %zu %s: %s (delivered=%zu of %zu failures=%d)\n", late, late ? "frames late" : "- two alternating frames", ok ? "ok" : "FAIL", c.done.size(), count, c.failures);
        if (!ok) ++bad;
    }
    // T14: the first frame after an outage also survives a lost packet, in any size or order.
    {
        int cases = 0, failed = 0;
        for (int gap : {1, 2, 17, 99, 1000}) for (uint32_t lostSize : {500u, 30000u}) for (uint32_t size : {500u, 30000u, 51000u}) {
            ClientConnection probe;
            const size_t count = sendFrame(probe, size, 1).pkts.size();
            for (size_t lost = 0; lost <= count; ++lost) for (size_t first : {size_t(0), count / 2, count - 2, count - 1}) {
                ClientConnection s; Client c;
                for (auto& p : sendFrame(s, 30000, 1).pkts) c.feed(p);
                for (int i = 0; i < gap; ++i) { if (i < 3) sendFrame(s, lostSize, 2 + i); else s.videoPacketCounter += 2; }
                Sent f = sendFrame(s, size, 2 + gap), g = sendFrame(s, size, 3 + gap);
                if (first != lost) c.feed(f.pkts[first]);
                for (size_t k = 0; k < count; ++k) if (k != lost && k != first) c.feed(f.pkts[k]);
                for (auto& p : g.pkts) c.feed(p);
                const bool ok = c.done.size() == 3 && c.done[1] == f.data && c.done[2] == g.data && c.failures == 1;
                ++cases; failed += !ok;
            }
        }
        printf("T14 first frame after an outage: %s (%d of %d cases failed)\n", failed ? "FAIL" : "ok", failed, cases); if (failed) ++bad;
    }
    // T15: old packets stay late, unless they are from newer and newer frames for half a second, as
    // in a stream hidden by a wrong index (T12).
    struct Old { const char* name; int frames, ms, pauseEvery, hold = 0; }; // so many frames over and over, the 16th more often
    for (const Old& old : { Old{ "one with pauses", 1, 600, 0 }, { "the same one", 1, 10, 0 }, { "2 frames", 2, 10, 0 }, { "15 frames", 15, 10, 0 },
            { "16 frames", 16, 10, 0 }, { "17 frames", 17, 10, 0 }, { "32 frames", 32, 10, 0 }, { "49 frames", 49, 10, 0 }, { "bursts with pauses", 99, 0, 100 },
            { "17 frames, the 16th for 0.8 s", 17, 10, 0, 84 } }) for (size_t start : {1, 90}) {
        ClientConnection s; Client c; std::vector<Sent> f(1);
        for (int i = 1; i <= 102; ++i) f.push_back(sendFrame(s, 500, i));
        for (int i = start; i <= 100; ++i) for (auto& p : f[i].pkts) c.feed(p);
        c.feed(f[101].pkts[0]);
        for (int n = 0; n < 400; ++n) {
            g_now += old.pauseEvery && n % old.pauseEvery == 0 ? 600 : old.ms;
            const int k = n % (old.frames + old.hold);
            c.feed(f[1 + k - std::clamp(k - 15, 0, old.hold)].pkts[0]);
        }
        for (int i = 101; i <= 102; ++i) for (size_t k = i == 101; k < f[i].pkts.size(); ++k) c.feed(f[i].pkts[k]);
        bool ok = c.done.size() == 103 - start && c.failures == 0;
        for (size_t n = 0; ok && n < c.done.size(); ++n) ok = c.done[n] == f[n + start].data;
        printf("T15 only old packets, %s: %s (delivered=%zu of %zu failures=%d)\n", old.name, ok ? "ok" : "FAIL", c.done.size(), 103 - start, c.failures); if (!ok) ++bad;
    }
    // T16: old frames that all arrive again as if live are not decoded again, also after losses.
    for (int lost : {0, 1, 50}) for (int lostSince : {0, 1}) {
        ClientConnection s; Client c; std::vector<Sent> f(1); size_t want = 0;
        for (int i = 1; i <= 202; ++i) f.push_back(sendFrame(s, 30000, i));
        auto feed = [&](int i) { g_now += 10; for (auto& p : f[i].pkts) c.feed(p); };
        for (int i = 1; i <= 200; ++i) if (i <= 180 - lost || (i > 180 && (i != 198 || !lostSince))) { feed(i); ++want; }
        const int failures = c.failures;
        for (int i = 1; i <= 197; ++i) feed(i);
        feed(201); feed(202);
        bool ok = c.done.size() == want + 2 && c.doneIdx[want] == 201 && c.doneIdx[want + 1] == 202 && c.failures == failures;
        printf("T16 every old frame again, %d lost before, %d since: %s (delivered=%zu of %zu)\n", lost, lostSince, ok ? "ok" : "FAIL", c.done.size(), want + 2); if (!ok) ++bad;
    }
    // T17: one packet with a wrong value costs no frame, unless it is the first of its frame and
    // the size or percentage is wrong.
    for (size_t at : {0, 1, 2, 20}) for (int field = 0; field < 6; ++field) {
        if (at == 0 && field >= 2 && field <= 4) continue;
        ClientConnection s; Client c; std::vector<Sent> f(1);
        for (int i = 1; i <= 3; ++i) f.push_back(sendFrame(s, 208000, i));
        VideoFrame& h = f[2].pkts[at].h;
        if (field == 0) h.sentTime ^= 1;
        if (field == 1) h.trackingFrameIndex ^= 1;
        if (field == 2) h.frameByteSize += 5000;
        if (field == 3) h.frameByteSize = 0;
        if (field == 4) h.fecPercentage *= 2;
        if (field == 5) { h.sentTime ^= 1; h.trackingFrameIndex ^= 1; }
        for (int i = 1; i <= 3; ++i) for (size_t k = 0; k < f[i].pkts.size(); ++k)
            if (i != 2 || field >= 2 || k != at + 9) c.feed(f[i].pkts[k]);
        bool ok = c.done.size() == 3 && c.failures == 0;
        for (size_t n = 0; ok && n < 3; ++n) ok = c.done[n] == f[n + 1].data;
        if (!ok || at == 20) printf("T17 packet %zu with wrong value %d: %s (delivered=%zu of 3 failures=%d)\n", at, field, ok ? "ok" : "FAIL", c.done.size(), c.failures);
        if (!ok) ++bad;
    }
    printf("hard failures: %d\n", bad);
    return bad ? 1 : 0;
}
