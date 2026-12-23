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
- Only one process may open a store. `StoreInUse` is checked inside one process only; two
  processes on the same file, such as an iOS app and its notification extension, would each
  hold their own view of the wallet, hand out the same addresses and overwrite each other's
  index. Give an extension its own way to learn about payments, not this store.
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
  others incrementally. An incremental sync asks about every revealed address and about the
  next ones on both keychains: 25 for account 0, 20 for accounts at index 1 and above. A
  payment found at one of those reveals up to it.
- `full_scan(stop_gap)` scans every account again. Use it after a restore from another
  device, where funds may sit at addresses this store never revealed.
- A full scan asks about every revealed address, and stops after `stop_gap` unused ones in a
  row past the last revealed one.
- One sync runs at a time. A `sync` called while another runs waits for it and returns its
  result with `joined = true`, when nothing changed since that sync chose what to ask: the
  same server, no account added or removed, no address revealed. Otherwise it runs its own
  sync. `full_scan` never joins.
- Balance, address and list calls do not wait for a sync's network work.
- `set_electrum_server` changes the server without reopening. A sync that was talking to the
  old server ends with `SyncSuperseded` and applies nothing, and `stop` ends a running sync
  with `WalletStopped`. A full scan ends between two addresses; an incremental sync after the
  account it is on, which is one round of requests for its revealed addresses.
- A sync whose account was removed, or removed and added again, while it ran returns
  `SyncSuperseded`; its other accounts are applied.
- A full scan follows at most 100,000 addresses per keychain past the last revealed one. A
  server that reports a payment at every address it is asked about fails the scan with
  `SyncFailed` there instead of keeping it going. There is no time limit, so a long scan on a slow connection finishes.
- An update is refused with `SyncFailed` when one of its transactions pays out more than
  21 million BTC, or when the transactions of all loaded accounts together would pay out
  more than 1,000 times that. Nothing of it is stored. Accounts stored one at a time that
  pass this bound together give `StoreCorrupt` when they are opened or added together.
- When one account fails, the accounts fetched before it are still applied and the call
  returns the error.
- The connection is checked against the network's genesis block: a server of another network
  returns `ServerNetworkMismatch`. A server that does not answer fails the connect
  after 10 seconds. A request on an open connection times out after 10 seconds and is tried
  once more on a new connection after a 2 second wait, so it fails after about 22 seconds at
  most (`Timeout` or `Connection`).

## Addresses

`new_address*` reveals the next address and stores its index before returning. If the write
fails the call returns `Persistence` and no address; the index is skipped, never reused.
`address_info_*_at_index` and `address_infos_*` derive without revealing.
`reveal_receive_addresses_to*` reveals up to an index, for an app that tracked a higher index
elsewhere. One call goes at most 10,000 addresses past the last revealed one; beyond that it
returns `RevealLimitExceeded { max_index }`. Reveal to `max_index` and call again. Every
revealed address is derived at each open and asked about in each sync, so reveal only what
was handed out.

## Moving a wallet from ldk-node

A new store knows nothing about the addresses ldk-node handed out. On its own, the first
`sync` full scans until 20 addresses in a row are unused and reveals up to the last one that
was *paid*. ldk-node may have handed out more. Two things go wrong without the step below:

- Funds are missed. A payment at an address more than 20 past the paid one before it is
  beyond the scan's stop gap, and beyond the 25 addresses later syncs look ahead. The
  wallet shows a lower balance. No later `sync` finds the rest, and a `full_scan` only with
  a stop gap wide enough to reach it.
- Addresses are reused. The wallet hands out again the addresses ldk-node showed after the
  last paid one, to another payer.

Right after the first `open` of a new store, before showing any address or balance:

1. For each address type the old wallet used, read ldk-node's last revealed receive index
   (the index of its newest address of that type).
2. Call `reveal_receive_addresses_to(type, index)`, following `max_index` if it returns
   `RevealLimitExceeded`.
3. Call `sync`. Its full scan asks about every revealed address and counts the stop gap
   only past the last one.

Do the same after `onchain_wallet_delete_store`, the recovery from `StoreCorrupt`: keep the
highest index per address type that the app revealed or showed, outside the store, and
reveal to it again before the `full_scan`.

## Store

One file, `onchain_wallet.sqlite`, in the `storagePath` directory. It holds the
wallet's network, a hash that identifies the seed, and per account the BDK change sets as
JSON: descriptors with public keys, revealed indexes, transactions and block anchors.

| Table | Content |
|---|---|
| `wallet_meta` | one row: `network`, `seed_id`, `created_at` |
| `accounts` | `address_type`, `account_index`, `last_full_scan_at`, `last_sync_at` |
| `changesets` | `account_id`, `data` (JSON), appended in order and merged on load |

`PRAGMA user_version` is the schema version (1). A sync result and its sync time commit in one
transaction, and no transaction is open during network work.

The file uses a rollback journal with `synchronous=FULL` and `fullfsync=ON`, not WAL. An open wallet holds no
lock on the file between two calls, so iOS does not end a suspended app for a lock on a file
in a shared container. A write is on disk when its call returns, and a crash in the middle
of one leaves the state before it.

## Errors

| Error | Meaning | What the app does |
|---|---|---|
| `SeedMismatch`, `NetworkMismatch` | the store belongs to another wallet or network | use another `storagePath`, or delete the store |
| `StoreCorrupt` | the file or a change set cannot be read | `onchain_wallet_delete_store`, `open`, reveal to the kept indexes (see Moving a wallet from ldk-node), `full_scan` |
| `StoreUnsupportedVersion` | written by a newer version | update the app |
| `StoreInUse` | another wallet has the store open | `stop` it first |
| `Persistence` | a write failed (disk full, I/O) | retry; staged changes go out with the next write |
| `Connection`, `Timeout` | the server could not be reached | retry or change server |
| `ServerNetworkMismatch` | the server is on another network | change server |
| `SyncFailed` | the server sent something unusable | retry or change server |
| `SyncSuperseded` | the server or accounts changed during the sync | sync again |
| `RevealLimitExceeded` | one reveal call went more than 10,000 addresses ahead | reveal to `max_index`, call again |
| `WalletStopped` | `stop` was called | open a new wallet |
| `Internal` | a bug or a panic in the wallet | `stop` and `open` again |

`reason` texts never quote the server: its message can name a transaction or an address, and
goes to the debug log only.

`onchain_wallet_delete_store(storage_path)` removes the file and its journal files. It returns
`StoreInUse` while a wallet has it open. The wallet's funds are found again by a full scan,
after revealing to the indexes the app kept.

## Tests

```bash
cargo test --lib modules::onchain_wallet
```

The regtest tests need bitcoind and electrs from bitkit-docker
(`docker compose up -d bitcoind electrs`):

```bash
cargo test --lib modules::onchain_wallet::tests::regtest -- --ignored --test-threads=1
```
