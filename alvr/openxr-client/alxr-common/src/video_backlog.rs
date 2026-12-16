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
// A frame up to this many frames back is late and not counted again (as in the FEC queue). Any
// other index counts as a new frame, so one wrong index cannot freeze the average.
const MAX_LATE_FRAMES: u64 = 256;

pub struct VideoBacklog {
    fec_enabled: bool,
    // The frame last counted in the average.
    frame_index: Option<u64>,
    // Moving average over about the last 16 frames.
    packets_per_frame: f32,
    // How many packets may be waiting, from the average.
    limit: usize,
    // Since when more packets than the limit have been waiting.
    over_limit_since: Option<Instant>,
}

impl VideoBacklog {
    pub fn new(fec_enabled: bool) -> Self {
        Self {
            fec_enabled,
            frame_index: None,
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
        if self
            .frame_index
            .is_none_or(|counted| counted.wrapping_sub(header.video_frame_index) > MAX_LATE_FRAMES)
        {
            self.count_frame(header);
        }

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
            data_packets + data_packets * u64::from(header.fec_percentage) / 100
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
    use std::cell::Cell;

    const FPS: u64 = 90;
    const FULL_FRAME: u32 = 208_000; // 150 Mbps at 90 fps
    const SMALL_FRAME: u32 = 5_000;

    fn packets(frame_byte_size: u32) -> usize {
        let data = (frame_byte_size as usize).div_ceil(PACKET_PAYLOAD_BYTES as usize);
        data + data * 5 / 100
    }

    fn header(
        video_frame_index: u64,
        frame_byte_size: u32,
        fec_percentage: u16,
    ) -> VideoFrameHeaderPacket {
        VideoFrameHeaderPacket {
            video_frame_index,
            frame_byte_size,
            fec_percentage,
            ..Default::default()
        }
    }

    #[test]
    fn frame_packets_are_counted_like_the_sender_does() {
        for (frame_byte_size, data_packets) in [(0, 1), (1, 1), (1400, 1), (1401, 2), (2800, 2)] {
            let mut backlog = VideoBacklog::new(true);
            backlog.fell_behind(&header(0, frame_byte_size, 0), 0, Instant::now);
            assert_eq!(backlog.packets_per_frame, data_packets as f32);
        }
    }

    // Reads frames in order, with `waiting_behind` packets waiting behind each frame read.
    struct Reader {
        backlog: VideoBacklog,
        start: Instant,
        time: Cell<Duration>,
        frame_index: u64,
    }

    impl Reader {
        fn new(fec_enabled: bool) -> Self {
            Self {
                backlog: VideoBacklog::new(fec_enabled),
                start: Instant::now(),
                time: Cell::new(Duration::ZERO),
                frame_index: 0,
            }
        }

        fn wait(&self, time: Duration) {
            self.time.set(self.time.get() + time);
        }

        // Returns true if any packet of the frame said to drop the backlog.
        fn read_frame(&mut self, frame_byte_size: u32, waiting_behind: usize) -> bool {
            self.frame_index += 1;
            let frame_packets = if self.backlog.fec_enabled {
                packets(frame_byte_size)
            } else {
                1
            };
            let (start, time) = (self.start, &self.time);
            let header = header(self.frame_index, frame_byte_size, 5);
            (0..frame_packets).any(|read| {
                self.backlog
                    .fell_behind(&header, frame_packets - 1 - read + waiting_behind, || {
                        start + time.get()
                    })
            })
        }

        // A reader that keeps up: one frame per frame interval, nothing waiting behind it.
        fn keep_up(&mut self, frame_byte_size: u32, frames: u64) {
            for _ in 0..frames {
                assert!(!self.read_frame(frame_byte_size, 0));
                self.wait(Duration::from_micros(1_000_000 / FPS));
            }
        }
    }

    #[test]
    fn a_reader_that_keeps_up_never_drops() {
        let mut reader = Reader::new(true);
        reader.keep_up(FULL_FRAME, 900);
        reader.keep_up(SMALL_FRAME, 900);
        reader.keep_up(FULL_FRAME, 900);
    }

    // After a still image the average frame is tiny; one keyframe behind it is not a backlog.
    #[test]
    fn a_large_frame_behind_small_ones_is_not_a_backlog() {
        let mut reader = Reader::new(true);
        reader.keep_up(FULL_FRAME, 90);
        reader.keep_up(SMALL_FRAME, 900);
        let keyframe = 1_000_000;
        assert!(packets(keyframe) > MAX_BACKLOG_FRAMES as usize * packets(SMALL_FRAME));
        assert!(!reader.read_frame(SMALL_FRAME, packets(keyframe)));
        assert!(!reader.read_frame(keyframe, 0));
        reader.keep_up(FULL_FRAME, 90);
    }

    // The same with a reader that is steadily a few frames behind: it is not falling behind.
    #[test]
    fn a_large_frame_behind_a_steady_queue_is_not_a_backlog() {
        for depth in 0..=8 {
            let mut reader = Reader::new(true);
            reader.keep_up(FULL_FRAME, 90);
            let steady = depth * packets(SMALL_FRAME);
            for _ in 0..180 {
                assert!(!reader.read_frame(SMALL_FRAME, steady));
                reader.wait(Duration::from_micros(1_000_000 / FPS));
            }
            let keyframe = 1_000_000;
            for left in (0..depth).rev() {
                let waiting = left * packets(SMALL_FRAME) + packets(keyframe);
                assert!(
                    !reader.read_frame(SMALL_FRAME, waiting),
                    "dropped with a steady queue of {depth} frames"
                );
                reader.wait(Duration::from_micros(1_000_000 / FPS));
            }
            assert!(!reader.read_frame(keyframe, steady));
        }
    }

    // One huge keyframe must not keep the limit high: a lagging reader is caught in about a second.
    #[test]
    fn a_backlog_of_small_frames_is_dropped_after_a_large_keyframe() {
        let mut reader = Reader::new(true);
        reader.keep_up(1_000_000, 1);
        reader.keep_up(SMALL_FRAME, 300);

        // Two frame intervals per frame read: the backlog grows by one frame per frame read.
        let mut dropped_at = None;
        for behind in 1..=400 {
            reader.wait(Duration::from_micros(2_000_000 / FPS));
            if reader.read_frame(SMALL_FRAME, behind * packets(SMALL_FRAME)) {
                dropped_at = Some(behind);
                break;
            }
        }
        let behind = dropped_at.expect("the backlog was never dropped");
        assert!((45..=90).contains(&behind), "dropped at {behind} frames");
    }

    // A stall leaves over half a second of video waiting, and the decoder does not catch up.
    #[test]
    fn a_backlog_that_stays_after_a_stall_is_dropped_once() {
        for fec_enabled in [true, false] {
            let mut reader = Reader::new(fec_enabled);
            reader.keep_up(FULL_FRAME, 90);
            let frame_packets = if fec_enabled { packets(FULL_FRAME) } else { 1 };
            let frame_interval = Duration::from_micros(1_000_000 / FPS);

            // Less than the limit can wait for as long as it likes.
            reader.wait(Duration::from_millis(400));
            for _ in 0..180 {
                assert!(!reader.read_frame(FULL_FRAME, 30 * frame_packets));
                reader.wait(frame_interval);
            }
            reader.keep_up(FULL_FRAME, 90);

            reader.wait(Duration::from_millis(600));
            let waiting = (50 * frame_packets).min(MAX_BACKLOG_PACKETS as usize + 1);
            let mut dropped_after = None;
            for frame in 0..90 {
                if reader.read_frame(FULL_FRAME, waiting) {
                    dropped_after = Some(frame);
                    break;
                }
                reader.wait(frame_interval);
            }
            let frames = dropped_after.expect("the backlog was never dropped");
            assert!((40..=50).contains(&frames), "dropped after {frames} frames");
            // The caller has dropped what was waiting.
            reader.keep_up(FULL_FRAME, 90);
        }
    }

    #[test]
    fn a_backlog_that_is_made_up_after_a_stall_is_kept() {
        let mut reader = Reader::new(true);
        reader.keep_up(FULL_FRAME, 90);
        reader.wait(Duration::from_millis(600));
        // Twice the stream's speed: the backlog shrinks by one frame per frame interval.
        for behind in (0..=50).rev() {
            assert!(!reader.read_frame(FULL_FRAME, behind * packets(FULL_FRAME)));
            reader.wait(Duration::from_micros(500_000 / FPS));
        }
        reader.keep_up(FULL_FRAME, 90);
    }

    fn steady_average() -> (VideoBacklog, f32) {
        let mut backlog = VideoBacklog::new(true);
        for index in 1..=100 {
            backlog.fell_behind(&header(index, FULL_FRAME, 5), 0, Instant::now);
        }
        let average = backlog.packets_per_frame;
        (backlog, average)
    }

    // The average only approaches a larger frame size; the limit must still be 45 such frames.
    #[test]
    fn the_limit_settles_on_whole_frames() {
        for frame_packets in 2..=130 {
            let mut backlog = VideoBacklog::new(true);
            for index in 0..1000 {
                let packets = if index == 0 { 1 } else { frame_packets };
                let frame_byte_size = packets * PACKET_PAYLOAD_BYTES as u32;
                backlog.fell_behind(&header(index, frame_byte_size, 0), 0, Instant::now);
            }
            assert_eq!(backlog.limit, 45 * frame_packets as usize);
        }
    }

    // A frame with absurd sizes counts for no more than the limit, and the average recovers.
    #[test]
    fn an_absurd_frame_size_is_capped() {
        let (mut backlog, average) = steady_average();

        backlog.fell_behind(&header(101, u32::MAX, u16::MAX), 0, Instant::now);
        assert!(backlog.packets_per_frame > average);
        assert!(backlog.packets_per_frame <= average + MAX_BACKLOG_PACKETS / 16.);

        for index in 102..=400 {
            backlog.fell_behind(&header(index, FULL_FRAME, 5), 0, Instant::now);
        }
        assert!((backlog.packets_per_frame - average).abs() < 1.);
    }

    #[test]
    fn a_wrong_frame_index_does_not_stop_the_average() {
        for wrong_index in [1 << 40, u64::MAX - 1000, u64::MAX] {
            let (mut backlog, average) = steady_average();
            backlog.fell_behind(&header(wrong_index, FULL_FRAME, 5), 0, Instant::now);

            // The stream goes on with smaller frames: the average has to follow.
            for index in 101..=400 {
                backlog.fell_behind(&header(index, SMALL_FRAME, 5), 0, Instant::now);
            }
            assert!(backlog.packets_per_frame < average / 4.);
        }
    }

    // Also when the packet is so late that the socket takes it for the start of a new count.
    #[test]
    fn a_late_frame_is_not_counted_again() {
        for (behind, late) in [(1, true), (256, true), (257, false)] {
            let mut backlog = VideoBacklog::new(true);
            backlog.fell_behind(&header(1000, SMALL_FRAME, 5), 0, Instant::now);
            let limit = backlog.limit;
            backlog.fell_behind(&header(1000 - behind, FULL_FRAME, 5), 0, Instant::now);
            backlog.fell_behind(&header(1000, SMALL_FRAME, 5), 0, Instant::now);
            assert_eq!(backlog.limit == limit, late, "{behind} frames late");
        }
    }
}
