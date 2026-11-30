//! Deterministic, dependency-free noise primitives for terrain generation.
//!
//! Everything here is pure integer/IEEE-754 arithmetic seeded from the level
//! seed, so identical seeds produce identical terrain on every run and machine.

/// SplitMix64 step: a small, high-quality 64-bit mixer used for seeding.
pub const fn splitmix64(mut state: u64) -> u64 {
    state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Hashes a seed with integer block coordinates into a 64-bit value.
pub const fn hash3(seed: u64, x: i32, y: i32, z: i32) -> u64 {
    let mut h = splitmix64(seed ^ 0x5851_F42D_4C95_7F2D);
    h = splitmix64(h ^ (x as u32 as u64));
    h = splitmix64(h ^ ((y as u32 as u64) << 1));
    splitmix64(h ^ ((z as u32 as u64) << 2))
}

/// Seeded 2D gradient (Perlin) noise with output roughly in `[-1, 1]`.
#[derive(Clone)]
pub struct Perlin2 {
    perm: [u8; 512],
    offset_x: f64,
    offset_z: f64,
}

impl Perlin2 {
    /// Builds a permutation table from `seed` (Fisher–Yates with SplitMix64).
    pub fn new(seed: u64) -> Self {
        let mut table = [0u8; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            *slot = i as u8;
        }
        let mut state = seed;
        for i in (1..256).rev() {
            state = splitmix64(state);
            let j = (state % (i as u64 + 1)) as usize;
            table.swap(i, j);
        }
        let mut perm = [0u8; 512];
        for i in 0..512 {
            perm[i] = table[i & 255];
        }
        // Random sub-lattice offsets keep integer coordinates off grid points,
        // where gradient noise would otherwise always be zero.
        let ox = splitmix64(state ^ 1);
        let oz = splitmix64(state ^ 2);
        Self {
            perm,
            offset_x: (ox >> 11) as f64 / (1u64 << 53) as f64 * 256.0,
            offset_z: (oz >> 11) as f64 / (1u64 << 53) as f64 * 256.0,
        }
    }

    fn grad(hash: u8, x: f64, z: f64) -> f64 {
        match hash & 7 {
            0 => x + z,
            1 => x - z,
            2 => -x + z,
            3 => -x - z,
            4 => x,
            5 => -x,
            6 => z,
            _ => -z,
        }
    }

    fn fade(t: f64) -> f64 {
        t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
    }

    fn lerp(t: f64, a: f64, b: f64) -> f64 {
        a + t * (b - a)
    }

    /// Samples the noise at `(x, z)`.
    pub fn sample(&self, x: f64, z: f64) -> f64 {
        let x = x + self.offset_x;
        let z = z + self.offset_z;
        let xf = x.floor();
        let zf = z.floor();
        let xi = (xf as i64 & 255) as usize;
        let zi = (zf as i64 & 255) as usize;
        let x = x - xf;
        let z = z - zf;
        let u = Self::fade(x);
        let v = Self::fade(z);
        let p = &self.perm;
        let aa = p[p[xi] as usize + zi];
        let ab = p[p[xi] as usize + zi + 1];
        let ba = p[p[xi + 1] as usize + zi];
        let bb = p[p[xi + 1] as usize + zi + 1];
        let n = Self::lerp(
            v,
            Self::lerp(u, Self::grad(aa, x, z), Self::grad(ba, x - 1.0, z)),
            Self::lerp(
                u,
                Self::grad(ab, x, z - 1.0),
                Self::grad(bb, x - 1.0, z - 1.0),
            ),
        );
        // Raw 2D gradient noise rarely exceeds ~0.7; stretch it toward [-1, 1].
        (n * 1.4).clamp(-1.0, 1.0)
    }
}

/// Fractal Brownian motion: several octaves of [`Perlin2`] at doubling frequency.
#[derive(Clone)]
pub struct Fbm {
    octaves: Vec<Perlin2>,
    scale: f64,
}

impl Fbm {
    /// Creates `octaves` layers sampling features roughly `scale` blocks wide.
    pub fn new(seed: u64, octaves: usize, scale: f64) -> Self {
        let mut state = seed;
        let octaves = (0..octaves.max(1))
            .map(|_| {
                state = splitmix64(state);
                Perlin2::new(state)
            })
            .collect();
        Self { octaves, scale }
    }

    /// Samples the normalised fractal sum at block coordinates, in `[-1, 1]`.
    pub fn sample(&self, x: f64, z: f64) -> f64 {
        let mut total = 0.0;
        let mut amplitude = 1.0;
        let mut norm = 0.0;
        let mut frequency = 1.0 / self.scale;
        for octave in &self.octaves {
            total += octave.sample(x * frequency, z * frequency) * amplitude;
            norm += amplitude;
            amplitude *= 0.5;
            frequency *= 2.0;
        }
        total / norm
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perlin_is_deterministic_and_bounded() {
        let a = Perlin2::new(42);
        let b = Perlin2::new(42);
        let c = Perlin2::new(43);
        let mut differs = false;
        for i in 0..2000 {
            let x = i as f64 * 0.173;
            let z = i as f64 * -0.311;
            let va = a.sample(x, z);
            assert_eq!(va.to_bits(), b.sample(x, z).to_bits());
            assert!((-1.0..=1.0).contains(&va));
            differs |= va != c.sample(x, z);
        }
        assert!(differs);
    }

    #[test]
    fn fbm_varies_across_space() {
        let fbm = Fbm::new(7, 4, 64.0);
        let (mut lo, mut hi) = (f64::MAX, f64::MIN);
        for i in 0..4096 {
            let v = fbm.sample(i as f64 * 3.0, (i / 64) as f64 * 5.0);
            lo = lo.min(v);
            hi = hi.max(v);
        }
        assert!(hi - lo > 0.5, "range {lo}..{hi} too flat");
    }
}
