# Pubky Swaps Module

Routes a Paykit payment through a [Pubky Swaps](https://github.com/coreyphillips/pubky-swap)
provider when no balance the wallet holds reaches an endpoint the contact published. The user
never picks the swap: the router does, and the review screen shows the route.

The first route is a reverse swap: the wallet pays over Lightning, the provider locks bitcoin on
chain, and this module claims it straight to the contact's on-chain address. The contact receives
exactly the amount asked for (`exact_out`): the lock covers the wallet's own claim fee.

## Flow

| Step | Paykit Capabilities | pubky-swap message | Owner |
|------|---------------------|--------------------|-------|
| Pick a route | router (§9.1) | `OfferRequest` → `Offer` | `pubky_swaps_route_paykit_payment` |
| Ask for a price | `rfq` → `quote` | `paykit-cap.rfq` → signed `paykit-cap.quote` | same call, up to 3 providers |
| Commit | `commit` → `contract` | `paykit-cap.commit` → signed `paykit-cap.contract` | `pubky_swaps_commit_route` |
| Fund | funding is the acceptance | hold invoice | **App** pays the invoice from spending |
| Claim | evidence from the rail | claim with the preimage | `pubky_swaps_advance` |

`pubky_swaps_route_paykit_payment` returns `Direct` when a balance reaches one of the contact's
endpoints, so the app only swaps when it must.

## Service routes

The direct-pay check and the service legs live in the `paykit_route` module
(`paykit_route_payment`). `pubky_swaps_route_paykit_payment` runs the same check first; when no
balance reaches the contact, it asks the providers for swap quotes and ranks them with the live
service legs for the request's mode: `Cheapest` (the default) takes whichever costs less in fees,
`Fastest` a quicker route that costs at most 1% more, and `MostPrivate` stops at the first usable
swap quote. `MostPrivate` asks no provider at all when a live leg is no more custodial than a swap
and publishes fewer transactions (a hash- or point-locked leg), since a quote request tells the
provider about the payment and no swap could win. In `Cheapest`, a swap wins a tie with a trusted leg, since a hash lock needs no one's
trust.

## Signed terms

Only providers whose offer lists `paykit-cap-v1` and `direct-rpc-v1` are quoted. Quotes and
contracts are signed (Paykit Capabilities §10), and swap-common's `CapClient` checks each one: the
quote's `terms_hash` binds this wallet, the provider, the request and the quote; the contract's
`commit_hash` binds it to this wallet's commit; and the invoice arrives sealed under a hash the
contract signs. A reply must be signed by the provider's own key or by the capability signing key
its published records delegate to (§5): the identity-signed Noise Key Authorization, then the
routing key's delegation for the same generation. Any other signer, and any unsigned reply to a
signed request, is refused. The commit carries the signed quote, so a provider that forgot it can
still honour it, and a provider that holds the swap without its signed contract gets the commit
again. The contract is kept in the swap record.

The offer itself is unsigned, so it only says who to ask; the signed quote is what the route is
priced on. A restore reads providers' plain listings and checks them against the wallet's own
keys and payments instead.

Before the invoice reaches the app, the module checks the quote against the request
(`validate_quote`), the contract against the quote and the chain tip (`validate_accept`), rebuilds
the HTLC from its own keys (`verify_contract`), and binds the hold invoice to the quote and the
payment hash (`validate_hold_invoice`). These checks are pubky-swap's own `swap-common`.

## Transport

Requests travel over iroh `pubky-swap/direct/1`. The provider authenticates the request by the
connection's key, so neither side needs a homeserver. iroh does need n0's infrastructure: it finds
each candidate's address through n0's discovery servers and publishes the wallet's own there, so
for each payment that needs a swap, n0 sees up to 30 candidate keys looked up from one swap identity
and IP. The caller's candidate list sets that exposure. Published Capability Descriptors
(coreyphillips/pubky-swap#104) would let the router ask only providers, not every contact. Paykit Capabilities §13.1 allows the same
payloads over this carrier.

## Keys and storage

- The wallet's identity towards providers derives from the seed. Each swap's claim key and preimage
  derive from the seed and a random 32-byte index, with HMAC-SHA512 under their own domain strings,
  so a restored wallet or a second device on the same seed never repeats a preimage an earlier
  claim published. The keys never collide with the seed's other keys, and the identity is not the
  user's Pubky identity.
- The index is not secret: the swap request carries it as `owner_ref`, which the provider keeps and
  lists back (`swap-list-v1`).
- `<base>/pubky_swaps/<swap_id>.json` holds the contract, the index and the signed claim, whose
  witness carries the preimage before the claim is broadcast; it is synced before the invoice
  reaches the app, and the claim before it is broadcast.
- `wipe_all_databases` deletes these files, `dispatch/` included, whether or not a swap is finished.
  A call still running then saves nothing more, but an advance still sends its claim once.
  An unfinished swap over iroh is then only reachable through a restore from the seed (see Restore).
  That can recover its money only while the provider still has the swap, since the random index
  behind its keys is read back from the provider's list, so the app should check for one before it
  wipes. A wipe that fails leaves the swaps it did not delete working as before.

## Restore

`pubky_swaps_restore` rebuilds the swaps a wallet started when it has only its seed. The providers
that advertise `swap-list-v1`, asked at once, list the swaps they hold for the wallet's swap
identity; the wallet derives each swap's keys from the index in its `owner_ref` and checks the
network, the payment hash and the contract against them. The listing is the provider's word, so the
amount is checked against what the wallet holds: a swap gets a record only when the app's
`sent_payments` holds its hash, for no more than the lockup plus the most fees the wallet accepts,
and no other record holds that hash.

The listing does not carry the contact's address, so a restored swap claims to a payout address the
app passes, the wallet's own. A claim the provider says it saw counts only once the chain shows it
with the preimage in its witness. Until then it counts only when the app's payment for it is
`settled`, so the preimage is public: the wallet then claims again once the lockup has its
confirmations, past the window too. With the payment pending, the listing counts for nothing. Finished swaps, other wallets' swaps and swaps without this wallet's `owner_ref`
get no record. The report names the swaps restored, those already on record, those finished, and
the providers whose list was not read in full, for a later restore. `pubky_swaps_advance` then
drives each restored and known swap.

## Claim

`pubky_swaps_advance` claims the lockup once it has its confirmations and while the timeout is more
than 6 blocks away, then reports `ClaimBroadcast` once a server took the claim, until it confirms,
and `Claimed` after. Each call checks the HTLC's history: a claim that dropped out of the mempool is
broadcast again, and a spend without the preimage in its witness (the provider's refund) or a
lockup that never came before the timeout ends in `Failed`. Each status carries the hold
invoice's `payment_hash_hex`, also for a restored swap, which keeps no invoice: once the node
shows that payment failed, the app stops advancing the swap. The claim's fee is
fixed when the route is quoted and is never bumped, so swap routes are refused on mainnet.

## Wakes

The claim needs the wallet running once the lockup has its confirmations. A reverse quote asks for
`claimable-hint-v1` when the provider's offer lists it, and `pubky_swaps_commit_route` reports
`provider_takes_wake` when the offer also lists `swap-wake-v1`. The app then creates a wake grant
for `swap.claimable` (`wake_create_grant`) and hands it over with
`pubky_swaps_send_wake_capability`. The provider wakes the device once, through the gateway, when
the lockup reaches depth. The app revokes the grant when the swap ends.

The provider answers with the swap's snapshot, and the call returns its `claimable` flag: a swap
already claimable gets no wake, so the app advances it now. The flag is a hint only;
`pubky_swaps_advance` checks the lockup on the wallet's own chain view. The grant token is a bearer
secret, so it stays out of the swap record, logs and errors, including a provider's refusal.

## Swaps on Pubky Dispatch

`dispatch.rs` is the wallet's side of the `swap` protocol
([swap spec](https://github.com/pubky/paykit-rs/blob/master/specs/swap/spec.md)), for swaps from
Lightning to on-chain. The iroh calls above stay as they are, for new swaps too; an app chooses per
swap. A swap on the Dispatch uses the user's own Pubky identity, and its state is the `swap.swaps`
record on the user's Dispatch, which Paykit's bindings read and write.

This module makes no Dispatch call and checks no message signature: the bindings do both. It takes
the record as JSON and does what needs the seed or the chain.

| Step | App calls | Then |
|------|-----------|------|
| Size the lockup | `pubky_swaps_dispatch_lockup_sat` | Paykit `swap_quote` with that amount |
| Check the price | `pubky_swaps_dispatch_check_quote` | review screen |
| Commit | `pubky_swaps_dispatch_new_keys` | Paykit `swap_open_payment`, `swap_commit` |
| Check the contract | `pubky_swaps_dispatch_check_contract` | write contract, `swap_id` and `lockup` to the record, then `swap_fund_payment` |
| Claim | `pubky_swaps_dispatch_advance` | what its answer says, until 6 confirmations |

- **The claim takes two calls.** The first signs it, saves it in `<base>/pubky_swaps/dispatch/` and
  answers `CommitClaim`. The app takes the swap's Dispatch claim and writes that txid to the record's
  `observed.claim_txid`, and the next call, given `claim_held` and the record as written, broadcasts
  it. A restored or second device signs the same claim, so it is asked too where the record names
  the txid already. So no other device of the user gives a swap up
  while its preimage may be public.
- **The payee gets the exact amount.** The claim pays `paykit.pay_to` and the rest to the wallet, above
  dust. The app passes the payee's address and amount as it verified them, and a record that names
  another output is refused. A swap that pays no attempt, or that the user resolved, pays the wallet alone.
- **The claim that confirms decides.** `Claimed` says in `paid_payee` whether it paid the payee,
  since another device can have claimed to the wallet alone, and `Claimed` and `Refunded` give the
  `evidence_ref` that closes the swap's Dispatch claim.
- **When it doesn't claim.** Within 6 blocks of the timeout, once the payment failed back, or on a
  record from before a provider loss until the user confirms, which it asks also within the 6
  blocks. A preimage that may be public already lifts the first limit. A claim this device sent goes
  on in every case, since it can still confirm and pay the payee.
- **Restores** need no provider list: the record holds everything, and its `owner_ref` gives the
  keys. A saved claim is not in the backup, so a `claim_txid` this device has no file for counts as
  sent.
- **Retries** are the app's: a failed call changes nothing, so back off and call again.

Not there yet: raising a claim's fee (so these swaps are refused on mainnet too), swaps from on-chain
to Lightning, Taproot lockups, and checking a contract recovered after a provider loss.

## What it does not do yet

- **Discovery:** candidates come from the caller, usually the user's contacts. Each is asked for
  its live offer over iroh; nothing reads published Capability Descriptors yet (§6, §7).
- **Paykit transport:** no `paykit-cap.*` messages over Encrypted Links. paykit-rs has no API to
  send extension kinds yet (§17).
- **Signed offers and restores:** offers and restore listings are unsigned; nothing reads the
  signed `swap/1` descriptor yet. Messages carry no `key_generation` until the §8.1 envelope lands,
  so a delegated signer is checked against the generation published now.
- **Submarine routes** (savings to a Lightning-only contact) and USDT. Pubky Swaps is Bitcoin and
  Lightning only.
- **Refunds and recovery:** a reverse swap needs no wallet refund (the provider cancels its hold
  invoice). A restore rebuilds swaps from providers' listings, within their retention window, and
  claims them to the wallet's own address; swap records are not in the wallet backup.
