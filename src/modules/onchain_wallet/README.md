# On-chain Wallet Module

`OnchainWallet` is an on-chain wallet on `bdk_wallet` 2, stored in one SQLite file and synced
with an Electrum server. It derives the same accounts and addresses as the wallet inside
ldk-node, which it replaces.

Sending, fee bumps and stored events are not part of it yet.

## Usage Examples

```kotlin
val wallet = OnchainWallet.open(
    mnemonic = mnemonic,
    passphrase = null,
    network = Network.BITCOIN,
    config = OnchainWalletConfig(
        addressType = OnchainAddressType.NATIVE_SEGWIT,
        addressTypesToMonitor = listOf(OnchainAddressType.TAPROOT),
        onchainWalletAccounts = emptyList(),
        includeUntrustedPendingInSpendable = true,
    ),
    electrumUrl = "ssl://electrum.example.com:50002",
    storagePath = "$filesDir/onchain",
)

// From the store, with no network call.
val balance = wallet.balance()
val address = wallet.newAddress()

// Brings the store up to date.
val result = wallet.sync()

wallet.stop()
```

```swift
let wallet = try await OnchainWallet.open(
    mnemonic: mnemonic,
    passphrase: nil,
    network: .bitcoin,
    config: config,
    electrumUrl: "ssl://electrum.example.com:50002",
    storagePath: storagePath
)
let balance = try await wallet.balance()
try await wallet.sync()
try await wallet.stop()
```

## Opening and stopping

- `OnchainWallet.open` reads the store and derives the accounts. It makes no network call, so
  it works offline and returns the balance, transactions, UTXOs and addresses of the last
  sync. A new store is empty until the first `sync`.
- One wallet per store per process. A second `open` on the same `storagePath` returns
  `StoreInUse` until the first wallet is stopped or freed. Call `stop` before reopening:
  Kotlin and Swift free the object late. After `stop` every call returns `WalletStopped`.
- The mnemonic and passphrase are zeroed in Rust once the seed is derived. The seed and the
  keys stay in memory while the wallet object lives. Nothing secret is written to the store,
  to logs or into an error.

## Accounts

Descriptors are ldk-node's: BIP 44 (`Legacy`), 49 (`NestedSegwit`), 84 (`NativeSegwit`) and
86 (`Taproot`), coin type 0 on mainnet and 1 elsewhere.

- `addressType` is the primary type: `new_address` and `new_address_info` use it.
- `addressTypesToMonitor` are further types at account 0. Their funds count in `balance`.
- `onchainWalletAccounts` are accounts at index 1 and above. Each needs the account xpub that
  `export_onchain_wallet_account_xpub` returns for this seed; another xpub is refused with
  `AccountXpubMismatch`.

The set can change while the wallet is open (`add_address_type_to_monitor`,
`remove_address_type_from_monitor`, `set_primary_address_type`, `add_onchain_wallet_account`,
`remove_onchain_wallet_account`). The wallet does not remember the set: pass it again in the
config on the next `open`. A removed account keeps its stored data, so adding it back shows
its funds without a new full scan.

## Syncing

- `sync` full scans every account that never finished a full scan (stop gap 20) and syncs the
  others incrementally. An incremental sync looks at revealed addresses only, plus 20 ahead
  for accounts at index 1 and above.
- `full_scan(stop_gap)` scans every account again. Use it after a restore from another
  device, where funds may sit at addresses this store never revealed.
- One sync runs at a time. A `sync` called while another runs waits for it and returns its
  result with `joined = true`, when the server and accounts are still the same. `full_scan`
  never joins.
- Balance, address and list calls do not wait for a sync's network work.
- `set_electrum_server` changes the server without reopening. A sync that was talking to the
  old server returns `SyncSuperseded` and applies nothing. So does a sync whose account was
  removed, or removed and added again, while it ran; its other accounts are applied.
- When one account fails, the accounts fetched before it are still applied and the call
  returns the error.
- The connection is checked against the network's genesis block: a server of another network
  returns `ServerNetworkMismatch`. Each request times out after 10 seconds (`Timeout`).

## Addresses

`new_address*` reveals the next address and stores its index before returning. If the write
fails the call returns `Persistence` and no address; the index is skipped, never reused.
`address_info_*_at_index` and `address_infos_*` derive without revealing.
`reveal_receive_addresses_to*` reveals up to an index, for an app that tracked a higher index
elsewhere.

## Store

One file, `onchain_wallet.sqlite`, in the `storagePath` directory (WAL mode). It holds the
wallet's network, a hash that identifies the seed, and per account the BDK change sets as
JSON: descriptors with public keys, revealed indexes, transactions and block anchors.

| Table | Content |
|---|---|
| `wallet_meta` | one row: `network`, `seed_id`, `created_at` |
| `accounts` | `address_type`, `account_index`, `last_full_scan_at`, `last_sync_at` |
| `changesets` | `account_id`, `data` (JSON), appended in order and merged on load |

`PRAGMA user_version` is the schema version (1). A sync result and its sync time commit in one
transaction, and no transaction is open during network work.

## Errors

| Error | Meaning | What the app does |
|---|---|---|
| `SeedMismatch`, `NetworkMismatch` | the store belongs to another wallet or network | use another `storagePath`, or delete the store |
| `StoreCorrupt` | the file or a change set cannot be read | `onchain_wallet_delete_store`, `open`, `full_scan` |
| `StoreUnsupportedVersion` | written by a newer version | update the app |
| `StoreInUse` | another wallet has the store open | `stop` it first |
| `Persistence` | a write failed (disk full, I/O) | retry; staged changes go out with the next write |
| `Connection`, `Timeout` | the server could not be reached | retry or change server |
| `ServerNetworkMismatch` | the server is on another network | change server |
| `SyncFailed` | the server sent something unusable | retry or change server |
| `SyncSuperseded` | the server or accounts changed during the sync | sync again |
| `WalletStopped` | `stop` was called | open a new wallet |
| `Internal` | a bug or a panic in the wallet | `stop` and `open` again |

`onchain_wallet_delete_store(storage_path)` removes the file and its WAL files. It returns
`StoreInUse` while a wallet has it open. The wallet's funds are found again by a full scan.

## Tests

```bash
cargo test --lib modules::onchain_wallet
```

The regtest tests need bitcoind and electrs from bitkit-docker
(`docker compose up -d bitcoind electrs`):

```bash
cargo test --lib modules::onchain_wallet::tests::regtest -- --ignored --test-threads=1
```
