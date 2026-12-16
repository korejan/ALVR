// Randomised end-to-end check: real server FECSend -> lossy network -> real client FECQueue and
// real LatencyManager/LatencyCollector, driven the way decoder_thread.cpp drives them.
#include <cstdio>
#include <cstdlib>
#include <cstdint>
#include <cstring>
#include <vector>
#include <random>
#include <algorithm>
#include <atomic>
#include <map>
#include <set>
#include "fec.h"
#include "latency_manager.h"
#include "timing.h"       // GetSystemTimestampUs for the server code
#include "server_shim.h"  // the server's real FECSend

static int g_reports = 0;
static void onTimeSync(const TimeSync*) {}
static void onErr() { ++g_reports; }

static std::mt19937 rng(777);
static double U() { return std::uniform_real_distribution<double>(0, 1)(rng); }
static void fillRandom(std::vector<uint8_t>& v) {
    size_t i = 0;
    for (; i + 4 <= v.size(); i += 4) { const uint32_t r = (uint32_t)rng(); std::memcpy(&v[i], &r, 4); }
    for (uint32_t r = (uint32_t)rng(); i < v.size(); ++i, r >>= 8) v[i] = (uint8_t)r;
}

struct Scenario { const char* name; double loss; double burstStart; double burstStay; int reorder; double dup; bool fecSwitch; uint32_t firstCounter; };

struct FrameInfo { std::vector<uint8_t> data; uint32_t len; uint32_t fec; };

// Can the frame be rebuilt from this set of fecIndex values? Same layout rules as both ends.
static bool recoverable(const FrameInfo& f, const std::set<uint32_t>& got) {
    const uint32_t shardPackets = CalculateFECShardPackets(f.len, f.fec);
    const uint32_t blockSize = shardPackets * ALVR_MAX_VIDEO_BUFFER_SIZE;
    const uint32_t dataShards = (f.len + blockSize - 1) / blockSize;
    const uint32_t parity = CalculateParityShards(dataShards, f.fec);
    const uint32_t dataPackets = (f.len + ALVR_MAX_VIDEO_BUFFER_SIZE - 1) / ALVR_MAX_VIDEO_BUFFER_SIZE;
    for (uint32_t col = 0; col < shardPackets; ++col) {
        uint32_t have = 0;
        for (uint32_t s = 0; s < dataShards + parity; ++s) {
            const uint32_t idx = s * shardPackets + col;
            const bool isPadding = s < dataShards && idx >= dataPackets; // never sent, known zero
            if (isPadding || got.count(idx)) ++have;
        }
        if (have < dataShards) return false;
    }
    return true;
}

static int run(const Scenario& sc, int frames) {
    ClientConnection s; s.videoPacketCounter = sc.firstCounter;
    FECQueue q;
    LatencyManager::Instance().Init({ .sendFn = nullptr, .timeSyncSendFn = onTimeSync, .videoErrorReportSendFn = onErr });
    g_reports = 0;

    std::map<uint64_t, FrameInfo> sent;
    std::vector<Pkt> wire;         // after loss/dup, before reordering
    uint64_t dropped = 0, total = 0;
    bool inBurst = false;
    for (int i = 1; i <= frames; ++i) {
        if (sc.fecSwitch && i == frames / 2) s.m_fecPercentage = 10;
        uint32_t len;
        const double r = U();
        if (r < 0.02) len = 1 + rng() % 3000;                    // tiny
        else if (r < 0.06) len = 900000 + rng() % 1600000;       // keyframe-sized
        else len = 120000 + rng() % 200000;                      // around 150 Mbps at 90 fps
        FrameInfo fi; fi.len = len; fi.fec = (uint32_t)s.m_fecPercentage.load();
        fi.data.resize(len); fillRandom(fi.data);
        std::vector<Pkt> out; g_out = &out;
        std::vector<uint8_t> copy = fi.data;
        s.FECSend(copy.data(), len, (uint64_t)i * 1000, (uint64_t)i);
        sent[i] = std::move(fi);
        for (auto& p : out) {
            ++total;
            if (inBurst) { if (U() > sc.burstStay) inBurst = false; }
            else if (U() < sc.burstStart) inBurst = true;
            if (inBurst || U() < sc.loss) { ++dropped; continue; }
            if (U() < sc.dup) wire.push_back(p);
            wire.push_back(std::move(p));
        }
    }
    // Reordering: each packet may be delayed by up to `reorder` positions.
    if (sc.reorder > 0) {
        std::vector<std::pair<double, size_t>> key(wire.size());
        for (size_t i = 0; i < wire.size(); ++i) key[i] = { i + (U() < 0.02 ? U() * sc.reorder : 0.0), i };
        std::stable_sort(key.begin(), key.end());
        std::vector<Pkt> re; re.reserve(wire.size());
        for (auto& k : key) re.push_back(std::move(wire[k.second]));
        wire.swap(re);
    }

    // Client, as in XrDecoderThread::QueuePacket.
    std::map<uint64_t, std::set<uint32_t>> gotBeforeNext;  // per frame: fecIndexes got while newest
    uint64_t newest = 0;
    std::vector<uint64_t> delivered; int bad = 0; int failures = 0;
    std::vector<size_t> failedAfter; // per failure report: frames delivered at the time
    for (auto& p : wire) {
        if (p.h.videoFrameIndex > newest) newest = p.h.videoFrameIndex;
        if (p.h.videoFrameIndex == newest) gotBeforeNext[newest].insert(p.h.fecIndex);
        LatencyManager::Instance().OnPreVideoPacketRecieved(p.h);
        bool fecFailure = false, complete = false;
        q.addVideoPacket(p.h, { p.payload.data(), p.payload.size() }, fecFailure);
        if (fecFailure) { ++failures; failedAfter.push_back(delivered.size()); }
        if ((complete = q.reconstruct())) {
            const uint64_t idx = p.h.videoFrameIndex;
            const auto& f = sent[idx];
            if (q.getFrameByteSize() != f.len || std::memcmp(q.getFrameBuffer(), f.data.data(), f.len) != 0) { if (bad < 5) printf("  CORRUPT frame %llu\n", (unsigned long long)idx); ++bad; }
            if (!delivered.empty() && idx <= delivered.back()) { if (bad < 5) printf("  OUT OF ORDER / DUPLICATE frame %llu after %llu\n", (unsigned long long)idx, (unsigned long long)delivered.back()); ++bad; }
            delivered.push_back(idx);
        }
        LatencyManager::Instance().OnPostVideoPacketRecieved(p.h, { complete, fecFailure });
    }

    uint64_t expectLost = 0;
    if (!wire.empty()) {
        const uint32_t first = wire.front().h.packetCounter;
        std::set<uint32_t> seen; uint32_t maxRel = 0;
        for (auto& p : wire) { const uint32_t rel = p.h.packetCounter - first; if (rel < 0x80000000u) { seen.insert(rel); maxRel = std::max(maxRel, rel); } }
        expectLost = (uint64_t)maxRel + 1 - seen.size();
    }
    // Oracle 1: which frames should have been delivered.
    std::set<uint64_t> del(delivered.begin(), delivered.end());
    int missedRecoverable = 0, deliveredUnrecoverable = 0, expectDelivered = 0;
    for (auto& [idx, f] : sent) {
        const bool can = gotBeforeNext.count(idx) && recoverable(f, gotBeforeNext[idx]);
        expectDelivered += can;
        if (can && !del.count(idx)) { if (missedRecoverable < 3) printf("  frame %llu was recoverable but not delivered (len=%u fec=%u)\n", (unsigned long long)idx, f.len, f.fec); ++missedRecoverable; }
        if (!can && del.count(idx)) ++deliveredUnrecoverable;
    }
    // Oracle 2: a failure report exactly where frames are missing between two delivered frames.
    int gapsWithoutReport = 0, reportsWithoutGap = 0, gaps = 0;
    {
        std::vector<int> reportsAfter(delivered.size() + 1, 0); // reports seen while `k` frames had been delivered
        for (const size_t n : failedAfter) reportsAfter[n]++;
        for (size_t k = 1; k < delivered.size(); ++k) {
            const bool gap = delivered[k] != delivered[k - 1] + 1;
            gaps += gap;
            const int rep = reportsAfter[k];
            if (gap && rep == 0) ++gapsWithoutReport;
            if (!gap && rep > 0) ++reportsWithoutGap;
        }
    }
    const uint64_t counted = LatencyCollector::Instance().getPacketsLostTotal();
    const uint64_t fecTotal = LatencyCollector::Instance().getFecFailureTotal();
    printf("%-28s frames=%d packets=%llu dropped=%llu (%.2f%%) | delivered=%zu expected=%d missed=%d extra=%d corrupt/order=%d | gaps=%d unreported=%d spurious=%d reports=%d(cb %d, stat %llu) | lost counted=%llu expected=%llu\n",
        sc.name, frames, (unsigned long long)total, (unsigned long long)dropped, dropped * 100.0 / total,
        delivered.size(), expectDelivered, missedRecoverable, deliveredUnrecoverable, bad, gaps, gapsWithoutReport, reportsWithoutGap, failures, g_reports, (unsigned long long)fecTotal,
        (unsigned long long)counted, (unsigned long long)expectLost);
    int fail = bad + missedRecoverable + deliveredUnrecoverable + gapsWithoutReport + reportsWithoutGap;
    if (failures != g_reports || (uint64_t)failures != fecTotal) { printf("  report counters disagree\n"); ++fail; }
    if (counted != expectLost) { printf("  loss counter wrong: expected %llu\n", (unsigned long long)expectLost); ++fail; }
    return fail;
}

// The client drops its backlog when decoding falls behind (connection.rs). Only what the network
// lost may count as lost or be reported as a failure, also when it follows such a drop.
static int run_skips(const bool tellEngine) {
    ClientConnection s;
    FECQueue q;
    LatencyManager::Instance().Init({ .sendFn = nullptr, .timeSyncSendFn = onTimeSync, .videoErrorReportSendFn = onErr });
    g_reports = 0;
    std::vector<Pkt> wire;
    uint64_t lostPackets = 0; int lostFrames = 0;
    for (uint64_t i = 1; i <= 600; ++i) {
        std::vector<uint8_t> data(120000 + rng() % 200000); fillRandom(data);
        std::vector<Pkt> out; g_out = &out;
        s.FECSend(data.data(), (uint32_t)data.size(), i * 1000, i);
        if (i % 100 == 99) { lostPackets += out.size(); ++lostFrames; continue; } // lost by the network
        for (auto& p : out) wire.push_back(std::move(p));
    }
    int skips = 0, badFrames = 0; uint64_t delivered = 0;
    size_t nextSkip = 5000;
    for (size_t n = 0; n < wire.size(); ++n) {
        if (n == nextSkip) {
            // Skip from inside one frame into a later one, well before the next network-lost frame.
            const uint64_t from = wire[n].h.videoFrameIndex;
            while (n < wire.size() && wire[n].h.videoFrameIndex < from + 12) ++n;
            n += 7 + rng() % 90;
            while (n < wire.size() && wire[n].h.videoFrameIndex % 100 >= 90) ++n;
            if (n >= wire.size()) break;
            ++skips;
            if (tellEngine) { LatencyManager::Instance().OnVideoPacketsSkipped(); q.onPacketsSkipped(); }
            nextSkip = n + 1;
            while (nextSkip < wire.size() && wire[nextSkip].h.videoFrameIndex % 100 != 10) ++nextSkip;
            nextSkip += rng() % 90;
        }
        const auto& p = wire[n];
        LatencyManager::Instance().OnPreVideoPacketRecieved(p.h);
        bool fecFailure = false;
        q.addVideoPacket(p.h, { p.payload.data(), p.payload.size() }, fecFailure);
        const bool complete = q.reconstruct();
        if (complete) { ++delivered; badFrames += q.getFrameByteSize() != p.h.frameByteSize; }
        LatencyManager::Instance().OnPostVideoPacketRecieved(p.h, { complete, fecFailure });
    }
    const uint64_t counted = LatencyCollector::Instance().getPacketsLostTotal();
    const bool ok = skips >= 5 && delivered > 400 && badFrames == 0 && counted == lostPackets && g_reports == lostFrames;
    printf("%-28s skips=%d delivered=%llu | lost counted=%llu expected=%llu | reports=%d expected=%d %s\n",
        tellEngine ? "backlog dropped by client" : "  (engine not told)", skips, (unsigned long long)delivered, (unsigned long long)counted, (unsigned long long)lostPackets,
        g_reports, lostFrames, ok ? "ok" : tellEngine ? "WRONG" : "differs, as it should");
    return tellEngine ? !ok : ok;
}

// After a drop the keyframe is requested with the first packet that follows (connection.rs), so it
// is a later frame than that packet's. If it is lost, whole or in part, that must be reported.
static int run_keyframe_after_skip() {
    std::vector<Pkt> frames[6];
    ClientConnection s;
    for (uint64_t i = 1; i <= 5; ++i) {
        std::vector<uint8_t> data(200000); fillRandom(data);
        g_out = &frames[i];
        s.FECSend(data.data(), (uint32_t)data.size(), i * 1000, i);
    }
    const size_t all = frames[1].size(); // the same for every frame
    struct { const char* name; uint64_t frame; size_t from, to; } resumes[] = {
        { "rest of the current frame", 2, 120, all },
        { "a whole frame",             3, 0,   all },
        { "inside a frame",            3, 80,  all },
        { "one packet of a frame",     3, 0,   1 },
    };
    int bad = 0;
    for (const auto& r : resumes) {
        for (const size_t keep : { size_t(0), size_t(60), all }) { // what arrives of the keyframe
            FECQueue q;
            int reports = 0; std::vector<uint64_t> delivered;
            const auto feed = [&](uint64_t f, size_t from, size_t to) {
                for (size_t n = from; n < to; ++n) {
                    const auto& p = frames[f][n];
                    bool failed = false;
                    q.addVideoPacket(p.h, { p.payload.data(), p.payload.size() }, failed);
                    reports += failed;
                    if (q.reconstruct()) delivered.push_back(f);
                }
            };
            feed(1, 0, all);
            feed(2, 0, 50);
            q.onPacketsSkipped();
            feed(r.frame, r.from, r.to);
            feed(r.frame + 1, 0, keep); // the keyframe
            feed(r.frame + 2, 0, all);
            std::vector<uint64_t> expect{ 1, r.frame + 1, r.frame + 2 };
            if (keep < all) expect.erase(expect.begin() + 1);
            const bool ok = reports == (keep < all) && delivered == expect;
            if (!ok) printf("  resumes with %s, %zu packets of the keyframe: %d reports, %zu frames WRONG\n", r.name, keep, reports, delivered.size());
            bad += !ok;
        }
    }
    printf("keyframe after a drop: 12 cases, %d wrong\n", bad);
    return bad;
}

int main(int argc, char** argv) {
    reed_solomon_init();
    const int frames = argc > 1 ? atoi(argv[1]) : 600;
    if (frames <= 0) { fprintf(stderr, "usage: stream_check [frames per scenario, at least 1]\n"); return 2; }
    const Scenario sc[] = {
        { "no loss",              0,      0,      0,    0, 0,    false, 1 },
        { "0.01% random",         0.0001, 0,      0,    0, 0,    false, 1 },
        { "0.1% random",          0.001,  0,      0,    0, 0,    false, 1 },
        { "1% random",            0.01,   0,      0,    0, 0,    false, 1 },
        { "3% random",            0.03,   0,      0,    0, 0,    false, 1 },
        { "5% random",            0.05,   0,      0,    0, 0,    false, 1 },
        { "10% random",           0.10,   0,      0,    0, 0,    false, 1 },
        { "40% random",           0.40,   0,      0,    0, 0,    false, 1 },
        { "bursts ~65 packets",   0,      0.0005, 0.985,0, 0,    false, 1 },
        { "bursts ~500 packets",  0,      0.0002, 0.998,0, 0,    false, 1 },
        { "bursts ~5000 packets", 0,      0.00005,0.9998,0,0,    false, 1 },
        { "1% + fec 5->10",       0.01,   0,      0,    0, 0,    true,  1 },
        { "counter wraps",        0.01,   0.0005, 0.985,0, 0,    false, 0xFFFFFFFFu - 50000 },
        { "counter starts at 0",  0.01,   0,      0,    0, 0,    false, 0 },
        { "duplicates 5%",        0.01,   0,      0,    0, 0.05, false, 1 },
        { "reorder window 8",     0,      0,      0,    8, 0,    false, 1 },
        { "reorder 8 + 1% loss",  0.01,   0,      0,    8, 0,    false, 1 },
        { "reorder window 400",   0.001,  0,      0,    400,0,   false, 1 },
    };
    int fail = 0;
    for (auto& s : sc) fail += run(s, frames);
    fail += run_keyframe_after_skip();
    const auto savedRng = rng;
    fail += run_skips(true);
    rng = savedRng;
    fail += run_skips(false); // without the call the same stream must be miscounted
    printf("checks failed: %d\n", fail);
    return fail != 0;
}
