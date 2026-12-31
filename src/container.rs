//! The container half of the client: sort the open container, and move the
//! backpack in or out of it. All three run as ordinary clicks on the local
//! player's open menu (`MenuRef::click`) — vanilla's own container clicks,
//! with vanilla's stacking, slot rules and packets. Nothing is written
//! behind the game's back, and a server that disagrees corrects as it always
//! does.
//!
//! Moving is easy: one `QuickMove` click per slot (vanilla's shift-click),
//! which merges into matching stacks and finds free slots exactly as a
//! player's fast hands would. Sorting is surgery: the container's storage
//! slots are read once, a complete click plan is built against a simulated
//! copy of them, and only a plan that provably ends with the wanted layout is
//! submitted — as one batch, and nothing at all otherwise. The plan is two
//! phases: merge partial stacks of one kind into as few stacks as possible,
//! then order the kinds by item id. One empty cursor is the only buffer, and
//! the walk is the classic cycle rotation: pick up, swap down the cycle,
//! place into the slot that started it empty. Every click is a legal vanilla
//! click, so whatever happens mid-plan, no item can ever be lost.
//!
//! The plan plays never as one giant batch but a few clicks per tick (see
//! `pump_clicks`): a big container's plan can be a hundred clicks, and one
//! hook call that plays them all would run past the engine's ~100 ms epoch
//! budget and take the whole mod group down with it.

use std::collections::VecDeque;
use std::sync::Mutex;

use mod_api::{ClientHost, Host, ItemKey, ItemStack, MenuClick, MenuRef, MenuSlotKind, MouseButton};

use super::button::{self, Action};
use super::sort::{category, same_kind};

/// Menu types whose container side is one uniform storage grid, where any
/// stack sits in any slot: chests (also double), shulker boxes, hoppers, and
/// droppers or dispensers as `generic_3x3`. Everything else (furnaces,
/// brewing stands, mod menus) may sort some other day.
pub(crate) fn sortable(menu_type: &str) -> bool {
    menu_type.starts_with("minecraft:generic_")
        || menu_type == "minecraft:shulker_box"
        || menu_type == "minecraft:hopper"
}

/// How many clicks of a queued plan one client tick may play. Small enough
/// that one hook call is always a blink of work, big enough that a full
/// chest sorts in a fraction of a second.
const CLICKS_PER_TICK: usize = 8;

/// The click plan playing out: the menu it plays on, the clicks left, and the
/// confirmation to say when the last one lands.
static QUEUE: Mutex<Option<(MenuRef, VecDeque<MenuClick>, &'static str)>> = Mutex::new(None);

/// Lock a static table, reading through a poisoned lock rather than panicking
/// on every later call.
fn lock<T>(mutex: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Run one container action on the open menu the last screen draw showed.
/// The click below refuses a menu whose screen has since gone, so a request
/// racing a closed screen changes nothing and says so.
pub fn run(host: &mut dyn ClientHost, action: Action) {
    if lock(&QUEUE).is_some() {
        // A plan is already playing; its clicks are the menu's only truth
        // right now, and a second plan against the same slots would meet it.
        button::say("上一个操作进行中");
        return;
    }
    if host
        .millis()
        .saturating_sub(button::container_seen())
        > 300
    {
        return;
    }
    let Some(menu) = button::open_menu() else {
        button::say("此界面暂不支持");
        return;
    };
    match action {
        Action::Deposit => transfer(host, menu, true),
        Action::Withdraw => transfer(host, menu, false),
        _ => sort_container(host, menu),
    }
}

/// One `QuickMove` click per filled slot: the backpack's 27 main slots into
/// the container, or the container's storage slots out into the backpack.
/// Vanilla routes and merges; whatever does not fit stays where it is.
fn transfer(host: &mut dyn ClientHost, menu: MenuRef, into_container: bool) {
    let Some(kinds) = menu.slot_kinds(host) else {
        button::say("此界面暂不支持");
        return;
    };
    let mut clicks: Vec<MenuClick> = Vec::new();
    for (index, kind) in kinds.iter().enumerate() {
        // In: the backpack's 27 main slots only (the player's own numbers 9
        // to 35). Out: the container's own storage slots. The hotbar (0 to
        // 8), the armor and the offhand never move.
        let wanted = match kind {
            MenuSlotKind::Player(number) => into_container && (9..=35).contains(number),
            MenuSlotKind::Storage => !into_container,
            _ => false,
        };
        if wanted && matches!(menu.slot(host, index), Some(Some(_))) {
            clicks.push(MenuClick::QuickMove { slot: index });
        }
    }
    if clicks.is_empty() {
        button::say(if into_container {
            "没有可存入的物品"
        } else {
            "箱子里没有物品"
        });
        return;
    }
    queue_clicks(
        menu,
        clicks,
        if into_container { "已存入" } else { "已取出" },
    );
}

/// Play a few queued clicks per tick. Each small batch is its own hook call
/// and its own vanilla click round-trip; the engine's per-call epoch budget
/// is never in danger, however long the plan is.
pub fn pump_clicks(host: &mut dyn ClientHost) {
    let mut guard = lock(&QUEUE);
    let Some((menu, clicks, done)) = guard.as_mut() else {
        return;
    };
    let batch: Vec<MenuClick> = clicks.drain(..CLICKS_PER_TICK.min(clicks.len())).collect();
    let done = *done;
    let finished = clicks.is_empty();
    let accepted = (*menu).click(host, &batch);
    if !accepted {
        *guard = None;
        button::say("操作未被接受，已中止");
    } else if finished {
        *guard = None;
        button::say(done);
    }
}

/// Hand a finished plan to the per-tick player.
fn queue_clicks(menu: MenuRef, clicks: Vec<MenuClick>, done: &'static str) {
    *lock(&QUEUE) = Some((menu, clicks.into(), done));
}

/// Sort the open container's storage slots. Only uniform grids (see
/// `sortable`), only with an empty cursor: the plan below uses the cursor as
/// its one buffer and a stack in hand has nowhere to go.
fn sort_container(host: &mut dyn ClientHost, menu: MenuRef) {
    let Some(menu_type) = button::open_menu_type() else {
        button::say("此界面暂不支持");
        return;
    };
    if !sortable(&menu_type) {
        button::say("此类容器暂不支持整理");
        return;
    }
    if matches!(menu.carried(host), Some(Some(_))) {
        button::say("手上先放下物品");
        return;
    }
    let Some(kinds) = menu.slot_kinds(host) else {
        button::say("此界面暂不支持");
        return;
    };
    let slots: Vec<usize> = kinds
        .iter()
        .enumerate()
        .filter(|(_, kind)| matches!(kind, MenuSlotKind::Storage))
        .map(|(index, _)| index)
        .collect();
    if slots.is_empty() {
        button::say("此容器暂不支持整理");
        return;
    }
    // One snapshot; the plan below is written against this copy alone.
    let mut virt: Vec<Option<ItemStack>> = Vec::with_capacity(slots.len());
    for &index in &slots {
        match menu.slot(host, index) {
            Some(stack) => virt.push(stack),
            None => {
                button::say("容器状态未知");
                return;
            }
        }
    }
    let Some(clicks) = plan(host, &slots, &mut virt) else {
        button::say("整理未能完成");
        return;
    };
    if clicks.is_empty() {
        button::say("箱子已经是整理好的");
        return;
    }
    queue_clicks(menu, clicks, "已整理箱子");
}

/// Build the whole click plan against `virt`, leaving `virt` at the wanted
/// layout. None means the plan cannot be trusted: nothing is submitted.
fn plan(
    host: &dyn Host,
    slots: &[usize],
    virt: &mut [Option<ItemStack>],
) -> Option<Vec<MenuClick>> {
    let mut clicks: Vec<MenuClick> = Vec::new();
    let mut cursor: Option<ItemStack> = None;
    let max_of = |item: ItemKey| host.max_stack_size(item).unwrap_or(64).max(1);
    // Each stack's maximum, read once: the loops below stay pure afterwards.
    let maxs: Vec<u32> = virt
        .iter()
        .map(|s| s.as_ref().map(|stack| max_of(stack.item())).unwrap_or(1))
        .collect();

    // Phase one: compact each kind into as few stacks as possible — pour a
    // kind's partial stacks into one accumulator, visiting each source stack
    // exactly once. Because no stack is ever visited twice, no pair of stacks
    // can trade items back and forth: the walk always ends. (The old "merge
    // any pair, restart" walk could ping-pong between two stacks for ever —
    // e.g. 60+20 into 64 and 16, then straight back — and the engine's epoch
    // interrupt killed the whole mod group when it did.) When the accumulator
    // fills, the source's remainder stays where it is and becomes the new
    // accumulator.
    let mut seen: Vec<ItemStack> = Vec::new();
    for i in 0..virt.len() {
        let Some(head) = virt[i].clone() else {
            continue;
        };
        if seen.iter().any(|k| same_kind(k, &head)) {
            continue;
        }
        seen.push(head.clone());
        // This kind's partial stacks, in slot order; full ones are done.
        let mine: Vec<usize> = (0..virt.len())
            .filter(|&j| {
                virt[j]
                    .as_ref()
                    .is_some_and(|s| same_kind(s, &head) && s.count() < maxs[j])
            })
            .collect();
        if mine.len() < 2 {
            continue;
        }
        let mut target = mine[0];
        for &source in &mine[1..] {
            if virt[target]
                .as_ref()
                .is_some_and(|t| t.count() >= maxs[target])
            {
                // The accumulator filled on the last pour: this source's
                // stack becomes the new one, untouched.
                target = source;
                continue;
            }
            // Pick the source up, pour it into the accumulator, and put
            // whatever did not fit right back where it came from.
            v_click(virt, &mut cursor, source, slots[source], &mut clicks, &max_of);
            v_click(virt, &mut cursor, target, slots[target], &mut clicks, &max_of);
            if cursor.is_some() {
                v_click(virt, &mut cursor, source, slots[source], &mut clicks, &max_of);
                target = source;
            }
        }
    }

    // Phase two: order the kinds by rough family first (tools, blocks, food,
    // whatever the look cannot place last - see `sort::category`), then by
    // item id inside each family, each kind in one run of slots, its stacks
    // interchangeable. Wanted layout: groups in that order, run lengths as
    // the stacks now stand.
    let mut groups: Vec<ItemStack> = Vec::new();
    let mut group_of: Vec<Option<usize>> = vec![None; virt.len()];
    for (position, stack) in virt.iter().enumerate() {
        let Some(stack) = stack else {
            continue;
        };
        group_of[position] = Some(match groups.iter().position(|g| same_kind(g, stack)) {
            Some(g) => g,
            None => {
                groups.push(stack.clone());
                groups.len() - 1
            }
        });
    }
    // The sort key (family, id, damage) is read once per group — not once
    // per comparison, which would be a host round-trip per swap.
    let mut keys: Vec<(u8, String, u32, usize)> = groups
        .iter()
        .enumerate()
        .map(|(g, stack)| {
            (
                category(host, stack.item()),
                stack.item().id(host),
                stack.damage(),
                g,
            )
        })
        .collect();
    keys.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let order: Vec<usize> = keys.iter().map(|k| k.3).collect();
    let mut wanted: Vec<Option<usize>> = vec![None; virt.len()];
    let mut at = 0;
    for &g in &order {
        for _ in 0..group_of.iter().filter(|slot| **slot == Some(g)).count() {
            wanted[at] = Some(g);
            at += 1;
        }
    }

    // The cycle rotation. `fixed` holds the positions already right; each
    // cycle starts by taking the one stack that belongs at the first wrong
    // position, then swaps down the cycle until the emptied slot takes the
    // last piece back.
    let mut fixed: Vec<bool> = group_of
        .iter()
        .zip(wanted.iter())
        .map(|(have, want)| have == want)
        .collect();
    for i in 0..virt.len() {
        if fixed[i] {
            continue;
        }
        // The stack (or emptiness) that belongs at i, taken from some other
        // wrong position. There is always one: the kinds balance over the
        // positions still wrong. The groups are read live from `virt`: earlier
        // cycles in this loop have already moved stacks around.
        let live: Vec<Option<usize>> = virt
            .iter()
            .map(|s| s.as_ref().and_then(|s| groups.iter().position(|g| same_kind(g, s))))
            .collect();
        let Some(j) = (0..virt.len()).find(|&j| !fixed[j] && live[j] == wanted[i]) else {
            return None;
        };
        if j != i {
            v_click(virt, &mut cursor, j, slots[j], &mut clicks, &max_of);
        }
        let mut t = i;
        loop {
            if virt[t].is_none() {
                if cursor.is_some() {
                    v_click(virt, &mut cursor, t, slots[t], &mut clicks, &max_of);
                }
                fixed[t] = true;
                break;
            }
            v_click(virt, &mut cursor, t, slots[t], &mut clicks, &max_of);
            fixed[t] = true;
            let held = cursor.as_ref().and_then(|stack| {
                groups.iter().position(|g| same_kind(g, stack))
            });
            let Some(next) = (0..virt.len()).find(|&k| !fixed[k] && wanted[k] == held) else {
                return None;
            };
            t = next;
        }
    }
    // Everything right, or the plan is thrown away whole.
    let settled = virt
        .iter()
        .zip(wanted.iter())
        .all(|(have, want)| match (have, want) {
            (None, None) => true,
            (Some(stack), Some(g)) => same_kind(stack, &groups[*g]),
            _ => false,
        });
    settled.then_some(clicks)
}

/// One vanilla left-click on the simulated slot `k`, emitting the real click
/// on the menu's own slot number `slots[k]`: pick up, place, merge a kind
/// into itself up to its maximum, or swap — exactly `ClickType.PICKUP` with
/// the left button.
fn v_click(
    virt: &mut [Option<ItemStack>],
    cursor: &mut Option<ItemStack>,
    k: usize,
    slot_number: usize,
    clicks: &mut Vec<MenuClick>,
    max_of: &dyn Fn(ItemKey) -> u32,
) {
    clicks.push(MenuClick::Pickup {
        slot: Some(slot_number),
        button: MouseButton::Left,
    });
    match (cursor.take(), virt[k].take()) {
        (None, stack) => *cursor = stack,
        (Some(held), None) => virt[k] = Some(held),
        (Some(held), Some(mut slot)) => {
            if same_kind(&held, &slot) {
                let room = max_of(slot.item()).saturating_sub(slot.count());
                let moved = held.count().min(room);
                if moved > 0 {
                    let _ = slot.grow(moved);
                    *cursor = held.shrink(moved); // None when it emptied
                } else {
                    *cursor = Some(held);
                }
                virt[k] = Some(slot);
            } else {
                virt[k] = Some(held);
                *cursor = Some(slot);
            }
        }
    }
}
