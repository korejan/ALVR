// Stubs so the server's FECSend and SendVideo (extracted by run.sh, included below) compile alone.
// Sent packets go to *g_out. Include after fec.h, with GetSystemTimestampUs() declared.
#pragma once
#include <atomic>
#include <cassert>
#include <cstdint>
#include <vector>

struct Pkt { VideoFrame h; std::vector<uint8_t> payload; };
static std::vector<Pkt>* g_out = nullptr;
static void VideoSend(const VideoFrame* h, const uint8_t* buf, int len) { g_out->push_back({*h, std::vector<uint8_t>(buf, buf + len)}); }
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
