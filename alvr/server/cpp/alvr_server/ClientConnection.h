#pragma once

#include <atomic>
#include <functional>
#include <memory>
#include <fstream>
#include <mutex>
#include <vector>

#include "ALVR-common/packet_types.h"
#include "Settings.h"

#include "openvr_driver.h"

class Statistics;

class ClientConnection {
public:

	ClientConnection();

	void FECSend(uint8_t *buf, uint32_t len, uint64_t targetTimestampNs, uint64_t videoFrameIndex);
	void SendVideo(uint8_t *buf, uint32_t len, uint64_t targetTimestampNs);
	// Start/end of a client connection. This object and the encoder thread outlive connections,
	// so per-client state is reset here, on the connection thread while no network tasks run.
	void OnStreamStart();
	void OnStreamStop();
 	void ProcessTimeSync(const TimeSync &data);
	float GetPoseTimeOffset();
	void OnFecFailure();
	std::shared_ptr<Statistics> GetStatistics();

	std::shared_ptr<Statistics> m_Statistics;

	uint32_t videoPacketCounter = 0;

	uint64_t m_RTT = 0;
	int64_t m_TimeDiff = 0;

	TimeSync m_reportedStatistics{};
	uint64_t m_lastFecFailure = 0;
	static const uint64_t CONTINUOUS_FEC_FAILURE = 60 * 1000 * 1000;
	static const int INITIAL_FEC_PERCENTAGE = 5;
	static const int MAX_FEC_PERCENTAGE = 10;
	// Written by OnFecFailure (network thread), read by FECSend (encoder thread).
	std::atomic<int> m_fecPercentage{ INITIAL_FEC_PERCENTAGE };

	uint64_t mVideoFrameIndex = 1;

	uint64_t m_LastStatisticsUpdate;

	// FEC reusable buffers - avoid per-frame allocations
	std::vector<uint8_t> m_fecParityBuffer;    // Contiguous parity shard storage
	std::vector<uint8_t> m_fecPaddingBuffer;   // Single padding buffer
	std::vector<uint8_t> m_rsBuffer;
};
