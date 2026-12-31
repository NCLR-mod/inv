//! The client half: the triggers, the buttons, and one queued request.
//!
//! The buttons are the game's own (`widget_button`), drawn in a row on the
//! window's empty strip just above the backpack's first row, clear of every
//! slot and word: on the player's own inventory the one sort, marked `Z`, and
//! over a box three — sort the box, put in, take out, the last two marked
//! with an up and a down arrow. The arrows of the two screens face opposite
//! ways because the box's are the ones that move something. No other
//! container screen — furnace, anvil, crafting table — gets any button at
//! all. R on a keyboard always sorts the backpack. Every press ends in one
//! queued `Action`, run by the next
//! client tick: the backpack sort travels to the server as one typed payload,
//! the container actions run here as clicks (see `container`).
//!
//! Touches on a button are cancelled so the game's own touch controls never
//! answer them; a press is cooled down so a held key or a double tap sends
//! one request, not a stream.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use mod_api::{
    ClientHost, DrawContext, Flow, GuiRenderPostEvent, MenuRef, MenuSlotKind,
    ScreenKeyPressedPreEvent, ScreenMouseButtonPressedPreEvent, ScreenRenderPostEvent, SoundPlay,
    Text, ToServer, TouchInputEvent,
};
use mod_api::text::TextContent;

/// The client->server channel carrying a backpack-sort request.
pub const SORT_CHANNEL: &str = "inv:sort_req";

/// The vanilla key name of R (`Screen.keyPressed`'s own naming).
const KEY_R: &str = "key.keyboard.r";

/// A menu whose screen has a text box of its own: typing R there must stay
/// typing. Anvil rename is the only one among the inventory-class screens.
const TEXT_BOX_MENUS: &[&str] = &["minecraft:anvil"];

/// 一颗按钮的边长（GUI 像素），正方形：原版按钮的九宫格边框只有 3 像素，
/// 14×14 是两排物品格之间那条空带（13 像素）容得下的最大方块 —— 再高就会
/// 压到容器最后一排的格子上去。
const BTN_W: f32 = 14.0;
const BTN_H: f32 = 14.0;
/// The air between two buttons, and between the row and the window's corner.
const BTN_GAP: f32 = 2.0;
const BTN_EDGE: f32 = 3.0;

/// The player's number of the backpack's first cell: slot 9 is the top left
/// of the 27, and the buttons hang just above the row it opens.
const BACKPACK_ROW: u32 = 9;

/// The least time between two requests, in milliseconds.
const COOLDOWN_MS: u64 = 250;

/// How long a confirmation line stays, in milliseconds.
const TOAST_MS: u64 = 1200;

/// What a press asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    SortBackpack,
    SortContainer,
    Deposit,
    Withdraw,
}

/// One drawn button and what it asks for.
struct Btn {
    rect: [f32; 4],
    action: Action,
}

/// A request queued by a screen hook or R, waiting for the next client tick.
static PENDING: Mutex<Option<Action>> = Mutex::new(None);

/// `millis` of the last request actually run, for the cooldown.
static LAST_SENT: AtomicU64 = AtomicU64::new(0);

/// `millis` of the last inventory screen drawn: a touch is only ours while a
/// screen is actually over the world.
static SCREEN_SEEN: AtomicU64 = AtomicU64::new(0);

/// `millis` of the last inventory screen that showed a container: the
/// container actions only run while one is (still) up.
static CONTAINER_SEEN: AtomicU64 = AtomicU64::new(0);

/// The drawn buttons of the current screen, empty when none is up.
static BUTTONS: LazyLock<Mutex<Vec<Btn>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// The open menu the last container screen showed. The click that uses it
/// later refuses it on its own once the menu is stale or shut.
static OPEN_MENU: Mutex<Option<MenuRef>> = Mutex::new(None);

/// The open menu's type id (`minecraft:generic_9x3`...), for the sort gate.
static MENU_TYPE: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));

/// The GUI's size in GUI pixels, learned from the drawing context: what turns
/// a touch's 0..1 point into GUI pixels.
static GUI_SIZE: LazyLock<Mutex<[f32; 2]>> = LazyLock::new(|| Mutex::new([0.0; 2]));

/// The confirmation line and when it ends, both from `millis`.
static TOAST: LazyLock<Mutex<Option<(u64, &'static str)>>> = LazyLock::new(|| Mutex::new(None));

/// The channel's sender, saved once at registration for the client hooks.
static SENDER: Mutex<Option<ToServer<bool>>> = Mutex::new(None);

/// Lock a static table, reading through a poisoned lock rather than panicking
/// on every later call: one hook panic must not break the mod for the session.
fn lock<T>(mutex: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Save the channel's sender at registration.
pub fn install(sender: ToServer<bool>) {
    *lock(&SENDER) = Some(sender);
}

/// Show `msg` as the confirmation line for a while.
pub fn say(msg: &'static str) {
    let now = LAST_SENT.load(Ordering::Relaxed);
    *lock(&TOAST) = Some((now + TOAST_MS, msg));
}

/// `millis` of the last container screen drawn.
pub fn container_seen() -> u64 {
    CONTAINER_SEEN.load(Ordering::Relaxed)
}

/// The open menu the last container screen showed.
pub fn open_menu() -> Option<MenuRef> {
    *lock(&OPEN_MENU)
}

/// The open menu's type id, as the screen reported it.
pub fn open_menu_type() -> Option<String> {
    lock(&MENU_TYPE).clone()
}

/// Whether `(x, y)` lies in the `[x, y, w, h]` rect — one pixel generous on
/// every side, so a thumb's edge still counts as a tap.
fn hit(rect: [f32; 4], point: [f32; 2]) -> bool {
    rect[2] > 0.0
        && rect[3] > 0.0
        && point[0] >= rect[0] - 1.0
        && point[0] <= rect[0] + rect[2] + 1.0
        && point[1] >= rect[1] - 1.0
        && point[1] <= rect[1] + rect[3] + 1.0
}

/// Queue an action for the next client tick.
fn queue(action: Action) {
    *lock(&PENDING) = Some(action);
}

/// A press's answer in the ear: vanilla's own button click, the same one the
/// game's buttons make.
fn click(host: &dyn ClientHost) {
    host.play_local_sound(&SoundPlay::ui("minecraft:ui.button.click"), 0);
}

/// R went down over a screen: sort the backpack, let everything else (chat,
/// options, the anvil's rename box) type in peace.
pub fn on_key(host: &dyn ClientHost, event: &mut ScreenKeyPressedPreEvent<'_>) -> Flow {
    if event.repeat || event.key != KEY_R || event.screen.id != "inventory" {
        return Flow::Continue;
    }
    if event
        .screen
        .menu
        .is_some_and(|menu| TEXT_BOX_MENUS.contains(&menu))
    {
        return Flow::Continue;
    }
    let _ = host;
    click(host);
    queue(Action::SortBackpack);
    // The press goes no further: vanilla binds nothing to R here, and a key
    // that starts something cannot also type.
    Flow::Cancel
}

/// A mouse button went down over a screen: the left one on a button asks.
pub fn on_mouse(host: &dyn ClientHost, event: &mut ScreenMouseButtonPressedPreEvent<'_>) -> Flow {
    if event.button != 0 || event.screen.id != "inventory" {
        return Flow::Continue;
    }
    let _ = host;
    for btn in lock(&BUTTONS).iter() {
        if hit(btn.rect, event.screen.mouse) {
            click(host);
            queue(btn.action);
            // The click goes no further: no slot under the button answers it.
            return Flow::Cancel;
        }
    }
    Flow::Continue
}

/// A finger landed: the tap a mouse press never became asks too. The finger
/// is taken so the game's own touch controls ignore it for the whole gesture.
pub fn on_touch(host: &mut dyn ClientHost, event: &mut TouchInputEvent) -> Flow {
    if event.phase != 0 || !host.playing() {
        return Flow::Continue;
    }
    // Only over a screen that is actually up now: the buttons' rects outlive
    // the screen that drew them, and must not answer taps elsewhere.
    if host
        .millis()
        .saturating_sub(SCREEN_SEEN.load(Ordering::Relaxed))
        > 200
    {
        return Flow::Continue;
    }
    let gui = *lock(&GUI_SIZE);
    if gui[0] <= 0.0 || gui[1] <= 0.0 {
        return Flow::Continue;
    }
    let point = [event.point[0] * gui[0], event.point[1] * gui[1]];
    for btn in lock(&BUTTONS).iter() {
        if hit(btn.rect, point) {
            click(host);
            queue(btn.action);
            return Flow::Cancel;
        }
    }
    Flow::Continue
}

/// The next client tick: run a queued request, cooled down so a held key or a
/// double tap runs once, not a stream of times. A queued click plan then
/// plays out a few clicks per tick (see `container`).
pub fn pump(host: &mut dyn ClientHost) {
    if let Some(action) = lock(&PENDING).take() {
        let now = host.millis();
        if now.saturating_sub(LAST_SENT.load(Ordering::Relaxed)) >= COOLDOWN_MS {
            LAST_SENT.store(now, Ordering::Relaxed);
            match action {
                Action::SortBackpack => {
                    if let Some(sender) = lock(&SENDER).as_ref() {
                        let _ = sender.send(host, &true);
                    }
                    say("已整理背包");
                }
                // A box's sort does the pair in one press: the backpack's own
                // sort goes to the server, and the box's click plan plays out
                // here. They touch different slots, so neither can undo the
                // other.
                Action::SortContainer => {
                    if let Some(sender) = lock(&SENDER).as_ref() {
                        let _ = sender.send(host, &true);
                    }
                    crate::container::run(host, Action::SortContainer);
                }
                other => crate::container::run(host, other),
            }
        }
    }
    crate::container::pump_clicks(host);
}

/// Over each screen: remember what is up, and lay its buttons on the window's
/// own empty strips — the slot boxes the client reports say where those are.
pub fn draw(host: &dyn ClientHost, event: &mut ScreenRenderPostEvent<'_>) {
    if event.screen.id != "inventory" {
        lock(&BUTTONS).clear();
        *lock(&OPEN_MENU) = None;
        *lock(&MENU_TYPE) = None;
        return;
    }
    // A window that a mod draws itself — the maid's management panel, for one
    // — puts its slots wherever its own art puts them, and reports the plain
    // chest panel the server opened underneath. Placing buttons by the game's
    // own slot geometry would drop them on top of that art; leave such a
    // window alone. R still sorts the backpack over it.
    if event.screen.menu.is_some() && !vanilla_window(event.screen.title) {
        lock(&BUTTONS).clear();
        *lock(&OPEN_MENU) = None;
        *lock(&MENU_TYPE) = None;
        return;
    }
    SCREEN_SEEN.store(host.millis(), Ordering::Relaxed);
    *lock(&GUI_SIZE) = event.draw.size();
    *lock(&MENU_TYPE) = event.screen.menu.map(str::to_owned);
    // The open menu (the player's own inventory on a screen without a
    // container) is kept for the slot geometry below and for the container
    // actions; the click that uses it later refuses a stale one on its own.
    if let Some(player) = host.local_player() {
        *lock(&OPEN_MENU) = player.container_menu(host);
    }
    if event.screen.menu.is_some() {
        CONTAINER_SEEN.store(host.millis(), Ordering::Relaxed);
    }
    // Only the player's own inventory and box screens carry buttons: the
    // backpack's one sort above its ninth cell, a box's three in the band
    // between its rows and the player's. Every other container screen stays
    // clean.
    let actions: Vec<Action> = if event.screen.menu.is_none() {
        vec![Action::SortBackpack]
    } else if event.screen.menu.is_some_and(box_screen) {
        // Up is the box: it sits above the backpack on the screen, and its
        // arrow moves things into it. Down sends them back.
        vec![Action::SortContainer, Action::Deposit, Action::Withdraw]
    } else {
        Vec::new()
    };
    if actions.is_empty() {
        lock(&BUTTONS).clear();
        return;
    }
    let menu = *lock(&OPEN_MENU);
    let boxes = menu.and_then(|menu| menu.slot_boxes(host));
    let [x, y, w, _h] = event.screen.rect;
    // The band the buttons sit in: its bottom is the player's first backpack
    // row, its top the row above. Both screens have that strip free — the
    // backpack's is the empty corner right of the 2x2 crafting panel.
    let (row, ninth) = match (menu, boxes.as_deref()) {
        (Some(menu), Some(boxes)) => (
            find_box(host, menu, boxes, BACKPACK_ROW),
            find_box(host, menu, boxes, BACKPACK_ROW + 8),
        ),
        _ => (None, None),
    };
    let by = row
        .map(|b| b[1] - BTN_H)
        .unwrap_or(y + BTN_EDGE)
        .max(y + 1.0);
    let mut buttons = Vec::new();
    let total = actions.len() as f32 * BTN_W + (actions.len() - 1) as f32 * BTN_GAP;
    // One button hangs over the ninth cell's column, where the eye already is;
    // three sit flush with the window's right edge, clear of the slots.
    let bx = match (actions.len(), ninth) {
        (1, Some(b)) => b[0].min(x + w - BTN_W - 1.0),
        _ => (x + w - BTN_EDGE - total).max(x + BTN_EDGE),
    };
    for (i, &action) in actions.iter().enumerate() {
        let rect = [bx + i as f32 * (BTN_W + BTN_GAP), by, BTN_W, BTN_H];
        buttons.push(Btn { rect, action });
        // The game's own button, drawn as its screens draw one: a single Z for
        // the sort, and a hand-made arrow for each of the two moves — the
        // font has no arrow of its own.
        let sort = matches!(action, Action::SortBackpack | Action::SortContainer);
        let label = Text::literal(if sort { "Z" } else { "" });
        let _ = event.draw.widget_button(rect, &label, true, false);
        if !sort {
            arrow(
                &mut *event.draw,
                [
                    rect[0] + ((BTN_W - 8.0) * 0.5).floor(),
                    rect[1] + ((BTN_H - 8.0) * 0.5).floor(),
                ],
                action == Action::Deposit,
            );
        }
    }
    *lock(&BUTTONS) = buttons;
}

/// The box of one player slot, in GUI pixels: `None` when the client reports
/// no boxes (a stale menu, or the recipe book covering the backpack).
fn find_box(
    host: &dyn ClientHost,
    menu: MenuRef,
    boxes: &[Option<[f32; 4]>],
    player_slot: u32,
) -> Option<[f32; 4]> {
    let kinds = menu.slot_kinds(host)?;
    for (index, kind) in kinds.iter().enumerate() {
        if matches!(kind, MenuSlotKind::Player(number) if *number == player_slot) {
            if let Some(Some(box_)) = boxes.get(index) {
                return Some(*box_);
            }
        }
    }
    None
}

/// 一个八像素见方的箭头：四道阶梯状的箭头头 + 两像素宽的箭杆，
/// 手写像素画，因为游戏字体里没有箭头字形。
fn arrow(draw: &mut dyn DrawContext, at: [f32; 2], up: bool) {
    let [x, y] = at;
    const INK: u32 = 0xFF_FF_FF_FF;
    if up {
        draw.fill([x + 3.0, y, 2.0, 1.0], INK);
        draw.fill([x + 2.0, y + 1.0, 4.0, 1.0], INK);
        draw.fill([x + 1.0, y + 2.0, 6.0, 1.0], INK);
        draw.fill([x, y + 3.0, 8.0, 1.0], INK);
        draw.fill([x + 3.0, y + 4.0, 2.0, 4.0], INK);
    } else {
        draw.fill([x + 3.0, y, 2.0, 4.0], INK);
        draw.fill([x, y + 4.0, 8.0, 1.0], INK);
        draw.fill([x + 1.0, y + 5.0, 6.0, 1.0], INK);
        draw.fill([x + 2.0, y + 6.0, 4.0, 1.0], INK);
        draw.fill([x + 3.0, y + 7.0, 2.0, 1.0], INK);
    }
}

/// A box screen's menu type: chests (single and double), barrels, ender and
/// trapped chests, shulker boxes. Only these — and the player's own
/// inventory — carry the toolkit's buttons; a furnace, anvil or crafting
/// table keeps its screen clean.
fn box_screen(menu_type: &str) -> bool {
    menu_type.starts_with("minecraft:generic_9x") || menu_type == "minecraft:shulker_box"
}

/// Whether the open menu's title is a window the game itself lays out: one of
/// its own `container.*` titles, or a plain renamed line, or none at all. Any
/// other translatable title is a mod's own window, whose slot geometry the
/// vanilla layout says nothing about.
fn vanilla_window(title: Option<&Text>) -> bool {
    match title.map(|title| &title.content) {
        Some(TextContent::Translatable { key, .. }) => key.starts_with("container."),
        _ => true,
    }
}

/// After the frame's GUI: the one-line confirmation while the toast lasts.
pub fn toast(host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
    if event.gui_hidden {
        return;
    }
    let now = host.millis();
    let mut guard = lock(&TOAST);
    match *guard {
        Some((until, _)) if now >= until => *guard = None,
        Some((_, msg)) => {
            event.batch.text(msg, [4.0, 18.0], 0xFF7F_FF7F, true);
        }
        None => {}
    }
}
