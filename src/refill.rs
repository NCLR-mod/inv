//! Auto refill: when the item in the player's hand runs out, the next one
//! from the backpack takes its place.
//!
//! A builder runs a stack of planks dry, a miner wears a pickaxe down to its
//! last use, an apple eaten is the last of its stack; either way the hand goes
//! empty. Two paths answer it, because the two ways an item leaves the hand
//! do not look alike:
//!
//! - `on_use_finish` runs the moment a use completes (eating, drinking, a
//!   mod's own consumable). Vanilla hands the mod what is left in the hand -
//!   nothing for the last apple, a bowl for the last stew - and lets it
//!   replace that. When nothing is left, the replacement from the backpack is
//!   handed back in its place: instant, and the game's own write puts it in
//!   the hand.
//! - `run` looks once per server tick at the selected slot. A tool that broke
//!   mid-swing, a stack placed away to nothing, or a hand emptied by anything
//!   else leaves the slot empty between ticks; there the mod remembers what
//!   that slot held and fills it again.
//!
//! Both take the whole stack, components and all, as the player's own
//! `Inventory.setItem` would. The backpack (9 to 35) is searched first and a
//! stack from the rest of the hotbar only when it has nothing; the slot the
//! item is going into and the armour are never read for one. The donor slot
//! is emptied, never shuffled.
//!
//! Nothing is guessed: an empty hand with nothing remembered moves nothing, a
//! switch from an empty slot forgets what the last one held, and a player with
//! a screen open - sorting, trading, moving things about - is left alone
//! entirely. Creative and spectator players, whose stacks never run out, are
//! not touched.

use std::sync::{LazyLock, Mutex};

use mod_api::{
    GameMode, Hand, ItemKey, ItemStack, LivingEntityUseItemFinishEvent, PlayerRef, ServerHost,
};

/// The 27 storage slots a refill prefers.
const FIRST_SLOT: u32 = 9;
const LAST_SLOT: u32 = 35;

/// The rest of the hotbar: only looked at when the backpack has nothing left
/// of the item.
const HOTBAR_FIRST: u32 = 0;
const HOTBAR_LAST: u32 = 8;

/// The offhand, where a used item may have been.
const OFF_HAND_SLOT: u32 = 40;

/// What each player held, keyed by their UUID: the slot and its item.
static LAST_HELD: LazyLock<Mutex<Vec<(u128, u32, ItemKey)>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

/// Lock a static table, reading through a poisoned lock rather than panicking
/// on every later call: one hook panic must not break the mod for the session.
fn lock<T>(mutex: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether a refill may run. Survival yes, and also a body whose game mode the
/// host cannot report at all - the client's own player in a single-player
/// world reports none on iOS - because a stack that runs out there still wants
/// replacing. Creative and spectator are left alone: their stacks never run
/// out.
fn may_refill(host: &mut dyn ServerHost, player: PlayerRef) -> bool {
    match player.game_mode(host) {
        Some(GameMode::Survival) | None => true,
        Some(_) => false,
    }
}

/// Note what a player holds, in which slot.
fn remember(uuid: u128, slot: u32, item: ItemKey) {
    let mut held = lock(&LAST_HELD);
    match held.iter_mut().find(|entry| entry.0 == uuid) {
        Some(entry) => {
            entry.1 = slot;
            entry.2 = item;
        }
        None => held.push((uuid, slot, item)),
    }
}

/// Forget a player, on request or on their way out.
pub fn forget(uuid: u128) {
    lock(&LAST_HELD).retain(|entry| entry.0 != uuid);
}

/// The best replacement for `item` among the stacks numbered `from` to `to`,
/// the destination slot aside: for a tool, the greatest durability left; for
/// anything else, the fullest stack.
fn search(
    max_damage: Option<u32>,
    slots: &[(u32, ItemStack)],
    probe: &ItemStack,
    exclude: u32,
    from: u32,
    to: u32,
) -> Option<(u32, ItemStack)> {
    let durable = max_damage.is_some_and(|max| max > 0);
    let mut best: Option<(u32, ItemStack, u32)> = None;
    for (number, stack) in slots {
        if *number == exclude || !(from..=to).contains(number) || !stack.same_item(probe) {
            continue;
        }
        let rank = if durable {
            max_damage
                .unwrap_or(0)
                .saturating_sub(stack.damage())
        } else {
            stack.count()
        };
        if best.as_ref().is_none_or(|(_, _, top)| rank > *top) {
            best = Some((*number, stack.clone(), rank));
        }
    }
    best.map(|(number, stack, _)| (number, stack))
}

/// The backpack first, the rest of the hotbar only if it has nothing.
fn find(
    max_damage: Option<u32>,
    slots: &[(u32, ItemStack)],
    probe: &ItemStack,
    exclude: u32,
) -> Option<(u32, ItemStack)> {
    search(max_damage, slots, probe, exclude, FIRST_SLOT, LAST_SLOT)
        .or_else(|| search(max_damage, slots, probe, exclude, HOTBAR_FIRST, HOTBAR_LAST))
}

/// A use just ran its time on the server. When it left the hand empty - the
/// last apple of a stack, the last drink - the next stack from the backpack
/// goes straight into that hand, through the very slot the game is about to
/// write. A use that leaves something behind (a bowl, an empty bucket) is left
/// alone: nothing ran out.
pub fn on_use_finish(host: &mut dyn ServerHost, event: &mut LivingEntityUseItemFinishEvent<'_>) {
    if event.result.is_some() {
        return;
    }
    let Some(player) = host.players().acting_player() else {
        return;
    };
    if !may_refill(host, player) {
        return;
    }
    // No screen check: the sorter only ever rewrites the 27 storage slots
    // (9 to 35), never one of the hand's, so a refill cannot fight it, and a
    // hand emptied while a chest screen is open wants stocking too.
    let slot = match event.hand {
        Hand::Main => match player.selected_slot(host) {
            Some(slot) => slot as u32,
            None => return,
        },
        Hand::Off => OFF_HAND_SLOT,
    };
    let item = event.stack.item();
    let Some(slots) = player.inventory_slots(host) else {
        return;
    };
    let probe = ItemStack::of(item);
    let Some((donor, replacement)) = find(host.max_damage(item), &slots, &probe, slot) else {
        return;
    };
    // The replacement is what the game writes into the hand; the donor is
    // emptied only once that is decided, so a refusal leaves both as they were.
    *event.result = Some(replacement);
    let _ = player.set_inventory_slot(host, donor, None);
    remember(player.uuid(), slot, item);
}

/// The end of a server tick: one refill look per online player.
pub fn run(host: &mut dyn ServerHost) {
    let players = host.players().server_players();
    for player in players {
        refill(host, player);
    }
}

/// The refill one player: remember the held item while there is one, and put
/// a replacement in its place once it is gone.
fn refill(host: &mut dyn ServerHost, player: PlayerRef) {
    let uuid = player.uuid();
    // Creative and spectator stacks never run out; a body with no inventory
    // to read is skipped too.
    if !may_refill(host, player) {
        return;
    }
    let Some(selected) = player.selected_slot(host) else {
        return;
    };
    let selected = selected as u32;
    // No screen check here either: see `on_use_finish`. Sorting never touches
    // the hand's slots, so the two cannot collide.
    let Some(slots) = player.inventory_slots(host) else {
        return;
    };
    // What the selected slot holds now.
    let held = slots
        .iter()
        .find(|(number, _)| *number == selected)
        .map(|(_, stack)| stack.clone());
    if let Some(stack) = &held {
        remember(uuid, selected, stack.item());
        return;
    }
    // The hand is empty. Only the slot that was holding something may be
    // filled, so a switch to an empty slot is not quietly stocked.
    let recalled = lock(&LAST_HELD)
        .iter()
        .find(|entry| entry.0 == uuid)
        .map(|entry| (entry.1, entry.2));
    let Some((slot, item)) = recalled else {
        return;
    };
    // The slot that ran dry may no longer be the selected one - the player can
    // have switched away while the stack was still running out. Refill that
    // slot anyway, as long as nothing else has taken its place: the item that
    // left is the one to put back.
    if slots.iter().any(|(number, _)| *number == slot) {
        // Something new sits there now; the player filled it themselves.
        forget(uuid);
        return;
    }
    let probe = ItemStack::of(item);
    let Some((donor, replacement)) = find(host.max_damage(item), &slots, &probe, slot) else {
        // Nothing to put in its place: forget, so a stack looted later is not
        // quietly put into a hand the player may have filled themselves.
        forget(uuid);
        return;
    };
    // The replacement goes in first, then the donor is emptied: a refusal
    // (a stale body, a stack the world refuses) leaves both slots as they
    // were, and the donor is emptied only once its stack has really moved.
    if player.set_inventory_slot(host, slot, Some(replacement)).is_ok() {
        let _ = player.set_inventory_slot(host, donor, None);
        remember(uuid, slot, item);
    }
}
