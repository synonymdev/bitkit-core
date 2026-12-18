# Pubky Swaps Module

Routes a Paykit payment through a [Pubky Swaps](https://github.com/coreyphillips/pubky-swap)
provider when no balance the wallet holds reaches an endpoint the contact published. The user
never picks the swap: the router does, and the review screen shows the route.

The supported route is a reverse swap. The wallet pays over Lightning, the provider locks bitcoin
on chain, and the wallet claims it directly to the contact's address. The lock covers the exact
payment and a claim fee reserve. The wallet recovers any unused reserve as on-chain change.

## Flow

| Step | Paykit Capabilities | pubky-swap message | Owner |
|------|---------------------|--------------------|-------|
| Pick a route | router (§9.1) | `OfferRequest` → `Offer` | `pubky_swaps_route_paykit_payment_with_change` |
| Ask for a price | `rfq` → `quote` | `paykit-cap.rfq` → signed `paykit-cap.quote` | same call, up to 3 providers |
| Commit | `commit` → `contract` | `paykit-cap.commit` → signed `paykit-cap.contract` | `pubky_swaps_commit_route` |
| Fund | funding is the acceptance | hold invoice | **App** pays the invoice from spending |
| Claim | evidence from the rail | claim with the preimage | `pubky_swaps_advance` |

## Mainnet and legacy callers

For a mainnet swap, call `pubky_swaps_route_paykit_payment_with_change` with a positive
`fee_rate_sat_vb` and a fresh change address controlled by the wallet. The module checks the
network and script type and rejects a change address equal to the destination. The caller must
ensure it owns the change address. The contact's address must match its advertised endpoint
(P2TR, P2WPKH, P2SH or P2PKH), and the payment must clear the dust threshold.

The legacy `pubky_swaps_route_paykit_payment` can still return a direct or service route on
mainnet. It offers fixed-fee swaps only on other networks. Mainnet commits require a fee reserve.
Existing records without a fee plan retain their fixed fee and can be rebroadcast without a bump.

## Service routes

The direct-pay check and the service legs live in the `paykit_route` module
(`paykit_route_payment`). `pubky_swaps_route_paykit_payment` and
`pubky_swaps_route_paykit_payment_with_change` run the same check first; when no balance reaches
the contact, they ask the providers for swap quotes and rank them, each at its maximum cost
including the full claim reserve, with the live service legs for the request's mode: `Cheapest` (the default) takes whichever costs less in fees,
`Fastest` a quicker route that costs at most 1% more, and `MostPrivate` stops at the first usable
swap quote. `MostPrivate` asks no provider at all when a live leg is no more custodial than a swap
and publishes fewer transactions (a hash- or point-locked leg), since a quote request tells the
provider about the payment and no swap could win. In `Cheapest`, a swap wins a tie with a trusted leg, since a hash lock needs no one's
trust.
A usable service leg still routes if asking for swap quotes fails.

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
- The module syncs the contract and index to `<base>/pubky_swaps/<swap_id>.json` before returning
  the invoice. It saves each signed claim, including the preimage in its witness, before broadcast.
  A fee plan also records the change address, starting rate, last signed fee and block height.

## Restore

`pubky_swaps_restore` needs the seed, the app's `sent_payments` and provider listings from
`swap-list-v1`. The wallet derives each swap's keys from the index in its `owner_ref` and checks
the network, payment hash and contract. It creates a record only for a matching Lightning payment
within the provider fee limit and only if no existing record holds that hash.

**Recovery from a seed cannot reconstruct the contact's address.** If a new claim is needed,
the wallet sweeps the lockup to its own `payout_address`. On mainnet the sweep can raise its fee
from that single output, capped at 20% of the lockup and 1,000 sat/vB for the estimated size.
Other networks use a fixed recovery fee. A recovered claim alone cannot establish that the
contact was paid. Check the confirmed outputs before deciding whether to pay again.

An existing local record keeps its destination and fee plan. For a quoted route with a reserve,
the module rejects a claim that lacks the exact contact output, including a sweep by another
device. If a provider lists a claim missing from chain history, only a matching settled Lightning
payment establishes that the preimage is public. The wallet can then claim after the lockup
reaches the required depth, even past the usual cutoff. A pending payment gives no such permission.

Finished swaps, other wallets' swaps and swaps without this wallet's `owner_ref` get no new
record. Advance restored and unfinished known swaps with `pubky_swaps_advance`. Retry providers
in `incomplete_providers`, including any beyond the first 30 in a call.

## Claim

Call `pubky_swaps_advance` until the swap reaches a terminal state. The first disclosure of the
preimage requires more than six blocks before timeout and the provider's required lockup depth,
with a floor of two confirmations on mainnet and one elsewhere. `ClaimBroadcast` means the server
accepted a claim or it appeared in chain history. Its transaction ID may change. The module waits
for the same depth before reporting `Claimed` or treating a provider refund as final. If no
claim was attempted, an absent lockup at timeout or an expired claim window leads to `Failed`.
Each status carries the hold invoice's `payment_hash_hex`, also for a restored swap, which
keeps no invoice: once the node shows that payment failed, the app stops advancing the swap.

### Claim fees and replacements

For a route with change, `claim_fee_sat` is the maximum claim fee. The starting rate is at least
2 sat/vB. The reserve uses the estimated two-output claim size and the lowest of four times the
starting rate, 1,000 sat/vB and the rate affordable with 20% of the payment amount. The provider's
fees are separate. `total_fee_sat` includes the entire reserve and excludes Lightning routing fees.

On mainnet the module checks Electrum's genesis block and requires a usable three-block fee
estimate at commit and before first disclosure. The first claim must leave enough for a non-dust
change output and at least a 1 sat/vB increase. After an accepted or observed broadcast the wallet
can keep trying even if estimates disappear or the cutoff passes. If the first broadcast outcome
is uncertain at the cutoff, the wallet waits for evidence of a spend or settlement. Keep calling
`pubky_swaps_advance` while the outcome is unresolved.

Each advance checks for dropped or unconfirmed claims. The wallet can rebroadcast at the same fee
or use replace-by-fee (RBF) at a higher tip, at most once per height. A replacement spends only
the lockup and reduces only change. If the remainder would be dust, the claim uses the full
reserve and omits change. At the cap the wallet can retry the claim but cannot increase its fee
further. Timely confirmation is not guaranteed.

## Wakes

The claim needs the wallet running once the lockup has its confirmations. A reverse quote asks for
`claimable-hint-v1` when the provider's offer lists it, and `pubky_swaps_commit_route` reports
`provider_takes_wake` when the offer also lists `swap-wake-v1`. Grant management is optional and
belongs to the app. To request a wake, create a `swap.claimable` grant with `wake_create_grant`,
pass it to `pubky_swaps_send_wake_capability` and revoke it when the swap ends. Records rebuilt
from provider listings cannot accept a wake grant. Keep polling and resume on restart even if a
grant was sent. A wake can be missed and does not drive fee replacements.

The provider answers with the swap's snapshot, and the call returns its `claimable` flag: a swap
already claimable gets no wake, so the app advances it now. The flag is a hint only;
`pubky_swaps_advance` checks the lockup on the wallet's own chain view. The grant token is a bearer
secret, so it stays out of the swap record, logs and errors, including a provider's refusal.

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
- **Recovery limits.** Seed recovery depends on provider retention and the wallet's Lightning
  payment history. If a provider refunds after learning the preimage, the Lightning payment may
  already have settled. A failed claim alone does not establish that the wallet got its money back.
