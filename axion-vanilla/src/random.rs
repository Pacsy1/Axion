//! Bit-exact ports of vanilla's random sources.
//!
//! Mirrors `Xoroshiro128PlusPlus`, `XoroshiroRandomSource`, `LegacyRandomSource`
//! (`java.util.Random`'s LCG), `BitRandomSource`, `MarsagliaPolarGaussian`,
//! `RandomSupport` and the positional factories of Minecraft 26.3.

use crate::md5::md5;

/// `RandomSupport.GOLDEN_RATIO_64`.
pub const GOLDEN_RATIO_64: i64 = -7_046_029_254_386_353_131;
/// `RandomSupport.SILVER_RATIO_64`.
pub const SILVER_RATIO_64: i64 = 7_640_891_576_956_012_809;

/// 2^-24, vanilla's float unit (`5.9604645E-8F`).
const FLOAT_UNIT: f32 = 1.0 / (1u32 << 24) as f32;
/// 2^-53, vanilla's double unit (`1.110223E-16F` widened, which is exactly 2^-53).
const DOUBLE_UNIT: f64 = 1.0 / (1u64 << 53) as f64;

/// `RandomSupport.mixStafford13`.
pub const fn mix_stafford13(mut z: i64) -> i64 {
    z = (z ^ ((z as u64) >> 30) as i64).wrapping_mul(-4_658_895_280_553_007_687);
    z = (z ^ ((z as u64) >> 27) as i64).wrapping_mul(-7_723_592_293_110_705_685);
    z ^ ((z as u64) >> 31) as i64
}

/// `RandomSupport.upgradeSeedTo128bit`: `(lo, hi)`.
pub const fn upgrade_seed_to_128bit(seed: i64) -> (i64, i64) {
    let lo = seed ^ SILVER_RATIO_64;
    let hi = lo.wrapping_add(GOLDEN_RATIO_64);
    (mix_stafford13(lo), mix_stafford13(hi))
}

/// `RandomSupport.seedFromHashOf`: MD5 of the UTF-8 text as two big-endian longs.
pub fn seed_from_hash_of(text: &str) -> (i64, i64) {
    let digest = md5(text.as_bytes());
    let mut lo = [0u8; 8];
    let mut hi = [0u8; 8];
    lo.copy_from_slice(&digest[..8]);
    hi.copy_from_slice(&digest[8..]);
    (i64::from_be_bytes(lo), i64::from_be_bytes(hi))
}

/// `Mth.getSeed(x, y, z)`; note the first product overflows as a 32-bit int.
pub const fn position_seed(x: i32, y: i32, z: i32) -> i64 {
    let mut seed =
        (x.wrapping_mul(3_129_871) as i64) ^ (z as i64).wrapping_mul(116_129_781) ^ y as i64;
    seed = seed
        .wrapping_mul(seed)
        .wrapping_mul(42_317_861)
        .wrapping_add(seed.wrapping_mul(11));
    seed >> 16
}

/// Java's `String.hashCode()`.
pub fn java_string_hash(text: &str) -> i32 {
    text.encode_utf16().fold(0i32, |hash, unit| {
        hash.wrapping_mul(31).wrapping_add(i32::from(unit))
    })
}

/// A vanilla random source (`RandomSource` implementations used by worldgen).
#[derive(Debug, Clone)]
pub enum Random {
    /// `XoroshiroRandomSource`.
    Xoroshiro(Xoroshiro),
    /// `LegacyRandomSource` (the `java.util.Random` LCG).
    Legacy(Legacy),
}

/// `XoroshiroRandomSource` state.
#[derive(Debug, Clone)]
pub struct Xoroshiro {
    lo: i64,
    hi: i64,
    gaussian: Gaussian,
}

/// `LegacyRandomSource` state.
#[derive(Debug, Clone)]
pub struct Legacy {
    seed: i64,
    gaussian: Gaussian,
}

/// `MarsagliaPolarGaussian` cache.
#[derive(Debug, Clone, Default)]
struct Gaussian {
    next: Option<f64>,
}

impl Xoroshiro {
    fn from_parts(lo: i64, hi: i64) -> Self {
        let (lo, hi) = if (lo | hi) == 0 {
            (GOLDEN_RATIO_64, SILVER_RATIO_64)
        } else {
            (lo, hi)
        };
        Self {
            lo,
            hi,
            gaussian: Gaussian::default(),
        }
    }

    fn next_long(&mut self) -> i64 {
        let s0 = self.lo;
        let mut s1 = self.hi;
        let result = s0.wrapping_add(s1).rotate_left(17).wrapping_add(s0);
        s1 ^= s0;
        self.lo = s0.rotate_left(49) ^ s1 ^ (s1 << 21);
        self.hi = s1.rotate_left(28);
        result
    }

    fn next_bits(&mut self, bits: u32) -> i64 {
        ((self.next_long() as u64) >> (64 - bits)) as i64
    }
}

impl Legacy {
    const MULTIPLIER: i64 = 25_214_903_917;
    const MASK: i64 = (1 << 48) - 1;

    fn new(seed: i64) -> Self {
        Self {
            seed: (seed ^ Self::MULTIPLIER) & Self::MASK,
            gaussian: Gaussian::default(),
        }
    }

    fn next(&mut self, bits: u32) -> i32 {
        self.seed = self.seed.wrapping_mul(Self::MULTIPLIER).wrapping_add(11) & Self::MASK;
        (self.seed >> (48 - bits)) as i32
    }
}

impl Random {
    /// `new XoroshiroRandomSource(seed)`.
    pub fn xoroshiro(seed: i64) -> Self {
        let (lo, hi) = upgrade_seed_to_128bit(seed);
        Self::Xoroshiro(Xoroshiro::from_parts(lo, hi))
    }

    /// `new XoroshiroRandomSource(seedLo, seedHi)`.
    pub fn xoroshiro_from(lo: i64, hi: i64) -> Self {
        Self::Xoroshiro(Xoroshiro::from_parts(lo, hi))
    }

    /// `new LegacyRandomSource(seed)`.
    pub fn legacy(seed: i64) -> Self {
        Self::Legacy(Legacy::new(seed))
    }

    /// `setSeed`.
    pub fn set_seed(&mut self, seed: i64) {
        match self {
            Self::Xoroshiro(x) => {
                let (lo, hi) = upgrade_seed_to_128bit(seed);
                *x = Xoroshiro::from_parts(lo, hi);
            }
            Self::Legacy(l) => *l = Legacy::new(seed),
        }
    }

    /// `BitRandomSource.next(bits)` semantics for either source (as used by
    /// `WorldgenRandom.next`).
    pub fn next_bits(&mut self, bits: u32) -> i32 {
        match self {
            Self::Xoroshiro(x) => x.next_bits(bits) as i32,
            Self::Legacy(l) => l.next(bits),
        }
    }

    /// `nextLong`.
    pub fn next_long(&mut self) -> i64 {
        match self {
            Self::Xoroshiro(x) => x.next_long(),
            Self::Legacy(l) => {
                let upper = i64::from(l.next(32));
                let lower = i64::from(l.next(32));
                (upper << 32).wrapping_add(lower)
            }
        }
    }

    /// `nextInt()`.
    pub fn next_int(&mut self) -> i32 {
        match self {
            Self::Xoroshiro(x) => x.next_long() as i32,
            Self::Legacy(l) => l.next(32),
        }
    }

    /// `nextInt(bound)`; `bound` must be positive.
    pub fn next_int_bounded(&mut self, bound: i32) -> i32 {
        assert!(bound > 0, "Bound must be positive");
        match self {
            Self::Xoroshiro(x) => {
                let bound64 = i64::from(bound);
                let mut bits = i64::from(x.next_long() as i32 as u32);
                let mut product = bits * bound64;
                let mut fraction = product & 0xFFFF_FFFF;
                if fraction < bound64 {
                    let threshold = i64::from((bound.wrapping_neg() as u32) % (bound as u32));
                    while fraction < threshold {
                        bits = i64::from(x.next_long() as i32 as u32);
                        product = bits * bound64;
                        fraction = product & 0xFFFF_FFFF;
                    }
                }
                (product >> 32) as i32
            }
            Self::Legacy(l) => {
                if bound & (bound - 1) == 0 {
                    return ((i64::from(bound) * i64::from(l.next(31))) >> 31) as i32;
                }
                loop {
                    let sample = l.next(31);
                    let modulo = sample % bound;
                    if sample.wrapping_sub(modulo).wrapping_add(bound - 1) >= 0 {
                        return modulo;
                    }
                }
            }
        }
    }

    /// `RandomSource.nextInt(origin, bound)`: `origin + nextInt(bound - origin)`.
    pub fn next_int_between_exclusive(&mut self, origin: i32, bound: i32) -> i32 {
        origin + self.next_int_bounded(bound - origin)
    }

    /// `RandomSource.nextIntBetweenInclusive(min, max)`.
    pub fn next_int_between_inclusive(&mut self, min: i32, max: i32) -> i32 {
        self.next_int_bounded(max - min + 1) + min
    }

    /// `nextBoolean`.
    pub fn next_bool(&mut self) -> bool {
        match self {
            Self::Xoroshiro(x) => x.next_long() & 1 != 0,
            Self::Legacy(l) => l.next(1) != 0,
        }
    }

    /// `nextFloat`.
    pub fn next_float(&mut self) -> f32 {
        let bits = match self {
            Self::Xoroshiro(x) => x.next_bits(24) as i32,
            Self::Legacy(l) => l.next(24),
        };
        bits as f32 * FLOAT_UNIT
    }

    /// `nextDouble`.
    pub fn next_double(&mut self) -> f64 {
        match self {
            Self::Xoroshiro(x) => x.next_bits(53) as f64 * DOUBLE_UNIT,
            Self::Legacy(l) => {
                let upper = i64::from(l.next(26));
                let lower = i64::from(l.next(27));
                ((upper << 27) + lower) as f64 * DOUBLE_UNIT
            }
        }
    }

    /// `nextGaussian` (Marsaglia polar method, as vanilla).
    pub fn next_gaussian(&mut self) -> f64 {
        let cached = match self {
            Self::Xoroshiro(x) => x.gaussian.next.take(),
            Self::Legacy(l) => l.gaussian.next.take(),
        };
        if let Some(value) = cached {
            return value;
        }
        loop {
            let x = 2.0 * self.next_double() - 1.0;
            let y = 2.0 * self.next_double() - 1.0;
            let radius = x * x + y * y;
            if radius < 1.0 && radius != 0.0 {
                let multiplier = (-2.0 * radius.ln() / radius).sqrt();
                let next = Some(y * multiplier);
                match self {
                    Self::Xoroshiro(state) => state.gaussian.next = next,
                    Self::Legacy(state) => state.gaussian.next = next,
                }
                return x * multiplier;
            }
        }
    }

    /// `consumeCount`.
    pub fn consume_count(&mut self, rounds: i32) {
        for _ in 0..rounds {
            match self {
                Self::Xoroshiro(x) => {
                    x.next_long();
                }
                Self::Legacy(l) => {
                    l.next(32);
                }
            }
        }
    }

    /// `fork`.
    pub fn fork(&mut self) -> Self {
        match self {
            Self::Xoroshiro(x) => {
                let lo = x.next_long();
                let hi = x.next_long();
                Self::xoroshiro_from(lo, hi)
            }
            Self::Legacy(_) => {
                let seed = self.next_long();
                Self::legacy(seed)
            }
        }
    }

    /// `forkPositional`.
    pub fn fork_positional(&mut self) -> PositionalRandom {
        match self {
            Self::Xoroshiro(x) => {
                let lo = x.next_long();
                let hi = x.next_long();
                PositionalRandom::Xoroshiro { lo, hi }
            }
            Self::Legacy(_) => PositionalRandom::Legacy {
                seed: self.next_long(),
            },
        }
    }
}

/// `PositionalRandomFactory`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionalRandom {
    /// `XoroshiroPositionalRandomFactory`.
    Xoroshiro {
        /// Low seed half.
        lo: i64,
        /// High seed half.
        hi: i64,
    },
    /// `LegacyPositionalRandomFactory`.
    Legacy {
        /// Base seed.
        seed: i64,
    },
}

impl PositionalRandom {
    /// `at(x, y, z)`.
    pub fn at(self, x: i32, y: i32, z: i32) -> Random {
        let position = position_seed(x, y, z);
        match self {
            Self::Xoroshiro { lo, hi } => Random::xoroshiro_from(position ^ lo, hi),
            Self::Legacy { seed } => Random::legacy(position ^ seed),
        }
    }

    /// `fromHashOf(name)`.
    pub fn from_hash_of(self, name: &str) -> Random {
        match self {
            Self::Xoroshiro { lo, hi } => {
                let (hash_lo, hash_hi) = seed_from_hash_of(name);
                Random::xoroshiro_from(hash_lo ^ lo, hash_hi ^ hi)
            }
            Self::Legacy { seed } => Random::legacy(i64::from(java_string_hash(name)) ^ seed),
        }
    }

    /// `fromSeed(seed)`.
    pub fn from_seed(self, value: i64) -> Random {
        match self {
            Self::Xoroshiro { lo, hi } => Random::xoroshiro_from(value ^ lo, value ^ hi),
            Self::Legacy { .. } => Random::legacy(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected values printed by vanilla 26.3 classes (scratch oracle `Rng.java`).
    #[test]
    fn xoroshiro_matches_vanilla() {
        let mut r = Random::xoroshiro(12345);
        assert_eq!(r.next_long(), -8_118_485_274_630_516_485);
        assert_eq!(r.next_int(), -778_892_930);
        assert_eq!(r.next_int_bounded(100), 87);
        assert_eq!(r.next_double().to_bits() as i64, 4_589_455_435_895_191_080);
        assert_eq!(r.next_float().to_bits() as i32, 1_058_029_652);
        assert!(!r.next_bool());
    }

    #[test]
    fn legacy_matches_vanilla() {
        let mut r = Random::legacy(12345);
        assert_eq!(r.next_long(), 6_674_089_274_190_705_457);
        assert_eq!(r.next_int(), -287_790_814);
        assert_eq!(r.next_int_bounded(100), 28);
        assert_eq!(r.next_int_bounded(64), 53);
        assert_eq!(r.next_double().to_bits() as i64, 4_585_590_068_420_932_912);
        assert_eq!(r.next_float().to_bits() as i32, 1_040_142_848);
        assert_eq!(
            r.next_gaussian().to_bits() as i64,
            -4_615_183_460_137_723_913
        );
    }

    #[test]
    fn positional_factories_match_vanilla() {
        let factory = Random::xoroshiro(42).fork_positional();
        assert_eq!(
            factory.at(10, -20, 30).next_long(),
            -6_886_667_091_456_450_600
        );
        assert_eq!(
            factory.from_hash_of("minecraft:offset").next_long(),
            2_458_873_966_747_037_180
        );
        assert_eq!(factory.from_seed(77).next_long(), 726_233_142_556_762_817);
        assert_eq!(position_seed(123_456, -64, -987_654), 63_092_131_959_973);
    }
}
