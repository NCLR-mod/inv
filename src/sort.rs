//! Shared, read-only item classification for the client-side sort planner.

use mod_api::{Host, ItemKey, ItemStack};

/// The rough family an item belongs to, so like gathers with like: 0 tools and
/// equipment (it wears out or is worn), 1 blocks (it places one), 2 food and
/// drink (it is consumed), 3 whatever the look cannot place — gathered last.
/// Coarse on purpose: the id order inside each family keeps the result stable,
/// and an odd item merely lands among the last.
pub fn category(host: &dyn Host, item: ItemKey) -> u8 {
    // A carved pumpkin both places and is worn; the block side wins.
    if host.item_block(item).is_some() {
        return 1;
    }
    // Durable, wearable or a tool by component: the tools family.
    if host.max_damage(item).is_some_and(|max| max > 0)
        || host
            .item_default_component(item, "minecraft:equippable")
            .is_some()
        || host
            .item_default_component(item, "minecraft:tool")
            .is_some()
    {
        return 0;
    }
    if host
        .item_default_component(item, "minecraft:food")
        .is_some()
        || host
            .item_default_component(item, "minecraft:consumable")
            .is_some()
    {
        return 2;
    }
    3
}

/// Whether two stacks belong to one mergeable group: the same item, the same
/// damage and the same components. Enchanted or renamed tools stay their own
/// stacks; only true equals are gathered.
pub fn same_kind(a: &ItemStack, b: &ItemStack) -> bool {
    a.same_item(b) && a.same_components(b) && a.damage() == b.damage()
}
