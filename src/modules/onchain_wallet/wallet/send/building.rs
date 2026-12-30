//! Building: which coins a transaction takes, how it is laid out and signed, and how
//! its coins are held.

use super::*;

impl OnchainWallet {
    // ── Coins ───────────────────────────────────────────────────────────

    /// Drops prepared sends past their time and frees their coins.
    pub(super) fn purge_expired(&self, state: &mut WalletState) {
        self.forget_freed(state);
        let now = now_secs();
        let expired: Vec<u64> = state
            .sends
            .prepared
            .iter()
            .filter(|(_, prepared)| self.is_expired(prepared, now))
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            Self::discard_prepared(state, id);
        }
    }

    /// Forgets the prepared sends whose objects were freed.
    pub(super) fn forget_freed(&self, state: &mut WalletState) {
        let freed = std::mem::take(&mut *self.freed_sends());
        for id in freed {
            Self::discard_prepared(state, id);
        }
    }

    fn is_expired(&self, prepared: &Prepared, now: u64) -> bool {
        let ttl = self.prepared_ttl_secs.load(Ordering::Acquire);
        !prepared.dispatching && now.saturating_sub(prepared.created_at) >= ttl
    }

    /// Whether a built transaction holds `outpoint`. Every call that asks first drops the
    /// prepared sends that expired or were freed ([`Self::purge_expired`]), once: a send
    /// that expires or is freed while the call runs holds its coins to the end of it, so
    /// the call sees each coin as held or free throughout.
    pub(super) fn is_held(state: &WalletState, outpoint: &OutPoint) -> bool {
        state.sends.reserved.contains_key(outpoint)
    }

    /// Runs `work`, which only reads, on the state as it is once the prepared sends that
    /// expired or were freed are dropped. A panic in `work` is returned as an error and
    /// leaves the wallet usable.
    pub(super) fn read_sends<T>(
        &self,
        work: impl FnOnce(&WalletState) -> Result<T, OnchainWalletError>,
    ) -> Result<T, OnchainWalletError> {
        self.with_state(|state| {
            self.purge_expired(state);
            let state = &*state;
            catch_panic(|| work(state), OnchainWalletError::internal)
        })
    }

    /// The prepared sends whose objects the app let go of. Freeing an object must not wait
    /// for the state lock, which a slow call can hold, so the id is left here and the next
    /// call that looks at held coins forgets the send.
    pub(super) fn freed_sends(&self) -> std::sync::MutexGuard<'_, Vec<u64>> {
        // A list of ids, pushed and taken whole: a panic cannot leave it half written.
        lock_or_recover(&self.freed_sends, "onchain wallet freed sends")
    }

    /// Forgets a prepared send: its coins are free, and its change address goes to the
    /// next send, since no wallet heard of it.
    pub(super) fn discard_prepared(state: &mut WalletState, id: u64) {
        state.sends.prepared.remove(&id);
        state.sends.release(id);
    }

    /// The coins a send may spend, which are the ones the spendable balance counts:
    /// confirmed and mature, plus unconfirmed ones of transactions only this wallet could
    /// have made, plus other unconfirmed coins when the wallet was opened to count them.
    /// Coins a built transaction holds are left out.
    pub(super) fn spendable_coins(
        &self,
        state: &WalletState,
    ) -> Vec<(OnchainWalletAccount, LocalOutput)> {
        self.spendable_classed(state)
            .into_iter()
            .map(|(account, output, _)| (account, output))
            .collect()
    }

    /// [`Self::spendable_coins`], each with what kind of coin it is.
    fn spendable_classed(
        &self,
        state: &WalletState,
    ) -> Vec<(OnchainWalletAccount, LocalOutput, CoinClass)> {
        let counted = Counted::new(&state.aggregate);
        let mut coins = Vec::new();
        for account in state.shown_accounts() {
            let Some(wallet) = state.aggregate.wallet(&account) else {
                continue;
            };
            let tip_height = wallet.latest_checkpoint().height();
            for output in wallet.list_unspent() {
                if output.is_spent || Self::is_held(state, &output.outpoint) {
                    continue;
                }
                let class = counted.classify(tip_height, &output);
                let spendable = match class {
                    CoinClass::Confirmed | CoinClass::TrustedPending => true,
                    CoinClass::UntrustedPending => self.include_untrusted_pending_in_spendable,
                    CoinClass::Immature => false,
                };
                if spendable {
                    coins.push((account, output, class));
                }
            }
        }
        coins
    }

    pub(super) fn utxo(
        &self,
        account: OnchainWalletAccount,
        output: &LocalOutput,
    ) -> OnchainWalletUtxo {
        let confirmation_height = match &output.chain_position {
            ChainPosition::Confirmed { anchor, .. } => Some(anchor.block_id.height),
            ChainPosition::Unconfirmed { .. } => None,
        };
        OnchainWalletUtxo {
            txid: output.outpoint.txid.to_string(),
            vout: output.outpoint.vout,
            value_sats: output.txout.value.to_sat(),
            address: Address::from_script(&output.txout.script_pubkey, self.network)
                .ok()
                .map(|address| address.to_string()),
            account,
            keychain: output.keychain.into(),
            derivation_index: output.derivation_index,
            is_confirmed: confirmation_height.is_some(),
            confirmation_height,
        }
    }

    pub(super) fn parse_address(&self, address: &str) -> Result<ScriptBuf, OnchainWalletError> {
        let unchecked: Address<bitcoin::address::NetworkUnchecked> = address
            .trim()
            .parse()
            .map_err(|_| OnchainWalletError::InvalidAddress)?;
        unchecked
            .require_network(self.network)
            .map(|address| address.script_pubkey())
            .map_err(|_| OnchainWalletError::AddressNetworkMismatch)
    }

    pub(super) fn check_amount(
        recipient: &ScriptBuf,
        amount_sats: u64,
    ) -> Result<(), OnchainWalletError> {
        if amount_sats == 0 {
            return Err(OnchainWalletError::ZeroAmount);
        }
        let min_sats = recipient.minimal_non_dust().to_sat();
        if amount_sats < min_sats {
            return Err(OnchainWalletError::AmountBelowDust { min_sats });
        }
        if amount_sats > Amount::MAX_MONEY.to_sat() {
            return Err(OnchainWalletError::InsufficientFunds);
        }
        Ok(())
    }

    // ── Building ────────────────────────────────────────────────────────

    /// The most the signature of an output on `keychain` of `account` weighs.
    fn satisfaction_wu(
        state: &WalletState,
        account: OnchainWalletAccount,
        keychain: KeychainKind,
        script: &ScriptBuf,
    ) -> u64 {
        state
            .aggregate
            .wallet(&account)
            .and_then(|wallet| {
                wallet
                    .public_descriptor(keychain)
                    .max_weight_to_satisfy()
                    .ok()
            })
            .unwrap_or_else(|| bdk_wallet_aggregate::utxo::calculate_utxo_weight(script))
            .to_wu()
    }

    pub(super) fn coin(
        state: &WalletState,
        account: OnchainWalletAccount,
        output: &LocalOutput,
    ) -> Coin {
        Coin {
            outpoint: output.outpoint,
            txout: output.txout.clone(),
            satisfaction_wu: Self::satisfaction_wu(
                state,
                account,
                output.keychain,
                &output.txout.script_pubkey,
            ),
        }
    }

    /// The coin at `outpoint`, spent or not, when one of the accounts owns it.
    fn coin_at(state: &WalletState, outpoint: OutPoint) -> Option<Coin> {
        let txout = known_txout(&state.aggregate, outpoint)?;
        let (account, keychain) =
            state
                .aggregate
                .wallets()
                .iter()
                .find_map(|(account, wallet)| {
                    wallet
                        .derivation_of_spk(txout.script_pubkey.clone())
                        .map(|(keychain, _)| (*account, keychain))
                })?;
        let satisfaction_wu = Self::satisfaction_wu(state, account, keychain, &txout.script_pubkey);
        Some(Coin {
            outpoint,
            txout,
            satisfaction_wu,
        })
    }

    /// The change address of the next transaction: the lowest index of the primary
    /// account's change keychain that no transaction pays which is confirmed, pending, held
    /// or handed to a server with no settled outcome. A send that was refused or cancelled
    /// took no index, so any number of them leaves no gap a restore from the seed would
    /// stop at. An index a transaction that may be in the network pays is never given again.
    pub(super) fn next_change(
        &self,
        state: &WalletState,
    ) -> (ScriptBuf, OnchainWalletAccount, u32) {
        let account = state.primary_account();
        let wallet = state.aggregate.primary_wallet();
        let mut used: HashSet<u32> = wallet
            .list_output()
            .filter(|output| output.keychain == KeychainKind::Internal)
            .map(|output| output.derivation_index)
            .collect();
        let mut pays = |tx: &Transaction| {
            for output in &tx.output {
                if let Some((KeychainKind::Internal, index)) =
                    wallet.derivation_of_spk(output.script_pubkey.clone())
                {
                    used.insert(index);
                }
            }
        };
        for row in state.sends.broadcasts.values() {
            pays(&row.tx);
        }
        for prepared in state.sends.prepared.values() {
            pays(&prepared.tx);
        }
        // One that is tracked no more, and can still confirm.
        for retired in state.sends.retired.values() {
            pays(&retired.row.tx);
        }
        // A held transaction's index can be past what the wallet has derived so far.
        used.extend(
            state
                .sends
                .prepared
                .values()
                .filter_map(|prepared| prepared.change)
                .filter(|(holder, _)| *holder == account)
                .map(|(_, index)| index),
        );
        let index = (0..=MAX_DERIVATION_INDEX)
            .find(|index| !used.contains(index))
            .unwrap_or(0);
        let script = wallet
            .peek_address(KeychainKind::Internal, index)
            .address
            .script_pubkey();
        (script, account, index)
    }

    /// The coins among the spendable ones that `chosen` names, in its order.
    fn chosen_coins(
        state: &WalletState,
        spendable: &[(OnchainWalletAccount, LocalOutput)],
        chosen: &[OutPoint],
    ) -> Result<Vec<Coin>, OnchainWalletError> {
        if chosen.is_empty() {
            return Err(OnchainWalletError::invalid_input(
                "no output is chosen to spend",
            ));
        }
        let by_outpoint: HashMap<OutPoint, &(OnchainWalletAccount, LocalOutput)> = spendable
            .iter()
            .map(|entry| (entry.1.outpoint, entry))
            .collect();
        chosen
            .iter()
            .map(|outpoint| {
                by_outpoint
                    .get(outpoint)
                    .map(|(account, output)| Self::coin(state, *account, output))
                    .ok_or(OnchainWalletError::UtxoNotSpendable)
            })
            .collect()
    }

    /// The coins a new payment to `scripts` must spend: one of every stored transaction of
    /// the payments there whose outcome is not settled
    /// ([`SendBook::unsettled_payments_to`]), so that only one of them all can confirm.
    /// With `chosen` coins, checks that they have one of each. Fails with the txid of a
    /// transaction of the payment when no coin of one can be spent, which the app answers
    /// by syncing, or by sending that one again, replacing it or dismissing it.
    pub(super) fn coins_of_unsettled_payments(
        state: &WalletState,
        spendable: &[(OnchainWalletAccount, LocalOutput)],
        scripts: &[ScriptBuf],
        chosen: Option<&[OutPoint]>,
    ) -> Result<(Vec<OutPoint>, Vec<Txid>), OnchainWalletError> {
        let scripts: Vec<ScriptBuf> = scripts
            .iter()
            .filter(|script| !is_ours(&state.aggregate, script))
            .cloned()
            .collect();
        let unsettled = state.sends.unsettled_payments_to(&scripts);
        let mut forced: Vec<OutPoint> = Vec::new();
        for (version, tracked) in &unsettled.versions {
            let inputs: Vec<OutPoint> = version
                .tx
                .input
                .iter()
                .map(|input| input.previous_output)
                .collect();
            let refused = || state.sends.refusal(version, *tracked, &unsettled.payments);
            match chosen {
                Some(chosen) => {
                    if !inputs.iter().any(|outpoint| chosen.contains(outpoint)) {
                        return Err(refused());
                    }
                }
                None => {
                    if inputs.iter().any(|outpoint| forced.contains(outpoint)) {
                        continue;
                    }
                    let coin = spendable
                        .iter()
                        .map(|(_, output)| output)
                        .filter(|output| inputs.contains(&output.outpoint))
                        .max_by_key(|output| (output.txout.value, output.outpoint))
                        .ok_or_else(refused)?;
                    forced.push(coin.outpoint);
                }
            }
        }
        Ok((forced, unsettled.payments))
    }

    /// `tx` of the coin at `txid` and the unconfirmed transactions before it, for what a
    /// payment from the coin waits behind. One whose fee the wallet cannot tell stands
    /// alone and pays nothing.
    fn waits_behind(state: &WalletState, txid: Txid) -> Vec<Ancestor> {
        let Some(tx) = any_tx(&state.aggregate, txid) else {
            return Vec::new();
        };
        match transaction_fee(&state.aggregate, &tx) {
            Some(fee) => Self::ancestors(state, &tx, fee),
            None => vec![Ancestor {
                txid,
                fee: 0,
                weight: tx.weight().to_wu(),
                parents: Vec::new(),
            }],
        }
    }

    /// What it would cost to bring the unconfirmed transactions before `inputs` to `rate`:
    /// nothing when a miner takes them at that rate as they are. The payment does not pay
    /// this. It is what a payment from these coins is behind one from confirmed coins.
    fn lift_cost(behind: &HashMap<Txid, Vec<Ancestor>>, inputs: &[Coin], rate: FeeRate) -> u64 {
        let mut seen: HashSet<Txid> = HashSet::new();
        let mut before: Vec<Ancestor> = Vec::new();
        for coin in inputs {
            for ancestor in behind.get(&coin.outpoint.txid).into_iter().flatten() {
                if seen.insert(ancestor.txid) {
                    before.push(ancestor.clone());
                }
            }
        }
        if before.is_empty() {
            return 0;
        }
        let (fee, weight) = left_to_lift(&before, rate.to_sat_per_kwu());
        build::fee_at(rate, weight).saturating_sub(fee)
    }

    /// `ReplacementFeeTooLow` with the rate that would do when `plan`, laid out at `rate`,
    /// pays less than the transactions a node may hold on `inputs` ask of a replacement.
    fn fee_to_beat(
        rivals: &Rivals,
        view: &Counted<'_>,
        inputs: &[Coin],
        rate: FeeRate,
        plan: &Plan,
    ) -> Result<(), OnchainWalletError> {
        match rivals.short_of(
            inputs.iter().map(|coin| coin.outpoint),
            &standing_on(view, inputs),
            rate.to_sat_per_kwu(),
            plan.fee,
            plan.weight,
        ) {
            Some(min_sat_per_kwu) => {
                Err(OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu })
            }
            None => Ok(()),
        }
    }

    /// Splits `contested`, coins that transactions this wallet handed out also spend, into
    /// those worth spending beside `base` at `rate` and those that are not.
    ///
    /// A coin with a rival on it costs more than its own input: the whole transaction
    /// has to pay the rival's fee and beat its rate. Coins that a rival connects are
    /// judged together, the groups that ask for the lowest rate first, and a group is
    /// taken when the transaction delivers more with it, at the rate it then needs, than
    /// without it. A small coin under an expensive transaction is left where it is, as a
    /// coin is that holds less than its own input costs.
    ///
    /// What a set delivers is measured as one output to `script`.
    fn worth_their_rivals(
        rivals: &Rivals,
        view: &Counted<'_>,
        base: Vec<Coin>,
        contested: Vec<Coin>,
        script: &ScriptBuf,
        rate: FeeRate,
    ) -> (Vec<Coin>, Vec<Coin>) {
        if contested.is_empty() {
            return (base, contested);
        }
        let output = [TxOut {
            value: Amount::ZERO,
            script_pubkey: script.clone(),
        }];
        let dust = script.minimal_non_dust().to_sat();
        // The rate a transaction of `set` needs, `rate` or more, and what it delivers.
        let judged = |set: &[Coin]| -> (u64, u64) {
            let asked = rate.to_sat_per_kwu();
            if set.is_empty() {
                return (asked, 0);
            }
            let weight = build::signed_weight(set, &output);
            let needed = rivals
                .short_of(
                    set.iter().map(|coin| coin.outpoint),
                    &standing_on(view, set),
                    asked,
                    build::fee_at(rate, weight),
                    weight,
                )
                .unwrap_or(asked);
            if needed > MAX_FEE_RATE_SAT_PER_KWU {
                return (needed, 0);
            }
            let fee = build::fee_at(FeeRate::from_sat_per_kwu(needed), weight);
            let held = set.iter().map(Coin::value).fold(0, u64::saturating_add);
            let delivered = held.saturating_sub(fee);
            (needed, if delivered < dust { 0 } else { delivered })
        };
        let mut by_outpoint: HashMap<OutPoint, Coin> = contested
            .into_iter()
            .map(|coin| (coin.outpoint, coin))
            .collect();
        let mut groups: Vec<Vec<Coin>> = rivals
            .groups(by_outpoint.keys().copied().collect::<Vec<_>>().into_iter())
            .into_iter()
            .map(|group| {
                group
                    .iter()
                    .filter_map(|outpoint| by_outpoint.remove(outpoint))
                    .collect()
            })
            .collect();
        groups.sort_by_cached_key(|group: &Vec<Coin>| {
            (judged(group).0, group.first().map(|coin| coin.outpoint))
        });
        let mut inputs = base;
        let mut left: Vec<Coin> = Vec::new();
        let mut delivered = judged(&inputs).1;
        for group in groups {
            let before = inputs.len();
            inputs.extend(group);
            let with = judged(&inputs).1;
            if with > delivered {
                delivered = with;
            } else {
                left.extend(inputs.drain(before..));
            }
        }
        // No rival spends these, whatever the caller took them for.
        inputs.extend(by_outpoint.into_values());
        (inputs, left)
    }

    /// Whether `inputs` hold enough for what the rivals on them ask: laid out by `layout`
    /// at the rate the rivals need, the transaction still comes out. `first` is the
    /// layout at `rate`. A set that pays at the rate asked for and cannot pay at the
    /// rate its rivals ask is short of funds, not of a rate, and needs another coin.
    fn funds_reach(
        rivals: &Rivals,
        view: &Counted<'_>,
        inputs: &[Coin],
        rate: FeeRate,
        first: &Plan,
        layout: &dyn Fn(FeeRate) -> Result<Plan, Short>,
    ) -> bool {
        if !inputs.iter().any(|coin| rivals.spends(&coin.outpoint)) {
            return true;
        }
        let beside = standing_on(view, inputs);
        let mut at = rate.to_sat_per_kwu();
        let mut plan = first.clone();
        // The layout can change with the rate, change giving way to none: asked again a
        // few times, as the caller's caller does.
        for _ in 0..4 {
            let asked = rivals.short_of(
                inputs.iter().map(|coin| coin.outpoint),
                &beside,
                at,
                plan.fee,
                plan.weight,
            );
            match asked {
                None => return true,
                Some(min) if min > MAX_FEE_RATE_SAT_PER_KWU => return false,
                Some(min) => match layout(FeeRate::from_sat_per_kwu(min)) {
                    Ok(next) => {
                        at = min;
                        plan = next;
                    }
                    Err(Short) => return false,
                },
            }
        }
        false
    }

    /// [`Self::draft_payment_at`] at the rate asked for, or `ReplacementFeeTooLow` with a
    /// rate it is made at.
    pub(super) fn draft_payment(
        &self,
        state: &WalletState,
        recipient: &ScriptBuf,
        amount_sats: u64,
        rate: FeeRate,
        chosen: Option<&[OutPoint]>,
    ) -> Result<Draft, OnchainWalletError> {
        at_asked_rate(rate, |rate| {
            self.draft_payment_at(state, recipient, amount_sats, rate, chosen)
        })
    }

    /// Lays out a payment of `amount_sats` to `recipient`: from the chosen coins exactly
    /// when given, else from the coins worth spending that make it cheapest.
    ///
    /// The coins are offered in steps, and the first step that pays is taken:
    ///
    /// 1. Confirmed coins, and the wallet's own unconfirmed change when the unconfirmed
    ///    transactions before it already pay the rate asked for: a miner takes those as
    ///    soon as it would take the payment. Change of a transaction whose broadcast has
    ///    no known outcome, or that the last sync missed, is left for step 2.
    /// 2. The rest of the wallet's own unconfirmed change with them. This is compared with
    ///    step 1 when both pay: the fee of each, plus what it would cost to bring the
    ///    transactions before the change to the rate, and the cheaper is taken.
    /// 3. Unconfirmed coins of others, when the wallet spends those at all.
    /// 4. Coins that a transaction this wallet handed out earlier also spends, one a sync
    ///    dropped or the app dismissed. A node that kept that one asks the payment to
    ///    replace it, so these come last, and with confirmed coins only beside them:
    ///    nodes do not let a replacement add an unconfirmed coin. An unconfirmed coin
    ///    that the earlier transaction spent is none it adds, and is taken while every
    ///    earlier transaction on the payment's coins spent from the same transaction:
    ///    a node can hold any one of them without the others.
    ///
    /// A payment to an address of an unsettled payment has to spend a coin of it, and
    /// adds coins as in step 4.
    ///
    /// In a step two sets are laid out and the one with the lower fee is taken: the coins
    /// that bring most after their own fee, as few as pay the amount, and the set Branch
    /// and Bound finds that pays it with nothing left for change, when there is one.
    /// Nothing is drawn at random, so the same wallet and request give the same coins and
    /// fee, in a quote and in a send.
    ///
    /// The fee is what `rate` gives. When the coins have a transaction on them that asks
    /// for more, the answer is `ReplacementFeeTooLow` with the rate that would do.
    fn draft_payment_at(
        &self,
        state: &WalletState,
        recipient: &ScriptBuf,
        amount_sats: u64,
        rate: FeeRate,
        chosen: Option<&[OutPoint]>,
    ) -> Result<Draft, OnchainWalletError> {
        struct Offer {
            class: CoinClass,
            /// A transaction this wallet handed out spends it.
            contested: bool,
            /// Unconfirmed change with transactions before it that pay less than the rate.
            waits: bool,
            candidate: Candidate,
        }
        let classed = self.spendable_classed(state);
        let spendable: Vec<(OnchainWalletAccount, LocalOutput)> = classed
            .iter()
            .map(|(account, output, _)| (*account, output.clone()))
            .collect();
        let payments = vec![TxOut {
            value: Amount::from_sat(amount_sats),
            script_pubkey: recipient.clone(),
        }];
        let (change_script, account, index) = self.next_change(state);
        let view = Counted::new(&state.aggregate);
        let rivals = rivals(state, &view, None);
        // Where the change sits says nothing about which output it is.
        let change_at = self.change_place(2);
        let layout = |inputs: &[Coin]| {
            build::plan(
                inputs,
                &payments,
                Remainder::Change(&change_script),
                change_at,
                rate,
            )
        };

        let (must_spend, _) = Self::coins_of_unsettled_payments(
            state,
            &spendable,
            std::slice::from_ref(recipient),
            chosen,
        )?;
        let (inputs, plan) = match chosen {
            Some(chosen) => {
                let inputs = Self::chosen_coins(state, &spendable, chosen)?;
                Chain::new(&view).take_all(&inputs)?;
                let plan = layout(&inputs).map_err(|_| OnchainWalletError::InsufficientFunds)?;
                (inputs, plan)
            }
            None => {
                // A coin of an unsettled payment to the recipient goes in whatever it costs.
                let forced: Vec<Coin> = spendable
                    .iter()
                    .filter(|(_, output)| must_spend.contains(&output.outpoint))
                    .map(|(account, output)| Self::coin(state, *account, output))
                    .collect();
                Chain::new(&view).take_all(&forced)?;
                // The transactions the unconfirmed ones of them came from.
                let forced_parents: Vec<Txid> = classed
                    .iter()
                    .filter(|(_, output, class)| {
                        must_spend.contains(&output.outpoint) && *class != CoinClass::Confirmed
                    })
                    .map(|(_, output, _)| output.outpoint.txid)
                    .collect();
                let mut behind: HashMap<Txid, Vec<Ancestor>> = HashMap::new();
                let mut offers: Vec<Offer> = Vec::new();
                for (account, output, class) in &classed {
                    if must_spend.contains(&output.outpoint) {
                        continue;
                    }
                    let coin = Self::coin(state, *account, output);
                    if !coin.is_economical(rate) {
                        continue;
                    }
                    let waits = *class == CoinClass::TrustedPending && {
                        let txid = coin.outpoint.txid;
                        let before = behind
                            .entry(txid)
                            .or_insert_with(|| Self::waits_behind(state, txid));
                        // A transaction of this wallet that no server is known to have,
                        // or that the last sync missed, is not one to build on first.
                        let unsure = state.sends.broadcasts.get(&txid).is_some_and(|row| {
                            row.missed_at.is_some() || row.state != OnchainBroadcastState::Accepted
                        });
                        unsure || left_to_lift(before, rate.to_sat_per_kwu()).1 > 0
                    };
                    offers.push(Offer {
                        class: *class,
                        contested: rivals.spends(&coin.outpoint),
                        waits,
                        candidate: Candidate {
                            coin,
                            output: output.clone(),
                        },
                    });
                }
                // In one order whatever order the wallets list them in.
                offers.sort_by_key(|offer| offer.candidate.coin.outpoint);

                // One that nodes relay before one they do not, then the lower fee with
                // what the coins wait behind, then the fewer inputs.
                let cost = |(inputs, plan): &(Vec<Coin>, Plan)| {
                    (
                        plan.weight > MAX_STANDARD_TX_WEIGHT,
                        plan.fee
                            .saturating_add(Self::lift_cost(&behind, inputs, rate)),
                        inputs.len(),
                    )
                };
                let confirmed = |offer: &Offer| offer.class == CoinClass::Confirmed;
                // Of the coins a transaction of this wallet also spends, those that bring
                // less than that transaction makes the payment pay.
                let mut not_worth: HashSet<OutPoint> = HashSet::new();
                if offers.iter().any(|offer| offer.contested) {
                    let (base, contested): (Vec<&Offer>, Vec<&Offer>) = offers
                        .iter()
                        .filter(|offer| confirmed(offer) || offer.contested)
                        .partition(|offer| !offer.contested);
                    let coins = |offers: &[&Offer]| -> Vec<Coin> {
                        offers
                            .iter()
                            .map(|offer| offer.candidate.coin.clone())
                            .collect()
                    };
                    let mut beside = forced.clone();
                    beside.extend(coins(&base));
                    let (_, left) = Self::worth_their_rivals(
                        &rivals,
                        &view,
                        beside,
                        coins(&contested),
                        recipient,
                        rate,
                    );
                    not_worth.extend(left.iter().map(|coin| coin.outpoint));
                }
                // The best set among `pool`, or whether coins that would have covered the
                // amount were passed over for the unconfirmed chain before them.
                let pay_from = |pool: Vec<&Offer>| -> Result<(Vec<Coin>, Plan), bool> {
                    if Chain::new(&view).take_all(&forced).is_err() {
                        return Err(true);
                    }
                    // The coins of `among` that bring most after their own fee, as few
                    // as pay the amount, with what they hold and what the coins passed
                    // over for the chain before them hold.
                    let most_first = |among: &[&Offer]| -> (Option<(Vec<Coin>, Plan)>, u64, u64) {
                        let mut order = among.to_vec();
                        order.sort_by_key(|offer| {
                            let coin = &offer.candidate.coin;
                            (std::cmp::Reverse(coin.effective_value(rate)), coin.outpoint)
                        });
                        let mut order = order.into_iter();
                        let mut chain = Chain::new(&view);
                        if chain.take_all(&forced).is_err() {
                            return (None, 0, 0);
                        }
                        let mut inputs = forced.clone();
                        let mut value = inputs.iter().map(Coin::value).fold(0, u64::saturating_add);
                        let mut passed_over = 0u64;
                        // The transactions whose unconfirmed outputs are in the set, kept
                        // when the set can have a rival on it.
                        let replaces =
                            !forced.is_empty() || among.iter().any(|offer| offer.contested);
                        let mut unconfirmed_parents = forced_parents.clone();
                        // The first set that pays the amount, kept in case no larger one
                        // pays what the rivals on its coins ask either.
                        let mut short_of_rivals: Option<(Vec<Coin>, Plan)> = None;
                        let found = loop {
                            // No layout pays more than its inputs hold.
                            if value >= amount_sats {
                                if let Ok(plan) = layout(&inputs) {
                                    let reach = Self::funds_reach(
                                        &rivals,
                                        &view,
                                        &inputs,
                                        rate,
                                        &plan,
                                        &|rate| {
                                            build::plan(
                                                &inputs,
                                                &payments,
                                                Remainder::Change(&change_script),
                                                change_at,
                                                rate,
                                            )
                                        },
                                    );
                                    if reach {
                                        break Some((inputs, plan));
                                    }
                                    if short_of_rivals.is_none() {
                                        short_of_rivals = Some((inputs.clone(), plan));
                                    }
                                }
                            }
                            match order.next() {
                                Some(offer) => {
                                    let coin = &offer.candidate.coin;
                                    // A replacement must not add an unconfirmed coin: with
                                    // this coin, every rival on the set has to have spent
                                    // from the parents of its unconfirmed ones.
                                    let checked =
                                        replaces && (offer.contested || !confirmed(offer));
                                    let mut parents = Vec::new();
                                    if checked {
                                        parents.clone_from(&unconfirmed_parents);
                                        if !confirmed(offer) {
                                            parents.push(coin.outpoint.txid);
                                        }
                                    }
                                    let adds_none = parents.is_empty()
                                        || rivals.all_spend_from(
                                            inputs
                                                .iter()
                                                .map(|taken| taken.outpoint)
                                                .chain(std::iter::once(coin.outpoint)),
                                            &parents,
                                        );
                                    if !adds_none {
                                        continue;
                                    }
                                    if chain.take(coin.outpoint.txid) {
                                        value = value.saturating_add(coin.value());
                                        inputs.push(coin.clone());
                                        if checked {
                                            unconfirmed_parents = parents;
                                        }
                                    } else {
                                        passed_over = passed_over.saturating_add(coin.value());
                                    }
                                }
                                None => break short_of_rivals.take(),
                            }
                        };
                        (found, value, passed_over)
                    };
                    let (mut by_value, value, passed_over) = most_first(&pool);
                    // With a rival on the coins the fee is what the rival asks, when
                    // that is more than the rate gives.
                    let replaces = !forced.is_empty() || pool.iter().any(|offer| offer.contested);
                    let cost = |set: &(Vec<Coin>, Plan)| {
                        let (nonstandard, mut fee, count) = cost(set);
                        if replaces {
                            let (inputs, plan) = set;
                            let asked = rivals.short_of(
                                inputs.iter().map(|coin| coin.outpoint),
                                &standing_on(&view, inputs),
                                rate.to_sat_per_kwu(),
                                plan.fee,
                                plan.weight,
                            );
                            if let Some(min) = asked {
                                let at = FeeRate::from_sat_per_kwu(min);
                                fee = fee.max(build::fee_at(at, plan.weight));
                            }
                        }
                        (nonstandard, fee, count)
                    };
                    // The coin that brings most is not the cheapest to spend when the
                    // coins are of several address types: a legacy input costs more
                    // than twice a taproot one. The coins of each type alone are laid
                    // out too, and the cheapest layout is taken. Not with a coin a lost
                    // transaction spends in the pool: a layout of one type that cannot
                    // pay what its rival asks would displace one that can.
                    let mut kinds: Vec<u64> = pool
                        .iter()
                        .map(|offer| offer.candidate.coin.weight())
                        .collect();
                    kinds.sort_unstable();
                    kinds.dedup();
                    if kinds.len() > 1 && !pool.iter().any(|offer| offer.contested) {
                        for kind in kinds {
                            let alike: Vec<&Offer> = pool
                                .iter()
                                .copied()
                                .filter(|offer| offer.candidate.coin.weight() == kind)
                                .collect();
                            if let (Some(set), _, _) = most_first(&alike) {
                                if by_value.as_ref().is_none_or(|best| cost(&set) < cost(best)) {
                                    by_value = Some(set);
                                }
                            }
                        }
                    }
                    // A forced coin is not one Branch and Bound may leave out, and it is
                    // not offered a coin that would make the payment a replacement.
                    let free: Vec<Candidate> = pool
                        .iter()
                        .filter(|offer| !offer.contested)
                        .map(|offer| offer.candidate.clone())
                        .collect();
                    let matched = forced
                        .is_empty()
                        .then(|| {
                            select::exact_match(&free, amount_sats, recipient, &change_script, rate)
                        })
                        .flatten()
                        .and_then(|picked| {
                            let picked: HashSet<OutPoint> = picked.into_iter().collect();
                            let inputs: Vec<Coin> = free
                                .iter()
                                .filter(|candidate| picked.contains(&candidate.coin.outpoint))
                                .map(|candidate| candidate.coin.clone())
                                .collect();
                            Chain::new(&view).take_all(&inputs).ok()?;
                            layout(&inputs).ok().map(|plan| (inputs, plan))
                        });
                    let found = match (by_value, matched) {
                        (Some(by_value), Some(matched)) if cost(&matched) < cost(&by_value) => {
                            Some(matched)
                        }
                        (Some(by_value), _) => Some(by_value),
                        (None, matched) => matched,
                    };
                    found.ok_or(passed_over > 0 && value.saturating_add(passed_over) >= amount_sats)
                };
                let own =
                    |offer: &Offer| confirmed(offer) || offer.class == CoinClass::TrustedPending;
                let pool = |keep: &dyn Fn(&Offer) -> bool| -> Vec<&Offer> {
                    offers.iter().filter(|offer| keep(offer)).collect()
                };
                let mut chain_full = false;
                let mut found: Option<(Vec<Coin>, Plan)> = None;
                if forced.is_empty() {
                    match pay_from(pool(&|offer| {
                        !offer.contested && own(offer) && !offer.waits
                    })) {
                        Ok(set) => found = Some(set),
                        Err(by_chain) => chain_full |= by_chain,
                    }
                    if offers.iter().any(|offer| !offer.contested && offer.waits) {
                        match pay_from(pool(&|offer| !offer.contested && own(offer))) {
                            Ok(set) => {
                                if found.as_ref().is_none_or(|first| cost(&set) < cost(first)) {
                                    found = Some(set);
                                }
                            }
                            Err(by_chain) => chain_full |= by_chain,
                        }
                    }
                    if found.is_none() && offers.iter().any(|offer| !offer.contested && !own(offer))
                    {
                        match pay_from(pool(&|offer| !offer.contested)) {
                            Ok(set) => found = Some(set),
                            Err(by_chain) => chain_full |= by_chain,
                        }
                    }
                }
                if found.is_none()
                    && (!forced.is_empty() || offers.iter().any(|offer| offer.contested))
                {
                    match pay_from(pool(&|offer| {
                        (confirmed(offer) || offer.contested)
                            && !not_worth.contains(&offer.candidate.coin.outpoint)
                    })) {
                        Ok(set) => found = Some(set),
                        Err(by_chain) => chain_full |= by_chain,
                    }
                    // Those not worth it only when the others cannot pay.
                    if found.is_none() && !not_worth.is_empty() {
                        match pay_from(pool(&|offer| confirmed(offer) || offer.contested)) {
                            Ok(set) => found = Some(set),
                            Err(by_chain) => chain_full |= by_chain,
                        }
                    }
                }
                match found {
                    Some(found) => found,
                    None if chain_full => {
                        return Err(OnchainWalletError::TooManyUnconfirmedAncestors)
                    }
                    None => return Err(OnchainWalletError::InsufficientFunds),
                }
            }
        };
        Self::fee_to_beat(&rivals, &view, &inputs, rate, &plan)?;
        let held = inputs.iter().map(|coin| coin.outpoint).collect();
        let change = plan.remainder.map(|_| (account, index));
        Ok(Draft {
            inputs,
            payments,
            plan,
            remainder: change_script,
            remainder_required: false,
            remainder_ours: true,
            rate,
            kind: OnchainBroadcastKind::Send,
            replaces: None,
            held,
            change,
            left_out: LeftOut::default(),
        })
    }

    /// [`Self::draft_drain_at`] at the rate asked for, or `ReplacementFeeTooLow` with a
    /// rate it is made at.
    pub(super) fn draft_drain(
        &self,
        state: &WalletState,
        destination: &ScriptBuf,
        rate: FeeRate,
        chosen: Option<&[OutPoint]>,
    ) -> Result<Draft, OnchainWalletError> {
        at_asked_rate(rate, |rate| {
            self.draft_drain_at(state, destination, rate, chosen)
        })
    }

    /// Lays out a send of everything to `destination`: every spendable coin, or the chosen
    /// ones, that brings more than its own fee at `rate`. The others are left where they
    /// are and counted in the draft. A send to an address of an unsettled payment replaces
    /// that payment, and takes confirmed coins only beside the coin of it.
    fn draft_drain_at(
        &self,
        state: &WalletState,
        destination: &ScriptBuf,
        rate: FeeRate,
        chosen: Option<&[OutPoint]>,
    ) -> Result<Draft, OnchainWalletError> {
        let classed = self.spendable_classed(state);
        let unconfirmed: HashSet<OutPoint> = classed
            .iter()
            .filter(|(_, _, class)| *class != CoinClass::Confirmed)
            .map(|(_, output, _)| output.outpoint)
            .collect();
        let spendable: Vec<(OnchainWalletAccount, LocalOutput)> = classed
            .into_iter()
            .map(|(account, output, _)| (account, output))
            .collect();
        let mut coins: Vec<Coin> = match chosen {
            Some(chosen) => Self::chosen_coins(state, &spendable, chosen)?,
            None => spendable
                .iter()
                .map(|(account, output)| Self::coin(state, *account, output))
                .collect(),
        };
        if coins.is_empty() {
            return Err(OnchainWalletError::NoSpendableOutputs);
        }
        coins.sort_by_key(|coin| coin.outpoint);
        let (must_spend, _) = Self::coins_of_unsettled_payments(
            state,
            &spendable,
            std::slice::from_ref(destination),
            chosen,
        )?;
        let view = Counted::new(&state.aggregate);
        let mut chain = Chain::new(&view);
        // A coin of an unsettled payment to the destination goes in whatever it costs.
        let (forced, others): (Vec<Coin>, Vec<Coin>) = coins
            .into_iter()
            .partition(|coin| must_spend.contains(&coin.outpoint));
        chain.take_all(&forced)?;
        // Nodes do not let a replacement add unconfirmed coins.
        let confirmed_only = !forced.is_empty() && chosen.is_none();
        let mut inputs = forced;
        let mut left: Vec<Coin> = Vec::new();
        let mut behind_a_full_chain = false;
        for coin in others {
            if !coin.is_economical(rate) || (confirmed_only && unconfirmed.contains(&coin.outpoint))
            {
                left.push(coin);
            } else if chain.take(coin.outpoint.txid) {
                inputs.push(coin);
            } else if chosen.is_some() {
                return Err(OnchainWalletError::TooManyUnconfirmedAncestors);
            } else {
                // Too many unconfirmed transactions come before it: nodes would not relay
                // a transaction that spends it with the others.
                behind_a_full_chain = true;
                left.push(coin);
            }
        }
        if inputs.is_empty() && behind_a_full_chain {
            return Err(OnchainWalletError::TooManyUnconfirmedAncestors);
        }
        // A coin under a transaction this wallet handed out earlier is worth spending
        // when it brings more than that transaction makes this one pay. One the send has
        // to spend is not asked.
        let rivals = rivals(state, &view, None);
        let (base, contested): (Vec<Coin>, Vec<Coin>) = inputs.into_iter().partition(|coin| {
            must_spend.contains(&coin.outpoint) || !rivals.spends(&coin.outpoint)
        });
        let (mut inputs, not_worth) =
            Self::worth_their_rivals(&rivals, &view, base, contested, destination, rate);
        left.extend(not_worth);
        inputs.sort_by_key(|coin| coin.outpoint);
        let left_out = LeftOut {
            count: u32::try_from(left.len()).unwrap_or(u32::MAX),
            sats: left.iter().map(Coin::value).fold(0, u64::saturating_add),
        };
        let plan = build::plan(&inputs, &[], Remainder::Required(destination), 0, rate)
            .map_err(|_| OnchainWalletError::UneconomicalOutputs)?;
        Self::fee_to_beat(&rivals, &view, &inputs, rate, &plan)?;
        let held = inputs.iter().map(|coin| coin.outpoint).collect();
        Ok(Draft {
            inputs,
            payments: Vec::new(),
            plan,
            remainder: destination.clone(),
            remainder_required: true,
            remainder_ours: false,
            rate,
            kind: OnchainBroadcastKind::SendAll,
            replaces: None,
            held,
            change: None,
            left_out,
        })
    }

    /// The pending transaction `txid` with its fee, for a fee bump of either kind.
    pub(super) fn pending_transaction(
        state: &WalletState,
        txid: Txid,
    ) -> Result<(Transaction, u64), OnchainWalletError> {
        let tx = state
            .aggregate
            .find_tx(txid)
            .ok_or(OnchainWalletError::TransactionNotFound)?;
        match state_of(&state.aggregate, &tx) {
            TxState::Pending => {}
            TxState::Confirmed => return Err(OnchainWalletError::TransactionAlreadyConfirmed),
            // Known to an account, and not counted: dropped, or displaced.
            _ => return Err(OnchainWalletError::TransactionNotFound),
        }
        let fee = transaction_fee(&state.aggregate, &tx)
            .ok_or(OnchainWalletError::TransactionFeeUnknown)?;
        Ok((tx, fee))
    }

    /// The transaction `txid` with its fee when a fee bump can replace it, and whether it
    /// is one a sync dropped: the wallets do not count that one, but another node may
    /// still have it, so its retry at a higher fee is a replacement all the same.
    fn replaceable(
        state: &WalletState,
        txid: Txid,
    ) -> Result<(Transaction, u64, bool), OnchainWalletError> {
        match Self::pending_transaction(state, txid) {
            // A transaction this wallet has no record of sending may be a channel funding
            // transaction of a Lightning node on the same seed. A replacement has another
            // txid, and the channel would never open.
            Ok((tx, _))
                if state.sends.version(&txid).is_none()
                    && tx
                        .output
                        .iter()
                        .any(|output| output.script_pubkey.is_p2wsh()) =>
            {
                Err(OnchainWalletError::TransactionMayFundChannel)
            }
            Ok((tx, fee)) => Ok((tx, fee, false)),
            // A transaction with an input of someone else's has no fee the wallet knows.
            Err(OnchainWalletError::TransactionFeeUnknown) => {
                Err(OnchainWalletError::TransactionNotOwned)
            }
            Err(OnchainWalletError::TransactionNotFound) => {
                let row = state
                    .sends
                    .broadcasts
                    .get(&txid)
                    .filter(|row| row.state == OnchainBroadcastState::Dropped && !row.confirmed)
                    .ok_or(OnchainWalletError::TransactionNotFound)?;
                let view = Counted::new(&state.aggregate);
                match tx_state(&view, &row.tx) {
                    TxState::Evicted => {
                        check_parents(&view, &state.sends, &row.tx)?;
                        Ok((row.tx.as_ref().clone(), row.fee_sats, true))
                    }
                    // Another transaction of the wallet spends one of its coins by now, or
                    // a coin of a transaction it descends from.
                    TxState::Conflicted { .. } => Err(OnchainWalletError::InputsAlreadySpent),
                    TxState::Confirmed => Err(OnchainWalletError::TransactionAlreadyConfirmed),
                    TxState::Pending => Err(OnchainWalletError::TransactionNotFound),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// The output of `original` a replacement takes its higher fee from: the one on a
    /// change keychain, the largest when a payment to one of the wallet's own change
    /// addresses makes it two, or the only output when that is this wallet's.
    fn reducible_output(state: &WalletState, original: &Transaction) -> Option<usize> {
        let change = original
            .output
            .iter()
            .enumerate()
            .filter(|(_, output)| is_our_change(&state.aggregate, &output.script_pubkey))
            .max_by_key(|(index, output)| (output.value, *index))
            .map(|(index, _)| index);
        change.or_else(|| match original.output.as_slice() {
            [only] if is_ours(&state.aggregate, &only.script_pubkey) => Some(0),
            _ => None,
        })
    }

    /// [`Self::draft_replacement_at`] at the rate asked for, or `ReplacementFeeTooLow` with
    /// a rate it is made at.
    pub(super) fn draft_replacement(
        &self,
        state: &WalletState,
        txid: Txid,
        rate: FeeRate,
    ) -> Result<Draft, OnchainWalletError> {
        at_asked_rate(rate, |rate| self.draft_replacement_at(state, txid, rate))
    }

    /// Lays out the replacement of the pending transaction `txid` at `rate`: the same
    /// inputs and payments, the fee taken from its change. When that does not reach, the
    /// largest confirmed coins worth spending at `rate` are added, and a change output is
    /// made for what they leave when the original had none.
    fn draft_replacement_at(
        &self,
        state: &WalletState,
        txid: Txid,
        rate: FeeRate,
    ) -> Result<Draft, OnchainWalletError> {
        let (original, original_fee, dropped) = Self::replaceable(state, txid)?;
        let mut inputs = Vec::with_capacity(original.input.len());
        for input in &original.input {
            let coin = Self::coin_at(state, input.previous_output)
                .ok_or(OnchainWalletError::TransactionNotOwned)?;
            inputs.push(coin);
        }
        let original_inputs: HashSet<OutPoint> = inputs.iter().map(|coin| coin.outpoint).collect();
        // A dropped transaction spends nothing in the wallets, so its coins are held for
        // the replacement like any other send's, and may be held by one already.
        let mut held = Vec::new();
        if dropped {
            if original_inputs
                .iter()
                .any(|outpoint| Self::is_held(state, outpoint))
            {
                return Err(OnchainWalletError::UtxoNotSpendable);
            }
            held.extend(inputs.iter().map(|coin| coin.outpoint));
        }
        if !original.is_explicitly_rbf() {
            return Err(OnchainWalletError::TransactionNotReplaceable);
        }
        // Replacing it would cancel whatever spends its outputs, a payment maybe. The fee
        // of the last transaction in that chain can be raised instead.
        if let Some(descendant_txid) = last_descendant(&state.aggregate, &original) {
            return Err(OnchainWalletError::TransactionHasDescendant {
                descendant_txid: descendant_txid.to_string(),
            });
        }
        // A node may hold another transaction this wallet handed out that spends one of
        // these coins: an earlier bump that a sync dropped, say. The replacement has to
        // beat the best paid of them, or that node refuses it.
        let view = Counted::new(&state.aggregate);
        let rivals = rivals(state, &view, Some((&original, original_fee)));
        let reducible = Self::reducible_output(state, &original);
        let payments: Vec<TxOut> = original
            .output
            .iter()
            .enumerate()
            .filter(|(index, _)| Some(*index) != reducible)
            .map(|(_, output)| output.clone())
            .collect();
        let (remainder, remainder_at, mut change) = match reducible {
            Some(index) => (original.output[index].script_pubkey.clone(), index, None),
            None => {
                let (script, account, index) = self.next_change(state);
                let at = self.change_place(payments.len() + 1);
                (script, at, Some((account, index)))
            }
        };
        // Whatever it adds, the bump pays 1 sat/vB above the best rate on the original's
        // coins. A coin is worth adding when it is worth its fee at that rate: one that
        // is not would keep the bump from the rate it needs.
        let worth_at = rivals
            .floor(
                inputs.iter().map(|coin| coin.outpoint),
                &standing_on(&view, &inputs),
            )
            .map_or(rate, |floor| {
                let above = floor.top_sat_per_kvb.saturating_add(1000) / 4;
                rate.max(FeeRate::from_sat_per_kwu(above))
            });
        // Relay rules let a replacement add confirmed coins only.
        let mut spare: Vec<Coin> = self
            .spendable_coins(state)
            .iter()
            .filter(|(_, output)| output.chain_position.is_confirmed())
            .filter(|(_, output)| !original_inputs.contains(&output.outpoint))
            .map(|(account, output)| Self::coin(state, *account, output))
            .filter(|coin| coin.is_economical(worth_at))
            .collect();
        // One that another stored transaction spends would make that one a rival too:
        // those come last.
        spare.sort_by_key(|coin| {
            (
                rivals.spends(&coin.outpoint),
                std::cmp::Reverse(coin.value()),
                coin.outpoint,
            )
        });
        // Without an output to take the fee from and without a coin to add, the
        // transaction has nothing a bump could use. With coins that did not reach, it is
        // the funds that are short.
        let nothing_to_add = spare.is_empty();
        let mut spare = spare.into_iter();
        // The first layout that pays the rate, with how many inputs it had, kept in case
        // no larger one pays what the rivals on its coins ask either.
        let mut short_of_rivals: Option<(usize, usize, Plan)> = None;
        let plan = loop {
            let remainder = if payments.is_empty() {
                Remainder::Required(&remainder)
            } else {
                Remainder::Change(&remainder)
            };
            let layout =
                |rate: FeeRate| build::plan(&inputs, &payments, remainder, remainder_at, rate);
            let laid_out = layout(rate);
            if let Ok(plan) = &laid_out {
                if Self::funds_reach(&rivals, &view, &inputs, rate, plan, &layout) {
                    break plan.clone();
                }
                if short_of_rivals.is_none() {
                    short_of_rivals = Some((inputs.len(), held.len(), plan.clone()));
                }
            }
            match (spare.next(), short_of_rivals.take()) {
                (Some(coin), first) => {
                    short_of_rivals = first;
                    held.push(coin.outpoint);
                    inputs.push(coin);
                }
                (None, Some((spent, kept, plan))) => {
                    inputs.truncate(spent);
                    held.truncate(kept);
                    break plan;
                }
                (None, None) if reducible.is_none() && nothing_to_add => {
                    return Err(OnchainWalletError::NoChangeOutput)
                }
                (None, None) => return Err(OnchainWalletError::InsufficientFunds),
            }
        };
        // Worked out for the coins as they are now: an added coin can be one that another
        // dropped transaction of this wallet spends.
        Self::fee_to_beat(&rivals, &view, &inputs, rate, &plan)?;
        if plan.remainder.is_none() {
            change = None;
        }
        Ok(Draft {
            inputs,
            remainder_required: payments.is_empty(),
            payments,
            plan,
            remainder,
            remainder_ours: true,
            rate,
            kind: OnchainBroadcastKind::FeeBump,
            replaces: Some(txid),
            held,
            change,
            left_out: LeftOut::default(),
        })
    }

    /// The outputs of the pending transaction `parent` that a child can spend: this wallet's,
    /// unspent and not held. An incoming payment counts whether or not the wallet spends
    /// unconfirmed coins of others otherwise: speeding it up is what the caller asked for.
    pub(super) fn cpfp_inputs(&self, state: &WalletState, parent: Txid) -> Vec<Coin> {
        let mut coins = Vec::new();
        for account in state.shown_accounts() {
            let Some(wallet) = state.aggregate.wallet(&account) else {
                continue;
            };
            coins.extend(
                wallet
                    .list_unspent()
                    .filter(|output| {
                        output.outpoint.txid == parent
                            && !output.is_spent
                            && !Self::is_held(state, &output.outpoint)
                    })
                    .map(|output| Self::coin(state, account, &output)),
            );
        }
        coins.sort_by_key(|coin| coin.outpoint);
        coins.dedup_by_key(|coin| coin.outpoint);
        coins
    }

    /// [`Self::draft_child_at`] at the rate asked for, or `ReplacementFeeTooLow` with a
    /// rate it is made at: an earlier child of the same parent that a sync
    /// dropped is a transaction on the same coins.
    pub(super) fn draft_child(
        &self,
        state: &WalletState,
        parent: Txid,
        rate: FeeRate,
        destination: Option<&ScriptBuf>,
    ) -> Result<Draft, OnchainWalletError> {
        at_asked_rate(rate, |rate| {
            self.draft_child_at(state, parent, rate, destination)
        })
    }

    /// Lays out a child that spends this wallet's outputs of the pending transaction
    /// `parent` into one output, at `rate` for the child itself.
    fn draft_child_at(
        &self,
        state: &WalletState,
        parent: Txid,
        rate: FeeRate,
        destination: Option<&ScriptBuf>,
    ) -> Result<Draft, OnchainWalletError> {
        match Self::pending_transaction(state, parent) {
            // The child needs the parent pending, not its fee.
            Ok(_) | Err(OnchainWalletError::TransactionFeeUnknown) => {}
            Err(error) => return Err(error),
        }
        let inputs = self.cpfp_inputs(state, parent);
        if inputs.is_empty() {
            return Err(OnchainWalletError::NoSpendableOutputs);
        }
        let view = Counted::new(&state.aggregate);
        Chain::new(&view).take_all(&inputs)?;
        // An output that costs more to spend than it holds would lower what the child has
        // left to pay with.
        let inputs: Vec<Coin> = inputs
            .into_iter()
            .filter(|coin| coin.is_economical(rate))
            .collect();
        if inputs.is_empty() {
            return Err(OnchainWalletError::UneconomicalOutputs);
        }
        let (remainder, change) = match destination {
            Some(destination) => {
                // A child spends its parent's outputs and nothing else.
                let outpoints: Vec<OutPoint> = inputs.iter().map(|coin| coin.outpoint).collect();
                Self::coins_of_unsettled_payments(
                    state,
                    &[],
                    std::slice::from_ref(destination),
                    Some(&outpoints),
                )?;
                (destination.clone(), None)
            }
            None => {
                let (script, account, index) = self.next_change(state);
                (script, Some((account, index)))
            }
        };
        // Each output is worth its own input, and together they may still leave less
        // than an output can hold after the child's fee.
        let plan = build::plan(&inputs, &[], Remainder::Required(&remainder), 0, rate)
            .map_err(|_| OnchainWalletError::UneconomicalOutputs)?;
        Self::fee_to_beat(&rivals(state, &view, None), &view, &inputs, rate, &plan)?;
        let held = inputs.iter().map(|coin| coin.outpoint).collect();
        Ok(Draft {
            inputs,
            payments: Vec::new(),
            plan,
            remainder_ours: change.is_some(),
            remainder,
            remainder_required: true,
            rate,
            kind: OnchainBroadcastKind::Cpfp,
            replaces: None,
            held,
            change,
            left_out: LeftOut::default(),
        })
    }

    /// Makes the account derive its change keychain up to the index a transaction takes.
    pub(super) fn derive_change(
        state: &mut WalletState,
        change: Option<(OnchainWalletAccount, u32)>,
    ) {
        let Some((account, index)) = change else {
            return;
        };
        if let Some(wallet) = state.aggregate.wallets_mut().get_mut(&account) {
            let revealed = wallet.derivation_index(KeychainKind::Internal);
            if revealed.is_none_or(|revealed| revealed < index) {
                let _ = wallet
                    .reveal_addresses_to(KeychainKind::Internal, index)
                    .count();
            }
        }
    }

    /// Signs a draft and checks the signed transaction against it.
    fn finish(state: &mut WalletState, draft: Draft) -> Result<Built, OnchainWalletError> {
        draft.check_weight()?;
        // With more sends held than the wallet derives addresses ahead, the change address
        // is one it does not know yet.
        let known = state
            .aggregate
            .wallets()
            .values()
            .any(|wallet| wallet.is_mine(draft.remainder.clone()));
        if draft.change.is_some() && !known {
            Self::derive_change(state, draft.change);
        }
        let unsigned = build::unsigned(&draft.inputs, &draft.plan, tip_height(&state.aggregate));
        // The outputs being spent are handed to the signer. Left to look each one up, it
        // walks every transaction of the wallet once per input.
        let mut psbt =
            Psbt::from_unsigned_tx(unsigned).map_err(|_| OnchainWalletError::SigningFailed)?;
        for (input, coin) in psbt.inputs.iter_mut().zip(&draft.inputs) {
            input.witness_utxo = Some(coin.txout.clone());
            input.non_witness_utxo =
                any_tx(&state.aggregate, coin.outpoint.txid).map(|tx| tx.as_ref().clone());
        }
        let tx = state
            .aggregate
            .sign_psbt_all(psbt)
            .map_err(|_| OnchainWalletError::SigningFailed)?;
        let outpoints: Vec<OutPoint> = draft.inputs.iter().map(|coin| coin.outpoint).collect();
        let (fee_sats, recipient_amount_sats) = verify_built(
            &state.aggregate,
            &tx,
            &Expect {
                payments: &draft.payments,
                inputs: &outpoints,
                remainder: &draft.remainder,
                remainder_required: draft.remainder_required,
                remainder_ours: draft.remainder_ours,
                rate: draft.rate,
            },
        )?;
        Ok(Built {
            tx,
            fee_sats,
            recipient_amount_sats,
            kind: draft.kind,
            replaces: draft.replaces,
            held: draft.held,
            change: draft.change,
            left_out: draft.left_out,
        })
    }

    /// `parent` and its unconfirmed ancestors whose fees the wallet knows. An ancestor paid
    /// by inputs the wallet does not know is left out, with everything above it.
    fn ancestors(state: &WalletState, parent: &Transaction, parent_fee: u64) -> Vec<Ancestor> {
        let view = Counted::new(&state.aggregate);
        let pending_parents = |tx: &Transaction| -> Vec<Txid> {
            let mut parents: Vec<Txid> = tx
                .input
                .iter()
                .map(|input| input.previous_output.txid)
                .filter(|txid| view.is_pending(txid))
                .collect();
            parents.sort();
            parents.dedup();
            parents
        };
        let mut found = vec![Ancestor {
            txid: parent.compute_txid(),
            fee: parent_fee,
            weight: parent.weight().to_wu(),
            parents: pending_parents(parent),
        }];
        let mut seen: HashSet<Txid> = HashSet::from([parent.compute_txid()]);
        let mut at = 0;
        while let Some(parents) = found.get(at).map(|ancestor| ancestor.parents.clone()) {
            at += 1;
            for txid in parents {
                if found.len() > MAX_PACKAGE_ANCESTORS || !seen.insert(txid) {
                    continue;
                }
                let Some(ancestor) = any_tx(&state.aggregate, txid) else {
                    continue;
                };
                let Some(fee) = transaction_fee(&state.aggregate, &ancestor) else {
                    continue;
                };
                found.push(Ancestor {
                    txid,
                    fee,
                    weight: ancestor.weight().to_wu(),
                    parents: pending_parents(&ancestor),
                });
            }
        }
        found
    }

    /// The child rate that brings `parent`, the unconfirmed ancestors a miner would not
    /// take without it and the child to `target` together, and the outputs of `parent`
    /// the child spends at that rate. The child is sized for `destination`, or a change
    /// address.
    pub(super) fn cpfp_rate_for_target(
        &self,
        state: &WalletState,
        parent: Txid,
        target: OnchainFeeRate,
        destination: Option<&ScriptBuf>,
    ) -> Result<OnchainFeeRate, OnchainWalletError> {
        let (parent_tx, parent_fee) = Self::pending_transaction(state, parent)?;
        let mut inputs = self.cpfp_inputs(state, parent);
        if inputs.is_empty() {
            return Err(OnchainWalletError::NoSpendableOutputs);
        }
        let script = match destination {
            Some(destination) => destination.clone(),
            None => self.next_change(state).0,
        };
        let output = [TxOut {
            value: Amount::ZERO,
            script_pubkey: script,
        }];
        let (package_fee, package_weight) = left_to_lift(
            &Self::ancestors(state, &parent_tx, parent_fee),
            target.sat_per_kwu,
        );
        // The child leaves out the outputs that cost more than they hold at its rate, and
        // a smaller child needs a higher rate to pay the same fee: so the rate is worked
        // out again until the outputs it is for are the ones worth spending at it.
        loop {
            let child_weight = build::signed_weight(&inputs, &output);
            let sat_per_kwu = cpfp_child_rate(
                package_fee,
                package_weight,
                child_weight,
                target.sat_per_kwu,
            )
            .max(MIN_FEE_RATE_SAT_PER_KWU);
            if sat_per_kwu > MAX_FEE_RATE_SAT_PER_KWU {
                return Err(OnchainWalletError::FeeRateTooHigh {
                    max_sat_per_kwu: MAX_FEE_RATE_SAT_PER_KWU,
                });
            }
            let rate = FeeRate::from_sat_per_kwu(sat_per_kwu);
            let spent = inputs.len();
            inputs.retain(|coin| coin.is_economical(rate));
            if inputs.is_empty() {
                return Err(OnchainWalletError::UneconomicalOutputs);
            }
            if inputs.len() == spent {
                // The outputs are each worth spending, and may still not pay for the
                // child's own output on top: a rate the child cannot be built at is not
                // an answer.
                let remainder = Remainder::Required(&output[0].script_pubkey);
                return match build::plan(&inputs, &[], remainder, 0, rate) {
                    Ok(_) => Ok(OnchainFeeRate { sat_per_kwu }),
                    Err(Short) => Err(OnchainWalletError::UneconomicalOutputs),
                };
            }
        }
    }

    // ── Holding coins ───────────────────────────────────────────────────

    /// Holds the coins a built transaction takes, so no other send picks them, and keeps
    /// the transaction until it is broadcast, cancelled or expired.
    fn hold(
        state: &mut WalletState,
        built: Built,
        one_shot: bool,
    ) -> Result<(u64, PreparedSummary), OnchainWalletError> {
        // No draft offers a held coin, so this only fails on a bug.
        if built
            .held
            .iter()
            .any(|outpoint| state.sends.reserved.contains_key(outpoint))
        {
            return Err(OnchainWalletError::internal(
                "a coin another send holds was picked",
            ));
        }
        let id = state.sends.next_id;
        state.sends.next_id += 1;
        for outpoint in &built.held {
            state.sends.reserved.insert(*outpoint, id);
        }
        let txid = built.tx.compute_txid();
        let weight_units = built.tx.weight().to_wu();
        let summary = PreparedSummary {
            txid,
            inputs: built
                .tx
                .input
                .iter()
                .map(|input| input.previous_output)
                .collect(),
            recipient_amount_sats: built.recipient_amount_sats,
            mining_fee_sats: built.fee_sats,
            weight_units,
            fee_rate: OnchainFeeRate {
                sat_per_kwu: rate_of(built.fee_sats, weight_units),
            },
            left_out: built.left_out,
        };
        state.sends.prepared.insert(
            id,
            Prepared {
                tx: Arc::new(built.tx),
                txid,
                kind: built.kind,
                replaces: built.replaces,
                fee_sats: built.fee_sats,
                change: built.change,
                created_at: now_secs(),
                // A send that is broadcast right away has no time to expire in.
                dispatching: one_shot,
            },
        );
        Ok((id, summary))
    }

    /// Builds one transaction under the state lock and holds its coins.
    pub(super) fn prepare(
        &self,
        one_shot: bool,
        build: impl FnOnce(&Self, &WalletState) -> Result<Draft, OnchainWalletError>,
    ) -> Result<(u64, PreparedSummary), OnchainWalletError> {
        self.with_state(|state| {
            self.purge_expired(state);
            let draft = build(self, state)?;
            let built = Self::finish(state, draft)?;
            Self::hold(state, built, one_shot)
        })
    }
}
