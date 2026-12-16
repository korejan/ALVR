// Stubs so the server's FECSend and SendVideo (extracted by run.sh, included below) compile alone.
// Sent packets go to *g_out. Include after fec.h, with GetSystemTimestampUs() declared.
// The server's own packet header and FEC layout are used here: the FEC layout must match the client's.
#pragma once
#include <atomic>
#include <cassert>
#include <cstdint>
#include <vector>

struct Pkt { VideoFrame h; std::vector<uint8_t> payload; };
static std::vector<Pkt>* g_out = nullptr;

namespace server {
#undef ALVRCLIENT_PACKETTYPES_H
#include "../../alvr/server/cpp/ALVR-common/packet_types.h"
void (*VideoSend)(const VideoFrame*, const uint8_t*, uint32_t) = [](const VideoFrame* h, const uint8_t* buf, uint32_t len) {
    // By name, as the Rust code between server and client does.
    ::VideoFrame copy{};
    copy.packetCounter = h->packetCounter;
    copy.trackingFrameIndex = h->trackingFrameIndex;
    copy.videoFrameIndex = h->videoFrameIndex;
    copy.sentTime = h->sentTime;
    copy.frameByteSize = h->frameByteSize;
    copy.fecIndex = h->fecIndex;
    copy.fecPercentage = h->fecPercentage;
    g_out->push_back({ copy, std::vector<uint8_t>(buf, buf + len) });
};
static inline void Debug(const char*, ...) {}
struct StatShim { void CountPackets(uint64_t, uint64_t) {} };
struct Settings { bool m_enableFec = true; static Settings& Instance() { static Settings s; return s; } };

struct ClientConnection {
    void FECSend(uint8_t* buf, uint32_t len, uint64_t targetTimestampNs, uint64_t videoFrameIndex);
    void SendVideo(uint8_t* buf, uint32_t len, uint64_t targetTimestampNs);
    uint64_t mVideoFrameIndex = 1;
    uint32_t videoPacketCounter = 1;
    std::atomic<int> m_fecPercentage{ 5 };
    std::vector<uint8_t> m_fecParityBuffer, m_fecPaddingBuffer, m_rsBuffer;
    StatShim stat; StatShim* m_Statistics = &stat;
};
#include "fecsend_body.inc"
#include "sendvideo_body.inc"
}
using server::ClientConnection, server::Settings;
