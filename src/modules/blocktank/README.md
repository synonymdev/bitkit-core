# Blocktank Module

Blocktank no longer sells Lightning channels. This module keeps the orders and CJIT entries Bitkit saved before then, so past activity and channel details still show them, and so older backups still restore them. It reads them from the local `blocktank.db`; nothing here creates, refreshes or pays an order.

It also fetches the on-chain fee rates (`get_info`) from the fee service's `/info`. Only `onchain.network` and `onchain.feeRates` are read; other fields in the response are ignored. A failed fetch keeps the HTTP status in the error, as `Failed to fetch info from Blocktank: Request failed with status 503 Service Unavailable: …`, so the apps can fall back to the saved fee rates.

## Available Methods

- `init_db(base_path)` opens `blocktank.db` next to the activity database.
- `update_blocktank_url(new_url)` points `get_info` at another fee service.
- `get_info(refresh)` returns the saved fee rates, fetched and saved first when `refresh` is true.
- `get_orders(order_ids, filter)` returns saved orders, optionally only the given ids or state.
- `get_cjit_entries(entry_ids, filter)` returns saved CJIT entries, optionally only the given ids or state.
- `upsert_info(info)`, `upsert_orders(orders)`, `upsert_cjit_entries(entries)` save records restored from a backup.
- `blocktank_wipe_all()` deletes every saved order, CJIT entry and fee rate record.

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
