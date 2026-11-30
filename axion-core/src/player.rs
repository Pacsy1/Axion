//! In-memory player, inventory and entity state for the play state.
//!
//! These types deliberately contain no packet encoding. `axion-protocol` owns
//! the 26.3 wire layout, while this module keeps authoritative server state in
//! plain Rust data structures. Nothing here spawns threads or uses crates.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Mutex;

/// Number of main-hand hotbar and storage slots.
pub const MAIN_SLOTS: usize = 36;
/// Index of the offhand slot in [`PlayerInventory`].
pub const OFFHAND_SLOT: usize = MAIN_SLOTS;
/// Total tracked slots, including the offhand.
pub const TOTAL_SLOTS: usize = MAIN_SLOTS + 1;

/// One Minecraft item stack; `count == 0` represents an empty slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemStack {
    /// Vanilla item registry id.
    pub item_id: i32,
    /// Stack size in `1..=64`; zero only for empty stacks.
    pub count: u8,
    /// Raw NBT component payload for the slot, if any.
    pub components: Option<Vec<u8>>,
}

impl ItemStack {
    /// Creates an empty stack.
    pub const fn empty() -> Self {
        Self {
            item_id: 0,
            count: 0,
            components: None,
        }
    }

    /// Creates a stack with `count` items.
    pub const fn new(item_id: i32, count: u8) -> Self {
        Self {
            item_id,
            count,
            components: None,
        }
    }

    /// Whether this stack occupies a slot.
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Returns a validation error for impossible stack data.
    pub fn validate(&self) -> Result<(), String> {
        if self.is_empty() {
            if self.components.is_some() {
                return Err("empty stack cannot carry components".to_owned());
            }
            return Ok(());
        }
        if self.count > 64 {
            return Err(format!("stack count {} exceeds 64", self.count));
        }
        if self.item_id < 0 {
            return Err("item id cannot be negative".to_owned());
        }
        Ok(())
    }
}

/// Player inventory state: 36 main slots, one offhand slot, and held slot index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayerInventory {
    slots: Vec<ItemStack>,
    held_slot: u8,
}

impl Default for PlayerInventory {
    fn default() -> Self {
        Self {
            slots: vec![ItemStack::empty(); TOTAL_SLOTS],
            held_slot: 0,
        }
    }
}

impl PlayerInventory {
    /// Returns the stack in `slot`, or `None` for an out-of-range slot.
    pub fn get(&self, slot: usize) -> Option<&ItemStack> {
        self.slots.get(slot)
    }

    /// Replaces the stack in `slot`, returning the previous one.
    pub fn set(&mut self, slot: usize, stack: ItemStack) -> Result<ItemStack, String> {
        if slot >= TOTAL_SLOTS {
            return Err(format!("inventory slot {slot} is out of range"));
        }
        stack.validate()?;
        Ok(std::mem::replace(&mut self.slots[slot], stack))
    }

    /// Currently selected hotbar slot in `0..=8`.
    pub const fn held_slot(&self) -> u8 {
        self.held_slot
    }

    /// Selects a hotbar slot in `0..=8`.
    pub fn set_held_slot(&mut self, slot: u8) -> Result<(), String> {
        if slot >= 9 {
            return Err(format!("held slot {slot} is outside the hotbar"));
        }
        self.held_slot = slot;
        Ok(())
    }

    /// Returns the held stack.
    pub fn held_stack(&self) -> &ItemStack {
        &self.slots[self.held_slot as usize]
    }

    /// Removes up to `count` items from `slot`, returning the removed stack.
    pub fn take(&mut self, slot: usize, count: u8) -> Result<ItemStack, String> {
        let current = self
            .get(slot)
            .cloned()
            .ok_or_else(|| format!("inventory slot {slot} is out of range"))?;
        if current.is_empty() {
            return Ok(ItemStack::empty());
        }
        let taken = count.min(current.count);
        let mut removed = ItemStack::new(current.item_id, taken);
        removed.components = current.components.clone();
        let mut remaining = current;
        remaining.count -= taken;
        if remaining.count == 0 {
            remaining.components = None;
        }
        self.slots[slot] = remaining;
        Ok(removed)
    }

    /// Returns all slots for serialization.
    pub fn slots(&self) -> &[ItemStack] {
        &self.slots
    }

    /// Validates every slot and the held slot index.
    pub fn validate(&self) -> Result<(), String> {
        for (index, stack) in self.slots.iter().enumerate() {
            stack
                .validate()
                .map_err(|error| format!("slot {index}: {error}"))?;
        }
        if self.held_slot >= 9 {
            return Err(format!(
                "held slot {} is outside the hotbar",
                self.held_slot
            ));
        }
        Ok(())
    }
}

/// Entity type key backed by the vendored `minecraft:entity_type` registry.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EntityKind(String);

impl EntityKind {
    /// Player entity type key.
    pub const PLAYER: &str = "minecraft:player";
    /// Fallback key for unknown entities.
    pub const UNKNOWN: &str = "minecraft:unknown";

    /// Creates an entity kind from a namespaced key.
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    /// Borrows the namespaced key.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Server-side entity record.
#[derive(Clone, Debug, PartialEq)]
pub struct Entity {
    /// Entity id used by spawn and movement packets.
    pub id: i32,
    /// Entity registry kind.
    pub kind: EntityKind,
    /// Optional profile UUID for players.
    pub uuid: Option<[u8; 16]>,
    /// Last known position `(x, y, z)`.
    pub position: (f64, f64, f64),
}

/// Allocates unique positive entity ids and tracks live entities.
#[derive(Debug)]
pub struct EntityRegistry {
    entities: Mutex<HashMap<i32, Entity>>,
    next_id: AtomicI32,
}

impl Default for EntityRegistry {
    fn default() -> Self {
        Self::with_next_id(1)
    }
}

impl EntityRegistry {
    /// Creates a registry whose next id is `next_id`.
    pub fn with_next_id(next_id: i32) -> Self {
        Self {
            entities: Mutex::new(HashMap::new()),
            next_id: AtomicI32::new(next_id),
        }
    }

    fn allocate(&self) -> Result<i32, String> {
        loop {
            let current = self.next_id.load(Ordering::Relaxed);
            if current <= 0 {
                return Err("entity id space exhausted".to_owned());
            }
            let next = if current == i32::MAX { 0 } else { current + 1 };
            if self
                .next_id
                .compare_exchange(current, next, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                return Ok(current);
            }
        }
    }

    /// Spawns an entity and returns its allocated id.
    pub fn spawn(
        &self,
        kind: EntityKind,
        uuid: Option<[u8; 16]>,
        position: (f64, f64, f64),
    ) -> Result<i32, String> {
        if !is_finite_position(position) {
            return Err("entity position must be finite".to_owned());
        }
        let mut entities = self.entities.lock_guard();
        let id = self.allocate()?;
        entities.insert(
            id,
            Entity {
                id,
                kind,
                uuid,
                position,
            },
        );
        Ok(id)
    }

    /// Removes an entity, returning it if it existed.
    pub fn remove(&self, id: i32) -> Option<Entity> {
        self.entities.lock_guard().remove(&id)
    }

    /// Looks up an entity by id.
    pub fn get(&self, id: i32) -> Option<Entity> {
        self.entities.lock_guard().get(&id).cloned()
    }

    /// Returns all live entities of `kind`, sorted by id.
    pub fn by_kind(&self, kind: &EntityKind) -> Vec<Entity> {
        let mut entities: Vec<Entity> = self
            .entities
            .lock_guard()
            .values()
            .filter(|entity| entity.kind == *kind)
            .cloned()
            .collect();
        entities.sort_by_key(|entity| entity.id);
        entities
    }

    /// Number of live entities.
    pub fn len(&self) -> usize {
        self.entities.lock_guard().len()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Updates an entity position, rejecting non-finite coordinates.
    pub fn set_position(&self, id: i32, position: (f64, f64, f64)) -> Result<(), String> {
        if !is_finite_position(position) {
            return Err("entity position must be finite".to_owned());
        }
        let mut entities = self.entities.lock_guard();
        let entity = entities
            .get_mut(&id)
            .ok_or_else(|| format!("entity {id} does not exist"))?;
        entity.position = position;
        Ok(())
    }
}

/// Internal mutex-like helper kept private so the public API stays simple.
trait LockGuard<T> {
    fn lock_guard(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T> LockGuard<T> for std::sync::Mutex<T> {
    fn lock_guard(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// Player gamemode mirrored from the 26.3 clientbound gamemode values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GameMode {
    /// Survival mode.
    Survival,
    /// Creative mode.
    Creative,
    /// Adventure mode.
    Adventure,
    /// Spectator mode.
    Spectator,
}

/// Authoritative player health and position state.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerState {
    /// Current health in `0.0..=20.0`.
    pub health: f32,
    /// Food level in `0..=20`.
    pub food: i32,
    /// Saturation level.
    pub saturation: f32,
    /// Current gamemode.
    pub gamemode: GameMode,
    /// Last validated position `(x, y, z, yaw, pitch)`.
    pub position: (f64, f64, f64, f32, f32),
}

impl Default for PlayerState {
    fn default() -> Self {
        Self {
            health: 20.0,
            food: 20,
            saturation: 5.0,
            gamemode: GameMode::Survival,
            position: (0.5, 64.0, 0.5, 0.0, 0.0),
        }
    }
}

impl PlayerState {
    /// Applies damage, returning `true` when the player died.
    pub fn damage(&mut self, amount: f32) -> bool {
        if !amount.is_finite() || amount <= 0.0 {
            return false;
        }
        self.health = (self.health - amount).max(0.0);
        self.health == 0.0
    }

    /// Heals the player without exceeding the maximum health.
    pub fn heal(&mut self, amount: f32) {
        if amount.is_finite() && amount > 0.0 {
            self.health = (self.health + amount).min(20.0);
        }
    }

    /// Restores the default respawn state.
    pub fn respawn(&mut self) {
        let position = self.position;
        *self = Self::default();
        self.position = position;
    }

    /// Validates and stores a movement update, normalising yaw and pitch.
    pub fn update_position(
        &mut self,
        x: f64,
        y: f64,
        z: f64,
        yaw: f32,
        pitch: f32,
    ) -> Result<(), String> {
        if !is_finite_position((x, y, z)) || !yaw.is_finite() || !pitch.is_finite() {
            return Err("movement contained a non-finite value".to_owned());
        }
        self.position = (x, y, z, normalize_yaw(yaw), pitch.clamp(-90.0, 90.0));
        Ok(())
    }
}

/// Whether all three coordinates are finite.
pub fn is_finite_position(position: (f64, f64, f64)) -> bool {
    position.0.is_finite() && position.1.is_finite() && position.2.is_finite()
}

/// Normalises a yaw value to `(-180.0, 180.0]`.
pub fn normalize_yaw(yaw: f32) -> f32 {
    if !yaw.is_finite() {
        return 0.0;
    }
    let mut wrapped = yaw % 360.0;
    if wrapped <= -180.0 {
        wrapped += 360.0;
    } else if wrapped > 180.0 {
        wrapped -= 360.0;
    }
    wrapped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_basics_and_bounds() {
        let mut inventory = PlayerInventory::default();
        assert_eq!(inventory.slots().len(), TOTAL_SLOTS);
        assert!(inventory.held_stack().is_empty());
        assert!(inventory.set(TOTAL_SLOTS, ItemStack::new(1, 1)).is_err());
        assert!(inventory.set(0, ItemStack::new(1, 65)).is_err());

        inventory.set(0, ItemStack::new(1, 10)).unwrap();
        let removed = inventory.take(0, 4).unwrap();
        assert_eq!(removed.count, 4);
        assert_eq!(inventory.get(0).unwrap().count, 6);
        assert!(inventory.set_held_slot(8).is_ok());
        assert!(inventory.set_held_slot(9).is_err());
        assert!(inventory.validate().is_ok());
    }

    #[test]
    fn entity_registry_rejects_exhaustion_and_missing_ids() {
        let registry = EntityRegistry::with_next_id(i32::MAX);
        assert!(registry
            .spawn(EntityKind::new(EntityKind::PLAYER), None, (0.0, 64.0, 0.0))
            .is_ok());
        assert!(registry
            .spawn(EntityKind::new(EntityKind::PLAYER), None, (0.0, 64.0, 0.0))
            .is_err());
        let players = EntityKind::new(EntityKind::PLAYER);
        assert_eq!(registry.by_kind(&players).len(), 1);
        assert_eq!(registry.by_kind(&players)[0].id, i32::MAX);
        assert!(registry.get(i32::MAX).is_some());
        assert!(registry.remove(i32::MAX).is_some());
        assert!(registry.by_kind(&players).is_empty());
        assert!(registry.is_empty());
        assert!(registry.set_position(7, (1.0, 2.0, 3.0)).is_err());
        assert!(registry
            .spawn(
                EntityKind::new(EntityKind::UNKNOWN),
                None,
                (f64::NAN, 0.0, 0.0)
            )
            .is_err());
    }

    #[test]
    fn player_state_handles_damage_and_movement() {
        let mut player = PlayerState::default();
        assert!(!player.damage(5.0));
        assert_eq!(player.health, 15.0);
        player.heal(100.0);
        assert_eq!(player.health, 20.0);
        assert!(player.damage(20.0));
        assert_eq!(player.health, 0.0);
        player.respawn();
        assert_eq!(player.health, 20.0);

        assert!(player.update_position(1.0, 64.0, 2.0, 190.0, 100.0).is_ok());
        assert_eq!(player.position.3, -170.0);
        assert_eq!(player.position.4, 90.0);
        assert!(player
            .update_position(f64::INFINITY, 0.0, 0.0, 0.0, 0.0)
            .is_err());
    }
}
