//! World generation for the Axion Minecraft server.
//!
//! [`NoiseWorldGenerator`] is the default overworld generator: seeded
//! continent/hill/ridge noise for terrain height, temperature/humidity noise
//! for biomes, a bedrock floor, stone with scattered ores, biome surface
//! layers (grass, sand, gravel, snow) and oceans filled to sea level 63.
//!
//! The older [`generate_simple_world_column`] 3x3 platform is kept for tests
//! and tooling that want a minimal world.

pub mod noise;
pub mod terrain;

pub use axion_core::world::{
    biome_id, BlockState, ChunkColumn, ChunkKey, Dimension, HeightmapSet, WorldGenerator,
};
pub use terrain::{Biome, ColumnSample, NoiseWorldGenerator};

/// Overworld sea level used by the simple spawn platform and heightmap fixtures.
pub const OVERWORLD_SEA_LEVEL: i32 = 63;
/// Footprint of the simple flat spawn platform in blocks (3 wide x 3 deep).
pub const SIMPLE_PLATFORM_SIZE: i32 = 3;
/// Y of the topmost solid block of the simple flat spawn platform.
pub const SIMPLE_PLATFORM_TOP_Y: i32 = OVERWORLD_SEA_LEVEL;

/// Generates one column of the simple flat spawn world.
///
/// The platform occupies the low corner of the column, so the default spawn
/// column carries it under the default spawn point.
pub fn generate_simple_world_column(key: ChunkKey, default_biome: i32) -> ChunkColumn {
    let mut column = ChunkColumn::new(key, default_biome);
    if key.dimension == Dimension::Overworld {
        let info = key.info();
        for z in 0..SIMPLE_PLATFORM_SIZE {
            for x in 0..SIMPLE_PLATFORM_SIZE {
                for y in (info.min_y..=info.max_y()).rev() {
                    let state = if y == SIMPLE_PLATFORM_TOP_Y {
                        BlockState::GRASS_BLOCK
                    } else {
                        BlockState::DIRT
                    };
                    let _ = column.set_block(x, y, z, state);
                }
            }
        }
    }
    column
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_world_generates_a_3x3_platform_stood_on_by_players() {
        let mut column = generate_simple_world_column(ChunkKey::new(Dimension::Overworld, 0, 0), 0);
        // The platform footprint is 3x3 and topped with grass at the sea level.
        for z in 0..SIMPLE_PLATFORM_SIZE {
            for x in 0..SIMPLE_PLATFORM_SIZE {
                assert_eq!(
                    column.block_at(x, SIMPLE_PLATFORM_TOP_Y, z).unwrap(),
                    BlockState::GRASS_BLOCK
                );
                // The player stands on top of the grass block.
                assert_eq!(
                    column.block_at(x, SIMPLE_PLATFORM_TOP_Y - 1, z).unwrap(),
                    BlockState::DIRT
                );
            }
        }
        // Outside the 3x3 footprint the column stays air.
        assert_eq!(
            column
                .block_at(SIMPLE_PLATFORM_SIZE, SIMPLE_PLATFORM_TOP_Y, 0)
                .unwrap(),
            BlockState::AIR
        );
        assert_eq!(
            column
                .block_at(0, SIMPLE_PLATFORM_TOP_Y, SIMPLE_PLATFORM_SIZE)
                .unwrap(),
            BlockState::AIR
        );

        // The typed heightmaps put the surface at the top of the platform, so a
        // player spawned at the sea level stands on solid ground.
        for z in 0..16 {
            for x in 0..16 {
                let _ = column.heightmaps_mut().set(
                    x,
                    z,
                    OVERWORLD_SEA_LEVEL as i16,
                    OVERWORLD_SEA_LEVEL as i16,
                );
            }
        }
        let index = (SIMPLE_PLATFORM_SIZE - 1) as usize * 16 + (SIMPLE_PLATFORM_SIZE - 1) as usize;
        assert_eq!(
            column.heightmaps().world_surface()[index],
            SIMPLE_PLATFORM_TOP_Y as i16
        );
        assert_eq!(
            column.heightmaps().motion_blocking()[index],
            SIMPLE_PLATFORM_TOP_Y as i16
        );
    }

    #[test]
    fn simple_world_generates_no_platform_outside_the_overworld() {
        let column = generate_simple_world_column(ChunkKey::new(Dimension::Nether, 0, 0), 0);
        for z in 0..SIMPLE_PLATFORM_SIZE {
            for x in 0..SIMPLE_PLATFORM_SIZE {
                for y in 0..SIMPLE_PLATFORM_TOP_Y {
                    assert_eq!(column.block_at(x, y, z).unwrap(), BlockState::AIR);
                }
            }
        }
    }
}
