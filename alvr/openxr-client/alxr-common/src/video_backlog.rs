// Decides when the decoder has fallen behind: more packets than MAX_BACKLOG_FRAMES average-size
// frames have waited for MAX_BACKLOG_TIME without a break (one large frame is not a backlog).

use alvr_sockets::{MAX_QUEUED_PACKETS, VideoFrameHeaderPacket};
use std::time::{Duration, Instant};

// Half a second at 90 fps.
const MAX_BACKLOG_FRAMES: f32 = 45.;
const MAX_BACKLOG_TIME: Duration = Duration::from_millis(500);
// Upper bound of the limit: below what the stream socket holds, or it could never be reached.
const MAX_BACKLOG_PACKETS: f32 = (MAX_QUEUED_PACKETS * 3 / 4) as f32;
// Payload bytes per video packet when a frame is split up (ALVR_MAX_VIDEO_BUFFER_SIZE).
const PACKET_PAYLOAD_BYTES: u64 = 1400;

pub struct VideoBacklog {
    fec_enabled: bool,
    // The frame last counted in the average.
    frame_index: Option<u64>,
    previous_index: Option<u64>,
    // Moving average over about the last 16 frames.
    packets_per_frame: f32,
    limit: usize,
    // Since when more packets than the limit have been waiting.
    over_limit_since: Option<Instant>,
}

impl VideoBacklog {
    pub fn new(fec_enabled: bool) -> Self {
        Self {
            fec_enabled,
            frame_index: None,
            previous_index: None,
            packets_per_frame: 0.,
            limit: 0,
            over_limit_since: None,
        }
    }

    /// Call for every video packet read, with the number of packets still waiting; returns true
    /// when they should be dropped. `now` is only called while the limit is exceeded.
    #[inline]
    pub fn fell_behind(
        &mut self,
        header: &VideoFrameHeaderPacket,
        waiting: usize,
        now: impl FnOnce() -> Instant,
    ) -> bool {
        // Counts each new frame once. If the newest frame or `is_late` decided, one wrong index
        // would stop the average.
        let index = Some(header.video_frame_index);
        if index > self.previous_index && index != self.frame_index {
            self.count_frame(header);
        }
        self.previous_index = index;

        if waiting <= self.limit {
            self.over_limit_since = None;
            return false;
        }

        let now = now();
        let since = *self.over_limit_since.get_or_insert(now);
        let behind = now.duration_since(since) >= MAX_BACKLOG_TIME;
        if behind {
            // The reader starts afresh after the drop.
            self.over_limit_since = None;
        }
        behind
    }

    fn count_frame(&mut self, header: &VideoFrameHeaderPacket) {
        let frame_packets = if self.fec_enabled {
            let data_packets = u64::from(header.frame_byte_size)
                .div_ceil(PACKET_PAYLOAD_BYTES)
                .max(1);
            // Rounded up, as by the server. (For frames above 25 kB it sends up to 6 % more.)
            data_packets + (data_packets * u64::from(header.fec_percentage)).div_ceil(100)
        } else {
            // The frame is not split up.
            1
        };
        // A header with absurd sizes must not outweigh the frames around it for long.
        let frame_packets = (frame_packets as f32).min(MAX_BACKLOG_PACKETS);

        if self.frame_index.is_none() {
            self.packets_per_frame = frame_packets;
        } else {
            self.packets_per_frame += (frame_packets - self.packets_per_frame) / 16.;
        }
        // Rounded: the average can stay a tiny bit below the number it is moving towards.
        self.limit = (MAX_BACKLOG_FRAMES * self.packets_per_frame)
            .round()
            .min(MAX_BACKLOG_PACKETS) as usize;
        self.frame_index = Some(header.video_frame_index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME_INTERVAL: Duration = Duration::from_micros(1_000_000 / 90);
    // Frame sizes in packets.
    const FULL_FRAME: usize = 156; // 150 Mbps at 90 fps
    const SMALL_FRAME: usize = 4;
    const KEYFRAME: usize = 750; // more than 45 small ones

    fn header(video_frame_index: u64, packets: usize) -> VideoFrameHeaderPacket {
        VideoFrameHeaderPacket {
            video_frame_index,
            frame_byte_size: packets as u32 * PACKET_PAYLOAD_BYTES as u32,
            ..Default::default()
        }
    }

    // As many as the server's FECSend sends. (Empty frames, which it skips, count as the smallest.)
    #[test]
    fn frame_packets_are_counted_like_the_sender_does() {
        for (frame_byte_size, fec_percentage, packets) in [
            (0, 5, 2),
            (1400, 5, 2),
            (1401, 5, 3),
            (25_200, 5, 19),
            (23_800, 10, 19),
        ] {
            let header = VideoFrameHeaderPacket {
                frame_byte_size,
                fec_percentage,
                ..Default::default()
            };
            let mut backlog = VideoBacklog::new(true);
            backlog.fell_behind(&header, 0, Instant::now);
            assert_eq!(backlog.packets_per_frame, packets as f32);
        }
    }

    struct Reader {
        backlog: VideoBacklog,
        now: Instant,
        frame_index: u64,
    }

    impl Reader {
        fn new(fec_enabled: bool) -> Self {
            Self {
                backlog: VideoBacklog::new(fec_enabled),
                now: Instant::now(),
                frame_index: 0,
            }
        }

        // With `waiting_behind` packets behind the frame. Returns true if they should be dropped.
        fn read_frame(&mut self, packets: usize, waiting_behind: usize) -> bool {
            self.frame_index += 1;
            let header = header(self.frame_index, packets);
            let packets = if self.backlog.fec_enabled { packets } else { 1 };
            let dropped = (waiting_behind..waiting_behind + packets)
                .rev()
                .any(|waiting| self.backlog.fell_behind(&header, waiting, || self.now));
            self.now += FRAME_INTERVAL;
            dropped
        }

        fn keep_pace(&mut self, packets: usize, waiting_behind: usize, frames: u64) {
            for _ in 0..frames {
                assert!(!self.read_frame(packets, waiting_behind));
            }
        }
    }

    #[test]
    fn a_large_frame_behind_small_ones_is_not_a_backlog() {
        let mut reader = Reader::new(true);
        for depth in 0..=8 {
            let steady = depth * SMALL_FRAME;
            reader.keep_pace(SMALL_FRAME, steady, 180);
            for left in (0..depth).rev() {
                let dropped = reader.read_frame(SMALL_FRAME, left * SMALL_FRAME + KEYFRAME);
                assert!(!dropped, "with a steady queue of {depth} frames");
            }
            assert!(!reader.read_frame(KEYFRAME, steady));
        }
    }

    // One huge keyframe must not keep the limit high: a lagging reader is caught within 2 seconds.
    #[test]
    fn a_backlog_of_small_frames_is_dropped_after_a_large_keyframe() {
        let mut reader = Reader::new(true);
        reader.keep_pace(KEYFRAME, 0, 1);
        reader.keep_pace(SMALL_FRAME, 0, 300);

        // Two frame intervals per frame read: the backlog grows by one frame per frame read.
        let dropped_at = (1..=400).find(|behind| {
            reader.now += FRAME_INTERVAL;
            reader.read_frame(SMALL_FRAME, behind * SMALL_FRAME)
        });
        assert!(matches!(dropped_at, Some(45..=90)), "{dropped_at:?}");
    }

    #[test]
    fn a_backlog_that_stays_after_a_stall_is_dropped_once() {
        for (fec_enabled, frame_packets) in [(true, FULL_FRAME), (false, 1)] {
            let mut reader = Reader::new(fec_enabled);
            let limit = (45 * frame_packets).min(MAX_BACKLOG_PACKETS as usize);
            reader.keep_pace(FULL_FRAME, limit, 180);

            reader.now += Duration::from_millis(600);
            let dropped_after = (0..90).find(|_| reader.read_frame(FULL_FRAME, limit + 1));
            assert!(matches!(dropped_after, Some(40..=50)), "{dropped_after:?}");
            assert!(!reader.read_frame(FULL_FRAME, limit + 1));
        }
    }

    #[test]
    fn a_backlog_that_is_made_up_after_a_stall_is_kept() {
        let mut reader = Reader::new(true);
        reader.keep_pace(FULL_FRAME, 0, 90);
        reader.now += Duration::from_millis(600);
        // Twice the stream's speed: the backlog shrinks by one frame per frame interval.
        for behind in (0..=50).rev() {
            assert!(!reader.read_frame(FULL_FRAME, behind * FULL_FRAME));
        }
    }

    // The average only approaches a larger frame size; the limit must still be 45 such frames.
    #[test]
    fn the_limit_settles_on_whole_frames() {
        for packets in 2..=130 {
            let mut reader = Reader::new(true);
            reader.keep_pace(1, 0, 1);
            reader.keep_pace(packets, 0, 300);
            assert_eq!(reader.backlog.limit, 45 * packets);
        }
    }

    #[test]
    fn an_absurd_frame_size_is_capped() {
        let mut reader = Reader::new(true);
        reader.keep_pace(FULL_FRAME, 0, 1);
        let absurd = VideoFrameHeaderPacket {
            frame_byte_size: u32::MAX,
            fec_percentage: u16::MAX,
            ..header(2, 0)
        };
        reader.backlog.fell_behind(&absurd, 0, Instant::now);
        let average = FULL_FRAME as f32;
        let with_capped_frame = average + (MAX_BACKLOG_PACKETS - average) / 16.;
        assert_eq!(reader.backlog.packets_per_frame, with_capped_frame);
    }

    #[test]
    fn a_wrong_frame_index_does_not_stop_the_average() {
        for wrong_index in [0, 200, u64::MAX] {
            let mut reader = Reader::new(true);
            reader.keep_pace(FULL_FRAME, 0, 100);
            let wrong = header(wrong_index, FULL_FRAME);
            reader.backlog.fell_behind(&wrong, 0, Instant::now);

            // The stream goes on with smaller frames: the average has to follow at once.
            reader.keep_pace(SMALL_FRAME, 0, 30);
            let average = reader.backlog.packets_per_frame;
            assert!(average < FULL_FRAME as f32 / 4., "index {wrong_index}");
        }
    }

    // With an average stuck at small frames, a few large ones waiting would look like a backlog.
    #[test]
    fn a_wrong_frame_index_does_not_cause_a_drop() {
        let mut reader = Reader::new(true);
        reader.keep_pace(SMALL_FRAME, 0, 100);
        let wrong = header(200, SMALL_FRAME);
        reader.backlog.fell_behind(&wrong, 0, Instant::now);
        reader.keep_pace(FULL_FRAME, 10 * FULL_FRAME, 90);
    }

    // The packets have a smaller frame size than the average: counting any of them would show.
    #[test]
    fn a_late_frame_is_not_counted_again() {
        let mut reader = Reader::new(true);
        reader.keep_pace(FULL_FRAME, 0, 100);
        // Two late packets, then the frame they interrupted goes on. The same with very late ones.
        for index in [99, 99, 100, 1, 1, 100] {
            let packet = header(index, SMALL_FRAME);
            reader.backlog.fell_behind(&packet, 0, Instant::now);
            let average = reader.backlog.packets_per_frame;
            assert_eq!(average, FULL_FRAME as f32, "frame {index}");
        }
    }
}
