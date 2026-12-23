use std::num::NonZeroU32;
use std::time::Duration;

use governor::clock::Clock;
use governor::{DefaultKeyedRateLimiter, Quota};

pub struct Limiter(DefaultKeyedRateLimiter<String>);

impl Limiter {
    #[must_use]
    pub fn new(attempts_per_minute: NonZeroU32) -> Self {
        Self(DefaultKeyedRateLimiter::keyed(Quota::per_minute(
            attempts_per_minute,
        )))
    }

    pub fn check(&self, address: &str) -> Result<(), Duration> {
        self.0
            .check_key(&address.to_owned())
            .map_err(|not_until| not_until.wait_time_from(self.0.clock().now()))
    }

    pub fn forget_idle(&self) {
        self.0.retain_recent();
    }
}

impl std::fmt::Debug for Limiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Limiter").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sixty_first_attempt_in_a_minute_waits_and_addresses_are_independent() {
        let limiter = Limiter::new(NonZeroU32::new(60).unwrap());
        for _ in 0..60 {
            assert!(limiter.check("a").is_ok());
        }
        let wait = limiter.check("a").unwrap_err();
        assert!(wait > Duration::ZERO && wait <= Duration::from_secs(1));
        assert!(limiter.check("b").is_ok());
    }
}
