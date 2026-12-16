// Send pacing for the throttled UDP protocol. The socket itself is the shared UDP implementation.

use governor::{
    Quota, RateLimiter, clock,
    state::{InMemoryState, NotKeyed},
};
use std::num::NonZeroU32;

// Don't go below this rate, limiting then is unneeded anyway.
const MINIMUM_BYTERATE: u32 = 30 * 1024 * 1024 * 3 / 2 / 8;
// Reserve includes audio along with other small fluctuations.
const RESERVE_BYTERATE: u32 = 5_000_000 / 8;

pub struct Throttle {
    limiter: RateLimiter<NotKeyed, InMemoryState, clock::DefaultClock>,
    burst: NonZeroU32,
}

impl Throttle {
    pub fn new(video_byterate: u32, bitrate_multiplier: f32) -> Self {
        // The byterate and burst amount computation here is based
        // on the previous C++ implementation.
        // (the float to integer cast saturates, so a huge or invalid multiplier cannot wrap)
        let byterate = ((video_byterate as f32 * bitrate_multiplier) as u32)
            .saturating_add(RESERVE_BYTERATE)
            .max(MINIMUM_BYTERATE);
        let burst = NonZeroU32::new(byterate / 1000).unwrap_or(NonZeroU32::MIN);
        let byterate = NonZeroU32::new(byterate).unwrap_or(NonZeroU32::MIN);

        Self {
            limiter: RateLimiter::direct(Quota::per_second(byterate).allow_burst(burst)),
            burst,
        }
    }

    #[inline]
    pub async fn wait_for(&self, bytes: usize) {
        // More than one burst is never granted at once, so larger packets pay one burst at a time.
        let burst = self.burst.get() as usize;
        let mut remaining = bytes;
        while let Some(part) = NonZeroU32::new(remaining.min(burst) as u32) {
            self.limiter.until_n_ready(part).await.ok();
            remaining -= part.get() as usize;
        }
    }
}
