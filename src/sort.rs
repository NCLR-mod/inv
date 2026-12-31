//! The server half: the sort itself.
//!
//! A request names nobody but its sender — the payload context's player. The
//! server reads that player's own inventory, plans the 27 storage slots anew
//! and writes only the slots that actually change, each through
//! `PlayerRef::set_inventory_slot`, the game's own `Inventory.setItem` route:
//! the client is told by the tick's inventory sync (`ContainerSetSlot`), as
//! vanilla's `broadcastChanges` does. The hotbar, the armor and the offhand
//! are never read for change and never written.
//!
//! The order of the sorted slots gathers like with like: groups of one item,
//! damage value and component set, merged into as few stacks as the item's
//! max stack size allows, gathered by rough family first — tools and
//! equipment, then blocks, then food and drink, and whatever the look cannot
//! place gathered last — then by the canonical item id and damage inside each
//! family. No category tables, nothing to configure.

use std::sync::{LazyLock, Mutex};

use mod_api::{Host, IPayloadContext, ItemKey, ItemStack, PlayerRef, ServerHost};

/// Where the sort runs: the 27 storage slots the game numbers 9 to 35. The
/// hotbar (0 to 8), the armor (36 to 39) and the offhand (-106) are never
/// touched.
const FIRST_SLOT: u32 = 9;
const LAST_SLOT: u32 = 35;

/// The requests received and not yet run: one sort per player per tick at
/// most, no matter how fast a client presses.
static PENDING: LazyLock<Mutex<Vec<PlayerRef>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// Lock a static table, reading through a poisoned lock rather than panicking
/// on every later call: one hook panic must not break the mod for the session.
fn lock<T>(mutex: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The payload handler the server runs for every request it receives: only the
/// sending player's own inventory will be sorted. A body from a connection
/// with no player here is refused without effect.
pub fn handle_request(_asked: bool, context: &mut dyn IPayloadContext) -> Result<(), String> {
    let player = context
        .player()
        .map_err(|_| "sort: no sending player".to_owned())?;
    let mut pending = lock(&PENDING);
    if !pending.iter().any(|queued| queued.uuid() == player.uuid()) {
        pending.push(player);
    }
    Ok(())
}

/// The end of a server tick: run the queued sorts. The queue is taken out of
/// the lock, not worked on inside it: every write below may run the game's
/// hooks again, on this same thread, and one of them reaching for a lock this
/// hook still held would deadlock the world.
pub fn run(host: &mut dyn ServerHost) {
    let queued = std::mem::take(&mut *lock(&PENDING));
    for player in queued {
        sort_player(host, player);
    }
}

/// Sort one player's storage slots. A stale handle (the player left as the
/// request arrived) reads as None and is simply skipped.
fn sort_player(host: &mut dyn ServerHost, player: PlayerRef) {
    let Some(slots) = player.inventory_slots(host) else {
        return;
    };
    // What the 27 storage slots hold now. `inventory_slots` lists non-empty
    // slots only; the rest are empty and stay empty unless a merge fills them.
    let mut current: [Option<ItemStack>; 27] = std::array::from_fn(|_| None);
    for (number, stack) in slots {
        if (FIRST_SLOT..=LAST_SLOT).contains(&number) {
            current[(number - FIRST_SLOT) as usize] = Some(stack);
        }
    }
    let Some(planned) = plan(host, &current) else {
        return;
    };
    // Write only what changed. All non-empty targets go first, empty clears
    // last: a refused write (for example a mod's larger stack limit that the
    // engine still rejects at this boundary) must never be followed by a
    // clear that would drop the items it was meant to move. If any write is
    // refused, put every slot already written back and leave the inventory
    // exactly as it was.
    let mut written: Vec<usize> = Vec::new();
    let mut refused = false;
    let order = (0..planned.len())
        .filter(|&index| planned[index].is_some())
        .chain((0..planned.len()).filter(|&index| planned[index].is_none()));
    for index in order {
        if planned[index] == current[index] {
            continue;
        }
        match player.set_inventory_slot(host, FIRST_SLOT + index as u32, planned[index].clone()) {
            Ok(()) => written.push(index),
            Err(_) => {
                refused = true;
                break;
            }
        }
    }
    if refused {
        for index in written.into_iter().rev() {
            let _ = player.set_inventory_slot(host, FIRST_SLOT + index as u32, current[index].clone());
        }
    }
}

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

/// The planned layout of the 27 storage slots: every group of stacks that
/// share an item, a damage value and their components merged to as few stacks
/// as the item's max stack size allows, the groups ordered by canonical item
/// id and then damage, the tail left empty. None only if planning itself
/// cannot say — never for an empty inventory, which plans all-empty.
fn plan(host: &dyn ServerHost, current: &[Option<ItemStack>; 27]) -> Option<[Option<ItemStack>; 27]> {
    // One group per (item, damage, components) triple, in first-seen order.
    let mut groups: Vec<Vec<ItemStack>> = Vec::new();
    for stack in current.iter().flatten() {
        match groups
            .iter_mut()
            .find(|group| same_kind(&group[0], stack))
        {
            Some(group) => group.push(stack.clone()),
            None => groups.push(vec![stack.clone()]),
        }
    }
    // Order by rough family first, then canonical item id, then damage; merge
    // each group into full stacks first, the remainder last.
    let mut keyed: Vec<(u8, String, u32, Vec<ItemStack>)> = Vec::new();
    for group in groups {
        let head = group[0].clone();
        let rank = category(host, head.item());
        let key = head.item().id(host);
        let damage = head.damage();
        keyed.push((rank, key, damage, group));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));

    let mut out: [Option<ItemStack>; 27] = std::array::from_fn(|_| None);
    let mut at = 0usize;
    for (_, _, _, group) in keyed {
        let head = group[0].clone();
        let max = host
            .max_stack_size(head.item())
            .unwrap_or(64)
            .max(1);
        let total: u32 = group.iter().map(|stack| stack.count()).sum();
        let mut left = total;
        while left > 0 {
            if at >= out.len() {
                // Merging never grows the stack count, so this cannot happen;
                // if it somehow did, no write must follow. Plan nothing.
                return None;
            }
            let take = left.min(max);
            let mut stack = head.clone();
            if stack.set_count(take).is_err() {
                // A stack that will not hold the count (a mod's odd limit):
                // rather than drop items, plan nothing and write nothing.
                return None;
            }
            out[at] = Some(stack);
            at += 1;
            left -= take;
        }
    }
    Some(out)
}

/// Whether two stacks belong to one mergeable group: the same item, the same
/// damage and the same components. Enchanted or renamed tools stay their own
/// stacks; only true equals are gathered.
pub fn same_kind(a: &ItemStack, b: &ItemStack) -> bool {
    a.same_item(b) && a.same_components(b) && a.damage() == b.damage()
}
