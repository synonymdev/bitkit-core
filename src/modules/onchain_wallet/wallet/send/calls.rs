//! The exported calls and their blocking bodies.

use super::*;

impl OnchainWallet {
    // ── Blocking bodies of the exported calls ───────────────────────────

    fn list_spendable_blocking(&self) -> Result<Vec<OnchainWalletUtxo>, OnchainWalletError> {
        self.read_sends(|state| {
            Ok(self
                .spendable_coins(state)
                .iter()
                .map(|(account, output)| self.utxo(*account, output))
                .collect())
        })
    }

    fn select_blocking(
        &self,
        target_amount_sats: u64,
        rate: OnchainFeeRate,
        algorithm: OnchainCoinSelectionAlgorithm,
        utxos: Option<Vec<OnchainOutPoint>>,
    ) -> Result<Vec<OnchainWalletUtxo>, OnchainWalletError> {
        let rate = fee_rate(rate)?;
        if target_amount_sats == 0 {
            return Err(OnchainWalletError::ZeroAmount);
        }
        if target_amount_sats > Amount::MAX_MONEY.to_sat() {
            return Err(OnchainWalletError::InsufficientFunds);
        }
        let among = utxos.as_deref().map(parse_outpoints).transpose()?;
        self.read_sends(|state| {
            let mut coins = self.spendable_coins(state);
            if let Some(among) = &among {
                let spendable: HashSet<OutPoint> =
                    coins.iter().map(|(_, coin)| coin.outpoint).collect();
                if among.iter().any(|outpoint| !spendable.contains(outpoint)) {
                    return Err(OnchainWalletError::UtxoNotSpendable);
                }
                coins.retain(|(_, coin)| among.contains(&coin.outpoint));
            }
            if coins.is_empty() {
                return Err(OnchainWalletError::InsufficientFunds);
            }
            // The recipient is not known here; a pay-to-taproot output is the largest
            // standard one, so a selection that pays for it pays for any.
            let mut recipient = vec![0x51, 0x20];
            recipient.extend_from_slice(&[0u8; 32]);
            let recipient = ScriptBuf::from_bytes(recipient);
            // A coin that costs its value to spend lowers what a selection can pay.
            let candidates: Vec<Candidate> = coins
                .iter()
                .map(|(account, output)| Candidate {
                    coin: Self::coin(state, *account, output),
                    output: output.clone(),
                })
                .filter(|candidate| candidate.coin.is_economical(rate))
                .collect();
            // Only its size and dust limit matter here; no address is taken.
            let change = state
                .aggregate
                .primary_wallet()
                .peek_address(KeychainKind::Internal, 0)
                .address
                .script_pubkey();
            let selected: HashSet<OutPoint> = select::with_algorithm(
                &candidates,
                target_amount_sats,
                &recipient,
                &change,
                rate,
                algorithm,
            )
            .ok_or(OnchainWalletError::InsufficientFunds)?
            .into_iter()
            .collect();
            Ok(coins
                .iter()
                .filter(|(_, coin)| selected.contains(&coin.outpoint))
                .map(|(account, coin)| self.utxo(*account, coin))
                .collect())
        })
    }

    fn total_fee_blocking(
        &self,
        address: &str,
        amount_sats: u64,
        rate: OnchainFeeRate,
        utxos: Option<Vec<OnchainOutPoint>>,
    ) -> Result<u64, OnchainWalletError> {
        let recipient = self.parse_address(address)?;
        Self::check_amount(&recipient, amount_sats)?;
        let rate = fee_rate(rate)?;
        let chosen = utxos.as_deref().map(parse_outpoints).transpose()?;
        self.with_state(|state| {
            self.purge_expired(state);
            let fee = self
                .draft_payment(state, &recipient, amount_sats, rate, chosen.as_deref())
                .and_then(|draft| draft.check_weight().map(|()| draft.plan.fee));
            match fee {
                // As ldk-node: an amount the balance covers but not with its fee on top is
                // a "send everything", and costs what that costs. An amount below what
                // that delivers is no such amount: the payment failed for which coins go
                // together, and the send of everything would not be the same payment.
                Err(OnchainWalletError::InsufficientFunds) if chosen.is_none() => {
                    let spendable: u64 = self
                        .spendable_coins(state)
                        .iter()
                        .map(|(_, coin)| coin.txout.value.to_sat())
                        .fold(0, u64::saturating_add);
                    if amount_sats > spendable {
                        return Err(OnchainWalletError::InsufficientFunds);
                    }
                    // A send of everything that cannot be made is not the payment's
                    // failure: the payment failed for its funds.
                    match self.draft_drain(state, &recipient, rate, None) {
                        Ok(draft)
                            if draft.check_weight().is_ok()
                                && amount_sats > draft.recipient_amount() =>
                        {
                            Ok(draft.plan.fee)
                        }
                        _ => Err(OnchainWalletError::InsufficientFunds),
                    }
                }
                other => other,
            }
        })
    }

    fn send_all_quote_blocking(
        &self,
        address: &str,
        rate: OnchainFeeRate,
        utxos: Option<Vec<OnchainOutPoint>>,
    ) -> Result<OnchainSendAllQuote, OnchainWalletError> {
        let destination = self.parse_address(address)?;
        let rate = fee_rate(rate)?;
        let chosen = utxos.as_deref().map(parse_outpoints).transpose()?;
        self.with_state(|state| {
            self.purge_expired(state);
            let draft = self.draft_drain(state, &destination, rate, chosen.as_deref())?;
            draft.check_weight()?;
            Ok(OnchainSendAllQuote {
                fee_sats: draft.plan.fee,
                recipient_amount_sats: draft.recipient_amount(),
                left_out_inputs: draft.left_out.count,
                left_out_sats: draft.left_out.sats,
            })
        })
    }

    #[allow(clippy::type_complexity)]
    fn payment_builder(
        &self,
        address: &str,
        amount_sats: u64,
        rate: OnchainFeeRate,
        utxos: Option<Vec<OnchainOutPoint>>,
    ) -> Result<
        impl FnOnce(&Self, &WalletState) -> Result<Draft, OnchainWalletError>,
        OnchainWalletError,
    > {
        let recipient = self.parse_address(address)?;
        Self::check_amount(&recipient, amount_sats)?;
        let rate = fee_rate(rate)?;
        let chosen = utxos.as_deref().map(parse_outpoints).transpose()?;
        Ok(move |wallet: &Self, state: &WalletState| {
            wallet.draft_payment(state, &recipient, amount_sats, rate, chosen.as_deref())
        })
    }

    #[allow(clippy::type_complexity)]
    fn drain_builder(
        &self,
        address: &str,
        rate: OnchainFeeRate,
        utxos: Option<Vec<OnchainOutPoint>>,
    ) -> Result<
        impl FnOnce(&Self, &WalletState) -> Result<Draft, OnchainWalletError>,
        OnchainWalletError,
    > {
        let destination = self.parse_address(address)?;
        let rate = fee_rate(rate)?;
        let chosen = utxos.as_deref().map(parse_outpoints).transpose()?;
        Ok(move |wallet: &Self, state: &WalletState| {
            wallet.draft_drain(state, &destination, rate, chosen.as_deref())
        })
    }

    #[allow(clippy::type_complexity)]
    fn replacement_builder(
        &self,
        txid: &str,
        rate: OnchainFeeRate,
    ) -> Result<
        impl FnOnce(&Self, &WalletState) -> Result<Draft, OnchainWalletError>,
        OnchainWalletError,
    > {
        let txid = parse_txid(txid)?;
        let rate = fee_rate(rate)?;
        Ok(move |wallet: &Self, state: &WalletState| wallet.draft_replacement(state, txid, rate))
    }

    /// Without a rate, asks the server for one, with no lock held.
    #[allow(clippy::type_complexity)]
    fn child_builder(
        &self,
        txid: &str,
        rate: Option<OnchainFeeRate>,
        destination_address: Option<&str>,
    ) -> Result<
        impl FnOnce(&Self, &WalletState) -> Result<Draft, OnchainWalletError>,
        OnchainWalletError,
    > {
        let parent = parse_txid(txid)?;
        let destination = destination_address
            .map(|address| self.parse_address(address))
            .transpose()?;
        let rate = match rate {
            Some(rate) => rate,
            None => self.cpfp_rate_blocking(parent, true, destination.as_ref())?,
        };
        let rate = fee_rate(rate)?;
        Ok(move |wallet: &Self, state: &WalletState| {
            wallet.draft_child(state, parent, rate, destination.as_ref())
        })
    }

    fn estimate_blocking(
        &self,
        targets: &[u16],
    ) -> Result<Vec<Option<OnchainFeeRate>>, OnchainWalletError> {
        // A stopped wallet makes no network call.
        self.read_state(|_| Ok(()))?;
        let (source, generation) = self.chain_source().map_err(|error| match error {
            OnchainWalletError::SyncSuperseded => OnchainWalletError::Connection {
                reason: "the Electrum server changed while connecting".into(),
            },
            other => other,
        })?;
        match source.estimate_fees(targets) {
            Ok(estimates) => Ok(estimates
                .into_iter()
                .map(|estimate| estimate.and_then(rate_from_btc_per_kvb))
                .collect()),
            Err(error) => {
                if needs_reconnect(&error) {
                    self.drop_chain_source(generation);
                }
                Err(error)
            }
        }
    }

    fn cpfp_rate_blocking(
        &self,
        parent: Txid,
        urgent: bool,
        destination: Option<&ScriptBuf>,
    ) -> Result<OnchainFeeRate, OnchainWalletError> {
        // Checked before the server is asked, so a wrong txid fails without the network.
        self.read_sends(|state| {
            Self::pending_transaction(state, parent)?;
            if self.cpfp_inputs(state, parent).is_empty() {
                return Err(OnchainWalletError::NoSpendableOutputs);
            }
            Ok(())
        })?;
        let target_blocks = if urgent {
            CPFP_URGENT_TARGET_BLOCKS
        } else {
            CPFP_NORMAL_TARGET_BLOCKS
        };
        let target = self
            .estimate_blocking(&[target_blocks])?
            .into_iter()
            .next()
            .flatten()
            .ok_or(OnchainWalletError::FeeEstimateUnavailable)?;
        self.read_sends(|state| self.cpfp_rate_for_target(state, parent, target, destination))
    }

    fn pending_broadcasts_blocking(
        &self,
    ) -> Result<Vec<OnchainPendingBroadcast>, OnchainWalletError> {
        self.read_state(|state| {
            let mut rows: Vec<&BroadcastRow> = state
                .sends
                .broadcasts
                .values()
                .filter(|row| !row.confirmed && !row.conflicted)
                .collect();
            rows.sort_by_key(|row| (row.created_at, row.txid));
            Ok(rows
                .into_iter()
                .map(|row| OnchainPendingBroadcast {
                    txid: row.txid.to_string(),
                    state: row.state,
                    kind: row.kind,
                    fee_sats: row.fee_sats,
                    replaces_txid: row.replaces.map(|txid| txid.to_string()),
                    created_at: row.created_at,
                    last_attempt_at: row.last_attempt_at,
                    attempts: row.attempts,
                })
                .collect())
        })
    }

    fn prepared_send(
        self: &Arc<Self>,
        id: u64,
        summary: PreparedSummary,
    ) -> Arc<PreparedOnchainSend> {
        Arc::new(PreparedOnchainSend {
            wallet: Arc::clone(self),
            id,
            summary,
            status: Mutex::new(PreparedStatus::Ready),
        })
    }

    #[cfg(test)]
    pub(in super::super::super) fn set_prepared_ttl_for_test(&self, secs: u64) {
        self.prepared_ttl_secs.store(secs, Ordering::Release);
    }

    #[cfg(test)]
    pub(in super::super::super) fn set_eviction_grace_for_test(&self, secs: u64) {
        self.eviction_grace_secs.store(secs, Ordering::Release);
    }

    #[cfg(test)]
    /// Makes the misses the syncs recorded `secs` older, as if that time had passed. A
    /// stopped wallet has none.
    pub(in super::super::super) fn age_misses_for_test(&self, secs: u64) {
        let aged = self.with_state(|state| {
            let writes = state
                .sends
                .broadcasts
                .values()
                .filter(|row| row.missed_at.is_some())
                .map(|row| {
                    BroadcastWrite::Put(BroadcastRow {
                        missed_at: row.missed_at.map(|at| at.saturating_sub(secs)),
                        ..row.clone()
                    })
                })
                .collect();
            Self::commit(state, writes, Vec::new())
        });
        assert!(matches!(
            aged,
            Ok(()) | Err(OnchainWalletError::WalletStopped)
        ));
    }

    #[cfg(test)]
    /// Makes the misses the syncs recorded `secs` later, as a clock set back by that
    /// much leaves them.
    pub(in super::super::super) fn postdate_misses_for_test(&self, secs: u64) {
        self.with_state(|state| {
            for row in state.sends.broadcasts.values_mut() {
                row.missed_at = row.missed_at.map(|at| at.saturating_add(secs));
            }
            Ok(())
        })
        .unwrap();
    }

    #[cfg(test)]
    /// How many syncs in a row have to miss a transaction before it is dropped.
    pub(in super::super::super) fn set_misses_before_drop_for_test(&self, misses: u32) {
        self.misses_before_drop.store(misses, Ordering::Release);
    }

    /// What a sync does to the stored broadcasts once its updates are applied.
    #[cfg(test)]
    pub(in super::super::super) fn settle_for_test(&self) {
        self.with_state(|state| {
            self.settle_broadcasts(state, &HashSet::new(), &Misses::default(), None)
        })
        .unwrap();
    }

    /// Where the change goes among `places`: anywhere, so that its place says nothing
    /// of which output it is.
    pub(super) fn change_place(&self, places: usize) -> usize {
        #[cfg(test)]
        {
            let fixed = self.change_place_for_test.load(Ordering::Acquire);
            if fixed != u64::MAX {
                return usize::try_from(fixed).unwrap_or(0) % places.max(1);
            }
        }
        rand::random::<usize>() % places.max(1)
    }

    /// Puts the change of every transaction at one place, so that a history of sends
    /// gives the same transactions each time it is run.
    #[cfg(test)]
    pub(in super::super::super) fn set_change_place_for_test(&self, place: u64) {
        self.change_place_for_test.store(place, Ordering::Release);
    }

    /// Makes the next broadcast panic before it does anything.
    #[cfg(test)]
    pub(in super::super::super) fn panic_in_next_dispatch_for_test(&self) {
        self.panic_in_dispatch.store(true, Ordering::SeqCst);
    }

    /// Runs `work` with the state locked, as a call that takes long does.
    #[cfg(test)]
    pub(in super::super::super) fn with_state_locked_for_test(&self, work: impl FnOnce()) {
        let _guard = self.lock_state().unwrap();
        work();
    }

    #[cfg(test)]
    pub(in super::super::super) fn set_unknown_dismiss_age_for_test(&self, secs: u64) {
        self.unknown_dismiss_age_secs.store(secs, Ordering::Release);
    }

    /// Whether the transaction `txid` has a stored broadcast row.
    fn is_tracked(&self, txid: Txid) -> Option<bool> {
        self.read_state(|state| Ok(state.sends.broadcasts.contains_key(&txid)))
            .ok()
    }

    /// Runs the check every signed transaction passes before it is broadcast.
    #[cfg(test)]
    pub(in super::super::super) fn verify_for_test(
        &self,
        tx: &Transaction,
        rate: OnchainFeeRate,
        check: &VerifyForTest,
    ) -> Result<(u64, u64), OnchainWalletError> {
        let rate = fee_rate(rate)?;
        let expect = Expect {
            payments: &check.payments,
            inputs: &check.inputs,
            remainder: &check.remainder,
            remainder_required: check.remainder_required,
            remainder_ours: check.remainder_ours,
            rate,
        };
        self.read_state(|state| verify_built(&state.aggregate, tx, &expect))
    }

    /// The change address the next send would take, for tests.
    #[cfg(test)]
    pub(in super::super::super) fn next_change_for_test(&self) -> (ScriptBuf, u32) {
        self.read_state(|state| {
            let (script, _, index) = self.next_change(state);
            Ok((script, index))
        })
        .unwrap()
    }

    /// Held coins and prepared sends, for tests that check nothing leaks.
    /// What sends did to the wallets' view and a stored write covers, in order.
    #[cfg(test)]
    pub(in super::super::super) fn send_effects_for_test(&self) -> Vec<String> {
        let guard = self.state.lock().unwrap();
        let state = guard.as_ref().unwrap();
        let short = |txid: &Txid| txid.to_string()[..6].to_string();
        state
            .sends
            .reported_for_test
            .iter()
            .map(|effect| match effect {
                SendEffect::Added { txid } => format!("added {}", short(txid)),
                SendEffect::Replaced { replaced, by } => {
                    format!("replaced {} by {}", short(replaced), short(by))
                }
                SendEffect::Evicted { txid, restored } => format!(
                    "evicted {} restored {}",
                    short(txid),
                    restored.as_ref().map(short).unwrap_or_default()
                ),
            })
            .collect()
    }

    #[cfg(test)]
    pub(in super::super::super) fn held_for_test(&self) -> (usize, usize) {
        let mut guard = self.lock_state().unwrap();
        let state = guard.as_mut().unwrap();
        self.forget_freed(state);
        (state.sends.reserved.len(), state.sends.prepared.len())
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl OnchainWallet {
    /// The server's fee estimates for confirmation within each of `target_blocks`, asked
    /// for now. Nothing is cached and the wallet never asks on its own.
    pub async fn estimate_fee_rates(
        self: Arc<Self>,
        target_blocks: Vec<u32>,
    ) -> Result<Vec<OnchainFeeEstimate>, OnchainWalletError> {
        if target_blocks.is_empty() || target_blocks.len() > MAX_FEE_TARGETS {
            return Err(OnchainWalletError::invalid_input(format!(
                "between 1 and {MAX_FEE_TARGETS} confirmation targets are needed"
            )));
        }
        let mut targets = Vec::with_capacity(target_blocks.len());
        for target in &target_blocks {
            if *target == 0 || *target > MAX_FEE_TARGET_BLOCKS {
                return Err(OnchainWalletError::invalid_input(format!(
                    "a confirmation target must be between 1 and {MAX_FEE_TARGET_BLOCKS} blocks"
                )));
            }
            targets.push(*target as u16);
        }
        self.call("onchain wallet fee estimates", move |wallet| {
            let rates = wallet.estimate_blocking(&targets)?;
            Ok(target_blocks
                .into_iter()
                .zip(rates)
                .map(|(target_blocks, fee_rate)| OnchainFeeEstimate {
                    target_blocks,
                    fee_rate,
                })
                .collect())
        })
        .await
    }

    /// The outputs a send may spend now.
    pub async fn list_spendable_outputs(
        self: Arc<Self>,
    ) -> Result<Vec<OnchainWalletUtxo>, OnchainWalletError> {
        self.call("onchain wallet spendable outputs", |wallet| {
            wallet.list_spendable_blocking()
        })
        .await
    }

    /// Picks outputs that pay `target_amount_sats` and their fee at `fee_rate`, among
    /// `utxos` or all spendable ones. Nothing is held: pass the result to a send.
    pub async fn select_utxos_with_algorithm(
        self: Arc<Self>,
        target_amount_sats: u64,
        fee_rate: OnchainFeeRate,
        algorithm: OnchainCoinSelectionAlgorithm,
        utxos: Option<Vec<OnchainOutPoint>>,
    ) -> Result<Vec<OnchainWalletUtxo>, OnchainWalletError> {
        self.call("onchain wallet coin selection", move |wallet| {
            wallet.select_blocking(target_amount_sats, fee_rate, algorithm, utxos)
        })
        .await
    }

    /// The fee of sending `amount_sats` to `address`. When the spendable balance covers the
    /// amount but not its fee on top, this is the fee of sending everything.
    pub async fn calculate_total_fee(
        self: Arc<Self>,
        address: String,
        amount_sats: u64,
        fee_rate: OnchainFeeRate,
        utxos_to_spend: Option<Vec<OnchainOutPoint>>,
    ) -> Result<u64, OnchainWalletError> {
        self.call("onchain wallet fee", move |wallet| {
            wallet.total_fee_blocking(&address, amount_sats, fee_rate, utxos_to_spend)
        })
        .await
    }

    /// The fee of sending every spendable coin to `address`, or every one of
    /// `utxos_to_spend`. Coins that cost more in fee than they hold are not sent and not
    /// paid for; [`Self::quote_send_all`] says how many those are.
    pub async fn calculate_send_all_fee(
        self: Arc<Self>,
        address: String,
        fee_rate: OnchainFeeRate,
        utxos_to_spend: Option<Vec<OnchainOutPoint>>,
    ) -> Result<u64, OnchainWalletError> {
        self.call("onchain wallet send all fee", move |wallet| {
            wallet
                .send_all_quote_blocking(&address, fee_rate, utxos_to_spend)
                .map(|quote| quote.fee_sats)
        })
        .await
    }

    /// What sending every spendable coin to `address` comes to, or every one of
    /// `utxos_to_spend`: the fee, what arrives, and the coins left where they are because
    /// each costs more in fee at `fee_rate` than it holds. Nothing is held.
    pub async fn quote_send_all(
        self: Arc<Self>,
        address: String,
        fee_rate: OnchainFeeRate,
        utxos_to_spend: Option<Vec<OnchainOutPoint>>,
    ) -> Result<OnchainSendAllQuote, OnchainWalletError> {
        self.call("onchain wallet send all quote", move |wallet| {
            wallet.send_all_quote_blocking(&address, fee_rate, utxos_to_spend)
        })
        .await
    }

    /// Sends `amount_sats` to `address`, from `utxos_to_spend` exactly when given. The
    /// transaction signals replace-by-fee. `Err` means nothing was sent and no coin is held.
    pub async fn send_to_address(
        self: Arc<Self>,
        address: String,
        amount_sats: u64,
        fee_rate: OnchainFeeRate,
        utxos_to_spend: Option<Vec<OnchainOutPoint>>,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        self.call("onchain wallet send", move |wallet| {
            let build = wallet.payment_builder(&address, amount_sats, fee_rate, utxos_to_spend)?;
            wallet.send_now(build)
        })
        .await
    }

    /// Sends every spendable coin to `address`, less the fee, or every one of
    /// `utxos_to_spend`. A coin that costs more in fee at `fee_rate` than it holds stays in
    /// the wallet; with nothing worth sending the call fails with `UneconomicalOutputs`.
    pub async fn send_all_to_address(
        self: Arc<Self>,
        address: String,
        fee_rate: OnchainFeeRate,
        utxos_to_spend: Option<Vec<OnchainOutPoint>>,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        self.call("onchain wallet send all", move |wallet| {
            let build = wallet.drain_builder(&address, fee_rate, utxos_to_spend)?;
            wallet.send_now(build)
        })
        .await
    }

    /// Builds and signs a send without broadcasting it, to show its txid and fee first. Its
    /// coins are held until it is broadcast, cancelled, dropped or ten minutes old.
    pub async fn prepare_send_to_address(
        self: Arc<Self>,
        address: String,
        amount_sats: u64,
        fee_rate: OnchainFeeRate,
        utxos_to_spend: Option<Vec<OnchainOutPoint>>,
    ) -> Result<Arc<PreparedOnchainSend>, OnchainWalletError> {
        let wallet = Arc::clone(&self);
        self.call("onchain wallet prepare send", move |_| {
            let build = wallet.payment_builder(&address, amount_sats, fee_rate, utxos_to_spend)?;
            let (id, summary) = wallet.prepare(false, build)?;
            Ok(wallet.prepared_send(id, summary))
        })
        .await
    }

    /// [`Self::prepare_send_to_address`] for every spendable coin, or every one of
    /// `utxos_to_spend`. The result says how many coins were left out as not worth their fee.
    pub async fn prepare_send_all_to_address(
        self: Arc<Self>,
        address: String,
        fee_rate: OnchainFeeRate,
        utxos_to_spend: Option<Vec<OnchainOutPoint>>,
    ) -> Result<Arc<PreparedOnchainSend>, OnchainWalletError> {
        let wallet = Arc::clone(&self);
        self.call("onchain wallet prepare send all", move |_| {
            let build = wallet.drain_builder(&address, fee_rate, utxos_to_spend)?;
            let (id, summary) = wallet.prepare(false, build)?;
            Ok(wallet.prepared_send(id, summary))
        })
        .await
    }

    /// Replaces the pending transaction `txid` with one that pays `fee_rate` and the same
    /// recipients. The higher fee comes out of its change, then out of confirmed coins
    /// that are worth their own fee at that rate; what those leave becomes change, also
    /// when the original had none. A transaction whose only output is this wallet's pays
    /// the fee out of that output. The result names the replacement.
    ///
    /// Fails with `TransactionHasDescendant` when a pending transaction of this wallet
    /// spends an output of `txid`: replacing would cancel that one too.
    ///
    /// `txid` may also name a transaction `list_pending_broadcasts` lists as `Dropped`. Its
    /// replacement spends the same coins, so only one of the two can confirm.
    pub async fn bump_fee_by_rbf(
        self: Arc<Self>,
        txid: String,
        fee_rate: OnchainFeeRate,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        self.call("onchain wallet fee bump", move |wallet| {
            let build = wallet.replacement_builder(&txid, fee_rate)?;
            wallet.send_now(build)
        })
        .await
    }

    /// [`Self::bump_fee_by_rbf`] without the broadcast, to show the replacement's fee
    /// first. Until it is broadcast the original is untouched and can be bumped another
    /// way; only coins the replacement adds are held. Of several prepared for one
    /// transaction, one can be broadcast.
    pub async fn prepare_bump_fee_by_rbf(
        self: Arc<Self>,
        txid: String,
        fee_rate: OnchainFeeRate,
    ) -> Result<Arc<PreparedOnchainSend>, OnchainWalletError> {
        let wallet = Arc::clone(&self);
        self.call("onchain wallet prepare fee bump", move |_| {
            let build = wallet.replacement_builder(&txid, fee_rate)?;
            let (id, summary) = wallet.prepare(false, build)?;
            Ok(wallet.prepared_send(id, summary))
        })
        .await
    }

    /// Spends this wallet's outputs of the pending transaction `txid` in a child that pays
    /// `fee_rate`, so miners take both. Without a rate, the one
    /// `calculate_cpfp_fee_rate(txid, true, destination_address)` gives is used. The child
    /// pays to `destination_address`, or to a change address of this wallet.
    pub async fn accelerate_by_cpfp(
        self: Arc<Self>,
        txid: String,
        fee_rate: Option<OnchainFeeRate>,
        destination_address: Option<String>,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        self.call("onchain wallet cpfp", move |wallet| {
            let build = wallet.child_builder(&txid, fee_rate, destination_address.as_deref())?;
            wallet.send_now(build)
        })
        .await
    }

    /// [`Self::accelerate_by_cpfp`] without the broadcast, to show the child's fee first.
    /// The parent's outputs it spends are held.
    pub async fn prepare_accelerate_by_cpfp(
        self: Arc<Self>,
        txid: String,
        fee_rate: Option<OnchainFeeRate>,
        destination_address: Option<String>,
    ) -> Result<Arc<PreparedOnchainSend>, OnchainWalletError> {
        let wallet = Arc::clone(&self);
        self.call("onchain wallet prepare cpfp", move |_| {
            let build = wallet.child_builder(&txid, fee_rate, destination_address.as_deref())?;
            let (id, summary) = wallet.prepare(false, build)?;
            Ok(wallet.prepared_send(id, summary))
        })
        .await
    }

    /// The fee rate a child of the pending transaction `parent_txid` needs so that the
    /// package pays the server's estimate for confirmation within 2 blocks (`urgent`) or 6.
    /// The package is the child, sized for `destination_address` or a change address, the
    /// parent, and the parent's unconfirmed ancestors whose fees this wallet knows. An
    /// ancestor paid from coins the wallet does not know is not counted, so the result can
    /// be too low below an incoming payment that itself waits on a cheap parent.
    ///
    /// Fails with `TransactionFeeUnknown` when the parent's own fee is not known: pass a
    /// rate to `accelerate_by_cpfp` then.
    pub async fn calculate_cpfp_fee_rate(
        self: Arc<Self>,
        parent_txid: String,
        urgent: bool,
        destination_address: Option<String>,
    ) -> Result<OnchainFeeRate, OnchainWalletError> {
        self.call("onchain wallet cpfp fee rate", move |wallet| {
            let destination = destination_address
                .as_deref()
                .map(|address| wallet.parse_address(address))
                .transpose()?;
            wallet.cpfp_rate_blocking(parse_txid(&parent_txid)?, urgent, destination.as_ref())
        })
        .await
    }

    /// [`Self::calculate_cpfp_fee_rate`] for a rate the caller already has. No network call.
    pub async fn calculate_cpfp_fee_rate_for_target(
        self: Arc<Self>,
        parent_txid: String,
        target_fee_rate: OnchainFeeRate,
        destination_address: Option<String>,
    ) -> Result<OnchainFeeRate, OnchainWalletError> {
        self.call("onchain wallet cpfp fee rate", move |wallet| {
            let parent = parse_txid(&parent_txid)?;
            self::fee_rate(target_fee_rate)?;
            let destination = destination_address
                .as_deref()
                .map(|address| wallet.parse_address(address))
                .transpose()?;
            wallet.read_state(|state| {
                wallet.cpfp_rate_for_target(state, parent, target_fee_rate, destination.as_ref())
            })
        })
        .await
    }

    /// Hands the transaction `txid` to the server again, unchanged: a pending one, or one
    /// listed as `Dropped`, which counts as pending again from this call on. For a send
    /// whose outcome is unknown or that a server lost this is the safe retry: it cannot pay
    /// twice. A refusal here changes nothing; a sync decides what became of the transaction.
    pub async fn rebroadcast_transaction(
        self: Arc<Self>,
        txid: String,
    ) -> Result<OnchainRebroadcastResult, OnchainWalletError> {
        self.call("onchain wallet rebroadcast", move |wallet| {
            wallet.rebroadcast_blocking(parse_txid(&txid)?)
        })
        .await
    }

    /// Forgets a broadcast a sync marked `Dropped`. The wallet keeps nothing of the
    /// transaction after this, so it can no longer be sent again or replaced, and a new
    /// send to the same address is no longer made to spend one of its coins. A node that
    /// still has the transaction can still confirm it: a payment sent to the recipient
    /// after this may then come on top of it.
    ///
    /// A broadcast whose outcome is still `Unknown` two weeks after its last attempt can be
    /// dismissed too. The wallet stops counting the transaction and its coins are free
    /// again, with the same risk. Any other broadcast is refused.
    ///
    /// The other transactions of the same payment on its coins that the app does not
    /// list are dismissed with it, a lost fee bump of it too. One in a block stays. The
    /// txid of a transaction that is no longer listed but still counts for its payment, as
    /// `DroppedBroadcastPaysAddress` can name one, is accepted.
    pub async fn dismiss_dropped_broadcast(
        self: Arc<Self>,
        txid: String,
    ) -> Result<(), OnchainWalletError> {
        self.call("onchain wallet dismiss broadcast", move |wallet| {
            wallet.dismiss_blocking(parse_txid(&txid)?)
        })
        .await
    }

    /// The transactions this wallet broadcast that are not confirmed, oldest first, with
    /// the ones a sync marked `Dropped`.
    pub async fn list_pending_broadcasts(
        self: Arc<Self>,
    ) -> Result<Vec<OnchainPendingBroadcast>, OnchainWalletError> {
        self.call("onchain wallet pending broadcasts", |wallet| {
            wallet.pending_broadcasts_blocking()
        })
        .await
    }
}

impl PreparedOnchainSend {
    fn status(&self) -> std::sync::MutexGuard<'_, PreparedStatus> {
        // The status is one value, written whole; a panic cannot leave it half set.
        lock_or_recover(&self.status, "prepared onchain send")
    }

    fn broadcast_blocking(&self) -> Result<OnchainSendResult, OnchainWalletError> {
        {
            let mut status = self.status();
            match *status {
                PreparedStatus::Ready => *status = PreparedStatus::Broadcasting,
                PreparedStatus::Broadcasting | PreparedStatus::Broadcast => {
                    return Err(OnchainWalletError::PreparedSendAlreadyBroadcast)
                }
                PreparedStatus::Cancelled => return Err(OnchainWalletError::PreparedSendCancelled),
            }
        }
        // A panic must not leave the send "broadcasting" for good.
        let outcome = catch_panic(
            || Ok(self.wallet.dispatch(self.id, false)),
            OnchainWalletError::internal,
        )
        .unwrap_or_else(|panic| {
            // Every step from the hand-over on catches its own panics, so this one came
            // before it. The store is asked all the same.
            if self.wallet.is_tracked(self.summary.txid) == Some(true) {
                return Ok(OnchainSendResult::Unknown {
                    txid: self.summary.txid.to_string(),
                    fee_sats: self.summary.mining_fee_sats,
                });
            }
            let _ = catch_panic(|| Ok::<_, ()>(self.wallet.let_go(self.id, true)), |_| ());
            Err((panic, false))
        });
        let mut status = self.status();
        match outcome {
            Ok(result) => {
                *status = PreparedStatus::Broadcast;
                Ok(result)
            }
            Err((error, still_prepared)) => {
                *status = if still_prepared {
                    PreparedStatus::Ready
                } else {
                    PreparedStatus::Cancelled
                };
                Err(error)
            }
        }
    }

    fn cancel_blocking(&self) -> Result<(), OnchainWalletError> {
        let mut status = self.status();
        match *status {
            PreparedStatus::Ready => {}
            PreparedStatus::Cancelled => return Ok(()),
            PreparedStatus::Broadcasting | PreparedStatus::Broadcast => {
                return Err(OnchainWalletError::PreparedSendAlreadyBroadcast)
            }
        }
        *status = PreparedStatus::Cancelled;
        match self.wallet.with_state(|state| {
            OnchainWallet::discard_prepared(state, self.id);
            Ok(())
        }) {
            // A stopped wallet holds nothing.
            Ok(()) | Err(OnchainWalletError::WalletStopped) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl Drop for PreparedOnchainSend {
    fn drop(&mut self) {
        // Runs on whatever thread the app's runtime frees the object on, the main thread
        // maybe: it must not wait for the state lock, and a panic here would abort the app.
        let _ = catch_panic(
            || {
                let mut status = self.status();
                if *status == PreparedStatus::Ready {
                    *status = PreparedStatus::Cancelled;
                    self.wallet.freed_sends().push(self.id);
                }
                Ok::<_, ()>(())
            },
            |_| (),
        );
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl PreparedOnchainSend {
    pub fn txid(&self) -> String {
        self.summary.txid.to_string()
    }

    /// The outputs the transaction spends.
    pub fn inputs(&self) -> Vec<OnchainOutPoint> {
        self.summary
            .inputs
            .iter()
            .map(|outpoint| OnchainOutPoint {
                txid: outpoint.txid.to_string(),
                vout: outpoint.vout,
            })
            .collect()
    }

    /// What the recipient gets: the amount asked for, or for a send of everything what is
    /// left after the fee.
    pub fn recipient_amount_sats(&self) -> u64 {
        self.summary.recipient_amount_sats
    }

    pub fn mining_fee_sats(&self) -> u64 {
        self.summary.mining_fee_sats
    }

    /// The fee rate the signed transaction pays: its fee over its weight.
    pub fn fee_rate(&self) -> OnchainFeeRate {
        self.summary.fee_rate
    }

    /// The weight of the signed transaction. Its virtual size is a quarter, rounded up.
    pub fn weight_units(&self) -> u64 {
        self.summary.weight_units
    }

    /// For a send of everything: how many coins stay in the wallet because each costs more
    /// in fee than it holds. Zero for every other send.
    pub fn left_out_inputs(&self) -> u32 {
        self.summary.left_out.count
    }

    /// The value of the coins [`Self::left_out_inputs`] counts.
    pub fn left_out_sats(&self) -> u64 {
        self.summary.left_out.sats
    }

    /// Broadcasts the transaction. After `Err(Connection)` or `Err(Timeout)` it is still
    /// prepared and can be broadcast again; after any other error it is cancelled.
    pub async fn broadcast(self: Arc<Self>) -> Result<OnchainSendResult, OnchainWalletError> {
        super::super::blocking("onchain wallet broadcast", move || {
            self.broadcast_blocking()
        })
        .await
    }

    /// Frees the coins. Does nothing when it is already cancelled.
    pub async fn cancel(self: Arc<Self>) -> Result<(), OnchainWalletError> {
        super::super::blocking("onchain wallet cancel send", move || self.cancel_blocking()).await
    }
}
