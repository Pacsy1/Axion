//! Seeded noise/climate overworld terrain.
//!
//! The generator layers a few octave-noise fields into a height per block
//! column, picks a biome from height plus temperature/humidity noise, then
//! fills bedrock, stone (with scattered ores), a biome surface layer and water
//! up to sea level. It is deterministic: the same seed and coordinates always
//! produce the same column. Caves, trees and structures are follow-ups.

use axion_core::world::{biome_id, BlockState, ChunkColumn, ChunkKey, Dimension, WorldGenerator};

use std::sync::OnceLock;

use crate::noise::{hash3, splitmix64, Fbm};
use crate::OVERWORLD_SEA_LEVEL;

/// Highest terrain y the generator will produce.
const MAX_TERRAIN_Y: i32 = 250;

/// Coarse biome classes chosen by the generator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Biome {
    /// Deep water far from land.
    DeepOcean,
    /// Ordinary ocean.
    Ocean,
    /// Ocean in cold climates.
    FrozenOcean,
    /// Ocean in hot climates.
    WarmOcean,
    /// Sandy shoreline.
    Beach,
    /// Shoreline in cold climates.
    SnowyBeach,
    /// Rocky shoreline below hills.
    StonyShore,
    /// Grassy lowland.
    Plains,
    /// Humid temperate lowland.
    Forest,
    /// Cool lowland.
    Taiga,
    /// Cold, snow-covered lowland.
    SnowyPlains,
    /// Hot, dry sand.
    Desert,
    /// Hot grassland.
    Savanna,
    /// Rolling high ground.
    WindsweptHills,
    /// Bare stone summits.
    StonyPeaks,
    /// Cold summits.
    JaggedPeaks,
}

impl Biome {
    /// Every biome, for id resolution.
    pub const ALL: [Self; 16] = [
        Self::DeepOcean,
        Self::Ocean,
        Self::FrozenOcean,
        Self::WarmOcean,
        Self::Beach,
        Self::SnowyBeach,
        Self::StonyShore,
        Self::Plains,
        Self::Forest,
        Self::Taiga,
        Self::SnowyPlains,
        Self::Desert,
        Self::Savanna,
        Self::WindsweptHills,
        Self::StonyPeaks,
        Self::JaggedPeaks,
    ];

    /// The vanilla registry key of this biome.
    pub const fn key(self) -> &'static str {
        match self {
            Self::DeepOcean => "minecraft:deep_ocean",
            Self::Ocean => "minecraft:ocean",
            Self::FrozenOcean => "minecraft:frozen_ocean",
            Self::WarmOcean => "minecraft:warm_ocean",
            Self::Beach => "minecraft:beach",
            Self::SnowyBeach => "minecraft:snowy_beach",
            Self::StonyShore => "minecraft:stony_shore",
            Self::Plains => "minecraft:plains",
            Self::Forest => "minecraft:forest",
            Self::Taiga => "minecraft:taiga",
            Self::SnowyPlains => "minecraft:snowy_plains",
            Self::Desert => "minecraft:desert",
            Self::Savanna => "minecraft:savanna",
            Self::WindsweptHills => "minecraft:windswept_hills",
            Self::StonyPeaks => "minecraft:stony_peaks",
            Self::JaggedPeaks => "minecraft:jagged_peaks",
        }
    }

    const fn index(self) -> usize {
        self as usize
    }
}

/// Block states used by the generator, resolved once from the curated table.
#[derive(Debug, Clone, Copy)]
struct Palette {
    stone: BlockState,
    dirt: BlockState,
    grass: BlockState,
    snowy_grass: BlockState,
    sand: BlockState,
    gravel: BlockState,
    bedrock: BlockState,
    water: BlockState,
    coal_ore: BlockState,
    iron_ore: BlockState,
}

impl Palette {
    fn resolve() -> Self {
        let get = |key: &str, fallback: BlockState| BlockState::by_key(key).unwrap_or(fallback);
        Self {
            stone: BlockState::STONE,
            dirt: BlockState::DIRT,
            grass: BlockState::GRASS_BLOCK,
            snowy_grass: get("grass_block[snowy=true]", BlockState::GRASS_BLOCK),
            sand: get("sand", BlockState::DIRT),
            gravel: get("gravel", BlockState::STONE),
            bedrock: get("bedrock", BlockState::STONE),
            water: BlockState::WATER,
            coal_ore: get("coal_ore", BlockState::STONE),
            iron_ore: get("iron_ore", BlockState::STONE),
        }
    }
}

/// Per-block-column terrain sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColumnSample {
    /// Y of the topmost solid block.
    pub height: i32,
    /// Biome at the surface.
    pub biome: Biome,
    /// Whether the surface is steep enough to expose stone.
    pub steep: bool,
}

/// Default seeded noise/climate overworld generator.
pub struct NoiseWorldGenerator {
    seed: u64,
    continents: Fbm,
    hills: Fbm,
    detail: Fbm,
    ridges: Fbm,
    temperature: Fbm,
    humidity: Fbm,
    palette: Palette,
    biome_ids: [i32; Biome::ALL.len()],
    spawn: OnceLock<(i32, i32)>,
}

impl NoiseWorldGenerator {
    /// Creates a generator for the given 64-bit level seed.
    pub fn new(seed: i64) -> Self {
        let seed = seed as u64;
        let layer = |n: u64| splitmix64(seed ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let fallback = biome_id("minecraft:plains").unwrap_or(0);
        let mut biome_ids = [fallback; Biome::ALL.len()];
        for biome in Biome::ALL {
            biome_ids[biome.index()] = biome_id(biome.key()).unwrap_or(fallback);
        }
        Self {
            seed,
            continents: Fbm::new(layer(1), 5, 900.0),
            hills: Fbm::new(layer(2), 4, 220.0),
            detail: Fbm::new(layer(3), 3, 48.0),
            ridges: Fbm::new(layer(4), 4, 420.0),
            temperature: Fbm::new(layer(5), 3, 1100.0),
            humidity: Fbm::new(layer(6), 3, 800.0),
            palette: Palette::resolve(),
            biome_ids,
            spawn: OnceLock::new(),
        }
    }

    /// Raw terrain height (before rounding) at block coordinates.
    fn height_at(&self, x: f64, z: f64) -> f64 {
        let c = self.continents.sample(x, z);
        // Continentalness: negative is ocean, positive rises inland.
        let base = if c < -0.08 {
            f64::from(OVERWORLD_SEA_LEVEL) - 4.0 + (c + 0.08) * 90.0
        } else {
            f64::from(OVERWORLD_SEA_LEVEL) + 1.0 + (c + 0.08) * 60.0
        };
        let inland = smoothstep(-0.08, 0.35, c);
        let hills = self.hills.sample(x, z) * (4.0 + 16.0 * inland);
        // Ridged noise forms mountain chains well inside continents.
        let ridge = 1.0 - self.ridges.sample(x, z).abs();
        let mountains = smoothstep(0.62, 0.95, ridge) * smoothstep(0.05, 0.45, c) * 105.0;
        let detail = self.detail.sample(x, z) * 2.5;
        (base + hills + mountains + detail).clamp(-40.0, f64::from(MAX_TERRAIN_Y))
    }

    /// Samples height, biome and steepness for one block column.
    pub fn sample_column(&self, x: i32, z: i32) -> ColumnSample {
        let (fx, fz) = (f64::from(x), f64::from(z));
        let h = self.height_at(fx, fz);
        let slope = (self.height_at(fx + 2.0, fz) - h)
            .abs()
            .max((self.height_at(fx, fz + 2.0) - h).abs());
        let height = h.floor() as i32;
        let temperature = self.temperature.sample(fx, fz) - f64::from((height - 90).max(0)) / 220.0;
        let humidity = self.humidity.sample(fx, fz);
        let sea = OVERWORLD_SEA_LEVEL;
        let steep = slope > 3.2;
        let biome = if height < sea - 18 {
            if temperature < -0.35 {
                Biome::FrozenOcean
            } else {
                Biome::DeepOcean
            }
        } else if height < sea - 1 {
            if temperature < -0.35 {
                Biome::FrozenOcean
            } else if temperature > 0.4 {
                Biome::WarmOcean
            } else {
                Biome::Ocean
            }
        } else if height <= sea + 1 && !steep {
            if temperature < -0.35 {
                Biome::SnowyBeach
            } else {
                Biome::Beach
            }
        } else if height <= sea + 2 && steep {
            Biome::StonyShore
        } else if height > 150 {
            if temperature < -0.1 {
                Biome::JaggedPeaks
            } else {
                Biome::StonyPeaks
            }
        } else if height > 108 {
            Biome::WindsweptHills
        } else if temperature > 0.38 && humidity < 0.05 {
            Biome::Desert
        } else if temperature > 0.3 {
            Biome::Savanna
        } else if temperature < -0.35 {
            Biome::SnowyPlains
        } else if temperature < -0.12 {
            Biome::Taiga
        } else if humidity > 0.12 {
            Biome::Forest
        } else {
            Biome::Plains
        };
        ColumnSample {
            height,
            biome,
            steep,
        }
    }

    fn surface_blocks(&self, sample: ColumnSample) -> (BlockState, BlockState, i32) {
        let p = &self.palette;
        let underwater = sample.height < OVERWORLD_SEA_LEVEL - 1;
        match sample.biome {
            Biome::DeepOcean | Biome::FrozenOcean => (p.gravel, p.gravel, 3),
            Biome::Ocean | Biome::WarmOcean => (p.sand, p.sand, 3),
            Biome::Beach | Biome::SnowyBeach | Biome::Desert => (p.sand, p.sand, 4),
            Biome::StonyShore | Biome::StonyPeaks | Biome::JaggedPeaks => (p.stone, p.stone, 1),
            _ if underwater => (p.sand, p.dirt, 3),
            _ if sample.steep => (p.stone, p.stone, 1),
            Biome::SnowyPlains => (p.snowy_grass, p.dirt, 3),
            _ => (p.grass, p.dirt, 3),
        }
    }

    fn generate_overworld(&self, key: ChunkKey) -> ChunkColumn {
        let info = key.info();
        let base_x = key.x.wrapping_mul(16);
        let base_z = key.z.wrapping_mul(16);
        let p = self.palette;
        // Index `z * 16 + x`, matching heightmap order.
        let samples: Vec<ColumnSample> = (0..256)
            .map(|i| self.sample_column(base_x + (i % 16), base_z + (i / 16)))
            .collect();
        let mut column = ChunkColumn::new(key, self.biome_ids[Biome::Plains.index()]);
        // One biome per 4x4 cell, taken from the cell's centre column.
        for cz in 0..4 {
            for cx in 0..4 {
                let sample = samples[(cz * 4 + 2) * 16 + cx * 4 + 2];
                let id = self.biome_ids[sample.biome.index()];
                let mut y = info.min_y;
                while y <= info.max_y() {
                    let _ = column.set_biome(cx as i32, y, cz as i32, id);
                    y += 4;
                }
            }
        }

        let sea = OVERWORLD_SEA_LEVEL;
        for z in 0..16 {
            for x in 0..16 {
                let sample = samples[(z * 16 + x) as usize];
                let (wx, wz) = (base_x + x, base_z + z);
                let height = sample.height.clamp(info.min_y + 1, info.max_y() - 1);
                let (top, filler, depth) = self.surface_blocks(sample);
                for y in info.min_y..=height {
                    let state = if y <= info.min_y + 4 && self.is_bedrock(wx, y - info.min_y, wz) {
                        p.bedrock
                    } else if y == height {
                        top
                    } else if y > height - depth {
                        filler
                    } else {
                        self.stone_or_ore(wx, y, wz)
                    };
                    let _ = column.set_block(x, y, z, state);
                }
                for y in (height + 1)..sea {
                    let _ = column.set_block(x, y, z, p.water);
                }
                // Same convention as `HeightmapSet::recompute`: WORLD_SURFACE
                // includes water, MOTION_BLOCKING is the top solid block.
                let surface = height.max(sea - 1) as i16;
                let _ = column
                    .heightmaps_mut()
                    .set(x as u8, z as u8, surface, height as i16);
            }
        }
        column
    }

    /// Searches outward from the origin, ring by ring in 16-block steps, for
    /// flat inland ground; falls back to the origin if none is found.
    fn find_spawn(&self) -> (i32, i32) {
        const STEP: i32 = 16;
        const MAX_RING: i32 = 128;
        let good = |x: i32, z: i32| {
            let s = self.sample_column(x, z);
            !s.steep
                && matches!(
                    s.biome,
                    Biome::Plains
                        | Biome::Forest
                        | Biome::Taiga
                        | Biome::SnowyPlains
                        | Biome::Desert
                        | Biome::Savanna
                )
        };
        for ring in 0..=MAX_RING {
            for i in -ring..=ring {
                for (dx, dz) in [(i, -ring), (i, ring), (-ring, i), (ring, i)] {
                    let (x, z) = (dx * STEP, dz * STEP);
                    if good(x, z) {
                        return (x, z);
                    }
                }
            }
        }
        (0, 0)
    }

    /// Vanilla-like bedrock floor: solid at the bottom, thinning over 4 layers.
    fn is_bedrock(&self, x: i32, layer: i32, z: i32) -> bool {
        if layer == 0 {
            return true;
        }
        (hash3(self.seed ^ 0xBED, x, layer, z) % 5) as i32 >= layer
    }

    fn stone_or_ore(&self, x: i32, y: i32, z: i32) -> BlockState {
        let roll = hash3(self.seed ^ 0x0BE5, x, y, z) % 1000;
        if roll < 9 && y < 128 {
            self.palette.coal_ore
        } else if roll < 14 && y < 64 {
            self.palette.iron_ore
        } else {
            self.palette.stone
        }
    }
}

impl WorldGenerator for NoiseWorldGenerator {
    fn spawn_point(&self) -> (i32, i32) {
        *self.spawn.get_or_init(|| self.find_spawn())
    }

    fn generate(&self, key: ChunkKey) -> ChunkColumn {
        match key.dimension {
            Dimension::Overworld | Dimension::OverworldCaves => self.generate_overworld(key),
            // Nether/End terrain is not implemented yet; keep them empty.
            Dimension::Nether | Dimension::End => ChunkColumn::new(key, 0),
        }
    }
}

fn smoothstep(edge0: f64, edge1: f64, x: f64) -> f64 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(seed: i64, x: i32, z: i32) -> ChunkColumn {
        NoiseWorldGenerator::new(seed).generate(ChunkKey::new(Dimension::Overworld, x, z))
    }

    #[test]
    fn same_seed_produces_identical_bytes() {
        for (x, z) in [(0, 0), (-3, 7), (120, -45)] {
            let a = column(1234, x, z).encode_map_chunk_body().unwrap();
            let b = column(1234, x, z).encode_map_chunk_body().unwrap();
            assert_eq!(a, b);
        }
    }

    #[test]
    fn different_seeds_produce_different_terrain() {
        let a = column(1, 0, 0).encode_map_chunk_body().unwrap();
        let b = column(2, 0, 0).encode_map_chunk_body().unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn columns_have_bedrock_floor_and_surface_matching_heightmap() {
        let generator = NoiseWorldGenerator::new(99);
        let key = ChunkKey::new(Dimension::Overworld, 5, -2);
        let col = generator.generate(key);
        let bedrock = BlockState::by_key("bedrock").unwrap();
        for z in 0..16 {
            for x in 0..16 {
                assert_eq!(col.block_at(x, -64, z).unwrap(), bedrock);
                let surface = col.heightmaps().world_surface()[(z * 16 + x) as usize] as i32;
                assert!(!col.block_at(x, surface, z).unwrap().is_air());
                assert!(col.block_at(x, surface + 1, z).unwrap().is_air());
            }
        }
    }

    #[test]
    fn terrain_is_varied_with_land_and_water() {
        let generator = NoiseWorldGenerator::new(42);
        let (mut lo, mut hi) = (i32::MAX, i32::MIN);
        let mut biomes = std::collections::HashSet::new();
        for i in -64..64 {
            for j in -64..64 {
                let s = generator.sample_column(i * 64, j * 64);
                lo = lo.min(s.height);
                hi = hi.max(s.height);
                biomes.insert(s.biome as usize);
            }
        }
        assert!(lo < OVERWORLD_SEA_LEVEL - 5, "no oceans (min {lo})");
        assert!(hi > OVERWORLD_SEA_LEVEL + 30, "no hills (max {hi})");
        assert!(biomes.len() >= 6, "only {} biomes", biomes.len());
    }

    #[test]
    fn spawn_point_is_deterministic_dry_land() {
        for seed in [0, 1, 42, 12345, -987654321] {
            let generator = NoiseWorldGenerator::new(seed);
            let (x, z) = generator.spawn_point();
            assert_eq!((x, z), NoiseWorldGenerator::new(seed).spawn_point());
            let sample = generator.sample_column(x, z);
            assert!(
                sample.height >= OVERWORLD_SEA_LEVEL,
                "seed {seed}: {sample:?}"
            );
            let col = generator.generate(ChunkKey::new(Dimension::Overworld, x >> 4, z >> 4));
            let top = col.block_at(x & 15, sample.height, z & 15).unwrap();
            assert!(!top.is_air() && top != BlockState::WATER, "seed {seed}");
        }
    }

    #[test]
    fn biome_keys_resolve_in_vendored_registry() {
        for biome in Biome::ALL {
            assert!(biome_id(biome.key()).is_some(), "{} missing", biome.key());
        }
    }

    #[test]
    fn generation_is_fast_enough() {
        let generator = NoiseWorldGenerator::new(7);
        let start = std::time::Instant::now();
        for i in 0..16 {
            let _ = generator.generate(ChunkKey::new(Dimension::Overworld, i, -i));
        }
        // Generous bound so debug-mode CI stays green.
        assert!(start.elapsed().as_secs_f64() < 16.0 * 0.25);
    }
}
