// Drives the real Statistics.h over simulated links.
#include "Statistics.h"
#include <cstdio>
#include <deque>
#include <utility>

enum Fate { Arrives, Incomplete, Vanishes }; // of a frame; of one that vanishes no packet arrives

struct Link {
    Fate (*fate)(uint64_t mbps, int frame) = [](uint64_t, int) { return Arrives; };
    uint64_t latencyUs = 8000; // of the frames that arrive
    double fill = 1;           // how much of the bitrate the encoder uses
    int reportDelay = 0;       // in frames
    int reportsBlocked = 0;    // for so many frames no report gets through, then all come at once
};

struct Result { uint64_t bitrate, highest; double lost; };

struct Connection {
    Statistics stats;
    bool unreported = false; // the client has not reported the last lost frames yet
    std::deque<int> reports; // in how many frames each of its reports arrives

    void start() {
        stats.OnStreamStart();
        unreported = false;
        reports.clear();
    }

    // Like the real client, reports lost frames once, with the first packet of a later frame, and
    // then resends the latency of the last good one.
    Result stream(const Link& link, double seconds) {
        const int fps = Settings::Instance().m_refreshRate, frames = int(seconds * fps);
        int lost = 0;
        uint64_t highest = 0;
        for (int frame = 0; frame < frames; ++frame) {
            g_nowUs += US_IN_S / fps;
            stats.CheckBitrateUpdated();
            const uint64_t mbps = stats.GetBitrate();
            highest = std::max(highest, mbps);
            stats.CountPackets(1, uint64_t(mbps * link.fill * BITS_IN_MBIT / 8 / fps));
            stats.EncodeOutput(3000);
            const Fate fate = link.fate(mbps, frame);
            if (fate != Vanishes && std::exchange(unreported, false))
                reports.push_back(std::max(link.reportDelay, link.reportsBlocked - frame));
            if (fate != Arrives) {
                unreported = true;
                ++lost;
            }
            for (; !reports.empty() && reports.front() <= 0; reports.pop_front())
                stats.OnFrameLost();
            for (int& left : reports)
                --left;
            stats.NetworkSend(link.latencyUs);
        }
        return { stats.GetBitrate(), highest, 100.0 * lost / frames };
    }
};

static bool check(const char* name, const Result& r, bool ok) {
    std::printf("%-47s bitrate %3llu Mbps (highest %3llu), %5.1f%% of the frames lost  %s\n", name,
        (unsigned long long)r.bitrate, (unsigned long long)r.highest, r.lost, ok ? "ok" : "WRONG");
    return ok;
}

int main() {
    const Link good{};
    const Link broken{ .fate = [](uint64_t, int) { return Incomplete; } };
    const Link silent{ .fate = [](uint64_t, int) { return Vanishes; } };
    const Link slow{ .latencyUs = 20000 };
    const Link bad{ .fate = [](uint64_t, int) { return Incomplete; }, .latencyUs = 20000 };
    const Link calm{ .fill = 0.6 }; // a scene that needs few bits
    // loses a frame every 10 s; its latency is neither low nor too high
    const Link fair{ .fate = [](uint64_t, int frame) { return frame % 900 ? Arrives : Incomplete; }, .latencyUs = 12000, .fill = 0.6 };
    const Link glitch{ .fate = [](uint64_t, int frame) { return frame < 90 ? Incomplete : Arrives; }, .fill = 0.6 }; // for a second
    const Link blocked{ .fate = glitch.fate, .fill = 0.6, .reportsBlocked = 90 }; // the reports, too
    // cuts off what is above 60 Mbps, so all frames; the reports take 0 or 100 ms
    const Link narrow{ .fate = [](uint64_t mbps, int) { return mbps > 60 ? Incomplete : Arrives; } };
    const Link narrowAndFar{ .fate = narrow.fate, .reportDelay = 9 };
    const Link noisy{ .fate = [](uint64_t, int frame) { return frame % 10 ? Arrives : Incomplete; } }; // at any bitrate

    bool ok = true;
    Connection connection;
    connection.start();
    Result r = connection.stream(good, 10);
    ok &= check("good link", r, r.bitrate == 200);
    r = connection.stream(broken, 2);
    ok &= check("every frame is incomplete", r, r.bitrate == 5);
    r = connection.stream(good, 30);
    ok &= check("good again", r, r.bitrate == 200);

    r = connection.stream(silent, 2);
    ok &= check("nothing arrives: says nothing about the bitrate", r, r.bitrate == 200);
    r = connection.stream(good, 0.5);
    ok &= check("just after it: one report for all lost frames", r, r.bitrate == 197);
    r = connection.stream(good, 1);
    ok &= check("a second later", r, r.bitrate == 200);

    connection.stream(narrow, 5);
    r = connection.stream(narrow, 60);
    ok &= check("link for 60 Mbps, once settled", r, r.lost < 3 && r.highest < 100 && r.bitrate > 30);
    connection.stream(narrowAndFar, 5);
    r = connection.stream(narrowAndFar, 60);
    ok &= check("the same, reports take 100 ms", r, r.lost < 10 && r.highest < 100 && r.bitrate > 20);
    r = connection.stream(noisy, 10);
    ok &= check("a frame in ten is lost", r, r.bitrate == 5);

    connection.start();
    r = connection.stream(fair, 60);
    ok &= check("fair link, a frame lost now and then", r, r.bitrate == 150);

    connection.start();
    r = connection.stream(calm, 10);
    ok &= check("calm scene: no need for more than at the start", r, r.bitrate == 150);
    r = connection.stream(glitch, 3);
    ok &= check("calm scene, 2 s after a glitch of 1 s", r, r.bitrate < 40); // goes up slowly
    r = connection.stream(calm, 5);
    ok &= check("calm scene, 7 s after it", r, r.bitrate == 150);
    r = connection.stream(blocked, 1.5);
    ok &= check("the same, but the reports come at once after it", r, r.bitrate == 147);

    connection.start();
    r = connection.stream(slow, 5);
    ok &= check("high latency, no loss", r, r.bitrate == 5);
    connection.start();
    r = connection.stream(bad, 0.2);
    ok &= check("high latency and losses: lowered once for both", r, r.bitrate > 90);

    connection.start();
    connection.stream(broken, 0.1);
    connection.stream(calm, 1.05); // the losses are being made up for
    const uint64_t during = connection.stream(slow, 0.1).bitrate;
    r = connection.stream(slow, 0.2);
    ok &= check("high latency after losses: lowered at each frame", r, r.bitrate == during - 18 * 3);

    // A loss while the bitrate is still going up, also in larger steps than down.
    for (uint64_t upRate : { 1, 3, 5 }) {
        Settings::Instance().m_adaptiveBitrateUpRate = upRate;
        Connection rising;
        rising.start();
        const double frame = 1.01 / Settings::Instance().m_refreshRate;
        for (int i = 0; i < 1000 && rising.stream(good, frame).bitrate == 150; ++i) {}
        rising.stream(broken, frame);
        const uint64_t before = rising.stream(good, frame).bitrate; // reports the loss
        r = rising.stream(good, 0.9);
        ok &= check("loss on the way up: lower for a second", r, before > 150 && r.highest < before && r.bitrate == before - 3);
        r = rising.stream(good, 10);
        ok &= check("then up to the maximum", r, r.bitrate == 200);
    }
    Settings::Instance().m_adaptiveBitrateUpRate = 1;

    connection.stream(good, 10);
    connection.stream(broken, 1.0 / 60);
    connection.stream(good, 0.05);
    connection.start(); // a new connection goes up at once
    r = connection.stream(good, 0.25);
    ok &= check("new connection just after a loss", r, r.bitrate > 150);

    connection.stream(broken, 1);
    connection.start();
    r = connection.stream(calm, 1);
    ok &= check("new connection after losses", r, r.bitrate == 150);
    std::printf(ok ? "PASSED\n" : "FAILED\n");
    return !ok;
}
