//! Broadcasting: the stored write before the server sees a transaction, the hand-over,
//! and what is recorded of the answer.

use super::*;

impl OnchainWallet {
    // ── Broadcasting ────────────────────────────────────────────────────

    /// Writes what the wallets have staged, the side writes queued for it and `writes` in
    /// one store transaction. The rows in memory change first: memory is what the wallet
    /// acts on, and a write that fails is repeated with the next one.
    ///
    /// `effects` say what the caller did to the wallets' view. They are kept until the
    /// write that stores their change sets succeeds, which is where events for them will be
    /// written, in the same transaction.
    pub(in super::super) fn commit(
        state: &mut WalletState,
        writes: Vec<BroadcastWrite>,
        effects: Vec<SendEffect>,
    ) -> Result<(), OnchainWalletError> {
        for write in &writes {
            match write {
                BroadcastWrite::Put(row) => {
                    state.sends.retired.remove(&row.txid);
                    state.sends.broadcasts.insert(row.txid, row.clone());
                }
                BroadcastWrite::Retire(txid) | BroadcastWrite::Dismiss(txid) => {
                    let dismissed = matches!(write, BroadcastWrite::Dismiss(_));
                    if let Some(mut row) = state.sends.broadcasts.remove(txid) {
                        // As the store gives it back: what it was is not kept.
                        row.state = OnchainBroadcastState::Accepted;
                        row.confirmed = false;
                        row.conflicted = false;
                        row.missed_at = None;
                        state
                            .sends
                            .retired
                            .insert(*txid, RetiredRow { row, dismissed });
                    } else if let Some(retired) = state.sends.retired.get_mut(txid) {
                        retired.dismissed |= dismissed;
                    }
                }
                BroadcastWrite::Delete(txid) => {
                    state.sends.broadcasts.remove(txid);
                    state.sends.retired.remove(txid);
                }
            }
        }
        state.sends.unwritten.extend(writes);
        state.sends.unreported.extend(effects);

        let mut accounts = Vec::new();
        let mut written = Vec::new();
        for (account, wallet) in state.aggregate.wallets() {
            let persister = state
                .aggregate
                .persisters()
                .get(account)
                .ok_or(OnchainWalletError::AccountNotRegistered)?;
            let changeset = wallet.staged().cloned();
            // A sync whose write failed left its sync time queued behind its change set.
            let side_writes = persister.queued().to_vec();
            if changeset.is_none() && side_writes.is_empty() {
                continue;
            }
            written.push((*account, changeset.is_some(), side_writes.len()));
            accounts.push(AccountWrite {
                account_id: persister.account_id(),
                changeset,
                side_writes,
            });
        }
        if accounts.is_empty() && state.sends.unwritten.is_empty() {
            Self::reported(state);
            return Ok(());
        }
        state.store.write_batch(&accounts, &state.sends.unwritten)?;
        // Only now are the change sets stored, so only now may the wallets forget them.
        for wallet in state.aggregate.wallets_mut().values_mut() {
            wallet.take_staged();
        }
        for (account, changeset, side_writes) in written {
            if let Some(persister) = state.aggregate.persisters_mut().get_mut(&account) {
                if persister.stored(changeset, side_writes) {
                    if let Err(error) = state.store.compact(persister.account_id()) {
                        log::warn!("onchain wallet: change sets were not compacted: {error}");
                    }
                }
            }
        }
        state.sends.unwritten.clear();
        Self::reported(state);
        Ok(())
    }

    /// [`Self::commit`] of row changes the caller reports as failed when the write fails:
    /// the rows in memory are put back, so the wallet does not act on what the caller was
    /// told did not happen.
    fn commit_or_rewind(
        state: &mut WalletState,
        writes: Vec<BroadcastWrite>,
    ) -> Result<(), OnchainWalletError> {
        let mark = state.sends.mark();
        Self::commit(state, writes, Vec::new()).inspect_err(|_| state.sends.rewind(mark))
    }

    /// The effects whose change sets are stored now. Nothing listens yet.
    fn reported(state: &mut WalletState) {
        let effects = std::mem::take(&mut state.sends.unreported);
        if !effects.is_empty() {
            log::debug!("onchain wallet: {} send effects stored", effects.len());
        }
        #[cfg(test)]
        state.sends.reported_for_test.extend(effects);
    }

    /// A "last seen" time that puts `tx` ahead of everything it conflicts with and past its
    /// own earlier eviction, so the wallets count it.
    fn last_seen_for(aggregate: &Aggregate, tx: &Transaction, now: u64) -> u64 {
        let txid = tx.compute_txid();
        let mut last_seen = now;
        for wallet in aggregate.wallets().values() {
            let graph = wallet.tx_graph();
            if let Some(evicted) = graph.get_last_evicted(txid) {
                last_seen = last_seen.max(evicted.saturating_add(1));
            }
            for input in &tx.input {
                for spender in graph.outspends(input.previous_output) {
                    if *spender == txid {
                        continue;
                    }
                    let seen = graph.get_tx_node(*spender).and_then(|node| node.last_seen);
                    if let Some(seen) = seen {
                        last_seen = last_seen.max(seen.saturating_add(1));
                    }
                }
            }
        }
        last_seen
    }

    /// Checks that a held transaction can still be sent: the transaction it replaces is
    /// still pending with nothing spending its outputs, and every other coin is still held
    /// for it and unspent. Of several fee bumps prepared for one transaction, the first to
    /// be broadcast passes; the others find their original replaced.
    fn check_sendable(
        state: &WalletState,
        id: u64,
        prepared: &Prepared,
    ) -> Result<(), OnchainWalletError> {
        let view = Counted::new(&state.aggregate);
        let replaced = match prepared.replaces {
            Some(replaces) => {
                let pending = any_tx(&state.aggregate, replaces)
                    .filter(|original| tx_state(&view, original) == TxState::Pending);
                match pending {
                    Some(original) => {
                        // A payment made from its change since the bump was prepared, say.
                        if let Some(descendant_txid) = last_descendant(&state.aggregate, &original)
                        {
                            return Err(OnchainWalletError::TransactionHasDescendant {
                                descendant_txid: descendant_txid.to_string(),
                            });
                        }
                        original
                            .input
                            .iter()
                            .map(|input| input.previous_output)
                            .collect::<HashSet<OutPoint>>()
                    }
                    // A dropped transaction spends nothing in the wallets, so its
                    // replacement holds every coin itself.
                    None if state
                        .sends
                        .broadcasts
                        .get(&replaces)
                        .is_some_and(|row| row.state == OnchainBroadcastState::Dropped) =>
                    {
                        HashSet::new()
                    }
                    None => return Err(OnchainWalletError::InputsAlreadySpent),
                }
            }
            None => HashSet::new(),
        };
        // Read once: asked about one output, a wallet walks all its transactions.
        let unspent: HashSet<OutPoint> = state
            .aggregate
            .wallets()
            .values()
            .flat_map(|wallet| wallet.list_unspent())
            .filter(|output| !output.is_spent)
            .map(|output| output.outpoint)
            .collect();
        for input in &prepared.tx.input {
            let outpoint = input.previous_output;
            if replaced.contains(&outpoint) {
                continue;
            }
            if state.sends.reserved.get(&outpoint) != Some(&id) {
                return Err(OnchainWalletError::InputsAlreadySpent);
            }
            if !unspent.contains(&outpoint) {
                return Err(OnchainWalletError::InputsAlreadySpent);
            }
        }
        Ok(())
    }

    /// Step one of a broadcast, under the state lock: puts the transaction into the wallets
    /// and stores it with its row. After this the store knows the transaction whatever
    /// happens next.
    fn record_before_broadcast(&self, id: u64) -> Result<Recorded, OnchainWalletError> {
        self.with_state(|state| {
            let prepared = state
                .sends
                .prepared
                .remove(&id)
                .ok_or(OnchainWalletError::PreparedSendExpired)?;
            let recorded = Self::record(state, id, &prepared);
            // Recorded, its coins are spent in the wallets; refused, they are free again.
            state.sends.release(id);
            let last_seen = recorded?;
            state.sends.begin_attempt(prepared.txid);
            Ok(Recorded {
                tx: Arc::clone(&prepared.tx),
                last_seen,
                fee_sats: prepared.fee_sats,
            })
        })
    }

    fn record(
        state: &mut WalletState,
        id: u64,
        prepared: &Prepared,
    ) -> Result<u64, OnchainWalletError> {
        // A row means this very transaction was handed to a server before. A refusal of
        // this copy would not say the first one is gone, so it is not a new send: the row
        // is what a retry goes through.
        if state.sends.broadcasts.contains_key(&prepared.txid) {
            return Err(OnchainWalletError::TransactionAlreadyBroadcast {
                txid: prepared.txid.to_string(),
            });
        }
        Self::check_sendable(state, id, prepared)?;
        let now = now_secs();
        let mark = state.sends.mark();
        let mut writes = Vec::new();
        // The payments the transaction is a version of. A fee bump makes no new payment:
        // it spends every coin of the one it replaces. Anything else is checked against
        // the payments to its addresses as they stand now, which may not be as they stood
        // when it was built.
        let payments = match (prepared.kind, prepared.replaces) {
            (OnchainBroadcastKind::FeeBump, Some(replaced)) => {
                match state.sends.version(&replaced) {
                    Some(row) => row.payments.clone(),
                    None => {
                        // A pending transaction this wallet has no row for. It is tracked
                        // from here on: it can confirm for as long as its replacement can.
                        if let Some(tx) = state.aggregate.find_tx(replaced) {
                            let fee_sats = transaction_fee(&state.aggregate, &tx).unwrap_or(0);
                            writes.push(BroadcastWrite::Put(BroadcastRow {
                                txid: replaced,
                                tx: Arc::new(tx),
                                state: OnchainBroadcastState::Accepted,
                                kind: OnchainBroadcastKind::Send,
                                replaces: None,
                                fee_sats,
                                created_at: now,
                                last_attempt_at: now,
                                attempts: 0,
                                missed_at: None,
                                confirmed: false,
                                conflicted: false,
                                payments: vec![replaced],
                            }));
                        }
                        vec![replaced]
                    }
                }
            }
            _ => {
                let scripts: Vec<ScriptBuf> = prepared
                    .tx
                    .output
                    .iter()
                    .map(|output| output.script_pubkey.clone())
                    .collect();
                let inputs: Vec<OutPoint> = prepared
                    .tx
                    .input
                    .iter()
                    .map(|input| input.previous_output)
                    .collect();
                let (_, unsettled) =
                    Self::coins_of_unsettled_payments(state, &[], &scripts, Some(&inputs))?;
                if unsettled.is_empty() {
                    vec![prepared.txid]
                } else {
                    unsettled
                }
            }
        };
        // The wallet's own transaction counts towards the bound a server's must keep.
        let known: u128 = state.aggregate.wallets().values().map(output_total).sum();
        let added: u128 = prepared
            .tx
            .output
            .iter()
            .map(|output| u128::from(output.value.to_sat()))
            .sum();
        if known + added > MAX_WALLET_OUTPUT_SATS {
            return Err(OnchainWalletError::internal(
                "the wallet's transactions are worth more than all bitcoin",
            ));
        }

        let displaced = prepared
            .replaces
            .filter(|replaces| state.aggregate.find_tx(*replaces).is_some());
        // The change address is the wallet's from here on, whatever the server says.
        Self::derive_change(state, prepared.change);
        let last_seen = Self::last_seen_for(&state.aggregate, &prepared.tx, now);
        for wallet in state.aggregate.wallets_mut().values_mut() {
            wallet.apply_unconfirmed_txs([(Arc::clone(&prepared.tx), last_seen)]);
        }
        // Later than the row of a transaction it replaces that is stored with it.
        let adopted = writes
            .iter()
            .any(|write| matches!(write, BroadcastWrite::Put(_)));
        let created_at = state
            .sends
            .created_at_for(&payments, now)
            .max(now.saturating_add(u64::from(adopted)));
        let row = BroadcastRow {
            txid: prepared.txid,
            tx: Arc::clone(&prepared.tx),
            state: OnchainBroadcastState::Unknown,
            kind: prepared.kind,
            replaces: prepared.replaces,
            fee_sats: prepared.fee_sats,
            created_at,
            last_attempt_at: now,
            attempts: 1,
            missed_at: None,
            confirmed: false,
            conflicted: false,
            payments,
        };
        let effect = match displaced {
            Some(replaced) => SendEffect::Replaced {
                replaced,
                by: prepared.txid,
            },
            None => SendEffect::Added {
                txid: prepared.txid,
            },
        };
        writes.push(BroadcastWrite::Put(row));
        let stored = if state_of(&state.aggregate, &prepared.tx) == TxState::Pending {
            Self::commit(state, writes, vec![effect])
        } else {
            // A confirmed transaction spends one of the inputs.
            Err(OnchainWalletError::InputsAlreadySpent)
        };
        if let Err(error) = stored {
            // Nothing was sent, so the transaction is taken out again and no row is ever
            // written: the rows are as they were, a retired one of this txid included.
            // What is staged goes out with the next write and stores the transaction as
            // dropped.
            Self::evict(state, prepared.txid, last_seen);
            state.sends.rewind(mark);
            return Err(error);
        }
        Ok(last_seen)
    }

    /// Takes `txid` out of every account that has it, whether the account counts it at
    /// the moment or not.
    ///
    /// `Wallet::apply_evicted_txs` leaves a transaction alone that the wallet does not
    /// count just then, one that stands behind a transaction spending the same coin.
    /// Such a transaction would be back as soon as the one in front of it is gone: a
    /// refused send behind the fee bump that went out while it waited, or an original
    /// in an account that still counts its dropped bump. So the eviction is written as
    /// an update, which is applied whatever the wallet counts.
    pub(super) fn evict(state: &mut WalletState, txid: Txid, last_seen: u64) {
        let now = now_secs();
        // An account counts a transaction while it counts one that spends from it. It
        // can hold such a one that the wallet as a whole does not count: a transaction
        // that lost to a block only another account knows of. Without its parent no
        // node has it, so it goes out with the parent. One the wallet counts stays, and
        // keeps the parent: a child whose broadcast is on its way.
        let mut updates = Vec::new();
        {
            let view = Counted::new(&state.aggregate);
            for (account, wallet) in state.aggregate.wallets() {
                let graph = wallet.tx_graph();
                if graph.get_tx_node(txid).is_none() {
                    continue;
                }
                let mut tx_update = bdk_chain::TxUpdate::default();
                tx_update.evicted_ats.insert((txid, last_seen.max(now)));
                let below: Vec<Txid> = graph
                    .walk_descendants(txid, |_, descendant| Some(descendant))
                    .collect();
                for descendant in below {
                    let Some(seen) = graph
                        .get_tx_node(descendant)
                        .and_then(|node| node.last_seen)
                    else {
                        continue;
                    };
                    let out = graph
                        .get_last_evicted(descendant)
                        .is_some_and(|evicted| evicted >= seen);
                    if !out && !view.counts(&descendant) {
                        tx_update.evicted_ats.insert((descendant, seen.max(now)));
                    }
                }
                updates.push((*account, tx_update));
            }
        }
        for (account, tx_update) in updates {
            let Some(wallet) = state.aggregate.wallets_mut().get_mut(&account) else {
                continue;
            };
            let update = bdk_wallet::Update {
                tx_update,
                ..Default::default()
            };
            // Without a chain in it, an update cannot fail to connect.
            if wallet.apply_update(update).is_err() {
                log::warn!("onchain wallet: an eviction was not applied");
            }
        }
    }

    /// Takes the tracked transaction of `row` out of the wallets and applies `writes`, which
    /// delete or retire the row, in one stored write. A tracked transaction that the
    /// wallets counted only through this one, one that a sync found the server without
    /// while its child was on the way, is marked dropped in the same write. `Err` means
    /// the rows are as they were, in memory and in the store, and a transaction the
    /// wallets counted counts again. One that was not counted, because it stood behind
    /// another transaction, keeps its eviction staged: putting it back would put it in
    /// front of that one. Its row stays, and the next sync marks it dropped.
    fn take_back(
        state: &mut WalletState,
        row: &BroadcastRow,
        last_seen: u64,
        mut writes: Vec<BroadcastWrite>,
    ) -> Result<(), OnchainWalletError> {
        let txid = row.txid;
        // A transaction the wallets count through one that spends its outputs cannot be
        // taken out alone.
        if let Some(descendant_txid) = last_descendant(&state.aggregate, &row.tx) {
            return Err(OnchainWalletError::TransactionHasDescendant {
                descendant_txid: descendant_txid.to_string(),
            });
        }
        let pending = |state: &WalletState| -> HashSet<Txid> {
            let view = Counted::new(&state.aggregate);
            state
                .sends
                .broadcasts
                .values()
                .filter(|other| tx_state(&view, &other.tx) == TxState::Pending)
                .map(|other| other.txid)
                .collect()
        };
        let before = pending(state);
        let counted = before.contains(&txid);
        let mark = state.sends.mark();
        let mut effects = Vec::new();
        if counted {
            Self::evict(state, txid, last_seen);
            let restored = row
                .replaces
                .filter(|replaced| state.aggregate.find_tx(*replaced).is_some());
            effects.push(SendEffect::Evicted { txid, restored });
        } else if matches!(
            state_of(&state.aggregate, &row.tx),
            TxState::Conflicted { .. }
        ) {
            // Behind another transaction, pending or in a block: a fee bump of it that
            // went out while its own answer was awaited, or a block the wallet had not
            // seen when it built this one. Out as well, or it counts again when the one
            // in front is dropped or its block is reorganised away, with no row to
            // settle it by.
            Self::evict(state, txid, last_seen);
        }
        let after = pending(state);
        let stored = if after.contains(&txid) {
            Err(OnchainWalletError::internal(
                "the wallets still count a transaction that was taken out",
            ))
        } else {
            let view = Counted::new(&state.aggregate);
            let mut orphaned: Vec<BroadcastRow> = state
                .sends
                .broadcasts
                .values()
                .filter(|other| other.txid != txid)
                .filter(|other| before.contains(&other.txid) && !after.contains(&other.txid))
                .filter(|other| tx_state(&view, &other.tx) != TxState::Confirmed)
                .cloned()
                .collect();
            orphaned.sort_by_key(|other| (other.created_at, other.txid));
            for mut other in orphaned {
                other.state = OnchainBroadcastState::Dropped;
                other.confirmed = false;
                writes.push(BroadcastWrite::Put(other));
            }
            Self::commit(state, writes, effects)
        };
        if let Err(error) = stored {
            state.sends.rewind(mark);
            if counted {
                let seen = Self::last_seen_for(&state.aggregate, &row.tx, now_secs());
                for wallet in state.aggregate.wallets_mut().values_mut() {
                    wallet.apply_unconfirmed_txs([(Arc::clone(&row.tx), seen)]);
                }
            }
            return Err(error);
        }
        Ok(())
    }

    /// Step three of a broadcast, under the state lock again: records what the server said
    /// and decides what the caller is told.
    ///
    /// `Rejected` is returned only when the wallet took the transaction back: it is out of
    /// the wallets, its row is deleted, and both are stored. A refusal the wallet did not
    /// act on is `Unknown`: the transaction stays with its row, and a sync settles it. So
    /// is every answer that could not be recorded, because the write failed, something
    /// panicked or the wallet was stopped meanwhile; only "accepted" is passed on as it is.
    fn record_after_broadcast(
        &self,
        recorded: &Recorded,
        reply: BroadcastReply,
    ) -> OnchainSendResult {
        let tx = &recorded.tx;
        let txid = tx.compute_txid();
        let fee_sats = recorded.fee_sats;
        let id = txid.to_string();
        let accepted = || OnchainSendResult::Accepted {
            txid: id.clone(),
            fee_sats,
        };
        let unknown = || OnchainSendResult::Unknown {
            txid: id.clone(),
            fee_sats,
        };
        let mut result = None;
        let stored = catch_panic(
            || {
                self.with_state(|state| {
                    state.sends.end_attempt(txid);
                    let Some(mut row) = state.sends.broadcasts.get(&txid).cloned() else {
                        // The row is gone: a fee bump of the transaction went out
                        // meanwhile and carries the payment, or a sync settled it. Its
                        // coins are not free, so a refusal is not passed on as one.
                        result = Some(match reply {
                            BroadcastReply::Accepted => accepted(),
                            _ => unknown(),
                        });
                        return Ok(());
                    };
                    // A fee bump of it that was handed over meanwhile spends its coins.
                    let bumped = state.sends.broadcasts.values().any(|other| {
                        other.replaces == Some(txid) && other.kind == OnchainBroadcastKind::FeeBump
                    });
                    // A sync found the transaction at the server while this call waited.
                    let listed_by_server =
                        row.state == OnchainBroadcastState::Accepted || row.confirmed;
                    // The grace before a sync may drop it counts from the end of the attempt.
                    row.last_attempt_at = now_secs();
                    match reply {
                        BroadcastReply::Accepted => {
                            result = Some(accepted());
                            // A sync that ran meanwhile may have put the replaced
                            // transaction back in front; the server now has this one.
                            let seen = Self::last_seen_for(&state.aggregate, tx, now_secs());
                            for wallet in state.aggregate.wallets_mut().values_mut() {
                                wallet.apply_unconfirmed_txs([(Arc::clone(tx), seen)]);
                            }
                            row.state = OnchainBroadcastState::Accepted;
                            // What it took the place of is tracked no more: the
                            // transaction it replaced, and a dropped one of the same
                            // payment whose coin it spends.
                            let replaced = state.sends.replaced_in_payment(&row);
                            let mut writes = vec![BroadcastWrite::Put(row)];
                            writes.extend(
                                replaced
                                    .into_iter()
                                    .filter(|(_, tracked)| *tracked)
                                    .map(|(other, _)| BroadcastWrite::Retire(other)),
                            );
                            Self::commit(state, writes, Vec::new())
                        }
                        // The refusal of the only copy ever sent: nothing of it is in the
                        // network through this wallet.
                        BroadcastReply::Rejected(reason)
                            if row.attempts <= 1 && !listed_by_server && !bumped =>
                        {
                            // Until the wallet has taken it back and stored that, the
                            // transaction is still there after a restart.
                            result = Some(unknown());
                            let writes = vec![BroadcastWrite::Delete(txid)];
                            Self::take_back(state, &row, recorded.last_seen, writes)?;
                            result = Some(OnchainSendResult::Rejected {
                                txid: id.clone(),
                                reason,
                            });
                            Ok(())
                        }
                        // A refusal of a transaction the server lists, or after another
                        // attempt, can be about another copy of it ("inputs spent", by
                        // itself), so it frees nothing. Nor does the refusal of one whose
                        // fee bump went out: the bump spends its coins, and the row stays
                        // until the bump is settled.
                        BroadcastReply::Rejected(_) | BroadcastReply::Unknown => {
                            result = Some(if listed_by_server {
                                // The server has it, whatever it said to this copy.
                                accepted()
                            } else {
                                unknown()
                            });
                            Self::commit(state, vec![BroadcastWrite::Put(row)], Vec::new())
                        }
                    }
                })
            },
            OnchainWalletError::internal,
        );
        if let Err(error) = stored {
            log::warn!("onchain wallet: a broadcast's outcome was not stored");
            log::debug!("onchain wallet: outcome not stored: {error}");
        }
        result.unwrap_or_else(|| match reply {
            BroadcastReply::Accepted => accepted(),
            BroadcastReply::Rejected(_) | BroadcastReply::Unknown => unknown(),
        })
    }

    /// A checked connection for one broadcast, or the error of the server that does not
    /// answer. The transaction is not stored before this passed, so an unreachable server
    /// leaves nothing behind.
    ///
    /// How long a send waits before it fails here, with the Electrum timeout of 10 s and a
    /// server that takes connections without answering: 10 s, with or without a kept
    /// connection (measured by `a_server_that_never_answers_fails_a_send_in_one_timeout`).
    /// A connection that is refused or breaks is tried once more; a timeout is not, which
    /// would make it 20 s and more. Once the transaction is handed over, a missing answer
    /// ends the send as `Unknown` after another 10 s.
    fn live_source(&self) -> Result<Box<dyn Broadcaster>, OnchainWalletError> {
        let superseded = |error| match error {
            OnchainWalletError::SyncSuperseded => OnchainWalletError::Connection {
                reason: "the Electrum server changed while connecting".into(),
            },
            other => other,
        };
        let (source, generation) = self.chain_source().map_err(superseded)?;
        match source.open_broadcast() {
            Ok(broadcaster) => Ok(broadcaster),
            Err(error) => {
                if !needs_reconnect(&error) {
                    return Err(error);
                }
                if matches!(error, OnchainWalletError::Timeout) {
                    // A server that does not answer already cost one timeout, and a
                    // second try would cost at least one more. The kept connection goes,
                    // so the next call starts with a new one.
                    self.drop_chain_source(generation);
                    return Err(error);
                }
                // The server may have been away for a moment, as while the app was in the
                // background. Nothing was sent, so trying once more is safe.
                self.drop_chain_source(generation);
                let (source, generation) = self.chain_source().map_err(superseded)?;
                match source.open_broadcast() {
                    Ok(broadcaster) => Ok(broadcaster),
                    Err(error) => {
                        self.drop_chain_source(generation);
                        Err(error)
                    }
                }
            }
        }
    }

    /// Hands `tx` to the server once, with no lock held, on a connection no other send
    /// uses. A panic below counts as no answer.
    fn hand_over(broadcaster: Box<dyn Broadcaster>, tx: &Transaction) -> BroadcastReply {
        catch_panic(|| Ok::<_, ()>(broadcaster.broadcast(tx)), |_| ())
            .unwrap_or(BroadcastReply::Unknown)
    }

    /// Lets go of the prepared send `id` after a failure before anything was handed over:
    /// forgets it, or leaves it prepared to be tried again. Returns whether it is still
    /// prepared.
    pub(super) fn let_go(&self, id: u64, discard: bool) -> bool {
        self.with_state(|state| {
            if discard {
                Self::discard_prepared(state, id);
                return Ok(false);
            }
            match state.sends.prepared.get_mut(&id) {
                Some(prepared) => {
                    prepared.dispatching = false;
                    Ok(true)
                }
                None => Ok(false),
            }
        })
        .unwrap_or(false)
    }

    /// Broadcasts the prepared send `id`. `Err` means nothing was handed to a server; the
    /// flag with it says whether the send is still prepared and can be tried again. Once
    /// the transaction was handed over the caller gets the outcome, `Unknown` at worst.
    pub(super) fn dispatch(
        &self,
        id: u64,
        one_shot: bool,
    ) -> Result<OnchainSendResult, (OnchainWalletError, bool)> {
        #[cfg(test)]
        if self.panic_in_dispatch.swap(false, Ordering::SeqCst) {
            panic!("the broadcast blew up before anything was sent");
        }
        self.with_state(|state| {
            self.purge_expired(state);
            match state.sends.prepared.get_mut(&id) {
                Some(prepared) => {
                    prepared.dispatching = true;
                    Ok(())
                }
                None => Err(OnchainWalletError::PreparedSendExpired),
            }
        })
        .map_err(|error| (error, false))?;

        // A panic in the connection's code must not leave the coins held for a send that
        // will never go out.
        let live = catch_panic(|| Ok(self.live_source()), OnchainWalletError::internal);
        let broadcaster = match live {
            Ok(Ok(live)) => live,
            Ok(Err(error)) => {
                let kept = self.let_go(id, one_shot);
                return Err((error, kept));
            }
            Err(panic) => {
                let kept = self.let_go(id, one_shot);
                return Err((panic, kept));
            }
        };

        let recorded = catch_panic(
            || self.record_before_broadcast(id),
            OnchainWalletError::internal,
        );
        let recorded = match recorded {
            Ok(recorded) => recorded,
            Err(error) => {
                self.let_go(id, true);
                return Err((error, false));
            }
        };
        let reply = Self::hand_over(broadcaster, &recorded.tx);
        Ok(self.record_after_broadcast(&recorded, reply))
    }

    pub(super) fn send_now(
        &self,
        build: impl FnOnce(&Self, &WalletState) -> Result<Draft, OnchainWalletError>,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        let (id, _) = self.prepare(true, build)?;
        self.dispatch(id, true).map_err(|(error, _)| error)
    }

    /// The transaction `txid` when it can be handed to a server again, with its row when
    /// the wallet broadcast it and whether the wallets count it now. One they do not count
    /// is refused when putting it back would change anything else they count.
    fn rebroadcastable(
        &self,
        state: &WalletState,
        txid: Txid,
    ) -> Result<(Arc<Transaction>, Option<BroadcastRow>, bool), OnchainWalletError> {
        let row = state.sends.broadcasts.get(&txid).cloned();
        let tx = match &row {
            Some(row) => Arc::clone(&row.tx),
            None => Arc::new(
                state
                    .aggregate
                    .find_tx(txid)
                    .ok_or(OnchainWalletError::TransactionNotFound)?,
            ),
        };
        let view = Counted::new(&state.aggregate);
        match tx_state(&view, &tx) {
            TxState::Pending => Ok((tx, row, true)),
            TxState::Confirmed => Err(OnchainWalletError::TransactionAlreadyConfirmed),
            // Another transaction of the wallet spends one of its coins: sending it again
            // would be a double spend of the wallet's own.
            TxState::Conflicted { .. } => Err(OnchainWalletError::InputsAlreadySpent),
            // Dropped: its coins are free in the wallets, unless a prepared send holds one.
            TxState::Evicted if row.is_some() => {
                check_parents(&view, &state.sends, &tx)?;
                if tx
                    .input
                    .iter()
                    .any(|input| Self::is_held(state, &input.previous_output))
                {
                    return Err(OnchainWalletError::UtxoNotSpendable);
                }
                Ok((tx, row, false))
            }
            TxState::Evicted => Err(OnchainWalletError::TransactionNotFound),
        }
    }

    pub(super) fn rebroadcast_blocking(
        &self,
        txid: Txid,
    ) -> Result<OnchainRebroadcastResult, OnchainWalletError> {
        // Checked before the network is touched.
        self.read_sends(|state| self.rebroadcastable(state, txid).map(|_| ()))?;
        let broadcaster = catch_panic(|| self.live_source(), OnchainWalletError::internal)?;
        // Counted before the server sees it, so a sync that started earlier does not drop
        // the transaction on what the server said before this attempt.
        let tx = self.with_state(|state| {
            self.purge_expired(state);
            let (tx, row, counted) = self.rebroadcastable(state, txid)?;
            let Some(before) = row else {
                return Ok(tx);
            };
            let mut effects = Vec::new();
            let mut seen = now_secs();
            if !counted {
                // Back into the wallets, in front of what it replaces: its coins are spent
                // again before the server sees it.
                let displaced = before
                    .replaces
                    .filter(|replaces| state.aggregate.find_tx(*replaces).is_some());
                seen = Self::last_seen_for(&state.aggregate, &tx, seen);
                for wallet in state.aggregate.wallets_mut().values_mut() {
                    wallet.apply_unconfirmed_txs([(Arc::clone(&tx), seen)]);
                }
                effects.push(match displaced {
                    Some(replaced) => SendEffect::Replaced { replaced, by: txid },
                    None => SendEffect::Added { txid },
                });
            }
            let mut row = before.clone();
            row.attempts = row.attempts.saturating_add(1);
            row.last_attempt_at = now_secs();
            // Whatever the answer, it may be at the server from here on: a sync that
            // missed it before says nothing any more. That one did say that the server no
            // longer had it, so it is not accepted until it is listed or accepted again.
            row.missed_at = None;
            if row.state == OnchainBroadcastState::Dropped || before.missed_at.is_some() {
                row.state = OnchainBroadcastState::Unknown;
            }
            let unwritten = state.sends.unwritten.len();
            let unreported = state.sends.unreported.len();
            let stored = if state_of(&state.aggregate, &tx) == TxState::Pending {
                Self::commit(state, vec![BroadcastWrite::Put(row)], effects)
            } else {
                // An input is gone for good: a transaction it came from is.
                Err(OnchainWalletError::InputsAlreadySpent)
            };
            if let Err(error) = stored {
                // Nothing was sent: as it was before the call.
                state.sends.unwritten.truncate(unwritten);
                state.sends.unreported.truncate(unreported);
                if !counted {
                    Self::evict(state, txid, seen);
                }
                state.sends.broadcasts.insert(txid, before);
                return Err(error);
            }
            state.sends.begin_attempt(txid);
            Ok(tx)
        })?;
        let reply = Self::hand_over(broadcaster, &tx);
        let stored = catch_panic(
            || {
                self.with_state(|state| {
                    state.sends.end_attempt(txid);
                    let Some(mut row) = state.sends.broadcasts.get(&txid).cloned() else {
                        return Ok(());
                    };
                    row.last_attempt_at = now_secs();
                    let mut writes = Vec::new();
                    // A refusal of a transaction sent before does not say it is not in the
                    // network: it may have confirmed and been spent. Only a sync settles that.
                    if reply == BroadcastReply::Accepted {
                        let seen = Self::last_seen_for(&state.aggregate, &tx, now_secs());
                        for wallet in state.aggregate.wallets_mut().values_mut() {
                            wallet.apply_unconfirmed_txs([(Arc::clone(&tx), seen)]);
                        }
                        row.state = OnchainBroadcastState::Accepted;
                        writes.extend(
                            state
                                .sends
                                .replaced_in_payment(&row)
                                .into_iter()
                                .filter(|(_, tracked)| *tracked)
                                .map(|(other, _)| BroadcastWrite::Retire(other)),
                        );
                    }
                    writes.insert(0, BroadcastWrite::Put(row));
                    Self::commit(state, writes, Vec::new())
                })
            },
            OnchainWalletError::internal,
        );
        if let Err(error) = stored {
            log::warn!("onchain wallet: a rebroadcast's outcome was not stored");
            log::debug!("onchain wallet: outcome not stored: {error}");
        }
        let txid = txid.to_string();
        Ok(match reply {
            BroadcastReply::Accepted => OnchainRebroadcastResult::Accepted { txid },
            BroadcastReply::Rejected(reason) => OnchainRebroadcastResult::Refused { txid, reason },
            BroadcastReply::Unknown => OnchainRebroadcastResult::Unknown { txid },
        })
    }

    pub(super) fn dismiss_blocking(&self, txid: Txid) -> Result<(), OnchainWalletError> {
        let min_age = self.unknown_dismiss_age_secs.load(Ordering::Acquire);
        self.with_state(|state| {
            // The other transactions of its payments on its coins go with it when the
            // app does not list them, so this is the only way it can give them up: the
            // retired ones, made before it or after it like a lost fee bump of it, and a
            // tracked one that lost to a transaction in a block and waits for that block
            // to be deep. One in a block itself stays: it is the payment, and a settling
            // pass would track it again at once.
            let mut writes = vec![BroadcastWrite::Dismiss(txid)];
            if let Some(row) = state.sends.version(&txid) {
                let unlisted = |other: &Txid, tracked: bool| {
                    !tracked
                        || state
                            .sends
                            .broadcasts
                            .get(other)
                            .is_some_and(|row| row.conflicted && !row.confirmed)
                };
                writes.extend(
                    state
                        .sends
                        .beside_in_payment(row, true)
                        .into_iter()
                        .filter(|(other, tracked)| unlisted(other, *tracked))
                        .map(|(other, _)| BroadcastWrite::Dismiss(other)),
                );
            }
            let Some(row) = state.sends.broadcasts.get(&txid).cloned() else {
                // A transaction of a payment that the app does not list, named by
                // `DroppedBroadcastPaysAddress` when the payment has none it lists.
                return match state.sends.retired.get(&txid) {
                    Some(retired) if !retired.dismissed => Self::commit_or_rewind(state, writes),
                    _ => Err(OnchainWalletError::TransactionNotFound),
                };
            };
            if row.confirmed {
                return Err(OnchainWalletError::TransactionNotFound);
            }
            match row.state {
                // A node that kept it can still get it mined.
                OnchainBroadcastState::Dropped => Self::commit_or_rewind(state, writes),
                // No server ever said what became of it, and nodes have dropped it by now
                // unless one was told to keep it. The wallets stop counting it.
                OnchainBroadcastState::Unknown
                    if !state.sends.attempt_running(&txid)
                        && now_secs().saturating_sub(row.last_attempt_at) >= min_age =>
                {
                    let last_seen = state
                        .aggregate
                        .wallets()
                        .values()
                        .filter_map(|wallet| wallet.tx_graph().get_tx_node(txid))
                        .filter_map(|node| node.last_seen)
                        .max()
                        .unwrap_or(0);
                    Self::take_back(state, &row, last_seen, writes)
                }
                _ => Err(OnchainWalletError::invalid_input(
                    "only a dropped broadcast, or one with no known outcome for two weeks, \
                     can be dismissed",
                )),
            }
        })
    }
}
