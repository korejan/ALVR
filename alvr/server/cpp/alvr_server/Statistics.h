#pragma once

#include <algorithm>
#include <atomic>
#include <stdint.h>
#include <time.h>

#include "Utils.h"
#include "Settings.h"

#define BITS_IN_MBIT 1000000
#define US_IN_S 1000000

class Statistics {
public:
	Statistics() {
		ResetAll();
		m_current = time(NULL);
	}

	void ResetAll() {
		m_packetsSentTotal = 0;
		m_packetsSentInSecond = 0;
		m_packetsSentInSecondPrev = 0;
		m_bitsSentTotal = 0;
		m_bitsSentInSecond = 0;
		m_bitsSentInSecondPrev = 0;
		m_bitrateSent = 0;

		m_framesInSecond = 0;
		m_framesPrevious = 0;

		m_totalLatency = 0;

		m_encodeLatencyTotalUs = 0;
		m_encodeLatencyMin = 0;
		m_encodeLatencyMax = 0;
		m_encodeSampleCount = 0;
		m_encodeLatencyAveragePrev = 0;
		m_encodeLatencyMinPrev = 0;
		m_encodeLatencyMaxPrev = 0;

		m_sendLatency = 0;
		m_frameLost = false;
		m_loweredByLosses = 0;
		m_raiseAt = 0;
	}

	// Encoder thread, once per frame.
	void CountPackets(uint64_t packets, uint64_t bytes) {
		CheckAndResetSecond();

		m_packetsSentTotal += packets;
		m_packetsSentInSecond += packets;
		m_bitsSentTotal += bytes * 8;
		m_bitsSentInSecond += bytes * 8;
	}

	void EncodeOutput(uint64_t latencyUs) {
		CheckAndResetSecond();

		m_framesInSecond++;
		m_encodeLatencyAveragePrev = latencyUs;
		m_encodeLatencyTotalUs += latencyUs;
		m_encodeLatencyMin = std::min(latencyUs, m_encodeLatencyMin);
		m_encodeLatencyMax = std::max(latencyUs, m_encodeLatencyMax);
		m_encodeSampleCount++;
	}

	void NetworkTotal(uint64_t latencyUs) {
		if (latencyUs > 5e5) // limit to 0.5s
			latencyUs = 5e5;
		if (m_totalLatency == 0) {
			m_totalLatency = latencyUs;
		} else {
			m_totalLatency = latencyUs * 0.05 + m_totalLatency * 0.95;
		}
	}

	void NetworkSend(uint64_t latencyUs) {
		if (latencyUs == 0) // not a measurement: the client reports 0 when it has none
			return;
		if (latencyUs > 5e5) // limit to 0.5s
			latencyUs = 5e5;
		if (m_sendLatency == 0) {
			m_sendLatency = latencyUs;
		} else {
			m_sendLatency = latencyUs * 0.1 + m_sendLatency * 0.9;
		}
	}

	void OnFrameLost() {
		m_frameLost = true;
	}

	uint64_t GetPacketsSentTotal() {
		return m_packetsSentTotal;
	}
	uint64_t GetPacketsSentInSecond() {
		return IsSecondStale() ? 0 : m_packetsSentInSecondPrev;
	}
	uint64_t GetBitrate() {
		return m_bitrateUpdated;
	}
	uint64_t GetBitsSentTotal() {
		return m_bitsSentTotal;
	}
	uint64_t GetBitsSentInSecond() {
		return IsSecondStale() ? 0 : m_bitsSentInSecondPrev;
	}
	float GetFPS() {
		return IsSecondStale() ? 0 : m_framesPrevious;
	}
	uint64_t GetTotalLatencyAverage() {
		return m_totalLatency;
	}
	uint64_t GetEncodeLatencyAverage() {
		return m_encodeLatencyAveragePrev;
	}
	uint64_t GetSendLatencyAverage() {
		return m_sendLatency;
	}

	bool CheckBitrateUpdated() {
		if (m_enableAdaptiveBitrate) {
			uint64_t latencyUs = m_sendLatency; // using video stream transport latency
			const bool highLatency = latencyUs > m_adaptiveBitrateTarget + m_adaptiveBitrateThreshold;
			const uint64_t now = GetSteadyTimeStampUS();
			const bool frameLost = m_frameLost.exchange(false);
			if (frameLost)
				m_raiseAt = now + US_IN_S;

			if (latencyUs != 0) { // check valid latency
				if (highLatency) {
					if (m_bitrate <= MIN_BITRATE + m_adaptiveBitrateDownRate)
						m_bitrate = MIN_BITRATE;
					else
						m_bitrate -= m_adaptiveBitrateDownRate;
				} else if (m_loweredByLosses == 0 && now >= m_raiseAt
						&& latencyUs + m_adaptiveBitrateThreshold < m_adaptiveBitrateTarget) { // avoids unsigned wrap
					if (m_bitrate >= m_adaptiveBitrateMaximum || m_adaptiveBitrateUpRate >= m_adaptiveBitrateMaximum - m_bitrate)
						m_bitrate = m_adaptiveBitrateMaximum; // maximum bitrate
					else if (m_bitrateSent > m_bitrate * m_adaptiveBitrateLightLoadThreshold * (m_framesPrevious == 0 ? m_refreshRate : m_framesPrevious) / m_refreshRate)
						m_bitrate += m_adaptiveBitrateUpRate; // increase bitrate if sent mbps is higher than set bitrate threshold (set bitrate * load threshold * valid framerate)
				}
			}

			// Losses since the last call count as one: old reports can arrive together. It goes back
			// up only ten times a second, as NVENC on Linux makes a keyframe at each change.
			const uint64_t bitrate = m_bitrate;
			uint64_t lowered = m_loweredByLosses;
			if (frameLost && !highLatency) {
				lowered += m_adaptiveBitrateDownRate;
			} else if (!highLatency && lowered != 0 && now >= m_raiseAt) {
				m_raiseAt = now + US_IN_S / 10;
				lowered -= std::min(lowered, m_adaptiveBitrateDownRate);
			}

			lowered = std::min(lowered, bitrate > MIN_BITRATE ? bitrate - MIN_BITRATE : 0);
			m_loweredByLosses = lowered;
			const uint64_t inUse = bitrate - lowered;
			if (m_bitrateUpdated != inUse) { // bitrate changed
				m_bitrateUpdated = inUse;
				return true;
			}
		}
		return false;
	}

	void Reset() {
		for(int i = 0; i < 6; i++) {
			m_statistics[i] = 0;
		}
		m_statisticsCount = 0;
	}
	void Add(float total, float encode, float send, float decode, float fps, float ping) {
		m_statistics[0] += total;
		m_statistics[1] += encode;
		m_statistics[2] += send;
		m_statistics[3] += decode;
		m_statistics[4] += fps;
		m_statistics[5] += ping;
		m_statisticsCount++;
	}
	float Get(uint32_t i) {
		return (m_statistics[i] / m_statisticsCount);
	}

	float m_hmdBattery;
	bool m_hmdPlugged;
	float m_leftControllerBattery;
	float m_rightControllerBattery;

private:
	void ResetSecond() {
		m_packetsSentInSecondPrev = m_packetsSentInSecond;
		m_bitsSentInSecondPrev = m_bitsSentInSecond;
		m_bitrateSent = m_bitsSentInSecondPrev / BITS_IN_MBIT;
		m_packetsSentInSecond = 0;
		m_bitsSentInSecond = 0;

		m_framesPrevious = m_framesInSecond;
		m_framesInSecond = 0;

		m_encodeLatencyMinPrev = m_encodeLatencyMin;
		m_encodeLatencyMaxPrev = m_encodeLatencyMax;
		m_encodeLatencyTotalUs = 0;
		m_encodeSampleCount = 0;
		m_encodeLatencyMin = UINT64_MAX;
		m_encodeLatencyMax = 0;

		if (m_adaptiveBitrateUseFrametime) {
			if (m_framesPrevious > 0) {
				m_adaptiveBitrateTarget = US_IN_S / m_framesPrevious + m_adaptiveBitrateTargetOffset; // fps to frametime (us) + offset
			}
			if (m_adaptiveBitrateTarget > m_adaptiveBitrateTargetMaximum) {
				m_adaptiveBitrateTarget = m_adaptiveBitrateTargetMaximum;
			}
		}
	}

	void CheckAndResetSecond() {
		time_t current = time(NULL);
		if (m_current != current) {
			if (current - m_current > 1) {
				// A whole second without frames: these counts are not the previous second's.
				m_packetsSentInSecond = 0;
				m_bitsSentInSecond = 0;
				m_framesInSecond = 0;
			}
			ResetSecond();
			m_current = current; // last: readers take the values as fresh from here on
		}
	}

	// Only the encoder thread rolls the per-second values over: without frames they go stale.
	bool IsSecondStale() {
		return time(NULL) - m_current > 1;
	}

	uint64_t m_packetsSentTotal;
	uint64_t m_packetsSentInSecond;
	uint64_t m_packetsSentInSecondPrev;

	// bit/s
	uint64_t m_bitsSentTotal;
	uint64_t m_bitsSentInSecond;
	uint64_t m_bitsSentInSecondPrev;
	// mbit/s
	uint64_t m_bitrateSent;

	uint32_t m_framesInSecond;
	uint32_t m_framesPrevious;

	uint64_t m_totalLatency = 0;

	uint64_t m_encodeLatencyTotalUs;
	uint64_t m_encodeLatencyMin;
	uint64_t m_encodeLatencyMax;
	uint64_t m_encodeSampleCount;
	uint64_t m_encodeLatencyAveragePrev = 0;
	uint64_t m_encodeLatencyMinPrev;
	uint64_t m_encodeLatencyMaxPrev;

	uint64_t m_sendLatency = 0;

	std::atomic<bool> m_frameLost{ false }; // since the last CheckBitrateUpdated
	std::atomic<uint64_t> m_raiseAt = 0; // steady clock, us

	// mbit/s
	static constexpr uint64_t MIN_BITRATE = 5;
	uint64_t m_bitrate = Settings::Instance().mEncodeBitrateMBs; // without losses
	std::atomic<uint64_t> m_loweredByLosses = 0;
	uint64_t m_bitrateUpdated = Settings::Instance().mEncodeBitrateMBs; // in use

	int64_t m_refreshRate = Settings::Instance().m_refreshRate;

	// mbit/s
	bool m_enableAdaptiveBitrate = Settings::Instance().m_enableAdaptiveBitrate;
	uint64_t m_adaptiveBitrateMaximum = Settings::Instance().m_adaptiveBitrateMaximum;
	uint64_t m_adaptiveBitrateUpRate = Settings::Instance().m_adaptiveBitrateUpRate;
	uint64_t m_adaptiveBitrateDownRate = Settings::Instance().m_adaptiveBitrateDownRate;
	// us
	bool m_adaptiveBitrateUseFrametime = Settings::Instance().m_adaptiveBitrateUseFrametime;
	uint64_t m_adaptiveBitrateTarget = Settings::Instance().m_adaptiveBitrateTarget;
	uint64_t m_adaptiveBitrateTargetMaximum = Settings::Instance().m_adaptiveBitrateTargetMaximum;
	int32_t m_adaptiveBitrateTargetOffset = Settings::Instance().m_adaptiveBitrateTargetOffset;
	uint64_t m_adaptiveBitrateThreshold = Settings::Instance().m_adaptiveBitrateThreshold;
	
	float m_adaptiveBitrateLightLoadThreshold = Settings::Instance().m_adaptiveBitrateLightLoadThreshold;

	time_t m_current;

	// Total/Encode/Send/Decode/ClientFPS/Ping
	float m_statistics[6];
	uint64_t m_statisticsCount = 0;
};
