/// Hardware counter and local interrupt source. Deadlines use the counter's
/// units, independent of whether the backend uses a comparator or a downcounter.
pub trait ArchTimer {
    fn now_ticks() -> u64;
    fn ticks_per_sec() -> u64;
    fn set_deadline(ticks: u64);
    fn set_timeout(ticks: u32) {
        Self::set_deadline(Self::now_ticks().saturating_add(u64::from(ticks)));
    }
    fn stop();
}

/// Fixed-point conversion; division is confined to initialization. The largest
/// usable shift retains precision on both slow counters and GHz TSCs.
#[derive(Clone, Copy)]
pub struct TimeScale {
    mult: u64,
    shift: u32,
}
impl TimeScale {
    pub fn new(frequency: u64) -> Option<Self> {
        if frequency == 0 {
            return None;
        }
        for shift in (0..=63).rev() {
            let mult = (1_000_000_000u128 << shift) / u128::from(frequency);
            if mult != 0 && mult <= u128::from(u64::MAX) {
                return Some(Self {
                    mult: mult as u64,
                    shift,
                });
            }
        }
        None
    }
    pub fn to_ns(self, ticks: u64) -> u64 {
        ((u128::from(ticks) * u128::from(self.mult)) >> self.shift).min(u128::from(u64::MAX)) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::TimeScale;
    #[test]
    fn counter_scaling_matches_exact_reference_without_overflow() {
        assert!(TimeScale::new(0).is_none());
        for frequency in [
            1,
            32_768,
            19_200_000,
            24_000_000,
            62_500_000,
            1_000_000_000,
            3_333_333_333,
            u64::MAX,
        ] {
            let scale = TimeScale::new(frequency).unwrap();
            for ticks in [
                0,
                1,
                frequency / 3,
                frequency,
                frequency.saturating_mul(86_400),
                u64::MAX,
            ] {
                let exact = (u128::from(ticks) * 1_000_000_000 / u128::from(frequency))
                    .min(u128::from(u64::MAX)) as u64;
                let got = scale.to_ns(ticks);
                assert!(got <= exact);
                assert!(
                    exact - got <= 2,
                    "frequency={frequency} ticks={ticks} got={got} exact={exact}"
                );
            }
        }
    }
}
