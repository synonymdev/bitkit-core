//! Settling broadcasts in a sync: which tracked transactions the server lost, which
//! leave the wallets, and what is written.

use super::*;

/// What a sync says about the tracked transactions it found the server without, and
/// with ([`OnchainWallet::lost_twice`]).
#[derive(Default)]
pub(in super::super) struct Misses {
    /// Missed again, long enough after the first miss: lost.
    pub(in super::super) twice: HashSet<Txid>,
    /// The time of the first miss each of these rows gets: `None` for one the server has.
    first: HashMap<Txid, Option<u64>>,
}

impl OnchainWallet {
    // ── Settling broadcasts in a sync ───────────────────────────────────

    /// The tracked transactions the server lost, for all a sync can tell. `listed` is what
    /// the server said about each one it was asked about, and `gone` are the transactions
    /// the sync's histories lack. A transaction is lost when
    ///
    /// - no broadcast of it runs or started since the sync took its requests, and the last
    ///   one ended a while ago: a server whose index is behind its mempool would otherwise
    ///   free the coins of a payment that is on its way; and
    /// - the server said its history does not list it, or the histories lack both it and
    ///   a transaction it spends from that is lost or is not this wallet's: without the
    ///   parent no node has the child.
    pub(in super::super) fn lost_by_server(
        &self,
        state: &WalletState,
        planned: &HashMap<Txid, Tracked>,
        listed: &HashMap<Txid, Option<bool>>,
        gone: &HashSet<Txid>,
    ) -> HashSet<Txid> {
        let grace = self.eviction_grace_secs.load(Ordering::Acquire);
        let now = now_secs();
        let rows = &state.sends.broadcasts;
        let settled: Vec<&BroadcastRow> = rows
            .values()
            .filter(|row| !state.sends.attempt_running(&row.txid))
            .filter(|row| {
                planned.get(&row.txid).map(|tracked| tracked.attempts) == Some(row.attempts)
            })
            .filter(|row| now.saturating_sub(row.last_attempt_at) >= grace)
            .collect();
        let mut lost: HashSet<Txid> = settled
            .iter()
            .filter(|row| listed.get(&row.txid) == Some(&Some(false)))
            .map(|row| row.txid)
            .collect();
        loop {
            let parent_gone = |parent: &Txid| {
                lost.contains(parent) || (gone.contains(parent) && !rows.contains_key(parent))
            };
            let orphans: Vec<Txid> = settled
                .iter()
                .filter(|row| !lost.contains(&row.txid) && gone.contains(&row.txid))
                .filter(|row| listed.get(&row.txid) != Some(&Some(true)))
                .filter(|row| {
                    planned
                        .get(&row.txid)
                        .is_some_and(|tracked| tracked.parents.iter().any(parent_gone))
                })
                .map(|row| row.txid)
                .collect();
            if orphans.is_empty() {
                break;
            }
            lost.extend(orphans);
        }
        lost
    }

    /// Of the transactions a sync found the server without, the ones an earlier sync missed
    /// too, at least [`MISS_GAP_SECS`] before. One sync is not enough to drop a payment
    /// and free its coins, and neither are two right after each other: a server that was
    /// just restarted has an empty mempool for a moment. `seen` are the transactions this
    /// sync found the server with.
    ///
    /// One that spends from a transaction lost this way is lost with it, at its own first
    /// miss.
    ///
    /// The time of the first miss is stored with the row until the transaction is seen
    /// again, sent again or dropped, so the second one can come in a later session. A
    /// sync that did not ask about it, because it asks about a few per sync, says nothing
    /// either way.
    pub(in super::super) fn lost_twice(
        &self,
        state: &WalletState,
        lost: HashSet<Txid>,
        seen: &HashSet<Txid>,
    ) -> Misses {
        let needed = self.misses_before_drop.load(Ordering::Acquire);
        let now = now_secs();
        let rows = &state.sends.broadcasts;
        let mut misses = Misses::default();
        for row in rows.values() {
            if row.missed_at.is_some() && seen.contains(&row.txid) {
                misses.first.insert(row.txid, None);
            }
        }
        for &txid in &lost {
            // A clock that was set back would make the wait for the second miss as long
            // as the step back: the miss counts from now instead.
            let first = rows
                .get(&txid)
                .and_then(|row| row.missed_at)
                .map(|at| at.min(now));
            let again = first.is_some_and(|at| now.saturating_sub(at) >= MISS_GAP_SECS);
            if needed <= 1 || again {
                misses.first.remove(&txid);
                misses.twice.insert(txid);
            } else {
                misses.first.insert(txid, Some(first.unwrap_or(now)));
            }
        }
        // No server has a transaction without its parent. One that waited for a miss of
        // its own would keep the lost parent counted, and listed as accepted, until then.
        loop {
            let orphans: Vec<Txid> = lost
                .iter()
                .filter(|txid| !misses.twice.contains(*txid))
                .filter(|txid| {
                    rows.get(*txid).is_some_and(|row| {
                        let mut parents = row.tx.input.iter().map(|i| i.previous_output.txid);
                        parents.any(|parent| misses.twice.contains(&parent))
                    })
                })
                .copied()
                .collect();
            if orphans.is_empty() {
                return misses;
            }
            for txid in orphans {
                misses.first.remove(&txid);
                misses.twice.insert(txid);
            }
        }
    }

    /// Takes out of every account each stored transaction that is in no block, that the
    /// server did not list in this sync, and that
    ///
    /// - is tracked and the server lost (`lost`),
    /// - is tracked and was dropped before: nothing but a listing brings it back, or
    /// - the wallets did not count before the sync, tracked or retired: one that another
    ///   transaction of the wallet stands in front of, which counts again when that one
    ///   is taken out, with no server having it.
    ///
    /// Taking one out can make another count again, so this is repeated until a pass
    /// takes nothing out. Every pass takes at least one transaction out for good, which
    /// ends it.
    ///
    /// Which stored transactions count is decided from the server's answers, not from
    /// what the wallets fall back to. One a counted child keeps in the wallets stays
    /// until the child goes.
    fn evict_unlisted(
        state: &mut WalletState,
        observed: &HashSet<Txid>,
        lost: &HashSet<Txid>,
        counted_before: &HashSet<Txid>,
    ) {
        loop {
            let view = Counted::new(&state.aggregate);
            let tracked = state
                .sends
                .broadcasts
                .values()
                .filter(|row| {
                    lost.contains(&row.txid)
                        || row.state == OnchainBroadcastState::Dropped
                        || (!counted_before.contains(&row.txid) && view.is_pending(&row.txid))
                })
                .map(|row| row.txid);
            let retired = state
                .sends
                .retired
                .keys()
                .filter(|txid| !counted_before.contains(*txid))
                .copied();
            let mut out: Vec<(Txid, u64)> = tracked
                .chain(retired)
                .filter(|txid| !observed.contains(txid) && view.confirmed_height(txid).is_none())
                .filter_map(|txid| {
                    // Only where an account still holds it as not dropped.
                    state
                        .aggregate
                        .wallets()
                        .values()
                        .filter_map(|wallet| {
                            let seen = wallet.tx_graph().get_tx_node(txid)?.last_seen?;
                            let gone = wallet
                                .tx_graph()
                                .get_last_evicted(txid)
                                .is_some_and(|evicted| evicted >= seen);
                            (!gone).then_some(seen)
                        })
                        .max()
                        .map(|seen| (txid, seen))
                })
                .collect();
            if out.is_empty() {
                return;
            }
            out.sort();
            for (txid, seen) in out {
                Self::evict(state, txid, seen);
            }
        }
    }

    /// Whether a sync may drop `txid` from the mempool view because the server's history
    /// lacks it. For a transaction this wallet broadcast that takes [`Self::lost_by_server`].
    pub(in super::super) fn may_evict(
        state: &WalletState,
        txid: Txid,
        lost: &HashSet<Txid>,
    ) -> bool {
        !state.sends.broadcasts.contains_key(&txid) || lost.contains(&txid)
    }

    /// Brings the stored broadcasts in line with the wallets, and writes them with
    /// everything the wallets have staged in one store transaction. `observed` are the
    /// transactions a sync's updates listed, `misses` what it found the server without
    /// ([`Self::lost_twice`]): the ones in `misses.twice` are lost.
    ///
    /// - In a block: the row is kept, marked confirmed and no longer listed, until the
    ///   block is six deep. A reorg that takes the transaction out again finds it tracked.
    /// - Lost to a confirmed conflict, its own or an ancestor's: kept, unlisted, until that
    ///   block is six deep, then deleted. A reorg can make the transaction valid again.
    /// - Pending and listed by the server: `Accepted`, also for one that was dropped.
    /// - No longer counted by the wallets, and the server does not have it: `Dropped`. The
    ///   row and its signed transaction stay, for a rebroadcast or a fee bump.
    /// - Replaced by a fee bump the server took: the row is retired.
    /// - Retired, and counted again: a wallet falls back to a replaced transaction when
    ///   its replacement is dropped. Listed by the server, it is tracked again, a dismissed
    ///   one too.
    /// - Counted again in this pass without the server listing it, tracked or retired:
    ///   taken out of every account, and a tracked one is `Dropped`. So is a tracked one
    ///   the server lost, and one that was dropped before. `counted_before` are the
    ///   stored transactions the wallets counted before the pass: `None` when the pass
    ///   is no sync, as when a wallet is opened, which takes nothing out.
    pub(in super::super) fn settle_broadcasts(
        &self,
        state: &mut WalletState,
        observed: &HashSet<Txid>,
        misses: &Misses,
        counted_before: Option<&HashSet<Txid>>,
    ) -> Result<(), OnchainWalletError> {
        if let Some(counted_before) = counted_before {
            Self::evict_unlisted(state, observed, &misses.twice, counted_before);
        }
        let writes = Self::settle_writes(state, observed, misses);
        Self::commit(state, writes, Vec::new())
    }

    fn settle_writes(
        state: &WalletState,
        observed: &HashSet<Txid>,
        misses: &Misses,
    ) -> Vec<BroadcastWrite> {
        let lost = &misses.twice;
        let view = Counted::new(&state.aggregate);
        let tip = tip_height(&state.aggregate);
        let now = now_secs();
        let deep = |height: u32| tip.saturating_sub(height).saturating_add(1) >= CONFIRMATIONS_KEPT;
        // A transaction that lost to one in a block is done with once that block is deep.
        let lost_for_good = |tx: &Transaction| conflict_height(&view, tx).is_none_or(deep);
        let mut writes = Vec::new();
        // What the transactions the server has took the place of.
        let mut replaced_by_accepted: Vec<Txid> = Vec::new();
        let mut deleted: HashSet<Txid> = HashSet::new();
        // In a fixed order, so the same wallet writes the same rows.
        let mut rows: Vec<&BroadcastRow> = state.sends.broadcasts.values().collect();
        rows.sort_by_key(|row| (row.created_at, row.txid));
        // A row whose broadcast is running is settled like the others: it is never among
        // the lost, and when the server lists it already the broadcast's own answer finds
        // it accepted.
        for row in rows {
            let mut next = row.clone();
            next.conflicted = false;
            // A clock that was set back must not leave the row waiting for a time that
            // is far off: the last attempt was now at the latest.
            next.last_attempt_at = row.last_attempt_at.min(now);
            if let Some(first) = misses.first.get(&row.txid) {
                next.missed_at = *first;
            }
            match tx_state(&view, &row.tx) {
                TxState::Confirmed => {
                    let height = view.confirmed_height(&row.txid).unwrap_or(tip);
                    if deep(height) {
                        deleted.insert(row.txid);
                        writes.push(BroadcastWrite::Delete(row.txid));
                        continue;
                    }
                    next.confirmed = true;
                    next.state = OnchainBroadcastState::Accepted;
                }
                TxState::Conflicted { confirmed: true } => {
                    if lost_for_good(&row.tx) {
                        deleted.insert(row.txid);
                        writes.push(BroadcastWrite::Delete(row.txid));
                        continue;
                    }
                    next.confirmed = false;
                    next.conflicted = true;
                    next.state = OnchainBroadcastState::Dropped;
                }
                TxState::Pending => {
                    // Out of its block again after a reorg, or seen by the server.
                    if row.confirmed || observed.contains(&row.txid) {
                        next.state = OnchainBroadcastState::Accepted;
                    } else if row.state == OnchainBroadcastState::Dropped
                        || lost.contains(&row.txid)
                    {
                        // The wallets count it, so it is not dropped. One the server lost
                        // that a child on its way keeps counted is not accepted either.
                        next.state = OnchainBroadcastState::Unknown;
                    }
                    next.confirmed = false;
                    if next.state == OnchainBroadcastState::Accepted {
                        replaced_by_accepted.extend(state.sends.displaced_by_listed(row));
                    }
                }
                // The sync dropped it, which [`Self::may_evict`] allowed.
                TxState::Evicted => {
                    next.confirmed = false;
                    next.state = OnchainBroadcastState::Dropped;
                }
                // Displaced by a pending transaction of the wallet: a lost fee bump behind
                // its original, a transaction behind the bump that replaced it, or a child
                // of one of those. It may still win, unless the server does not have it.
                TxState::Conflicted { confirmed: false } => {
                    next.confirmed = false;
                    if lost.contains(&row.txid)
                        || was_evicted(&state.aggregate, row.txid)
                        || row.conflicted
                    {
                        next.state = OnchainBroadcastState::Dropped;
                    }
                }
            }
            // A dropped one waits for nothing.
            if next.state == OnchainBroadcastState::Dropped {
                next.missed_at = None;
            }
            if next != *row {
                writes.push(BroadcastWrite::Put(next));
            }
        }
        // The server has a transaction of the payment: what it replaced is tracked no more.
        for replaced in replaced_by_accepted {
            let Some(replaced_row) = state.sends.broadcasts.get(&replaced) else {
                continue;
            };
            let counted = matches!(
                tx_state(&view, &replaced_row.tx),
                TxState::Pending | TxState::Confirmed
            );
            if !counted && deleted.insert(replaced) {
                writes.retain(
                    |write| !matches!(write, BroadcastWrite::Put(put) if put.txid == replaced),
                );
                writes.push(BroadcastWrite::Retire(replaced));
            }
        }
        // A retired transaction is kept while it can still confirm.
        let mut retired: Vec<&RetiredRow> = state.sends.retired.values().collect();
        retired.sort_by_key(|retired| retired.row.txid);
        for retired in retired {
            let row = &retired.row;
            match tx_state(&view, &row.tx) {
                TxState::Confirmed => {
                    let height = view.confirmed_height(&row.txid).unwrap_or(tip);
                    if deep(height) {
                        writes.push(BroadcastWrite::Delete(row.txid));
                    } else {
                        // It confirmed after all, and is the payment now. A dismissed
                        // one is tracked again with it.
                        let mut next = row.clone();
                        next.confirmed = true;
                        writes.push(BroadcastWrite::Put(next));
                    }
                }
                TxState::Conflicted { confirmed: true } if lost_for_good(&row.tx) => {
                    writes.push(BroadcastWrite::Delete(row.txid));
                }
                // The server lists it again: the payment has a transaction in the network.
                // A dismissed one is tracked again: the app gave it up, the network did not.
                TxState::Pending if observed.contains(&row.txid) => {
                    writes.push(BroadcastWrite::Put(row.clone()));
                }
                _ => {}
            }
        }
        writes
    }
}
