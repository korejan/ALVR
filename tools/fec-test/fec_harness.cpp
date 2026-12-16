// Server's real FECSend -> loss, reordering, duplication, bad headers -> client's real FECQueue.
// Args: none = well-formed scenarios T1-T11, "bad <n>" = malformed case n, "empty" = empty frame.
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
#include "fec.h"          // client FECQueue (pulls packet_types.h, rs_auto.h)

static uint64_t GetSystemTimestampUs() { return 1; }
#include "server_shim.h"  // the server's real FECSend / SendVideo

struct Result { int completed = 0; int failures = 0; bool dataOk = true; };

// Feeds packets of several frames to one FECQueue, as decoder_thread does.
struct Client {
    FECQueue q;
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
    case 8: name = "fecIndex just past the last shard"; m[10].h.fecIndex = 19 * 9; break;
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
    // T10: the sender restarts its frame counter, far enough behind not to look like a late packet.
    {
        ClientConnection s; Client c; Sent f1 = sendFrame(s, 208000, 100000);
        for (auto& p : f1.pkts) c.feed(p);
        ClientConnection s2; Sent g1 = sendFrame(s2, 208000, 1), g2 = sendFrame(s2, 208000, 2);
        for (auto& p : g1.pkts) c.feed(p);
        for (auto& p : g2.pkts) c.feed(p);
        bool ok = c.done.size() == 3 && c.done[1] == g1.data && c.done[2] == g2.data;
        printf("T10 frame counter restarts: %s (delivered=%zu)\n", ok ? "ok" : "FAIL", c.done.size()); if (!ok) ++bad;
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
    printf("hard failures: %d\n", bad);
    return bad ? 1 : 0;
}
