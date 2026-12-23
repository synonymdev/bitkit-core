# Changelog

## Unreleased

- Add `pubky_session_list_files`, which returns the names of all files directly in a directory, `/priv/` directories included, from every page of the listing. It takes a grant session and reads from the homeserver the grant names; a cookie session is refused with `PubkyError::Identity`. A missing directory is an empty list; a refusal is an error, as for `pubky_session_get`, and so is a list that can't be read to its end within 1,000 pages of up to 1,000 entries and 64 MiB of names. A file written or deleted while the pages are read can be missing. `pubky_session_list` stays as it is.
- Add `pubky_session_is_current`, which tells whether the identity behind a grant session still names the session's homeserver, by its record fetched past every cache. `false` means that the record names another homeserver or none, or that a newer one in the caches does; a record that can't be fetched, isn't found or doesn't verify is `PubkyError::Transport`. Both calls take the optional `timeout_ms` of `pubky_session_get`.
- `fetch_legacy_paykit_state` and `read_legacy_paykit_backup` also return the payments of Bitkit 3.2 that its ledger has no attempt for, as `payment_attempts`: subscription periods paid by hand, requests paid in USDT and requests paid before Bitkit 3.1. They come from the proofs the wallet sent to the payee. The `attempt_id` is the proof's event ID, `admitted_at` the time it was written, and the amount that of the request. An unresolved attempt with a proof for the same request and period is `Succeeded`: it keeps its `attempt_id`, and the time and `is_automatic` are the proof's, the amount the request's. Proofs that Bitkit 3.2 had set aside as invalid or replaced are left out. Payee and request ID have to be the same in the proof and the request, a subscription's proof has to name the period, and the amount has to be in BTC, USD or USDT; otherwise nothing is added. This is for showing the history only.
- `fetch_legacy_paykit_state` and `read_legacy_paykit_backup` return the `note` of the request behind each payment attempt and receipt from Bitkit 3.2, or the subscription's name, and whether an Allowance made the attempt, as `is_automatic`. A request that is no longer in the state, can't be read or came in two versions has no note. This is for showing the history only: `LegacyPaykitPaymentAttempt` and `LegacyPaykitReceipt` have the new fields without a default.
- `fetch_pubky_file_bounded` and `pubky_session_get` take an optional time limit in milliseconds, `timeout_ms`, as a new last argument. It has a default for Swift and Python callers; Kotlin callers have to pass it, with `null` for no limit. When it is over the read is stopped and its connection closed, and the call returns `PubkyError::Transport`; zero is `InvalidInput`. Without it the calls behave as before.
- Add the wallet's side of Pubky Swaps on Pubky Dispatch, for swaps from Lightning to on-chain: `pubky_swaps_dispatch_new_keys`, `pubky_swaps_dispatch_lockup_sat`, `pubky_swaps_dispatch_check_quote`, `pubky_swaps_dispatch_check_contract` and `pubky_swaps_dispatch_advance`. The app exchanges the messages and keeps the swap's record with Paykit v0.2; nothing changes for swaps over iroh.
- `decode`, `get_lnurl_invoice`, `get_lnurl_invoice_for_pay_data` and `lnurl_auth` give up on an LNURL server that has not answered a request within 30 seconds, instead of waiting for it without end.
- `fetch_legacy_paykit_state` no longer returns `StateUnavailable` for good when an update stopped Bitkit 3.2 in the middle of a write. It waits at most ten seconds for such a write to end, then reads the state as it is.
- `onchain_broadcast_raw_tx` sends the transaction at most once per call instead of trying again by itself after a lost reply, so an `ElectrumError` whose details start with `Broadcast failed: Electrum server error:` answers the only attempt that was made. After any other `Broadcast failed:`, which names the cause of that one attempt, the transaction may be out.
- Pubky Swaps: a panic while a swap's lock, the quote cache or the swap store was held no longer makes every later `pubky_swaps_advance` of that swap, route, commit, restore or `init_db` panic; the next call takes the lock over and continues from the swap record last saved. A panic in the blocking work behind `pubky_swaps_advance` or in `pubky_swaps_commit_route`'s chain-tip read returns `PubkySwapError::Chain` with the panic message, as `<task> task panicked: <message>`, and a provider whose offer or swap-list task panics is skipped and logged. `get_orders` returns `BlocktankError::DatabaseError` for a saved order whose state it does not know, instead of panicking.
- A Trezor or Jade transport callback failure that UniFFI reports to Rust, such as a Kotlin exception, now fails only the call in progress with that call's own error (`TrezorError::TransportError`, `ConnectionError` or `IoError`; `JadeError::IoError`) instead of panicking inside the transport, and the panic message is logged. A `TrezorUiCallback` that throws cancels the PIN or passphrase request (`PinCancelled`, `PassphraseCancelled`) and nothing is sent to the device in its place. A throwing `get_pairing_code` is treated like a user cancel: trezor-connect-rs retries the pairing a few times, then fails the connect, and no code is ever sent. When Trezor's `get_chunk_size` throws, chunk reads and writes are refused until it answers again, and when Jade's throws, `jade_connect` fails and closes the device it had opened.
- Android and iOS: `trezor_disconnect` ends a `trezor_connect` that is still running, which then returns `TrezorError::UserCancelled`. The cancelled connect no longer reaches the device, clears its stored pairing or saves a pairing once a newer connect to the device has started, and the next connect to the same device waits for the native call it is still in.
- `OnchainWallet` sends and bumps fees. `send_to_address` and `send_all_to_address` take a fee rate (`OnchainFeeRate`, sat/kwu) and return `OnchainSendResult`: `Accepted`, `Rejected` with a reason (the transaction is out of the wallet, its coins are free, and that is stored, so it holds after a restart) or `Unknown` (no usable answer, or a refusal the wallet could not act on: the transaction and its spent coins stay until a sync settles it or `rebroadcast_transaction` sends the same transaction again). One call hands a transaction to the server once, over a connection of its own that never resends, so a refusal is never the answer to a second copy; `rebroadcast_transaction` returns `OnchainRebroadcastResult` (`Accepted`, `Refused`, `Unknown`), none of which frees coins. A transaction a sync finds missing at the server is kept as `Dropped` in `list_pending_broadcasts` with its signed bytes: its coins are spendable again, `rebroadcast_transaction` and `bump_fee_by_rbf` retry it without a risk of paying twice, a sync that sees it again restores it, and `dismiss_dropped_broadcast` forgets it (also an entry still `Unknown` two weeks after its last attempt). A sync decides that a server lost a transaction from the history of one of its scripts, not from a lookup by txid, which servers such as electrs answer from a cache; it asks about at most 20 transactions and stops at a connection error. A new send to an address a `Dropped` entry pays spends one of that entry's coins, so only one of the two can confirm, or fails with `DroppedBroadcastPaysAddress` naming the entry; a new address of the same recipient is not covered. A dropped transaction whose parent is dropped too is not sent again or replaced before the parent (`ParentTransactionDropped`). A confirmed broadcast keeps its row, unlisted, for six blocks, so a reorg followed by a loss is reported. Building a transaction that is already listed returns `TransactionAlreadyBroadcast`. A transaction is written to the store before it is handed to the server, so a crash never forgets one that may be in the network, and a server's "already in mempool" or "already in chain" is a success. `prepare_send_to_address`, `prepare_send_all_to_address`, `prepare_bump_fee_by_rbf` and `prepare_accelerate_by_cpfp` return a signed `PreparedOnchainSend` (txid, inputs, recipient amount, fee, fee rate, weight) to `broadcast` or `cancel`, for the screen where the user confirms; it holds its coins for up to 10 minutes, and two sends never pick the same coin. Also `calculate_total_fee`, `calculate_send_all_fee`, `quote_send_all`, `list_spendable_outputs`, `select_utxos_with_algorithm`, `bump_fee_by_rbf`, `accelerate_by_cpfp`, `calculate_cpfp_fee_rate`, `calculate_cpfp_fee_rate_for_target`, `estimate_fee_rates` (the server's estimates, fetched when called and never at startup) and `list_pending_broadcasts`. The wallet lays out every transaction itself and checks the signed one against that layout: exactly the planned inputs and outputs, and a fee of at least the whole rate asked for. Every transaction signals replace-by-fee. A coin that costs more to spend than it holds at the rate asked for is left out of payments, fee bumps and sends of everything, so a send of everything delivers the most the wallet can and reports the coins it leaves, and a wallet of many small coins pays at any fee rate its coins can carry. A send of everything can be limited to named outputs. Change goes to the lowest change address no transaction that may be in the network pays, so refused, cancelled and quoted sends take none, and a fee bump keeps its original's. A fee bump adds a change output when it adds coins, folds change below the dust limit into the fee, and can replace a transaction whose only output is the wallet's. An unconfirmed output is trusted, for the balance and for spending alike, only when every input of its transaction is the wallet's, whichever address it pays to. New `OnchainWalletError` cases cover the address, amount, fee rate, funds and fee-bump preconditions; adding them changes exhaustive Kotlin `when` and Swift `switch` statements over the error, which is source breaking. The wallet writes every account's changes, sync times and broadcast rows in one store transaction, whichever call makes the write. The store's schema v1 gains a `broadcasts` table; a store made by an earlier build of this unreleased version must be deleted.
- Add `OnchainWallet`, an on-chain wallet on `bdk_wallet` 2 that will replace the one inside ldk-node. `OnchainWallet.open` loads the wallet from one SQLite file under `storage_path` (`onchain_wallet.sqlite`, rollback journal) with no network call, so the balance, transactions, UTXOs and addresses of the last sync are there at once and offline; `sync` (a full scan for an account that never had one, incremental after) and `full_scan` update it from an Electrum server, which `set_electrum_server` changes without reopening. Accounts use ldk-node's descriptors (BIP 44/49/84/86, account 0 per monitored address type plus accounts at index 1 and above checked against their xpub), and the address, balance, monitored-type, primary-type and account calls keep ldk-node's names. The store holds public data only. A store of another seed or network returns `SeedMismatch` or `NetworkMismatch`, and an unreadable one `StoreCorrupt`, which `onchain_wallet_delete_store` and a `full_scan` recover from. A new address is stored before it is returned, and an app moving from ldk-node reveals up to ldk-node's last index per address type after the first open (`reveal_receive_addresses_to`, at most 10,000 addresses per call, else `RevealLimitExceeded`). Only one process may open a store. Events are not in yet. The crate becomes a Cargo workspace with ldk-node's `bdk-wallet-aggregate` vendored under `crates/`.
- Add `pubky_revoke_grants_for_path`, which ends every grant of an identity that names a given path, so a wallet can disconnect an app, and returns how many ended. A grant that covers the path only through a folder above it, root included, is kept.
- Add `pubky_deliver_companion_message`, which sends an already signed message (up to 2,008 bytes) over the companion claim channel of a Pubky grant auth URL, without the identity key and without approving the grant.
- A panic in the blocking work behind the sweep and legacy recovery calls and `onchain_broadcast_raw_tx` returns that call's own error (`SweepFailed` or `TaskError`) with the panic message, as `<task> task panicked: <message>`. A panic on an xpub watcher's thread no longer leaves the watcher silently dead: during startup `onchain_start_watcher` returns `WatcherError` with the panic message, and afterwards the listener gets a last `WatcherEvent::Error` and the watcher id is free to start again. `onchain_stop_watcher` for a watcher that is not running now succeeds instead of returning `WatcherError`, so the apps can still remove the wallet or switch servers after such an error. An `EventListener` failure that UniFFI reports to Rust, such as a Kotlin exception, no longer stops its watcher; the failure is logged and the watcher keeps running. The Swift protocol cannot throw, and a Swift trap still crashes the app. A panic while the watcher list is locked no longer makes every later watcher start and stop fail.
- A panic or cancellation in the work behind `decode`, the LNURL calls, the sweep and legacy recovery calls, `blocktank_wipe_all` and `wipe_all_databases` now returns that call's own error (`RequestFailed`, `SweepFailed` or the database error, with the panic message where the error has a field) instead of a Kotlin `InternalException` or Swift internal `rustPanic` error. Other exported async calls already returned their own error or an empty value, and now log the failure. A panic while the activity database is locked no longer makes every later activity call fail, and a panic in Android's Bluetooth init returns `false` instead of aborting the app.
- BIP 321 amounts follow the BIP's grammar (`*digit [ "." *digit ]`, decimal BTC) and are parsed with integer math instead of `f64`: `amount=1e3` no longer reads as 1,000 BTC nor `inf` as the largest amount, and an amount with an exponent, unit, comma or sign is invalid. An on-chain amount must be whole satoshis, and an invalid one stays 0, as before; beside a Lightning invoice or LNURL-pay the amount may go down to a millisatoshi. `bitcoin:?amount=…&lightning=<BOLT11>` returns `InvalidAmount` when the amount is invalid, differs from the invoice's amount (compared in millisatoshis), or the invoice states no amount or zero. `bitcoin:?amount=…&lightning=<LNURL>` decodes an LNURL-pay with `min_sendable` and `max_sendable` set to the amount, so the apps treat it as fixed, and returns `InvalidAmount` when the amount is invalid, zero, outside the service's range, or beside a non-pay LNURL; zero and malformed amounts are refused before the LNURL is fetched.
- Android: the native library is built for size (opt-level `z`, LTO, one codegen unit), so its arm64 library shrinks from 46.9 MB to 26.8 MB and its armeabi-v7a library from 32.3 MB to 20.3 MB.
- The iOS package links in one app with Paykit v0.2: its headers sit in their own `bitkitcoreFFI` folder, and BLAKE3 is built as pure Rust, so the two libraries no longer clash over `module.modulemap` or BLAKE3's C symbols.
- `pubky_swaps_route_paykit_payment` in `MostPrivate` asks no swap provider for a quote when a service leg is at least as private as a swap (hash- or point-locked), and pays through that leg.
- `paykit_route_payment` takes `paykit-router` from pubky/paykit-rs master: a service leg whose atomicity is `direct` or `fiat_attested` is no longer taken, and `Fastest` always asks the cheapest swap provider for a quote.
- `paykit_route_payment` routes a bitcoin amount with the Paykit Router (`paykit-router` from pubky/paykit-rs v0.2). `PaykitRouteRequest` gains an optional `mode` (`PaykitRouteMode`: `Cheapest`, the default, `Fastest`, `MostPrivate`), a defaulted last argument for Swift and Kotlin callers, which also decides between a service leg and a Pubky Swaps route; `MostPrivate` asks swap providers for quotes one at a time and stops at the first usable one, and `Fastest` takes a quicker route that costs at most 1% of the amount more. Routes stay as before in the default mode, except that an on-chain endpoint whose value is no address of its network and type is no longer paid (swaps included), a service or swap quote must hold 5 s past now, legs that debit the same are ordered by atomicity then service name, and a bitcoin leg that debits another asset is no longer taken. Other assets route as before. A service leg whose atomicity is unknown is no longer taken, whatever its asset.
- Approving a Pubky grant request refuses a relay that is not an absolute HTTP(S) URL up front, so a signup request whose approval cannot be delivered no longer creates the account first.
- `fetch_pubky_profile`, `fetch_pubky_contacts` and Pubky Swaps' provider delegation check read the files of a raw or `pubky`-prefixed key, instead of failing on an address the Pubky storage parser refuses.
- Add Pubky identity calls ported from Paykit v0.1, so the apps can drop Paykit v0.1: grant-session sign-up, sign-in, import and revoke (`pubky_grant_*`, `pubky_import_grant_session`, `pubky_revoke_grant_session`), Ring-style approval of an app's grant request with an optional signed companion claim, grant requests the app creates for a signer to approve (`pubky_start_grant_auth`, `pubky_await_grant_auth`, `pubky_cancel_grant_auth`), for Paykit v0.2 enrollment, Pubky app profile read, write and delete with revisions (pubky.app and Pubky social v1 layouts), avatar upload, follows, bounded file reads, directory pages, identity record republish (`pubky_republish_identity`), and public-key helpers. `pubky_secret_key_from_mnemonic` derives the identity key exactly as Paykit v0.1 did, so no user's Pubky identity changes. `pubky` moves to 0.16.2, so `resolve_pubky_url` returns the `/storage/<key>/` form, `PubkyAuthDetails` gains `client_id`, and Android apps must call `to.bitkit.services.RustlsInit.nativeInit(context)` once before any Pubky call (breaking). `PubkyError` gains `InvalidInput`, `Refused`, `Identity`, `SignupCodeRejected`, `Transport` and `ConcurrentUpdate`, and `pubky_session_put`, `pubky_session_delete` and `pubky_session_list` report a 401 or 403 as `Identity` and a retryable restore failure as `Transport` (breaking).
- Hardware-wallet receive metadata is kept per payment. `add_pre_activity_metadata` and `upsert_pre_activity_metadata` no longer drop a hardware wallet's pending receive row when another payment's row lands at the same address, and a received hardware activity takes only its own row (by activity id, else txid, else an address row that names no transaction) instead of consuming every row at the address. Main-wallet receive rows keep one row per address.
- Jade QR mode: `jade_parse_account_export` reads the account a Jade shows as an animated `ur:crypto-account` QR (Options > Wallet > Export Xpub), and `jade_qr_pin_reply` answers a locked Jade's QR PIN request through Blockstream's PIN server, so the apps can add, unlock and sign with a Jade by QR codes alone.
- Remove Blocktank order, CJIT and gift support, since Blocktank no longer sells channels. Gone: `create_order`, `open_channel`, `refresh_active_orders`, `get_min_zero_conf_tx_fee`, `estimate_order_fee`, `estimate_order_fee_full`, `create_cjit_entry`, `refresh_active_cjit_entries`, `get_payment`, `gift_pay`, `gift_order`, `get_gift`, `register_device`, `test_notification`, `blocktank_remove_all_orders`, `blocktank_remove_all_cjit_entries`, the `regtest_*` functions, `calculate_channel_liquidity_options` and `get_default_lsp_balance`, with the types only they used (`CreateOrderOptions`, `CreateCjitOptions`, `IBt0ConfMinTxFeeWindow`, `IBtEstimateFeeResponse`, `IBtEstimateFeeResponse2`, the `IGift*` types, `ChannelLiquidityParams`, `ChannelLiquidityOptions`, `DefaultLspBalanceParams`). `get_orders` and `get_cjit_entries` lose their `refresh` parameter and read only the saved records (breaking). Saved orders and CJIT entries, `upsert_*`, `blocktank_wipe_all`, `get_info` and `update_blocktank_url` stay, so past activity and older backups keep working. `Scanner::Gift` is gone: a `bitkit://gift-…` link now fails to decode like any other unsupported input. Removing a `Scanner` case changes exhaustive Kotlin `when` and Swift `switch` statements over it, which is source breaking.
- `get_info` reads only the on-chain fee rates, so a fee service that serves just `onchain.network` and `onchain.feeRates` works: `IBtInfo` keeps only `onchain`, and `IBtInfoOptions` and `IBtInfoVersions` are gone (breaking). A failed fetch's error keeps the HTTP status, as `Request failed with status 503 Service Unavailable`.
- Pubky Swaps: `PubkySwapRouteStatus` gains `payment_hash_hex`, the hold invoice's hash, also for a swap `pubky_swaps_restore` rebuilt, so the app can stop advancing a swap whose payment failed. It defaults to empty in the Swift and Kotlin initializers.
- Update the locked `serde_json` to 1.0.157.
- Paykit router amounts carry their asset: `PaykitRouteRequest.amount` and `ServiceRouteLeg.delivered`/`debit` are `PaykitAmount` (asset, decimals, smallest-unit integer), and `PaykitRouteRequest.balances` lists what the wallet can spend per asset and rail, replacing `amount_sat`, `lightning_spendable_sat`, `onchain_spendable_sat`, `delivered_sat` and `debit_sat` (breaking). A USDT0 balance pays a contact's `usdt-arbitrum-address` directly, and a leg may deliver USDT for a sats debit. A request with an unknown asset, wrong decimals, a balance on a rail that can't pay its asset, two balances for one rail or legs debiting different assets returns `InvalidRequest`.
- Add `paykit_route_filter_endpoints`, the endpoint filter the router uses: it splits a contact's endpoints into routable ones and skipped ones with a reason (`UnknownIdentifier`, `OtherNetwork`, `EmptyValue`), so the apps stop dropping endpoints silently.
- `LightningActivity` gains an optional `cross_chain` (`CrossChainTransfer`): the provider, order and quote ids, the paying Spark identity key, chain, asset, recipient, quoted and delivered amounts, delivery transaction hash and status of a payment that paid an address on another chain, such as a USDT payment from Spark through Orchestra. It is stored with the activity and kept when an update leaves it unset. Swift and Kotlin callers that build a `LightningActivity` get it as a defaulted last argument.
- Pubky Swaps: a reverse quote asks for the claimable hint from a provider that sends it. `PubkySwapRoutePayment` gains `provider_takes_wake`, and `pubky_swaps_send_wake_capability` hands the provider a `swap.claimable` wake grant, so it wakes the device when the swap can be claimed.
- `decode` sends input to Lightning only when it starts with `lightning:` or is a bare `lnbc`/`lntb` invoice. A `bitcoin:` URI with `lightning:` inside a parameter value such as `label` or `message` now decodes as that URI instead of failing. The `lightning:` scheme is matched in any case, so `LIGHTNING:` followed by an LNURL, a node id (`pubkey@host:port`) or a Lightning address now decodes instead of returning `InvalidFormat`.
- Decode BIP 321 `bitcoin:` URIs without an address. `bitcoin:?lightning=<BOLT11>` (served over NFC by Numo point-of-sale terminals, and planned by Square, which serves `lightning:<BOLT11>` today) returns `Scanner::Lightning`, and a segwit address in the `bc`, `tb` or `bcrt` parameter returns `Scanner::OnChain` with that address, keeping other instructions such as `lightning` in `params`. An address in the wrong parameter (`bc=tb1…`) returns `InvalidAddress`. `lno`, `sp` or `pay` alone returns `UnsupportedType`, and no payment instruction returns `InvalidAddress` as before. Any `req-` parameter, `req-pop` included, now returns `InvalidFormat`, because Bitkit handles none of them and BIP 321 forbids paying such a URI (breaking for callers that paid `req-pop` URIs).
- Update `lightning` to 0.2.8.
- Wake: a default registration `timestamp` is one past the last in this process when needed, so two quick registrations no longer get 409 `stale_registration`. `WakeError::GatewayRejected` gains `server_time` and `retry_after_secs`. Add `wake_get_device` and `wake_send_test`. `wake_set_topics` now returns `WakeSubscription` with `unknown_topics` (breaking).
- Add `paykit_route_payment`, which picks how to pay a Paykit contact: directly when a held balance reaches one of the contact's endpoints, otherwise through the cheapest quoted service leg, such as a Spark withdrawal to the contact's on-chain address.
- Upgrade `trezor-connect-rs` to 10.0.1. The THP handshake now accepts a paired state only with a verified stored credential. A paired state without one, or an unknown state, returns `TrezorError::ConnectionError` instead of continuing to session creation. A malformed completion frame is now an error too, and the callback transport retries it like other temporary failures. A stored credential with a low-order device key no longer verifies, so the device pairs again.
- `onchain_compose_transaction` keeps the synced watch-only wallet per extended key, script type, network and Electrum URL, so later composes for the same account run an incremental sync that reuses stored transactions instead of a full sync. Every compose still syncs before building PSBTs. Composes with and without a fingerprint share one wallet. Against the staging regtest Electrum with the Trezor emulator account, a compose drops from about 7.5 s to about 3.4 s after the first one.
- Add a `wake` module for the wake push gateway: device key, secret and install id generation, a signed registration (`wake_prepare_registration`, `wake_sign_pubky_proof`, `wake_register`), decryption of legacy (v0) and v1 envelopes from any delivered push (`wake_decrypt_push`), and the device routes for acks, presence, topics and unregistering. Grants let a peer wake the device (`wake_create_grant`, `wake_list_grants`, `wake_revoke_grant`), and `wake_send_peer_wake` sends a peer wake with a grant token another device handed over. The v1 wire format is experimental until the apps adopt it.
- Remove the Boltz swap module, since the Boltz service has shut down. All `boltz*` functions and the Boltz types (`BoltzNetwork`, `BoltzSwapType`, `BoltzSwapStatus`, `BoltzPairInfo`, `SubmarineSwapResponse`, `ReverseSwapResponse`, `BoltzSwap`, `BoltzSwapEvent`, `BoltzError`, `BoltzEventListener`) are gone, along with the `boltz-client` dependency. `init_db` no longer creates or opens `boltz.db`, and leaves an existing one on disk untouched. Note that removing the `DbError.DbBoltzError` case changes exhaustive Kotlin `when` and Swift `switch` statements over `DbError`, which is source breaking for consumers.

## 0.5.16 - 2026-09-14

- Serialize Jade discovery, connection setup, and teardown. A disconnect now cancels connection attempts that are in progress or queued, and a transport opened by a cancelled attempt is closed instead of leaked. A scan started while another lifecycle operation is running returns `DeviceBusy`.
- Bump `jade-client-rs` to `d52ccd9`, now sourced from `synonymdev/jade-client-rs`. The client closes transports after handshake or post-connect failures, bounds fragment and pinserver responses under absolute deadlines, rejects PSBTs without key origins, and releases serial descriptors on close.

## 0.5.15 - 2026-09-07

- Add Blockstream Jade hardware wallet support: device discovery, connect, PIN unlock via the blind pinserver, extended public key and account export, on-device address verification, message signing, and PSBT signing, over Bluetooth on every platform and USB CDC serial on desktop and Python. Signed PSBTs feed the existing `finalize_psbt` path. The protocol lives in the `jade-client-rs` crate; this repo carries the UniFFI adapter.
- Add `HardwareWalletVendor.Blockstream` and catalog entries for Jade and Jade Plus. Note that adding an enum case makes exhaustive Kotlin `when` and Swift `switch` statements over `HardwareWalletVendor` non-exhaustive, which is source breaking for consumers.

## 0.5.14 - 2026-09-02

- Prevent Android ARM32 startup crashes by generating `Int` carriers for direct unsigned 8-bit and 16-bit UniFFI returns while preserving Kotlin unsigned APIs.

## 0.5.13 - 2026-09-01

- Drop the legacy `idx_onchain_id` and `idx_lightning_id` unique indexes on activity init. Older releases created them when an activity id was globally unique, which contradicts the `PRIMARY KEY (wallet_id, id)` the activity tables now use and blocked storing the same on-chain id once per wallet scope, for example a transaction visible to both the Bitkit wallet and a watched hardware wallet. `CREATE ... IF NOT EXISTS` never removed them from databases that already had them, so they are dropped unconditionally.

## 0.5.12 - 2026-08-28

- Add `get_activities_tags(wallet_id: Option<String>)` and `get_pre_activity_metadata_list(wallet_id: Option<String>)`, wallet-scoped reads of the two tag-backup tables where `None` returns every scope. Apps backing up a single wallet scope (for example a `trezor:{hash}` hardware wallet) can now name that scope in the call instead of fetching every scope and filtering client-side, so which records leave the device is visible in the FFI call. The unscoped `get_all_activities_tags()` and `get_all_pre_activity_metadata()` are unchanged and now delegate to the scoped versions.

## 0.5.11 - 2026-08-27

- Add keep consumer rules for JNA types UniFFI needs under R8.

## 0.5.10 - 2026-08-27

- Watch-only watcher events now include the synchronized next unused external address and full derivation path.

## 0.5.9 - 2026-08-26

- Ship the initial Android R8 consumer keep rules for the UniFFI/JNA FFI surface.

## 0.5.8 - 2026-08-26

- Preserve UR decoder scan progress across invalid frames.
- Reject signed PSBT previous-output metadata that differs from the original transaction.
- Enforce encoded UR frame-size bounds.

## 0.5.7 - 2026-08-24

- Add a generic hardware-wallet catalog with Foundation Passport support, multipart UR QR encoding and decoding, Passport single-signature account export parsing, and signed PSBT finalization across the UniFFI bindings.

## 0.5.6 - 2026-08-14

- Stop writing secrets and user data to stdout. Library logs go through the `log` facade.

## 0.5.5 - 2026-08-03

- Add `serialized_extended_pubkey` for canonical 78-byte BIP32 xpub/tpub payloads, exposed as Swift `Data` and Kotlin `ByteArray`.

## 0.5.4 - 2026-07-30

- Persist the submarine-swap refund destination so `boltzGetSwap` and `boltzListSwaps` return it after completion.

## 0.5.3 - 2026-07-28

- Validate Boltz create responses, claim and refund addresses, and fee rates before swapping.
- Keep a settled reverse swap pending until its claim txid is recorded locally, and retry those claims on the updates stream.

## 0.5.2 - 2026-07-20

- Swap status updates now reconcile against Boltz's REST status whenever a swap is (re)subscribed, both on `boltz_start_swap_updates` and when `boltz_create_reverse_swap` adds a swap to a running stream. A confirmed reverse-swap lockup is therefore caught up and auto-claimed even when its live WebSocket event was missed (for example because the updates stream was down while the lockup confirmed), instead of the swap silently stalling until a manual claim. No FFI signature change.
- Add instant-claim and periodic reconcile for Boltz reverse swaps.

## 0.5.1 - 2026-07-15

- Upgrade `trezor-connect-rs` to 0.4.0.

## 0.5.0 - 2026-07-15

- Add a Boltz module for submarine (onchain → Lightning) and reverse (Lightning → onchain) swaps behind the UniFFI surface.

## 0.4.4 - 2026-07-28

- Add stable ELF build IDs to published Android libraries.

## 0.4.3 - 2026-07-23

- Publish the Android library with NDK r28c and 16 KB page-size validation on the AAR publication path.

## 0.4.2 - 2026-07-16

- Add `serialized_extended_pubkey` for converting Base58Check BIP32 xpub/tpub values into their canonical 78-byte payload, exposed as Swift `Data`, Kotlin `ByteArray`, and Python `bytes`.

## 0.4.1 - 2026-07-10

- `onchain_broadcast_raw_tx` now returns the transaction's canonical txid, computed locally in Rust, and treats Electrum "already known / already in mempool / already in block chain" responses as success (returning that same txid). This lets native apps complete Blocktank funding bookkeeping when they retry a broadcast after an ambiguous network failure, without relying on a signer-provided txid. Genuine connectivity failures and unrelated broadcast rejections remain typed `BroadcastError`s, and there is no FFI signature change.

## 0.4.0 - 2026-07-08

- Add Core-owned backup migration for wallet-scoped activity data, covering the backup-JSON boundary so apps can inject a default wallet id on legacy records.

## 0.3.9 - 2026-07-01

- Surface a locked Trezor during the THP handshake as the typed `TrezorError::DeviceBusy` instead of a generic connection error, so mobile clients back off and prompt the user to unlock rather than reconnecting in a loop. Backed by `trezor-connect-rs` 0.3.4, which classifies `DeviceLocked` as a distinct, non-retryable state: it no longer churns the transport (close/reopen loop) on a locked device and instead makes a single `try_to_unlock` handshake attempt so the device prompts for unlock.

## 0.3.8 - 2026-06-30

- Validate LNURL-pay amount.

## 0.3.7 - 2026-06-30

- Serialized activity records always include `walletId`.

## 0.3.6 - 2026-06-29

- Add `get_supported_hardware_wallets()` so apps render the supported-device catalog from core.
- Improve LNURL-pay payment validation.

## 0.3.4 - 2026-06-24

- Add `derive_wallet_id(device_type, xpubs)` so platforms derive the same hardware watch-only wallet id.
- Expose `get_default_gap_limit()` as the shared BIP44 gap-limit default.
- Watcher emits persistence-ready activities the app can store through the normal activity APIs.

## 0.3.3 - 2026-06-22

- Surface wrong/cancelled/expected Trezor PIN failures as typed `TrezorError` variants (`InvalidPin`, `PinCancelled`, `PinRequired`) instead of generic device errors, so mobile clients can clear the PIN spinner, prompt a deliberate retry, and avoid reconnecting while the device is mid-flow. Backed by `trezor-connect-rs` 0.3.3, which maps protocol `Failure` codes to typed errors; unknown failure codes remain generic `TrezorError::DeviceError`.

## 0.3.2 - 2026-06-22

- Expose Trezor lock state through `TrezorFeatures.unlocked` so mobile apps can distinguish PIN protection from the current locked/unlocked session state.
- Add `trezor_refresh_features()` as an explicit one-shot refresh for fresh Trezor feature state without background polling.
- Surface busy Trezor transport state as `TrezorError::DeviceBusy`, including structured native callback busy results, so mobile clients can back off while the device is busy or awaiting user action.
