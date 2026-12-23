# On-chain Wallet Module

`OnchainWallet` is an on-chain wallet on `bdk_wallet` 2, stored in one SQLite file and synced
with an Electrum server. It derives the same accounts and addresses as the wallet inside
ldk-node, which it replaces.

It sends, bumps fees by RBF and CPFP, and reads fee estimates from the server. Stored events
are not part of it yet.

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

// Sign first, show the fee, then broadcast or cancel.
val rate = wallet.estimateFeeRates(listOf(6u)).first().feeRate ?: OnchainFeeRate(500u)
val prepared = wallet.prepareSendToAddress(address = to, amountSats = 50_000u, feeRate = rate, utxosToSpend = null)
showFee(prepared.miningFeeSats())
when (val sent = prepared.broadcast()) {
    is OnchainSendResult.Accepted -> showSent(sent.txid)
    is OnchainSendResult.Rejected -> showFailed(sent.reason) // nothing was spent
    is OnchainSendResult.Unknown -> showPending(sent.txid) // counted as sent; a sync settles it
}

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

## Sending

All amounts are satoshis. A fee rate is `OnchainFeeRate(sat_per_kwu)`: 250 is 1 sat/vB.

| Call | Does |
|---|---|
| `send_to_address(address, amount_sats, fee_rate, utxos_to_spend)` | pays one address, from the named outputs exactly when given |
| `send_all_to_address(address, fee_rate)` | spends every spendable output into one output, fee taken from it |
| `prepare_send_to_address`, `prepare_send_all_to_address` | the same, signed and not sent: a `PreparedOnchainSend` with `txid`, `inputs`, `recipient_amount_sats`, `mining_fee_sats`, `broadcast` and `cancel` |
| `calculate_total_fee`, `calculate_send_all_fee` | the fee such a send would pay now |
| `list_spendable_outputs`, `select_utxos_with_algorithm` | the outputs a send may spend, and a selection among them or among given ones |
| `bump_fee_by_rbf(txid, fee_rate)` | replaces a pending payment of the wallet by one that pays `fee_rate` |
| `accelerate_by_cpfp(txid, fee_rate, destination_address)` | spends the wallet's outputs of a pending transaction, incoming ones included, in a child |
| `calculate_cpfp_fee_rate(parent_txid, urgent)`, `calculate_cpfp_fee_rate_for_target` | the child's rate that brings parent and child to the server's estimate (2 blocks when urgent, else 6) or to a given rate |
| `estimate_fee_rates(target_blocks)` | the server's estimates, asked for now; `fee_rate` is `None` where the server has none |
| `rebroadcast_transaction(txid)` | hands a pending transaction to the server again, unchanged |
| `list_pending_broadcasts()` | the wallet's own transactions that are not confirmed yet |

**What is spendable.** Confirmed outputs (coinbase after 100 blocks) and the wallet's own
unconfirmed change. Unconfirmed outputs received from others count only with
`include_untrusted_pending_in_spendable`. `accelerate_by_cpfp` spends an incoming unconfirmed
output either way. There is no reserve.

**Checks.** The address must parse and be of the wallet's network, the amount at least the
address's dust limit, the fee rate between 250 and 1,250,000 sat/kwu (1 and 5,000 sat/vB).
Every transaction signals replace-by-fee. After signing, the transaction is read back against
the request (inputs owned and signed, the payment output and its amount, any other output the
wallet's own change, the fee and its rate, the weight) and is not broadcast when it differs:
`TransactionVerificationFailed`.

**Held coins.** A built transaction holds its inputs until it is broadcast, cancelled or, for
a prepared send, 10 minutes old. No other send, selection or fee bump is given a held coin, so
two sends at once never spend the same one. A send that fails or is cancelled frees its coins
and gives its change address back. A prepared send lives in memory: `stop` or a restart
forgets it, and nothing of it was sent.

**Fee quotes.** Coin selection draws at random among the coins that fit, so
`calculate_total_fee` without `utxos_to_spend` can differ from what a later send pays. A
prepared send's `mining_fee_sats` is exact, and so is a quote for named outputs or for a send
of everything.

### Broadcast outcomes

Before a transaction is handed to the server it is put into the wallet and written to the
store with a row in `broadcasts`, in one write. A crash at any later point finds it at the
next open. The connection is checked first, so a server that cannot be reached fails the call
(`Connection`, `Timeout`) with nothing stored and a prepared send still usable.

| Result | When | The wallet afterwards |
|---|---|---|
| `Accepted { txid }` | the server took it, or says it already has it | transaction listed, inputs spent, change spendable |
| `Rejected { txid, reason }` | the server answered with a refusal it names (`FeeTooLow`, `Conflict`, `MissingInputs`, `TooLongMempoolChain`, `Policy`, `Invalid`) | as before the send: not listed, inputs free, row deleted |
| `Unknown { txid }` | no answer, a broken connection, an answer the wallet does not recognise | as `Accepted`, row kept as `Unknown` |

An unknown transaction may be in the network, so it and its inputs stay. Then:

- A sync that sees it in the mempool marks it `Accepted`; one that sees it confirmed, or
  displaced by a confirmed transaction, deletes the row.
- A sync whose server lists no such transaction drops it and frees its inputs only when the
  server also answers that it does not have the transaction, the last broadcast attempt is 30
  seconds old, and none started during the sync. Until then it stays.
- `rebroadcast_transaction` sends the same signed transaction again. A refusal there changes
  nothing: the first copy may have arrived.

The same holds for a transaction the server accepted and later dropped from its mempool.
A fee bump that is rejected, or dropped this way, puts the original payment back.

### Fee bumps

`bump_fee_by_rbf` needs a pending transaction whose inputs are all the wallet's, that signals
replace-by-fee, whose outputs no pending transaction of the wallet spends, and a rate at least
1 sat/vB above its current one. The replacement keeps the payment outputs and takes the fee
from the change; it adds a confirmed output when the change is too small. The transaction it
replaces leaves the list at once.

`accelerate_by_cpfp` without a fee rate reads the server's 2-block estimate and fails with
`FeeEstimateUnavailable` when there is none. The child pays to the wallet's next change
address unless a destination is given.

## Moving a wallet from ldk-node

A new store knows nothing about the addresses ldk-node handed out. On its own, the first
`sync` full scans until 20 addresses in a row are unused and reveals up to the last one that
was *paid*. ldk-node may have handed out more. Two things go wrong without the step below:

- Funds are missed. The scan stops 20 unused addresses past the last paid one, and later
  syncs look 25 ahead. No `sync` finds a payment further ahead than that, and a `full_scan`
  only with a stop gap wide enough to reach it. The wallet shows a lower balance until then.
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
| `broadcasts` | `txid`, `raw_tx` (the signed transaction), `state` (`unknown`, `accepted`), `kind` (`send`, `send_all`, `rbf`, `cpfp`), `replaces_txid`, `fee_sats`, `created_at`, `last_attempt_at`, `attempts` |

`PRAGMA user_version` is the schema version (1). A sync result and its sync time commit in one
transaction, as do a sent transaction and its `broadcasts` row, and no transaction is open
during network work. A `broadcasts` row is deleted when its transaction confirms or is given up.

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
| `InvalidAddress`, `AddressNetworkMismatch` | the address does not parse, or is of another network | ask for another address |
| `ZeroAmount`, `AmountBelowDust { min_sats }` | the amount is zero or below the address's dust limit | raise the amount |
| `FeeRateTooLow { min_sat_per_kwu }`, `FeeRateTooHigh { max_sat_per_kwu }` | the fee rate is outside 250 to 1,250,000 sat/kwu | change the rate |
| `InsufficientFunds` | the spendable or chosen outputs do not cover amount and fee | lower the amount or the rate |
| `NoSpendableOutputs` | nothing to send, or the transaction has no output of the wallet to spend | nothing to do |
| `UtxoNotSpendable` | a named output is unknown, spent, immature, untrusted or held by another send | list the spendable outputs again |
| `TransactionTooLarge` | the transaction would be over 400,000 weight units | send in parts, or name fewer outputs |
| `TransactionNotFound` | the wallet has no such transaction, or it was replaced or dropped | sync |
| `TransactionAlreadyConfirmed` | a fee bump or rebroadcast of a confirmed transaction | nothing to do |
| `TransactionNotOwned` | a fee bump by RBF of a transaction with inputs of someone else | use `accelerate_by_cpfp` |
| `TransactionNotReplaceable` | it does not signal replace-by-fee, or a pending transaction spends its outputs | use `accelerate_by_cpfp` |
| `ReplacementFeeTooLow { min_sat_per_kwu }` | the new rate is not 1 sat/vB above the current one | use at least `min_sat_per_kwu` |
| `NoChangeOutput` | the bump has no change to take the fee from and no confirmed output to add | use `accelerate_by_cpfp` |
| `FeeEstimateUnavailable` | the server has no estimate for the target | pass a fee rate |
| `InputsAlreadySpent` | an input of a prepared or stored transaction was spent meanwhile | build the send again |
| `PreparedSendCancelled`, `PreparedSendExpired`, `PreparedSendAlreadyBroadcast` | the prepared send was cancelled, is over 10 minutes old, or was sent | prepare again |
| `SigningFailed`, `TransactionVerificationFailed { reason }` | the transaction could not be signed, or differs from the request | report it; nothing was sent |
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
