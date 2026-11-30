//! Bit-exact port of vanilla Minecraft 26.3 world generation.
//!
//! Every module mirrors the corresponding vanilla class and is verified
//! against values printed by Mojang's own 26.3 code. The engine depends only on
//! `axion-data` (the build-time extracted vanilla data); `axion-worldgen`
//! adapts its output to Axion's chunk types.
//!
//! Floating-point code keeps Java's operand types and evaluation order: 26.3
//! samples noise and density functions in 32-bit floats, and any reordering
//! changes rounding and therefore terrain.

pub mod md5;
pub mod noise;
pub mod random;
