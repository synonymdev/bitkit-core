# On-chain Wallet Module

`OnchainWallet` is an on-chain wallet on `bdk_wallet` 2, stored in one SQLite file and synced
with an Electrum server. It derives the same accounts and addresses as the wallet inside
ldk-node, which it replaces.

It sends, bumps fees by RBF and CPFP, and reads fee estimates from the server. It stores an
event for every change to its list of transactions until the app acknowledges it.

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
val prepared = try {
    wallet.prepareSendToAddress(address = to, amountSats = 50_000u, feeRate = rate, utxosToSpend = null)
} catch (e: OnchainWalletException.ReplacementFeeTooLow) {
    // It would replace an earlier transaction of this wallet, which takes a higher rate.
    // The wallet never raises the rate itself: show it, and ask again with it.
    if (!userAccepts(OnchainFeeRate(e.minSatPerKwu))) return
    wallet.prepareSendToAddress(address = to, amountSats = 50_000u, feeRate = OnchainFeeRate(e.minSatPerKwu), utxosToSpend = null)
}
showFee(prepared.miningFeeSats())
when (val sent = prepared.broadcast()) {
    is OnchainSendResult.Accepted -> showSent(sent.txid)
    is OnchainSendResult.Rejected -> showFailed(sent.reason) // nothing was spent
    is OnchainSendResult.Unknown -> showPending(sent.txid) // counted as sent; a sync settles it
}

// After a sync: offer a retry for what a server lost. Never retry with a new send.
wallet.listPendingBroadcasts()
    .filter { it.state == OnchainBroadcastState.DROPPED }
    .forEach { offerRetry(it.txid) } // rebroadcastTransaction, bumpFeeByRbf or dismissDroppedBroadcast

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
  with `WalletStopped`. Both end after the batch of requests that is out.
- Requests go out in batches: address histories, the transactions in them, the transactions
  those spend from, and the headers and proofs of their blocks. A batch starts at 5 requests,
  doubles while the server answers within 2 seconds (up to 50, headers and proofs 200), and
  halves when it takes more than 4. One the server refuses, or that the connection breaks or
  times out on, is sent again in batches of 5, and the rest of the sync stays at half its
  size or below. Later syncs try twice the size again, less and less often when that keeps
  failing. A sync whose server is gone fails after about 45 seconds at most.
- A full scan asks about addresses in groups of 50, so the server sees up to 49 addresses
  past the ones the stop gap needs.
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

## Events

Every change to the list `list_transactions` returns is stored as an `OnchainWalletEvent`,
in the same write as the change, and stays until the app acknowledges it. There is no
callback: read the events after `sync` and `full_scan`, after every call that sends, bumps,
rebroadcasts or dismisses, and at start.

```swift
let events = try await wallet.listPendingEvents(limit: 500)
let created = try applyOnchainWalletEvents(walletId: walletId, events: events)
// Announce what is new: events with `own` and `history` false.
if let last = events.last { try await wallet.acknowledgeEvents(upToId: last.id) }
```

| Kind | The transaction |
|---|---|
| `Received` | is new in the list, unconfirmed. Carries its details. |
| `Confirmed` | is in a block: for the first time, or in another block than the last event said. One first found in a block gives only this. Carries its details and the block's hash, height and time. |
| `Reorged` | was confirmed and is unconfirmed again. |
| `Replaced` | left the list, and `conflicts` are the listed transactions that spend its inputs. Also told for the transaction a fee bump of this wallet replaces when that one had left the list before (a dropped one, already told as `Evicted`): `conflicts` is the bump. |
| `Evicted` | left the list, and nothing listed spends its inputs. |

- The details (`OnchainEventTransaction`) are the amount (received minus sent, over the
  accounts the app sees), the fee and fee rate when every input's previous output is known,
  the wallet's own address an incoming payment pays or, for a payment, the address of the
  first other output that has one, the time it was first seen, and its inputs and outputs in the shape of the
  activity module's `TransactionDetails`.
- A transaction over two accounts is one event. Only the accounts the app sees count.
  Adding or removing an account or address type and changing the primary type change the
  list and give no events: read `list_transactions` again after those calls. A payment
  that arrived at an address type while it was switched off is told as new, without
  `history`, by the first sync after the type is switched on again.
- `own` marks the app's own doing: a transaction this wallet made (also when a sync finds
  it again after it was dropped), a transaction replaced only by ones this wallet made,
  and a dropped one the app dismissed. `history` marks a transaction new to the list that
  a full scan found, the first scan of an account or `full_scan`, so it can be old. The
  app applies both kinds and announces neither.
- A send tells nothing until its first broadcast has an answer. `Accepted` and `Unknown`
  give `Received` (and `Replaced` for what a fee bump replaced). A refused transaction is
  taken back and leaves no event.
- `list_pending_events(limit)` returns the oldest events first, at most 1,000 per call,
  from the store alone: no network call, and it does not wait for a sync.
  `acknowledge_events(up_to_id)` deletes the events up to that id; an id that is unknown or
  was acknowledged before is not an error. Ids rise and are never used twice in a store.
- An app that stops between reading and acknowledging reads the same events again. A
  write that fails stores neither the change nor its events, and the next write that
  succeeds stores both. One event can repeat: when the app ends while a send's first
  broadcast waits for its answer, the next start tells that transaction (`Received`, and
  `Replaced` for what it replaced, down a chain of such bumps) at every start until a sync or an answer settles its
  row. So does a transaction of another device after a refused fee bump, when a sync missed it
  and its one rebroadcast from here got no answer. Events are never lost, so apply them in a way that holds when repeated:
  `apply_onchain_wallet_events` of the activity module does.
- Apply events with one reader at a time, in the order they are read. A single old event
  applied after a later one can undo it: an old `Received` after a `Confirmed` leaves the
  activity unconfirmed until the `Confirmed` is applied again.
- `onchain_wallet_delete_store` deletes the events with the store. The scan that follows
  tells every transaction again, with `history`.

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
| `send_all_to_address(address, fee_rate, utxos_to_spend)` | spends the spendable outputs, or the named ones, into one output, fee taken from it. Outputs that cost more to spend than they bring at the rate stay in the wallet and are counted in `left_out_inputs` (see "Coins not worth their fee") |
| `prepare_send_to_address`, `prepare_send_all_to_address` | the same, signed and not sent: a `PreparedOnchainSend` with `txid`, `inputs`, `recipient_amount_sats`, `mining_fee_sats`, `fee_rate`, `weight_units`, `left_out_inputs`, `left_out_sats`, `broadcast` and `cancel` |
| `calculate_total_fee`, `calculate_send_all_fee` | the fee such a send would pay now |
| `quote_send_all(address, fee_rate, utxos_to_spend)` | the fee of a send of everything, what arrives, and how many coins and satoshis it leaves in the wallet |
| `list_spendable_outputs`, `select_utxos_with_algorithm` | the outputs a send may spend, and a selection among them or among given ones |
| `bump_fee_by_rbf(txid, fee_rate)`, `prepare_bump_fee_by_rbf` | replaces a pending transaction of the wallet by one that pays `fee_rate`, or prepares that replacement |
| `accelerate_by_cpfp(txid, fee_rate, destination_address)`, `prepare_accelerate_by_cpfp` | spends the wallet's outputs of a pending transaction, incoming ones included, in a child, or prepares that child |
| `calculate_cpfp_fee_rate(parent_txid, urgent, destination_address)`, `calculate_cpfp_fee_rate_for_target` | the child's rate that brings the package to the server's estimate (2 blocks when urgent, else 6) or to a given rate |
| `estimate_fee_rates(target_blocks)` | the server's estimates, asked for now; `fee_rate` is `None` where the server has none |
| `rebroadcast_transaction(txid)` | hands a pending or dropped transaction to the server again, unchanged; returns `OnchainRebroadcastResult` |
| `list_pending_broadcasts()` | the wallet's own transactions that are not confirmed yet, with the ones a server lost (`Dropped`) |
| `dismiss_dropped_broadcast(txid)` | forgets a `Dropped` entry, or one that is `Unknown` for two weeks |

**What is spendable.** Confirmed outputs (coinbase after 100 blocks) and unconfirmed outputs
of transactions only this wallet could have made: every input is the wallet's, back to
confirmed coins. Change is the usual case. Every other unconfirmed output is untrusted,
whichever address it pays to, a change address included, and counts only with
`include_untrusted_pending_in_spendable`. The balance (`trusted_pending_sats`,
`untrusted_pending_sats`, `spendable_sats`) and the sends read the same rule, so a send
of everything spends what `spendable_sats` counts, less the coins that cost more than
they hold. A payment can fail with `InsufficientFunds` below that: beside a coin that a
lost transaction of this wallet spends it takes confirmed coins only (step 4 below). `accelerate_by_cpfp` spends an incoming
unconfirmed output either way; the child's output is untrusted like its parent. There is no
reserve.

**Which coins a payment takes.** Without `utxos_to_spend`, a payment tries these in order
and takes the first that pays:

1. Coins that do not wait: confirmed ones, and the wallet's own unconfirmed change when
   every unconfirmed transaction before it already pays the rate asked for. A miner takes
   those as soon as it would take the payment, so such change is as good as confirmed.
2. The same with the rest of the wallet's own change, which sits behind a transaction that
   pays less than the rate asked for (or one the server is not known to have). The payment
   would wait for that transaction, so this layout is compared with the one of step 1 by
   its fee plus what it would cost to bring the transactions before it up to the rate, and
   the cheaper is taken. The payment itself still pays only its own rate: at a low parent
   fee the parent holds it back, and `accelerate_by_cpfp` on the payment lifts both. So a
   small urgent payment does not wait behind a slow one whose change it could have spent,
   and a large one is not paid from dozens of small confirmed coins at many times the fee
   to avoid one unconfirmed input.
3. Unconfirmed coins of others too, where `include_untrusted_pending_in_spendable` allows
   them.
4. Coins that a transaction this wallet handed out earlier also spends, when the server
   lost that one (see "Replacing what a node may still hold"), with the confirmed coins
   of step 1. The coins of steps 1 to 3 leave those out: a payment to someone else does
   not replace a dropped payment when other coins can pay. A dismissed transaction's
   coins count as such too, because a node may still hold it.

Nodes do not let a replacement add an unconfirmed coin, so step 4 takes none that no lost
transaction spent, and a payment that could be paid only with one fails with
`InsufficientFunds`. An unconfirmed coin a lost transaction spent, own change that a
dropped payment was made from say, is none the replacement adds. It is taken while every
lost transaction on the payment's coins spent from the same transaction: a node may hold
any one of them without the others, and one that holds only a transaction that did not
spend it would refuse the payment. An unconfirmed coin the payment has to spend, because
its address is that of an unsettled payment, counts the same way: a coin of a lost
transaction that did not spend from the same transaction is not added beside it.

Among the coins of one such step a payment is laid out several ways and the cheapest
layout is sent: the coins that bring most after their own input fee at the rate asked for,
as few as pay the amount; the same from the coins of each address type alone, when the step
has coins of several types; and the coins that pay the amount with nothing left for change,
when Branch and Bound finds such a set. A legacy coin costs more than twice as much to
spend as a taproot one, so in a wallet of several address types the larger coin is not
always taken. These are the layouts tried, not every set of coins: a mix of types that no
layout above finds can be cheaper still.
Nothing is drawn at random, so the same wallet and request give the same coins and the same
fee, and `calculate_total_fee`, a prepared send and a send agree. A payment of the most the
coins can pay, which `quote_send_all` gives, is built too.

One case differs, as it did in ldk-node, whose callers rely on it: for an amount the
spendable balance covers but not with its fee on top, `calculate_total_fee` without
`utxos_to_spend` returns the fee of sending everything, where the send fails with
`InsufficientFunds`. An app that shows a fee for "the whole balance" before it knows the
fee gets a number this way; send it with `send_all_to_address`. This holds for amounts
above what a send of everything delivers at that rate, and only when a send of everything
can be made at it: otherwise the quote fails with `InsufficientFunds` like the send. Every
other failure of the send is the failure of the quote.

Nodes relay a transaction with at most 24 unconfirmed transactions before it, and at most
25 in a row from one unconfirmed transaction. A payment leaves out a coin that would take
it past that. When the other coins do not reach and the coins left out for this would have
paid, or a named coin is such a coin, the call fails with `TooManyUnconfirmedAncestors`:
wait for a confirmation, or bump the last transaction of the chain. An amount the wallet
cannot pay with those coins either is `InsufficientFunds`. A send of everything leaves
such coins in the wallet and counts them in `left_out_inputs`.

The cheapest transaction for a payment is nearly always one large coin with change, so
small coins are left where they are and a wallet that receives many small payments
collects them. Nothing consolidates them on its own. An app that wants them spent while
fees are low does it itself: `send_all_to_address` to an own address with those coins in
`utxos_to_spend`, or a payment that names them. `select_utxos_with_algorithm` runs the
algorithm it is asked for (Branch and Bound there falls back to a random draw, as in BDK)
and returns a selection the app can pass as `utxos_to_spend`.

**Coins not worth their fee.** A coin that holds no more than its own input costs at the
fee rate asked for is left out: of the coins a payment is selected from, of the coins a fee
bump adds, of the parent's outputs a child spends, and of a send of everything. `send_all_to_address` therefore delivers the most the
wallet can deliver at that rate, and the coins it leaves stay in the balance;
`quote_send_all` and a prepared send say how many they are and what they hold, so the app can
explain the rest. When no coin is worth sending the call fails with `UneconomicalOutputs`.
The same goes for coins that a transaction a server lost also spends (next section but
one): spending them makes the new transaction a replacement, which has to pay that
transaction's fee and beat its rate over its whole size. When that costs more than those
coins bring, a send of everything leaves them out and counts them. Coins that the same
lost transactions connect are judged together. A payment takes a coin of a lost
transaction only when the other coins cannot pay, first one that brings more than it
costs, and then names the rate that takes. A send
of everything that the address rule forces onto such a coin spends it whatever it costs.
A send of everything that takes such a coin pays the lost transaction's rate over its whole
size, every other coin included, and with a large coin under an expensive lost transaction
that is a large fee. The quote and the prepared send show it before anything is sent. To
avoid it, send the dropped payment again or bump it first, so its coin is no longer one a
lost transaction spends, or name the outputs to send in `utxos_to_spend`.
Outputs named in `utxos_to_spend` of a payment are spent as named. A send of everything that
would be over 400,000 weight units fails with `TransactionTooLarge`: name a part of the
outputs per send.

**Change.** Change goes to the lowest address of the primary account's change keychain that
no transaction pays which is confirmed, pending, prepared or of unknown outcome. A quote, a
cancelled or expired prepared send, a send that failed before the broadcast and one the
server refused take no address, so no number of them moves the change of the next send past
what a restore from the seed looks through. An address paid by a transaction that may be in
the network is not used for another one. That holds for a transaction the wallet no longer
tracks, too: one a fee bump replaced, or one the app dismissed, keeps its change address
taken until a transaction that conflicts with it confirms. A fee bump keeps the change
address of the transaction it replaces. Change below the dust limit of its own script goes to the fee.

**Checks.** The address must parse and be of the wallet's network, the amount at least the
address's dust limit, the fee rate between 250 and 1,250,000 sat/kwu (1 and 5,000 sat/vB).
Every transaction signals replace-by-fee. After signing, the transaction is read back against
the layout it was signed from (exactly the planned inputs, owned and signed; each payment
output and its amount; at most one other output, to the planned change address or
destination; a fee of at least the whole rate asked for and at most that plus signature
rounding and change too small to make, worked out from the signed transaction with none of
the code that laid it out; the weight) and is not broadcast when it differs: `TransactionVerificationFailed`.

**Held coins.** A built transaction holds its inputs until it is broadcast, cancelled or, for
a prepared send, 10 minutes old. No other send, selection or fee bump is given a held coin, so
two sends at once never spend the same one. A send that fails or is cancelled frees its
coins. A prepared send lives in memory: `stop` or a restart forgets it, and nothing of it
was sent. A prepared fee bump holds only the coins it adds: the transaction it would replace
stays as it is, can be bumped or boosted another way meanwhile, and of several bumps prepared
for it the first to be broadcast wins (the others fail with `InputsAlreadySpent`).

**Fee quotes and the review screen.** A quote is what a send built right after pays, as long
as the wallet's coins do not change in between: a sync, another send or a prepared send
that holds coins can change them. For the screen where the user confirms a payment, a fee
bump or a child, use the prepared call (`prepare_send_to_address`,
`prepare_send_all_to_address`, `prepare_bump_fee_by_rbf`, `prepare_accelerate_by_cpfp`): it
shows the fee, rate, weight and amount of the very transaction that `broadcast` then sends,
and holds its coins meanwhile. The quotes are for showing a fee before the user has decided. `Accepted` and `Unknown` carry the fee paid.

### Broadcast outcomes

Before a transaction is handed to the server it is put into the wallet and written to the
store with a row in `broadcasts`, in one write. A crash at any later point finds it at the
next open. The connection is checked first, so a server that cannot be reached fails the call
(`Connection`, `Timeout`) with nothing stored and a prepared send still usable. Against a
server that takes the connection and never answers, that is after one Electrum timeout of
10 seconds: a connection that is refused or breaks is tried once more, a timeout is not.
After the hand-over a missing answer ends the call as `Unknown` after 10 more seconds.

One call hands the transaction over once. Every broadcast opens its own connection, which
never sends a request again after a failure, and a reply that does not arrive is `Unknown`.
A slow or broken broadcast does nothing to another one or to a sync.
Nothing in the wallet sends a transaction on its own: not `open`, not a sync. Only
`rebroadcast_transaction` sends one again.

| Result | When | The wallet afterwards |
|---|---|---|
| `Accepted { txid, fee_sats }` | the server took it, or says it already has it, or a sync found it at the server while the call waited | transaction listed, inputs spent, change spendable |
| `Rejected { txid, reason }` | the server answered the only copy ever sent with a refusal it names (`FeeTooLow`, `Conflict`, `MissingInputs`, `TooLongMempoolChain`, `Policy`, `Invalid`), and the wallet took the transaction back and stored that | as before the send: not listed, inputs free, row deleted |
| `Unknown { txid, fee_sats }` | no answer, a broken connection, an answer the wallet does not recognise, or a refusal the wallet did not act on | as `Accepted`, row kept as `Unknown` |

`Rejected` frees the coins, so it is only returned for a first attempt that no sync saw at
the server, and only once the transaction is out of the wallet and its row is deleted on
disk. When that write fails, the wallet was stopped meanwhile, a rebroadcast of the same
transaction started, or another transaction of the wallet already spends its outputs, the
call returns `Unknown` and the transaction stays until a sync settles it. `Rejected` is
therefore still true after a restart.

A send whose fee bump went out while its own answer was awaited is never `Rejected`,
whatever the server said to it: the call returns `Unknown` with the send's own txid. **The
replacement carries the payment**: its coins are spent and the recipient is paid by the
bump, which `list_pending_broadcasts` lists (`replaces_txid` is the send's txid). The
result does not name the replacement. A refusal after the first attempt can be about an
earlier copy ("inputs spent", by itself) and frees nothing: `rebroadcast_transaction` returns its own `OnchainRebroadcastResult`
(`Accepted`, `Refused { reason }`, `Unknown`), none of which changes what the wallet holds
true about the coins, and building the very transaction of a listed row again fails with
`TransactionAlreadyBroadcast` before anything is sent.

An unknown transaction may be in the network, so it and its inputs stay. Then:

- A sync that sees it in the mempool marks it `Accepted`. One that sees it confirmed takes
  it off `list_pending_broadcasts` and keeps the row until the block is six deep: after a
  reorg that takes the transaction out again it is listed again, and marked `Dropped` if
  the mempool lost it. One that sees it displaced by a confirmed transaction, its own
  coins' or an ancestor's, takes it off the list and keeps the row until that block is six
  deep: after a reorg that takes the other transaction out, it is listed again, `Dropped`
  or `Accepted` by what the server has.
- A sync whose server lists no such transaction marks it `Dropped` and frees its inputs only
  when the server confirms that in a second request, the last broadcast attempt ended
  30 seconds ago or more, none runs or started during the sync, **and an earlier sync
  missed the transaction too, at least 60 seconds before**. Until then it stays. A server that was just restarted has an empty mempool for
  a moment: one sync against it frees no coin, and neither do two right after each other,
  as when the app comes to the foreground and the user refreshes. The first
  miss is kept until the server lists the transaction again or the wallet drops it, also
  through syncs that did not ask about it. A rebroadcast of the transaction forgets it,
  whatever its answer, and the entry is `Unknown` until a server accepts or lists it.
  `set_electrum_server` with another server
  forgets every miss: what one server lacks says nothing of the next. Its time is stored
  with the entry, so the second miss can come in a later session of the app: a wallet
  that is only ever open for a moment drops a lost payment too. A transaction the server
  lacks that spends from one it lost goes with that one, at its own first miss: no server
  has it without its parent. A wallet that is opened
  with another server URL than it was closed with keeps the stored misses: change servers
  with `set_electrum_server`.
  The server is asked the same about a tracked transaction that another pending transaction
  of the wallet is in front of, such as a fee bump whose answer was lost.
- When a dropped transaction was a fee bump or a follow-up payment, the wallets count the
  transaction behind it again. The same sync takes that one out too unless the server
  lists it, and marks its entry `Dropped`: it was replaced at the server, or lost with the
  one in front. This goes on until taking one out brings no other back, also in a sync
  that got an answer for only some of the transactions it asked about. So **an entry is
  `Accepted` only while a server lists its transaction**, and a payment whose transactions
  the server all lost has none. A lost one that the wallets still count, because a
  transaction that spends from it is being broadcast or was in the last 30 seconds, is
  `Unknown` until a sync finds it listed again or drops both. An entry that was `Dropped` already and comes to count
  again this way is taken out at once, without two more misses.
- `rebroadcast_transaction` sends the same signed transaction again.

The second request is for the history of one script of the transaction, one of the wallet's
own where it has one. It is not a lookup by txid: servers answer those from a cache that
keeps transactions which left the mempool (electrs does), so the answer would be "I have
it" for good. A history too long to judge by (over 1,000 entries) or a refusal of the
request counts as "do not know" and drops nothing. A connection error ends the lookups of
that sync, and one sync asks about 20 transactions at most; the next one goes on where it
stopped, so with more lost transactions than that each is dropped the second time its
turn comes. A transaction whose unconfirmed parent the histories lack as well, such as the
child of an incoming payment its sender replaced, is dropped with the parent even without
that answer: no node keeps a child without its parent.

A device clock that was set back does not hide any of this: a transaction the server lists
counts although the wallet dropped it at a later time on the clock, and the other way
round. A last attempt stored with a time in the future, made while the clock was ahead,
counts as made when the wallet next opens or syncs, which stores that: the 30 seconds and
the two weeks before a dismissal run from there. A miss from a time that has not come
yet counts from the sync that sees it. A clock that jumps forward does the opposite, and
this is not corrected: every wait is over at once, so an `Unknown` entry can be dismissed
early, a sync does not wait 30 seconds after an attempt and the 60 seconds between two
misses are over. The second sync and the server's second answer are still needed before
anything is dropped.

**Reorgs deeper than six blocks.** A row is deleted when its transaction, or the one it
lost to, is six blocks deep. A reorg that goes deeper finds the transaction untracked: when
the mempool lost it, one sync takes it out of the wallet, it is not listed as `Dropped`,
and the signed transaction is gone, so the payment has to be made again. The rule that a
payment is not paid twice (below) no longer knows it either.

The same holds for a transaction the server accepted and later dropped from its mempool.
A fee bump that is rejected puts the original payment back. One that is dropped does so
only when a server lists the original.

### Dropped broadcasts

A server that does not have a transaction does not make it gone: another node may hold it and
a miner may still confirm it. So a dropped transaction keeps its row, with the signed
transaction, in state `Dropped`:

- It is not in `list_transactions` and its coins are spendable again.
- It stays in `list_pending_broadcasts`, also after a restart, so the app can offer a retry.
- **Retry the payment with `rebroadcast_transaction` or `bump_fee_by_rbf` (or
  `prepare_bump_fee_by_rbf`) on its txid.** The first sends the same transaction; the second
  replaces it with one that spends the same coins. Either way the payment cannot arrive
  twice. From the rebroadcast on the transaction counts as pending again, whatever the server
  answers; a later sync drops it again if the server still does not have it.
- **A new send to an address the entry pays spends one of its coins**, or fails with a
  typed error. See "One payment, paid once" below.
- A new send for another purpose may spend the entry's coins; the dropped entry then cannot
  be sent again or replaced (`InputsAlreadySpent`).
- A dropped transaction that spends an output of another dropped transaction cannot be sent
  again or replaced before its parent is back: both fail with
  `ParentTransactionDropped { parent_txid }` and change nothing. Send the parent again
  first. When the parent cannot be sent again, both fail with `InputsAlreadySpent`: a
  coin of it was spent by another transaction meanwhile, or its entry was dismissed.

A `Dropped` entry ends in one of these ways:

| What happens | The entry |
|---|---|
| a sync sees the transaction at the server again | `Accepted` |
| a sync sees another transaction of its payment that spends one of its coins at the server | off the list, kept unlisted for the rule below; a lost fee bump of the listed transaction too: bump the listed one again instead |
| the transaction confirms | off the list; the transaction is in `list_transactions` |
| a fee bump of it, or a new send to its address that spends one of its coins, is accepted by a server | off the list: the new transaction is the payment's entry |
| a transaction spending one of its coins, or a coin of a transaction it descends from, confirms | off the list, and deleted when that block is six deep |
| `dismiss_dropped_broadcast(txid)` | off the list; the wallet keeps nothing to send again |

`dismiss_dropped_broadcast` takes a dropped entry, and an entry that is still `Unknown` two
weeks after its last attempt (`InvalidInput` otherwise; `TransactionHasDescendant` when a
pending transaction of the wallet spends its outputs). Nodes drop an unconfirmed
transaction after two weeks by default, so by then no sync is likely to say more. The
`Unknown` entry's transaction leaves `list_transactions` and its coins are free again.

**A dismissed transaction can still confirm** when a node kept it. A payment made to the
recipient after the dismissal then comes on top of it: nothing ties the two together any
more. Dismiss only what the user gave up, and prefer `bump_fee_by_rbf`, which cannot pay
twice. A dismissed transaction that a server lists again, in its mempool or in a block, is
tracked again from that sync on: it is back in `list_pending_broadcasts` as `Accepted`
while it is pending, it counts for its payment, and it can be bumped. A dismissal whose
write to the store failed did not happen: the call returns the error and the entry is
still listed.

When a wallet opens it takes no transaction out of its accounts. Only a sync does, and
only one the wallets came to count again in that same sync because its replacement was
dropped. It goes out of every account, also one that counts it only once the replacement
is out of that account too.

A transaction that is dropped, dismissed or refused goes out of every loaded account. An
account can hold a transaction that its own syncs never ask about: one that spends an
output of a transaction of its own, or one that stands behind another transaction, pending
or in a block. Such a transaction is taken out with the others. Left in, it would count again once the transaction in front of it is dropped or
its block is reorganised away, with no server having it. With a transaction go the ones
that spend from it and that the wallet as a whole does not count, like one that lost to a
block which only another account knows of: an account counts a transaction for as long as
it counts one that spends from it. A child the wallet does count stays and keeps its
parent, as while its broadcast is on its way.

**Transactions of an account the app took away.** Taking an address type off the
monitored ones, removing an account, or opening the wallet without it leaves the entries
of its transactions in the list. While an entry spends from such an account or pays it,
the account stays loaded and hidden: it is synced, and its entries are settled, sent again
(`rebroadcast_transaction`) and bumped (`bump_fee_by_rbf`) like any other. Nothing else
shows it: balances, coins, coin choice, addresses, transaction lists and sync results
leave it out, and a call that names it fails with `AccountNotRegistered`. A new send to
the address such an entry pays cannot share a coin with it, and fails with
`UnsettledBroadcastPaysAddress` or `DroppedBroadcastPaysAddress` until the entry is
settled, sent again or dismissed. Adding the type or account again shows it as it is, and
it is unloaded after the sync that finds no entry needing it. A dismissed entry needs
none: while its account is not loaded, a server that lists the dismissed transaction
again does not bring it back.

### One payment, paid once

A server that lost a transaction, or never answered for it, says nothing about the other
nodes. So the wallet keeps every transaction it handed to a server, and knows which
**payment** each belongs to:

- a send starts a payment;
- a fee bump belongs to the payment of the transaction it replaces;
- a new send to an address of a payment that has no settled outcome joins that payment.

A payment is **settled** while a server lists one of its transactions or one is in a
block: an entry of it is `Accepted`, or it is confirmed. Until then any of its
transactions may still confirm: one whose answer is awaited, one that is `Unknown`, one
that is `Dropped`, one that a fee bump replaced. The rule:

> While a payment is not settled, a new send to one of its addresses spends a coin of
> every transaction of the payment, or fails. Only one of them all can then confirm.

- It holds for every new payment, send of everything and CPFP child with a destination, at
  once or prepared, and is checked again when a prepared send is broadcast: the payment may
  have changed since it was built.
- Without `utxos_to_spend` the wallet takes the coins itself, one per transaction of the
  payment that needs one. With named outputs they must include such a coin of each.
- When that cannot be done, nothing is sent and the call fails with
  - `UnsettledBroadcastPaysAddress { txid }` when a transaction of the payment has no
    outcome yet: its broadcast is running, or it is `Unknown`. Its coins are spent as far
    as the wallet counts, so nothing can share them. **Sync and try again**; after two
    syncs a minute apart it is `Accepted` (the payment
    is made) or `Dropped`.
  - `DroppedBroadcastPaysAddress { txid }` when the coins of a dropped transaction are
    named away, spent, or held by a prepared send. Answer the entry first:
    `rebroadcast_transaction`, `bump_fee_by_rbf` or `dismiss_dropped_broadcast`.
  `txid` is an entry of `list_pending_broadcasts` whenever the payment has one that is
  not `Accepted`. It is never an entry a server lists: that one belongs to a payment that
  is settled, and nothing can be done with it.
- So a second send to an address right after a first one whose answer was lost fails until
  a sync has settled the first, and of two sends to one address at the same moment one
  fails. A payment to an address whose earlier payment is `Accepted` or confirmed is a new
  payment and is free.
- A fee bump and a rebroadcast make no new payment and are always allowed: a bump spends
  every coin of the transaction it replaces.
- A transaction that takes the place of earlier ones of its payment becomes the payment's
  only entry in `list_pending_broadcasts` once a server has accepted it. The earlier ones
  are kept, unlisted, and still count for the rule should the new one be dropped too.
  When a server lists one of them again, it is tracked and listed again, and the dropped
  transactions of the payment on its coins leave the list in turn, also ones made after
  it: none of them can be sent again or bumped over the listed one. That holds for a
  lost fee bump of the listed transaction too: it still counts for the rule and for the
  fee of the next bump, and is listed again when a server lists it.
- `dismiss_dropped_broadcast` takes a transaction out of the rule, with the others of its
  payment on its coins that the app does not list, made before it or after it: the ones
  it replaced, a lost fee bump of it that left the list, and one that lost to a
  transaction in a block and waits for that block to be six deep. One that is in a block
  itself stays: it is the payment. The call also accepts
  the txid of an unlisted one.
- A dropped transaction whose coin a payment to someone else took cannot confirm while
  that payment stands, and leaves the list when that payment confirms. A reorg could
  still bring it back, so it counts for the rule until that block is six deep: a send to
  its address in that hour fails with `DroppedBroadcastPaysAddress` naming it. Wait, or
  dismiss it by that txid.
- The rule reads the stored rows and their states only, never which transactions the
  wallet counts at the moment: a wallet counts a transaction before a server answered for
  it, and counts a replaced transaction again when its replacement is dropped. When a
  server loses a fee bump, the transaction it replaced is therefore not brought back
  unless a server lists it: it is not in `list_transactions`, its change is not spendable,
  and the dropped bump can be bumped or sent again.

**What the rule does not cover.**

- It goes by the address. A new address of the same recipient, or an invoice with another
  address, is not covered: the wallet cannot know it is the same payment. Offer the retry
  of the listed entry before a new send.
- Only transactions this store broadcast are known. A store restored from the seed, or
  another device on the same seed, has no rows.
- A dismissed transaction can still confirm (see above).
- A row is deleted when its transaction or the one it lost to is six blocks deep; a
  deeper reorg finds nothing.

A send that the rule forces onto the coin of a dropped transaction is a replacement of it
for a node that still holds that one, and pays as one (next section). It adds confirmed
coins, and unconfirmed ones only as step 4 of a payment does: nodes do not let a
replacement spend an unconfirmed coin the replaced transaction did not spend. A forced
send of everything leaves the unconfirmed coins in the wallet and counts them in
`left_out_inputs`.

### Replacing what a node may still hold

**The wallet never pays more than the fee rate it is asked for.** The fee of every
transaction is the rate times its signed size, rounded up for signature sizes; the only
addition is change too small for an output, which goes to the miner. (A child made by
`accelerate_by_cpfp` pays for its parents by design: there the rate is the one the child
and its parents reach together.)

A transaction can need more than that. When one of its coins is also spent by a transaction
this wallet handed out earlier and a server lost (`Dropped`, replaced by a fee bump that
was itself lost, or dismissed), a node that kept the earlier one takes the new one only as a
replacement: its fee must be at least the fees of everything it takes out of that node's
mempool plus 1 sat/vB of its own size, at a rate above theirs. The wallet compares rates
as a node does, over the size in virtual bytes, and asks for 1 sat/vB more than the
highest. Then every call fails with
`ReplacementFeeTooLow { min_sat_per_kwu }`: `calculate_total_fee`, `quote_send_all`,
`calculate_send_all_fee`, the prepared and direct sends, `bump_fee_by_rbf`,
`accelerate_by_cpfp` (for a second child where a first one was lost) and their prepared
forms. Nothing is built or held. Show the user that rate and ask again with it; at that
rate the call does not fail for its fee again. When the transaction cannot be made at
the rate it would need, for its funds say, the call fails with that reason and names no
rate. A minimum above 1,250,000 sat/kwu is
`FeeRateTooHigh`.

A node also refuses a replacement that pushes more than 100 transactions out of its
mempool. The wallet does not count them: a wallet with that many lost transactions on one
set of coins gets the refusal from the server.

What a node can ask is worked out from the stored transactions, as the most any mempool
could hold of them:

- Versions of one payment (a send and its fee bumps) spend the same coin, so a node holds
  one of them: the best paid counts, not their sum, however many there are.
- Transactions that share no coin can sit in a mempool together: their fees add up.
- A transaction counts with the stored transactions that spend from it, such as a child
  made by `accelerate_by_cpfp`: a node drops those with it. Of those that share a coin,
  the versions of one child say, a node holds one, and the best paid counts.
- The rate to beat is the highest rate a transaction on the same coin reaches, alone or
  together with a set of the stored transactions that spend from it. Bitcoin Core before
  cluster mempool compares with the rate of each
  transaction that shares a coin with the new one, and with cluster mempool with the
  rate of the chunk it would be mined in; this is never below either. The rate of a
  child alone is not a rate to beat: after a parent at 1 sat/vB and a child at 100 are
  both lost, a spend of the parent's coins pays the fees of the two and its own relay,
  not 101 sat/vB.
- A dismissed transaction counts like any other. The wallet forgot it; a node may not have.
- A confirmed transaction, and one that lost to a confirmed transaction, no longer count.

A stored transaction that spends an unconfirmed coin's ancestor differently than the
wallet does now cannot be in a mempool with the new transaction, and does not count.

Both are what a node could ask or more, never less. The fee is exact for payments with fee
bumps, for sends that span several of them, and for a transaction with children and
versions of those. Where stored transactions share coins crosswise (two sends that each
took a coin of the other's payment, or children of different parents on one coin) it can
be above what a node would ask. The rate is exact for a transaction with any number of
children, and can be above what a node would ask where children have children of their
own.

The rate named is one at which the call makes its transaction: the wallet asks itself
again at each rate a refusal names until the transaction is made. After 16 refusals it
stops and names the last rate it tried, which was refused too: the call at that rate
names the next. The rate named is not always the
lowest such rate. Which coins a call takes depends on the rate: coins drop out and change
disappears as the rate goes up, and a rate below the one named can work with other coins.
With coins under two unrelated lost transactions at very different rates, the coin that
brings most is taken first and can be the one under the dearer transaction: naming the
outputs in `utxos_to_spend` can give a lower rate.
In the random histories of `tests/fee_rule.rs` a fee at a rate the wallet named was
never more than twice what a node asks. A payment whose coins cannot pay what the
transactions on them ask at any rate takes another coin. In step 4 the coins that bring most after
their own fee come first, whether a lost transaction spends them or not, so the payment
takes as few coins as pay it. With other coins to choose from, a lower rate may still be
possible with `utxos_to_spend`.

With `utxos_to_spend`, and in a send of everything that has no coin of an unsettled
payment to spend, the wallet does not check that a replacement adds no unconfirmed coin. A node that still
holds the replaced transaction refuses such a transaction, and one that does not takes it.

### Fee bumps

`bump_fee_by_rbf` needs a pending transaction whose inputs are all the wallet's, that signals
replace-by-fee, whose outputs no pending transaction of the wallet spends, and a rate at least
1 sat/vB above its current one. When the store has another transaction that
spends one of the same coins (an earlier bump a server lost, say), a node may still hold
that one, so the bump must pay for it too, as the section above describes:
`ReplacementFeeTooLow { min_sat_per_kwu }` gives the rate, and a bump at that rate pays
that rate and no more. Thirty bumps of one payment each cost their own rate. The replacement keeps the payment
outputs and takes the fee from the change. When the change does not reach, it adds the largest confirmed outputs that
are worth their fee at the new rate, and at the rate the transactions on the original's
coins ask when that is higher, from any account, and what they leave becomes change,
also when the original had none. A transaction whose only output is the wallet's (a child
made by `accelerate_by_cpfp`, a send of everything to an own address) pays the higher fee out
of that output. A send of everything to someone else has nothing to take the fee from: with
no confirmed output to add it fails with `NoChangeOutput`. With outputs to add that do not
reach the new fee, a bump fails with `InsufficientFunds`. The transaction it replaces
leaves the list at once.

A transaction this store did not broadcast that has a pay-to-witness-script-hash output is
not replaced: `TransactionMayFundChannel`. It may be the funding transaction of a channel
of the Lightning node that used the same seed before, and a replacement has another txid,
so the channel would never open. `accelerate_by_cpfp` speeds it up and leaves the txid as
it is. A send of this wallet to such an address has a row and can be bumped. A taproot
channel is not covered: its funding output looks like any taproot payment, so refusing it
would refuse every bump of a taproot payment made on another device.

A lost fee bump whose original a server lists has no entry: `rebroadcast_transaction` of
it fails with `TransactionNotFound`, and the app bumps the original again. A dropped fee
bump whose original is dropped too is sent again like any dropped transaction.

When a pending transaction of the wallet spends an output of the one to bump, replacing it
would cancel that transaction too. The call fails with
`TransactionHasDescendant { descendant_txid }`, which names the last transaction of that
chain: bump that one, by RBF or with a child, and miners take the chain with it. A
prepared bump whose original got such a transaction before `broadcast` fails the same way.

`accelerate_by_cpfp` without a fee rate reads the server's 2-block estimate and fails with
`FeeEstimateUnavailable` when there is none. The child pays to a change address of the wallet
unless a destination is given.

A child spends the parent's outputs that are the wallet's and hold more than their input
costs at the child's rate. When none does, or when what they hold after the child's fee
is below the dust limit, the call fails with `UneconomicalOutputs`.

`calculate_cpfp_fee_rate` counts the child, sized for the destination it will pay to, the
parent, and the parent's unconfirmed ancestors whose fees the wallet knows, which are its own
transactions. An ancestor that pays the target rate together with what it spends from is
left out with those: a miner takes it for its own fee, and counting that fee would leave the
parent below the target. The rate is for the child that is built, without the outputs not
worth spending at it. When no child the wallet can build pays that rate, because the
parent's outputs hold too little, the call fails with `UneconomicalOutputs` and names no
rate. The wallet does not see an ancestor paid from coins of others, nor
other descendants of those ancestors, so below an incoming payment that itself waits on a
cheap parent the rate can be too low; a second, higher bump of the child corrects that. When the wallet does not
know the parent's own fee (an incoming payment whose inputs the server did not hand out) the
call fails with `TransactionFeeUnknown`, and so does `accelerate_by_cpfp` without a rate:
pass a rate.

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
| `events` | `id` (rising, never used twice), `data` (the event as JSON), deleted when acknowledged |
| `broadcasts` | `txid`, `raw_tx` (the signed transaction), `state` (`unknown`, `accepted`, `dropped`, `confirmed`, `conflicted` for one that lost to a confirmed transaction not yet six deep, `retired` for one that is listed no more but can still confirm, counts for its payment and keeps its change address taken, `dismissed` for one the app dismissed, which only keeps its change address), `kind` (`send`, `send_all`, `rbf`, `cpfp`), `replaces_txid`, `fee_sats`, `created_at`, `last_attempt_at`, `attempts`, `payments` (the txids of the first transaction of each payment it belongs to), `missed_at` (when a sync first found the server without the transaction, empty once a server has it, it is sent again or it is dropped) |

`PRAGMA user_version` is the schema version (4). Versions 1 to 3 were written only by builds
from before the first release and are refused as `StoreCorrupt`: delete the store and scan again.
The wallet has one write: the staged change
sets of every account, the sync times queued with them, the `broadcasts` rows and the
events that tell the change go out in
one transaction, whichever call makes it (a send, a sync, a new address, `stop`). So a sync
result commits with its sync time and with the rows it settled, a sent transaction with its
row, and a change set never reaches the disk without the row changes that belong to it. A
write that fails leaves everything staged for the next one. No transaction is open during
network work. When the wallet opens, rows that disagree with the loaded wallets are brought
in line. A `broadcasts` row is deleted when its transaction is six blocks deep, when a
transaction that spends one of its coins or an ancestor's is six blocks deep, or when a
refused first attempt is taken back. `stop` after a panic under the wallet's lock writes
nothing that was staged: the store keeps what the last whole write left.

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
| `InsufficientFunds` | the spendable or chosen outputs do not cover amount and fee, or only unconfirmed coins would and the payment has to spend a coin of a lost transaction | lower the amount or the rate, or settle the dropped payment first |
| `UneconomicalOutputs` | a send of everything or a child where no coin holds more than its fee, or what is left is below the dust limit; a CPFP target no child can pay | lower the rate |
| `NoSpendableOutputs` | nothing to send, or the transaction has no output of the wallet to spend | nothing to do |
| `UtxoNotSpendable` | a named output is unknown, spent, immature, untrusted or held by another send | list the spendable outputs again |
| `TransactionTooLarge` | the transaction would be over 400,000 weight units | send in parts, or name fewer outputs |
| `TransactionNotFound` | the wallet has no such transaction, or does not count it any more: it was replaced, dismissed, or dropped without an entry | sync |
| `TooManyUnconfirmedAncestors` | the coins that would pay sit at the end of a chain of unconfirmed transactions: the transaction would have more than 24 before it, or be the 26th in a row | wait for a confirmation, or bump the last transaction of the chain |
| `TransactionMayFundChannel` | a fee bump by RBF of a transaction this store did not broadcast that has a P2WSH output | use `accelerate_by_cpfp` |
| `TransactionAlreadyBroadcast { txid }` | the transaction just built is one `list_pending_broadcasts` lists | `rebroadcast_transaction(txid)`, or `bump_fee_by_rbf` |
| `TransactionAlreadyConfirmed` | a fee bump or rebroadcast of a confirmed transaction | nothing to do |
| `TransactionNotOwned` | a fee bump by RBF of a transaction with inputs of someone else | use `accelerate_by_cpfp` |
| `TransactionNotReplaceable` | it does not signal replace-by-fee | use `accelerate_by_cpfp` |
| `TransactionHasDescendant { descendant_txid }` | a pending transaction of the wallet spends its outputs | bump `descendant_txid` instead |
| `DroppedBroadcastPaysAddress { txid }` | the send pays an address of a payment that is not settled and cannot spend a coin of one of its dropped transactions | `rebroadcast_transaction(txid)`, `bump_fee_by_rbf(txid, ..)` or `dismiss_dropped_broadcast(txid)` |
| `UnsettledBroadcastPaysAddress { txid }` | the send pays an address of a payment one of whose transactions has no outcome yet | `sync`, then send again |
| `ParentTransactionDropped { parent_txid }` | a rebroadcast or fee bump of a dropped transaction whose parent is a dropped entry that can be sent again | `rebroadcast_transaction(parent_txid)` first |
| `TransactionFeeUnknown` | the wallet does not know every input of the parent, so not its fee | pass a fee rate to `accelerate_by_cpfp` |
| `ReplacementFeeTooLow { min_sat_per_kwu }` | from any call that builds or quotes a transaction: at the rate asked for it would not replace a transaction this wallet handed out earlier that spends one of the same coins. A bump replaces its original, so it gets this at any rate that does not pay the original's fee plus its own relay at 1 sat/vB above the original's rate | ask again with `min_sat_per_kwu`; the wallet does not raise the rate itself |
| `NoChangeOutput` | the bump has no change to take the fee from and no confirmed output worth adding | use `accelerate_by_cpfp` |
| `FeeEstimateUnavailable` | the server has no estimate for the target | pass a fee rate |
| `InputsAlreadySpent` | an input of a prepared, stored or dropped transaction was spent meanwhile | for a prepared send: build it again. For a tracked or dropped payment: `sync`, then check `list_transactions` for the transaction that spent the coin. It may be a replacement that already paid the recipient (a fee bump from another device, for one), so do not send the payment again before that |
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

`tests/payments.rs` checks the rule of "One payment, paid once" on random histories: sends,
named coins, sends of everything, children, prepared sends and fee bumps, sends whose
answer is awaited (and sent again meanwhile), writes that fail, a stop during a broadcast,
fee bumps, rebroadcasts, dismissals, syncs, restarts and reorgs, an address type that is
removed and added again or missing after a restart, and a change of server, against a
server that forgets transactions and gets them back and a miner that confirms anything
ever handed over, up to six blocks deep. Two oracles judge every new transaction. One takes a payment as settled from the
wallet's list, as an app does. The other reads the fake server and chain alone: a payment
no server listed for as many syncs as the wallet needs to drop a transaction, each a
minute after the one before, is not settled whatever the wallet lists, with no margin on
that number. No sync may bring a transaction into the wallet that the server does not
have. After quiet syncs the list must say what the server has and a settled
payment must leave a new send alone, and an app that does what each error says must get
its payment out. After every step the stored events, applied to the list the app had,
must give the wallet's list. A failure prints its seed, its history, the stored rows and the model.
A seed repeats its history, txids included: the tests fix where change goes, which is
random otherwise, and pick from lists in an order that does not depend on the clock.
`PAYMENTS_TRACE=1` prints a history that held. The model goes by what the wallet could
know: a dismissal takes the unlisted versions the wallet's rows did not have in a block,
and a transaction made while the app had dismissed another of its payment does not have
to share a coin with that one when a server lists it again. The seeds that found
something are kept in `the_histories_that_found_something_hold`. More histories:

```bash
PAYMENTS_SEEDS=100000..100200 cargo test --lib no_history_pays_a_payment_twice_long -- --ignored
```

`tests/stress.rs` runs random calls from several tasks at once, with failing writes and a
wallet stopped part way, and checks that the wallet settles and that the store holds what
memory holds. More rounds:

```bash
STRESS_ROUNDS=12 cargo test --lib random_calls_from_several_tasks_keep_the_wallet_whole_long -- --ignored
```

`tests/fee_rule.rs` checks the fee rule of "Replacing what a node may still hold" the same
way, on wallets of one and of four address types: no transaction pays more than its rate
(plus change too small to make), and each pays what a node could ask of it, found by trying
every mempool a node can have, with none of the code that builds a transaction. That node
asks for the fees of what it drops and the relay of the new transaction, for a rate
1 sat/vB above each transaction that shares a coin with it, and for no unconfirmed coin
that those did not spend from. At a rate the wallet names the fee is at most twice what
that node asks, and the rate at most twice a lower one at which the call is made.
Histories have small coins and named coins. More histories:

```bash
FEE_RULE_SEEDS=1000..1400 cargo test --lib no_call_pays_more_than_its_rate_or_less_than_a_node_asks_long -- --ignored
```

The regtest tests need bitcoind and electrs from bitkit-docker
(`docker compose up -d bitcoind electrs`):

```bash
cargo test --lib modules::onchain_wallet::tests::regtest -- --ignored --test-threads=1
```

`ONCHAIN_WALLET_ELECTRUM` (default `tcp://127.0.0.1:60001`) and
`ONCHAIN_WALLET_BITCOIND_RPC` (default `http://127.0.0.1:43782`) point them at another
chain. Three of them, with `node_restart` in their names, restart bitcoind themselves and
fail without their setup: a node started with `persistmempool=0`, so that a restart
empties the mempool, and the command that restarts it in `ONCHAIN_WALLET_RESTART_BITCOIND`
(`docker restart <the bitcoind container>`). Skip them otherwise (`--skip node_restart`),
and start the node with its usual arguments again afterwards.

The tests pay from the node's own wallet. They mine 101 blocks for it only when it holds
less than 1 BTC, on a chain of fewer than 1,000 blocks: regtest halves the block reward every 150 blocks, so on an older
chain mining adds no coins, and a node wallet that ran dry (`Insufficient funds` from
`sendtoaddress`) needs a new chain.
