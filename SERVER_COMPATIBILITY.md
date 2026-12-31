# inv 0.1.7 — server compatibility repair (source only)

Imported from the user-supplied 一键整理.hmod version 0.1.6.
Mod ID `inv` and Chinese display name remain unchanged.

## Root cause
The original backpack-sort action invokes required custom payload
`inv:sort_req` and uses `ServerHost` / `PlayerRef::set_inventory_slot`.
Servers without this mod cannot service the request. The old button also
reported success regardless of whether the payload was sent. Container
sorting and transfer already use the vanilla menu click path.

## Changes
- All four UI actions use ordinary `MenuRef::click`; side is now client.
- Backpack mapping is derived from the current menu, and requires exactly
  the 27 distinct player indices 9–35.
- Box sort keeps the previous behavior of sorting both container and backpack.
- Each sort click checks its expected slot and cursor before and after it.
  Unchanged state may wait up to 600ms for server synchronization; a diverging
  state aborts without replay. An interrupted cycle can leave a held stack
  on the cursor; place it back manually before retrying.
- Sort plan checks empty final cursor and item/component group conservation.
- Existing refill.rs is preserved but was not hooked by the original lib.rs;
  the separate automatic refill mod remains independent.

## Validation
An independent Python simulation of the merge/cycle algorithm passed 10,000
random 27-/54-slot scenarios. This is not an execution of the Rust/WASM code.
Two Rust tests exercise backpack menu mapping, but have not been compiled or
run in this environment. Rust/Cargo, Horizon SDK and NCLR verifier are missing.
The original package's WASM binary is intentionally not included; its hash in
horizon-mod.toml is a legacy placeholder, and the final packaging tool
must regenerate it. Do not install this source ZIP as an HMOD.

Real server tests still required: local player inventory, chest/double chest,
high-latency network, interrupted plan, custom slot rules, stack limits,
empty cursor, and GUI closing/reopening. Server policies may limit automation.
