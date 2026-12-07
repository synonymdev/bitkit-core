# Blocktank Module

Blocktank no longer sells Lightning channels. This module keeps the orders and CJIT entries Bitkit saved before then, so past activity and channel details still show them, and so older backups still restore them. It reads them from the local `blocktank.db`; nothing here creates, refreshes or pays an order.

It also still serves Blocktank's service information (`get_info`), which the apps read for on-chain fee rates and Blocktank's node list.

## Available Methods

- `init_db(base_path)` opens `blocktank.db` next to the activity database.
- `update_blocktank_url(new_url)` points `get_info` at another Blocktank server.
- `get_info(refresh)` returns the saved service information, fetched from Blocktank and saved first when `refresh` is true.
- `get_orders(order_ids, filter)` returns saved orders, optionally only the given ids or state.
- `get_cjit_entries(entry_ids, filter)` returns saved CJIT entries, optionally only the given ids or state.
- `upsert_info(info)`, `upsert_orders(orders)`, `upsert_cjit_entries(entries)` save records restored from a backup.
- `blocktank_wipe_all()` deletes every saved order, CJIT entry and service information record.

## Usage Examples

### Android (Kotlin)

```kotlin
initDb(basePath = context.filesDir.absolutePath)

val orders = getOrders(orderIds = null, filter = null)
val entries = getCjitEntries(entryIds = null, filter = null)

// Restoring a backup
upsertOrders(backup.orders)
upsertCjitEntries(backup.cjitEntries)
```

### iOS (Swift)

```swift
try initDb(basePath: dbPath)

let orders = try await getOrders(orderIds: nil, filter: nil)
let entries = try await getCjitEntries(entryIds: nil, filter: nil)

// Restoring a backup
try await upsertOrders(orders: backup.orders)
try await upsertCjitEntries(entries: backup.cjitEntries)
```
