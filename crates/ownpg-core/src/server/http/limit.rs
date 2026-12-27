use std::net::{IpAddr, Ipv6Addr};
use std::num::NonZeroU32;
use std::time::Duration;

use governor::clock::Clock;
use governor::{DefaultKeyedRateLimiter, Quota};

pub struct Limiter(DefaultKeyedRateLimiter<String>);

#[must_use]
pub fn place_of(address: IpAddr) -> String {
    match address.to_canonical() {
        IpAddr::V4(address) => address.to_string(),
        IpAddr::V6(address) => {
            let [first, second, third, fourth, ..] = address.segments();
            format!(
                "{}/64",
                Ipv6Addr::new(first, second, third, fourth, 0, 0, 0, 0)
            )
        }
    }
}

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
    fn one_ipv6_network_and_both_forms_of_an_ipv4_address_share_one_place() {
        let place = |text: &str| place_of(text.parse().unwrap());
        assert_eq!(place("2001:db8:1:2::5"), place("2001:db8:1:2:ffff::9"));
        assert_ne!(place("2001:db8:1:2::5"), place("2001:db8:1:3::5"));
        assert_eq!(place("::ffff:10.0.0.2"), place("10.0.0.2"));
        assert_ne!(place("10.0.0.3"), place("10.0.0.2"));
    }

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
