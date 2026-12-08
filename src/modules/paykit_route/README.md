# Paykit Route Module

Picks how the wallet pays a Paykit contact, from the contact's published Payment Endpoints and what
the wallet can spend. The user never picks the route: `paykit_route_payment` does, and the review
screen shows it.

## Amounts

Every amount is a `PaykitAmount`: an asset (the first segment of the Payment Endpoint Identifiers it
pays, such as `btc` or `usdt`), its decimals and an integer in the asset's smallest unit. The router
knows `btc` (8 decimals, so sats) and `usdt` (6 decimals, as USDT0 on Arbitrum), and refuses a
request with another asset or other decimals. Amounts are `u64`, so an asset whose amounts don't fit
in its smallest unit, such as an 18-decimal token, can't be routed.

The wallet states what it can spend as one `PaykitBalance` per asset and rail, net of the fees the
payment costs. The rail is the middle segment of the identifiers the balance pays: `lightning`
(Spark's balance counts here), the wallet network's on-chain rail (`bitcoin`, `testnet`, `signet`,
`regtest`) or `arbitrum`. A balance on a rail that can't pay its asset on the wallet's network, such
as btc on `bitcoin` in a regtest wallet, is refused rather than read as zero.

## Endpoints

`paykit_route_filter_endpoints` splits a contact's endpoints into those the router can pay and those
it skips, with why: an identifier it doesn't know, an on-chain identifier for another network, or no
value. Both apps pass the contact's full list to it and to the router, so neither drops an endpoint
silently, and the router applies the same filter. It knows:

- `btc-lightning-bolt11`, `btc-lightning-lnurl`
- `btc-{rail}-p2tr`, `p2wpkh`, `p2sh`, `p2pkh` for the wallet's network
- `usdt-arbitrum-address`, on every network: the apps decide whether they hold USDT0

## Rules

1. **Direct.** When a balance of the amount's asset reaches an endpoint the contact published, the
   wallet pays it directly. Endpoints of another asset are never paid directly. For bitcoin,
   Lightning comes first (`btc-lightning-bolt11`, then `btc-lightning-lnurl`), then on chain
   (`p2tr`, `p2wpkh`, `p2sh`, `p2pkh`, in that order). A BOLT11 invoice counts only when it is for
   the wallet's network, unexpired and amountless or for exactly the amount; an LNURL only needs a
   value, since checking it takes a network call.
2. **Service leg.** Otherwise the router keeps the cheapest of `service_legs` that delivers exactly
   the amount, in its asset, to a non-Lightning endpoint the contact published and whose quote has
   not expired. A leg is a one-step route through a service the wallet holds a balance on, such as a
   Spark withdrawal to the contact's on-chain address. It may debit another asset than it delivers
   (sats for USDT, say). Since every kept leg delivers the same amount, the cheapest is the one
   debiting least, so all legs in a request must debit one asset: no rate compares two. The app
   quotes each leg with that service's engine and runs the one the router returns; the router
   never talks to the service. `atomicity` states who the leg trusts (`trusted` for Spark's
   operators).
3. **None.** Nothing reaches the contact. `reason` is English detail for logs; the app shows its
   own localized text.

The spec has no Testnet4 rail and BOLT11 has no Testnet4 currency, so a Testnet4 wallet routes no
bitcoin: no Lightning endpoint, on-chain endpoint or service leg to one.
