//! The client-side sorter: sort the open container or backpack, and move the
//! backpack in or out of it. All four actions run as ordinary clicks on the local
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
//! queued, and nothing at all otherwise. The plan is two
//! phases: merge partial stacks of one kind into as few stacks as possible,
//! then order the kinds by item id. One empty cursor is the only buffer, and
//! the walk is the classic cycle rotation: pick up, swap down the cycle,
//! place into the slot that started it empty. Slot and cursor checks stop stale
//! plans; the actual server still determines the result of every click.
//!
//! The plan plays one click per tick (see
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

/// A planned sorting click records the exact state it expects and produces.
struct Check {
    slot: usize,
    stack: Option<ItemStack>,
    cursor: Option<ItemStack>,
}

impl Check {
    fn matches(&self, host: &dyn ClientHost, menu: MenuRef) -> bool {
        menu.slot(host, self.slot).is_some_and(|stack| stack == self.stack)
            && menu.carried(host).is_some_and(|stack| stack == self.cursor)
    }
}

struct Step {
    click: MenuClick,
    before: Option<Check>,
    after: Option<Check>,
}

struct PendingCheck {
    before: Check,
    after: Check,
    sent_at: u64,
}

struct ClickQueue {
    menu: MenuRef,
    clicks: VecDeque<Step>,
    verify: Option<PendingCheck>,
    done: &'static str,
}

static QUEUE: Mutex<Option<ClickQueue>> = Mutex::new(None);

fn lock<T>(mutex: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn reset() {
    *lock(&QUEUE) = None;
}

/// Use the real active menu, including a player's inventory on remote servers.
pub fn run(host: &mut dyn ClientHost, action: Action) {
    if lock(&QUEUE).is_some() {
        button::say("上一个操作进行中");
        return;
    }
    if host.observed_screen_id().is_none() || button::open_menu().is_none()
        || host.millis().saturating_sub(button::inventory_seen()) > 300
    {
        return;
    }
    let Some(menu) = host.local_player().and_then(|p| p.container_menu(host)) else {
        button::say("此界面暂不支持");
        return;
    };
    if !matches!(menu.carried(host), Some(None)) {
        button::say("请先放下手上的物品");
        return;
    }
    match action {
        Action::SortBackpack => sort_menu(host, menu, false),
        Action::SortContainer => sort_menu(host, menu, true),
        Action::Deposit => transfer(host, menu, true),
        Action::Withdraw => transfer(host, menu, false),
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
    let mut clicks: Vec<Step> = Vec::new();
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
            clicks.push(Step {
                click: MenuClick::QuickMove { slot: index },
                before: None,
                after: None,
            });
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

/// One vanilla click per client tick. Check the prior click and the next
/// expected cursor/slot state before continuing, so server corrections do not
/// cause a stale plan to act on unrelated stacks.
pub fn pump_clicks(host: &mut dyn ClientHost) {
    let Some(mut queue) = lock(&QUEUE).take() else { return };
    if host.observed_screen_id().is_none() || button::open_menu().is_none()
        || host.millis().saturating_sub(button::inventory_seen()) > 300
    {
        return;
    }
    if let Some(check) = queue.verify.take() {
        if !check.after.matches(host, queue.menu) {
            // Some clients apply a remote menu update only after the server
            // replies. Wait for a still-unchanged slot/cursor without sending
            // a second click; never retry a mutation against unknown state.
            if check.before.matches(host, queue.menu)
                && host.millis().saturating_sub(check.sent_at) < 600
            {
                queue.verify = Some(check);
                *lock(&QUEUE) = Some(queue);
                return;
            }
            button::say("物品状态发生变化，已中止；请放下鼠标上的物品");
            return;
        }
    }
    let Some(step) = queue.clicks.pop_front() else {
        if matches!(queue.menu.carried(host), Some(None)) {
            button::say(queue.done);
        } else {
            button::say("物品状态发生变化，请检查物品栏");
        }
        return;
    };
    if step.before.as_ref().is_some_and(|check| !check.matches(host, queue.menu))
        || (step.before.is_none() && !matches!(queue.menu.carried(host), Some(None)))
    {
        button::say("物品状态发生变化，已中止；请放下鼠标上的物品");
        return;
    }
    if !queue.menu.click(host, &[step.click]) {
        button::say("服务器未接受操作，已中止");
        return;
    }
    queue.verify = match (step.before, step.after) {
        (Some(before), Some(after)) => Some(PendingCheck { before, after, sent_at: host.millis() }),
        _ => None,
    };
    *lock(&QUEUE) = Some(queue);
}

fn queue_clicks(menu: MenuRef, clicks: Vec<Step>, done: &'static str) {
    *lock(&QUEUE) = Some(ClickQueue { menu, clicks: clicks.into(), verify: None, done });
}

/// Read only the 27 storage slots (not the quickbar, armor or offhand).
/// The menu's actual slot mapping matters: chest and player menu indices differ.
fn backpack_slots(kinds: &[MenuSlotKind]) -> Option<Vec<usize>> {
    let mut slots = [None; 27];
    for (index, kind) in kinds.iter().enumerate() {
        if let MenuSlotKind::Player(number) = kind {
            if (9..=35).contains(number) {
                let target = &mut slots[(*number - 9) as usize];
                if target.replace(index).is_some() {
                    return None;
                }
            }
        }
    }
    slots.into_iter().collect()
}

fn snapshot(host: &dyn ClientHost, menu: MenuRef, slots: &[usize]) -> Option<Vec<Option<ItemStack>>> {
    slots.iter().map(|&index| menu.slot(host, index)).collect()
}

/// The box button retains its original behaviour: sort both grids. Their
/// disjoint slot mappings share one click queue and each plan ends cursor-empty.
fn sort_menu(host: &mut dyn ClientHost, menu: MenuRef, include_container: bool) {
    if include_container && !button::open_menu_type().is_some_and(|kind| sortable(&kind)) {
        button::say("此类容器暂不支持整理");
        return;
    }
    let Some(kinds) = menu.slot_kinds(host) else {
        button::say("此界面暂不支持");
        return;
    };
    let Some(player_slots) = backpack_slots(&kinds) else {
        button::say("无法识别完整的背包存储格");
        return;
    };
    let mut grids = vec![player_slots];
    if include_container {
        let storage: Vec<_> = kinds.iter().enumerate()
            .filter_map(|(index, kind)| matches!(kind, MenuSlotKind::Storage).then_some(index))
            .collect();
        if storage.is_empty() {
            button::say("此容器暂不支持整理");
            return;
        }
        grids.push(storage);
    }
    let mut all = Vec::new();
    for slots in grids {
        let Some(mut virt) = snapshot(host, menu, &slots) else {
            button::say("容器状态未知");
            return;
        };
        let Some(clicks) = plan(host, &slots, &mut virt) else {
            button::say("整理未能完成");
            return;
        };
        all.extend(clicks);
    }
    if all.is_empty() {
        button::say("已经整理好了");
        return;
    }
    queue_clicks(menu, all, if include_container { "已整理背包与箱子" } else { "已整理背包" });
}

/// Build the whole click plan against `virt`, leaving `virt` at the wanted
/// layout. None means the plan cannot be trusted: nothing is submitted.
fn plan(
    host: &dyn Host,
    slots: &[usize],
    virt: &mut [Option<ItemStack>],
) -> Option<Vec<Step>> {
    let original = virt.to_vec();
    let mut clicks: Vec<Step> = Vec::new();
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
            v_click(virt, &mut cursor, source, slots[source], &mut clicks, &max_of)?;
            v_click(virt, &mut cursor, target, slots[target], &mut clicks, &max_of)?;
            if cursor.is_some() {
                v_click(virt, &mut cursor, source, slots[source], &mut clicks, &max_of)?;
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
            v_click(virt, &mut cursor, j, slots[j], &mut clicks, &max_of)?;
        }
        let mut t = i;
        loop {
            if virt[t].is_none() {
                if cursor.is_some() {
                    v_click(virt, &mut cursor, t, slots[t], &mut clicks, &max_of)?;
                }
                fixed[t] = true;
                break;
            }
            v_click(virt, &mut cursor, t, slots[t], &mut clicks, &max_of)?;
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
    (settled && cursor.is_none() && conserved(&original, virt)).then_some(clicks)
}

/// Check each distinct item/component group survives the simulated plan.
fn conserved(before: &[Option<ItemStack>], after: &[Option<ItemStack>]) -> bool {
    before.iter().flatten().all(|item| {
        let sum = |slots: &[Option<ItemStack>]| -> u64 {
            slots.iter().flatten().filter(|s| same_kind(s, item)).map(|s| u64::from(s.count())).sum()
        };
        sum(before) == sum(after)
    }) && after.iter().flatten().all(|item| {
        before.iter().flatten().any(|s| same_kind(s, item))
    })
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
    clicks: &mut Vec<Step>,
    max_of: &dyn Fn(ItemKey) -> u32,
) -> Option<()> {
    let before = Check { slot: slot_number, stack: virt[k].clone(), cursor: cursor.clone() };
    match (cursor.take(), virt[k].take()) {
        (None, stack) => *cursor = stack,
        (Some(held), None) => virt[k] = Some(held),
        (Some(held), Some(mut slot)) => {
            if same_kind(&held, &slot) {
                let room = max_of(slot.item()).saturating_sub(slot.count());
                let moved = held.count().min(room);
                if moved > 0 {
                    slot.set_count(slot.count().checked_add(moved)?).ok()?;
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
    let after = Check { slot: slot_number, stack: virt[k].clone(), cursor: cursor.clone() };
    clicks.push(Step {
        click: MenuClick::Pickup { slot: Some(slot_number), button: MouseButton::Left },
        before: Some(before),
        after: Some(after),
    });
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_backpack_by_player_slot_not_container_index() {
        let mut kinds = vec![MenuSlotKind::Storage];
        kinds.extend((9..=35).rev().map(MenuSlotKind::Player));
        kinds.push(MenuSlotKind::Player(0));
        let slots = backpack_slots(&kinds).unwrap();
        assert_eq!(slots, (1..=27).rev().collect::<Vec<_>>());
        assert!(!slots.contains(&0));
        assert!(!slots.contains(&28));
    }

    #[test]
    fn rejects_incomplete_or_duplicate_backpack_mapping() {
        let mut kinds: Vec<_> = (9..=34).map(MenuSlotKind::Player).collect();
        assert!(backpack_slots(&kinds).is_none());
        kinds.push(MenuSlotKind::Player(35));
        assert!(backpack_slots(&kinds).is_some());
        kinds.push(MenuSlotKind::Player(9));
        assert!(backpack_slots(&kinds).is_none());
    }
}
