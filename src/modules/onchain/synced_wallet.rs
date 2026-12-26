//! The wallet behind the account, compose, sweep and watcher calls: a `bdk_wallet` wallet
//! without a store, filled from one scan of an Electrum server.
//!
//! These calls ran on `bdk` 0.30 before, and the apps rely on what its wallet answered. So the
//! scan asks what 0.30's Electrum sync asked, and [`SyncedWallet`] answers the way 0.30's wallet
//! did: which scripts are scanned, which address is the next unused one, how a balance splits,
//! what a transaction sent, received and paid. `bdk_wallet` keeps the script index, builds
//! transactions and signs.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use bdk_chain::{BlockId, ConfirmationBlockTime, TxUpdate};
use bdk_wallet::{AddressInfo, KeychainKind, LocalOutput, SignOptions, Update, Wallet};
use bitcoin::psbt::Psbt;
use bitcoin::{BlockHash, OutPoint, Script, ScriptBuf, Transaction, TxOut, Txid};
use electrum_client::ElectrumApi;

/// Scripts scanned per keychain, and how many more a scan adds while it needs more: 0.30's
/// `CACHE_ADDR_BATCH_SIZE`.
const SCRIPT_BATCH: u32 = 100;
/// Unused scripts that have to follow the last used one: 0.30's stop gap for a plain client.
pub(crate) const DEFAULT_STOP_GAP: usize = 20;
/// 0.30 gave up growing the scan after this many rounds.
const MAX_ROUNDS: usize = 100;
/// Blocks a coinbase output has to be under the tip, by 0.30's count: one more than consensus.
const COINBASE_MATURITY: u32 = 100;

const KEYCHAINS: [KeychainKind; 2] = [KeychainKind::External, KeychainKind::Internal];

fn slot(keychain: KeychainKind) -> usize {
    match keychain {
        KeychainKind::External => 0,
        KeychainKind::Internal => 1,
    }
}

/// Why a scan failed, in the words 0.30's error had.
#[derive(Debug)]
pub(crate) enum ScanError {
    Electrum(electrum_client::Error),
    /// The server's answers do not fit together.
    Misbehaving,
    Wallet(String),
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Electrum(e) => write!(f, "Electrum client error: {e}"),
            Self::Misbehaving => write!(f, "Generic error: electrum server misbehaving"),
            Self::Wallet(e) => write!(f, "{e}"),
        }
    }
}

impl From<electrum_client::Error> for ScanError {
    fn from(e: electrum_client::Error) -> Self {
        Self::Electrum(e)
    }
}

/// What a scan learned. It is kept between scans, so a later one fetches only what is new, and
/// it can be cloned to build a second wallet over the same data.
#[derive(Debug, Clone, Default)]
pub(crate) struct ScanResult {
    /// Scripts scanned per keychain.
    scripts: u32,
    /// The transactions the server lists for those scripts, with the height it gave. `None`
    /// is the mempool.
    transactions: BTreeMap<Txid, (Arc<Transaction>, Option<u32>)>,
    /// The outputs those transactions spend.
    prevouts: BTreeMap<OutPoint, TxOut>,
    /// Hash and time of the block at each of those heights.
    blocks: BTreeMap<u32, (BlockHash, u32)>,
    /// The server's tip after the scan.
    tip: Option<(u32, BlockHash)>,
    /// The index 0.30 stored per keychain: the highest one any scan found used, or a later one
    /// that [`AddressIndex::LastUnused`] or a build handed out. It never goes down.
    last_index: [Option<u32>; 2],
}

#[cfg(test)]
impl ScanResult {
    /// What a scan would have learned, for a wallet a test fills by hand: `scripts` scripts per
    /// keychain, `transactions` with the block each is in, the height of the tip if there was
    /// a scan at all, and the stored index of the external and the internal keychain.
    pub(crate) fn for_test(
        scripts: u32,
        transactions: Vec<(Transaction, Option<BlockTime>)>,
        tip: Option<u32>,
        last_index: [Option<u32>; 2],
    ) -> Self {
        use bitcoin::hashes::Hash;
        let block_hash = |height: u32| BlockHash::hash(&height.to_le_bytes());
        let mut result = ScanResult {
            scripts,
            tip: tip.map(|height| (height, block_hash(height))),
            last_index,
            ..ScanResult::default()
        };
        for (tx, block) in transactions {
            if let Some(block) = block {
                result.blocks.insert(
                    block.height,
                    (block_hash(block.height), block.timestamp as u32),
                );
            }
            result
                .transactions
                .insert(tx.compute_txid(), (Arc::new(tx), block.map(|b| b.height)));
        }
        result
    }

    /// The stored index of the external and of the internal keychain.
    pub(crate) fn last_index(&self) -> [Option<u32>; 2] {
        self.last_index
    }
}

/// When a transaction was confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockTime {
    pub height: u32,
    pub timestamp: u64,
}

/// A listed transaction as 0.30's `TransactionDetails` described it.
#[derive(Debug, Clone)]
pub(crate) struct TxDetails {
    pub txid: Txid,
    pub transaction: Arc<Transaction>,
    /// What its outputs pay to the wallet.
    pub received: u64,
    /// What its inputs spend of the wallet's.
    pub sent: u64,
    pub fee: Option<u64>,
    pub confirmation_time: Option<BlockTime>,
}

/// 0.30's `Balance`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Balance {
    pub immature: u64,
    pub trusted_pending: u64,
    pub untrusted_pending: u64,
    pub confirmed: u64,
}

/// Which address to give, as 0.30's enum of this name said it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum AddressIndex {
    /// The address at the stored index, or the one after it when a listed transaction pays
    /// the stored one. The stored index moves along.
    LastUnused,
    /// The address at this index. Nothing is stored.
    Peek(u32),
}

/// The descriptor's scripts are no addresses.
#[derive(Debug)]
pub(crate) struct NoAddressForm;

impl std::fmt::Display for NoAddressForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Script doesn't have address form")
    }
}

/// The script of `keychain` at `index`, known to the wallet or not.
fn script_at(wallet: &Wallet, keychain: KeychainKind, index: u32) -> ScriptBuf {
    wallet
        .public_descriptor(keychain)
        .at_derivation_index(index)
        .expect("an address index is not hardened")
        .script_pubkey()
}

/// Makes an empty wallet. A scan fills a new one each time, so that a transaction the server
/// no longer lists is gone, as 0.30 deleted it.
pub(crate) type MakeWallet = Arc<dyn Fn() -> Result<Wallet, String> + Send + Sync>;

pub(crate) struct SyncedWallet {
    make: MakeWallet,
    wallet: Wallet,
    scan: ScanResult,
    /// `ScanResult::last_index` as it is now. Reading an address moves it, as on 0.30, where
    /// that went through a shared reference too.
    last_index: [Cell<Option<u32>>; 2],
}

/// An Electrum connection with the stop gap its scans use, as 0.30's type of this name was.
pub(crate) struct ElectrumBlockchain {
    client: electrum_client::Client,
    stop_gap: usize,
}

impl ElectrumBlockchain {
    pub(crate) fn new(client: electrum_client::Client, stop_gap: usize) -> Self {
        Self { client, stop_gap }
    }

    pub(crate) fn client(&self) -> &electrum_client::Client {
        &self.client
    }
}

impl From<electrum_client::Client> for ElectrumBlockchain {
    fn from(client: electrum_client::Client) -> Self {
        Self::new(client, DEFAULT_STOP_GAP)
    }
}

impl SyncedWallet {
    /// A wallet that knows its scripts and no transaction yet.
    pub(crate) fn new(make: MakeWallet) -> Result<Self, String> {
        Self::from_scan(make, ScanResult::default())
    }

    /// A wallet over what an earlier scan learned.
    pub(crate) fn from_scan(make: MakeWallet, scan: ScanResult) -> Result<Self, String> {
        let wallet = filled(make()?, &scan)?;
        let last_index = scan.last_index.map(Cell::new);
        Ok(Self {
            make,
            wallet,
            scan,
            last_index,
        })
    }

    /// What the wallet holds, to build another wallet over it.
    pub(crate) fn scan_result(&self) -> ScanResult {
        ScanResult {
            last_index: [self.last_index[0].get(), self.last_index[1].get()],
            ..self.scan.clone()
        }
    }

    /// Scans the server and replaces what the wallet holds with the answer. On an error the
    /// wallet is as it was.
    pub(crate) fn sync(&mut self, blockchain: &ElectrumBlockchain) -> Result<(), ScanError> {
        let previous = self.scan_result();
        let scan = scan(
            &self.wallet,
            &blockchain.client,
            blockchain.stop_gap,
            &previous,
        )?;
        let empty = (self.make)().map_err(ScanError::Wallet)?;
        self.wallet = filled(empty, &scan).map_err(ScanError::Wallet)?;
        self.last_index = scan.last_index.map(Cell::new);
        self.scan = scan;
        Ok(())
    }

    /// The height of the server's tip at the last scan.
    pub(crate) fn tip_height(&self) -> Option<u32> {
        self.scan.tip.map(|(height, _)| height)
    }

    /// The address 0.30's `get_address` gave for `index`.
    pub(crate) fn get_address(&self, index: AddressIndex) -> Result<AddressInfo, NoAddressForm> {
        self.address(KeychainKind::External, index)
    }

    /// The change address 0.30's `get_internal_address` gave for `index`.
    pub(crate) fn get_internal_address(
        &self,
        index: AddressIndex,
    ) -> Result<AddressInfo, NoAddressForm> {
        self.address(KeychainKind::Internal, index)
    }

    fn address(
        &self,
        keychain: KeychainKind,
        index: AddressIndex,
    ) -> Result<AddressInfo, NoAddressForm> {
        let index = match index {
            AddressIndex::Peek(index) => index,
            AddressIndex::LastUnused => {
                let stored = &self.last_index[slot(keychain)];
                let current = stored.get().unwrap_or(0);
                let script = script_at(&self.wallet, keychain, current);
                let used = self
                    .scan
                    .transactions
                    .values()
                    .flat_map(|(tx, _)| tx.output.iter())
                    .any(|output| output.script_pubkey == script);
                let index = if used { current + 1 } else { current };
                stored.set(Some(index));
                index
            }
        };
        let script = script_at(&self.wallet, keychain, index);
        bitcoin::Address::from_script(&script, self.wallet.network())
            .map(|address| AddressInfo {
                index,
                address,
                keychain,
            })
            .map_err(|_| NoAddressForm)
    }

    /// The change script 0.30's `AddressIndex::New` would give: the one after the stored index.
    /// [`Self::use_change_index`] stores it.
    pub(crate) fn next_change_script(&mut self) -> (u32, ScriptBuf) {
        let stored = self.last_index[slot(KeychainKind::Internal)].get();
        let index = stored.map_or(0, |index| index + 1);
        // The builder writes a key origin only for a script the wallet has revealed.
        let _ = self
            .wallet
            .reveal_addresses_to(KeychainKind::Internal, index);
        (
            index,
            script_at(&self.wallet, KeychainKind::Internal, index),
        )
    }

    pub(crate) fn use_change_index(&self, index: u32) {
        self.last_index[slot(KeychainKind::Internal)].set(Some(index));
    }

    pub(crate) fn is_mine(&self, script: &Script) -> bool {
        self.wallet.is_mine(script.to_owned())
    }

    /// Unspent outputs, in the order 0.30's memory database listed them.
    pub(crate) fn list_unspent(&self) -> Vec<LocalOutput> {
        let mut unspent: Vec<LocalOutput> = self.wallet.list_unspent().collect();
        unspent.sort_by_key(|utxo| {
            (
                bitcoin::hashes::Hash::to_byte_array(utxo.outpoint.txid),
                utxo.outpoint.vout.to_le_bytes(),
            )
        });
        unspent
    }

    /// The listed transactions, in the order 0.30's memory database listed them.
    pub(crate) fn list_transactions(&self) -> Vec<TxDetails> {
        self.scan
            .transactions
            .iter()
            .map(|(txid, (tx, height))| {
                let mut sent = 0;
                let mut inputs_sum = 0;
                for input in &tx.input {
                    // A coinbase input spends nothing.
                    if let Some(prevout) = self.scan.prevouts.get(&input.previous_output) {
                        inputs_sum += prevout.value.to_sat();
                        if self.is_mine(&prevout.script_pubkey) {
                            sent += prevout.value.to_sat();
                        }
                    }
                }
                let mut received = 0;
                let mut outputs_sum = 0;
                for output in &tx.output {
                    outputs_sum += output.value.to_sat();
                    if self.is_mine(&output.script_pubkey) {
                        received += output.value.to_sat();
                    }
                }
                TxDetails {
                    txid: *txid,
                    transaction: tx.clone(),
                    received,
                    sent,
                    // Zero for a coinbase, whose outputs are more than its inputs.
                    fee: Some(inputs_sum.saturating_sub(outputs_sum)),
                    confirmation_time: height.and_then(|height| {
                        self.scan.blocks.get(&height).map(|(_, time)| BlockTime {
                            height,
                            timestamp: u64::from(*time),
                        })
                    }),
                }
            })
            .collect()
    }

    /// Whether 0.30 held back a coin as a coinbase output that is not mature: one that is
    /// fewer than [`COINBASE_MATURITY`] blocks under the tip.
    pub(crate) fn is_immature(&self, utxo: &LocalOutput) -> bool {
        let Some((tx, height)) = self.scan.transactions.get(&utxo.outpoint.txid) else {
            return false;
        };
        match (tx.is_coinbase(), height, self.tip_height()) {
            (true, Some(height), Some(tip)) => tip.saturating_sub(*height) < COINBASE_MATURITY,
            (true, None, _) => true,
            _ => false,
        }
    }

    /// 0.30's `get_balance`: change in the mempool is trusted, anything else there is not.
    pub(crate) fn balance(&self) -> Balance {
        let mut balance = Balance::default();
        if self.scan.tip.is_none() {
            return balance;
        }
        for utxo in self.wallet.list_unspent() {
            let value = utxo.txout.value.to_sat();
            let confirmed = self
                .scan
                .transactions
                .get(&utxo.outpoint.txid)
                .is_some_and(|(_, height)| height.is_some());
            if confirmed {
                if self.is_immature(&utxo) {
                    balance.immature += value;
                } else {
                    balance.confirmed += value;
                }
            } else if utxo.keychain == KeychainKind::Internal {
                balance.trusted_pending += value;
            } else {
                balance.untrusted_pending += value;
            }
        }
        balance
    }

    /// The `bdk_wallet` wallet, for building a transaction.
    pub(crate) fn bdk_wallet_mut(&mut self) -> &mut Wallet {
        &mut self.wallet
    }

    pub(crate) fn bdk_wallet(&self) -> &Wallet {
        &self.wallet
    }

    pub(crate) fn sign(
        &self,
        psbt: &mut Psbt,
        options: SignOptions,
    ) -> Result<bool, bdk_wallet::signer::SignerError> {
        self.wallet.sign(psbt, options)
    }
}

/// Puts what `scan` learned into the empty `wallet`.
fn filled(mut wallet: Wallet, scan: &ScanResult) -> Result<Wallet, String> {
    if scan.scripts > 0 {
        for keychain in KEYCHAINS {
            // The index has to know a script before a transaction that pays it is applied.
            let _ = wallet.reveal_addresses_to(keychain, scan.scripts - 1);
        }
    }
    let Some((tip_height, tip_hash)) = scan.tip else {
        return Ok(wallet);
    };

    let seen_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    // The hash of a block a transaction is in wins over the tip's at the same height, so that
    // every confirmed transaction is in the chain the wallet is given.
    let mut blocks = BTreeMap::from([(tip_height, tip_hash)]);
    let mut update = TxUpdate::<ConfirmationBlockTime>::default();
    for (txid, (tx, height)) in &scan.transactions {
        update.txs.push(tx.clone());
        match height.and_then(|height| Some((height, scan.blocks.get(&height)?))) {
            Some((height, (hash, time))) => {
                blocks.insert(height, *hash);
                let anchor = ConfirmationBlockTime {
                    block_id: BlockId {
                        height,
                        hash: *hash,
                    },
                    confirmation_time: u64::from(*time),
                };
                update.anchors.insert((anchor, *txid));
            }
            None => {
                update.seen_ats.insert((*txid, seen_at));
            }
        }
    }
    update.txouts = scan.prevouts.clone();

    // The wallet's own genesis block stays: this chain is never compared with the server's.
    let mut chain = wallet.latest_checkpoint();
    for (height, hash) in blocks {
        if height > chain.height() {
            chain = chain
                .push(BlockId { height, hash })
                .map_err(|_| "Blocks of a scan are out of order".to_string())?;
        }
    }
    wallet
        .apply_update(Update {
            last_active_indices: BTreeMap::new(),
            tx_update: update,
            chain: Some(chain),
        })
        .map_err(|e| format!("Failed to apply a scan: {e}"))?;
    Ok(wallet)
}

/// 0.30's Electrum sync. For each keychain it asks for the history of the first
/// [`SCRIPT_BATCH`] scripts, and of that many more for as long as the last used script of a
/// keychain has fewer than `stop_gap` scripts after it. Then it fetches the transactions it
/// does not have, the outputs they spend, the headers of their blocks and the tip.
fn scan(
    wallet: &Wallet,
    client: &impl ElectrumApi,
    stop_gap: usize,
    previous: &ScanResult,
) -> Result<ScanResult, ScanError> {
    let chunk = stop_gap + 1;
    let mut scripts = previous.scripts.max(SCRIPT_BATCH);
    // Per keychain, the history of each script scanned so far.
    let mut histories: [Vec<Vec<electrum_client::GetHistoryRes>>; 2] = Default::default();
    let last_used = |histories: &[Vec<Vec<electrum_client::GetHistoryRes>>; 2], keychain| {
        histories[slot(keychain)]
            .iter()
            .rposition(|history| !history.is_empty())
    };

    for _ in 0..MAX_ROUNDS {
        for keychain in KEYCHAINS {
            let scanned = histories[slot(keychain)].len() as u32;
            let pending: Vec<ScriptBuf> = (scanned..scripts)
                .map(|index| script_at(wallet, keychain, index))
                .collect();
            for batch in pending.chunks(chunk) {
                let found = client.batch_script_get_history(batch.iter().map(|s| s.as_script()))?;
                if found.len() != batch.len() {
                    return Err(ScanError::Misbehaving);
                }
                histories[slot(keychain)].extend(found);
            }
        }
        let missing = KEYCHAINS.iter().find_map(|keychain| {
            let after_last = scripts as usize - (last_used(&histories, *keychain)? + 1);
            (after_last < stop_gap).then(|| stop_gap - after_last)
        });
        match missing {
            Some(missing) => scripts += (missing as u32).max(SCRIPT_BATCH),
            None => break,
        }
    }

    // A height of zero or less is the mempool.
    let mut listed = BTreeMap::<Txid, Option<u32>>::new();
    for entry in histories.iter().flatten().flatten() {
        listed.insert(
            entry.tx_hash,
            u32::try_from(entry.height).ok().filter(|h| *h > 0),
        );
    }

    let mut result = ScanResult {
        scripts,
        last_index: previous.last_index,
        ..ScanResult::default()
    };
    for keychain in KEYCHAINS {
        if let Some(last) = last_used(&histories, keychain) {
            let stored = &mut result.last_index[slot(keychain)];
            *stored = Some(stored.map_or(last as u32, |index| index.max(last as u32)));
        }
    }

    // Transactions of the last scan are not fetched again, nor are the outputs they spend.
    let mut unknown = Vec::new();
    for (txid, height) in &listed {
        match previous.transactions.get(txid) {
            Some((tx, _)) => {
                for input in &tx.input {
                    if let Some(prevout) = previous.prevouts.get(&input.previous_output) {
                        result
                            .prevouts
                            .insert(input.previous_output, prevout.clone());
                    }
                }
                result.transactions.insert(*txid, (tx.clone(), *height));
            }
            None => unknown.push(*txid),
        }
    }
    for batch in unknown.chunks(chunk) {
        let fetched = fetch_transactions(client, batch)?;
        let parents: Vec<Txid> = fetched
            .values()
            .flat_map(|tx| tx.input.iter())
            .filter(|input| !input.previous_output.is_null())
            .map(|input| input.previous_output.txid)
            .filter(|txid| !fetched.contains_key(txid))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let parent_txs = fetch_transactions(client, &parents)?;
        for (txid, tx) in &fetched {
            for input in tx.input.iter().filter(|i| !i.previous_output.is_null()) {
                let outpoint = input.previous_output;
                let parent = fetched
                    .get(&outpoint.txid)
                    .or_else(|| parent_txs.get(&outpoint.txid))
                    .or_else(|| previous.transactions.get(&outpoint.txid).map(|(tx, _)| tx))
                    .ok_or(ScanError::Misbehaving)?;
                let prevout = parent
                    .output
                    .get(outpoint.vout as usize)
                    .ok_or(ScanError::Misbehaving)?;
                result.prevouts.insert(outpoint, prevout.clone());
            }
            result
                .transactions
                .insert(*txid, (tx.clone(), listed[txid]));
        }
    }

    // 0.30 kept the block time of a transaction for as long as the server gave the same height
    // for it, and asked for the header otherwise.
    let mut unknown_heights = BTreeSet::new();
    for (txid, height) in &listed {
        let Some(height) = *height else { continue };
        let known = previous
            .transactions
            .get(txid)
            .filter(|(_, previous_height)| *previous_height == Some(height))
            .and_then(|_| previous.blocks.get(&height));
        match known {
            Some(block) => {
                result.blocks.entry(height).or_insert(*block);
            }
            None => {
                unknown_heights.insert(height);
            }
        }
    }
    let unknown_heights: Vec<u32> = unknown_heights.into_iter().collect();
    for batch in unknown_heights.chunks(chunk) {
        let headers = client.batch_block_header(batch.iter().copied())?;
        if headers.len() != batch.len() {
            return Err(ScanError::Misbehaving);
        }
        for (height, header) in batch.iter().zip(headers) {
            result
                .blocks
                .insert(*height, (header.block_hash(), header.time));
        }
    }

    let tip = client.block_headers_subscribe()?;
    let tip_height = u32::try_from(tip.height).map_err(|_| ScanError::Misbehaving)?;
    result.tip = Some((tip_height, tip.header.block_hash()));
    drop_conflicts(&mut result);
    Ok(result)
}

/// Of the transactions that spend the same coin, keeps one: the one in a block, or else the
/// one with the highest fee. What spends an output of a dropped one is dropped too.
///
/// A server answers for some scripts before a replacement reaches it and for others after, so
/// one scan can list both. 0.30 kept the higher fee as well, even over a confirmed one.
fn drop_conflicts(scan: &mut ScanResult) {
    let mut best_first: Vec<(bool, u64, Txid)> = scan
        .transactions
        .iter()
        .map(|(txid, (tx, height))| {
            let inputs: u64 = tx
                .input
                .iter()
                .filter_map(|input| scan.prevouts.get(&input.previous_output))
                .map(|prevout| prevout.value.to_sat())
                .sum();
            let outputs: u64 = tx.output.iter().map(|output| output.value.to_sat()).sum();
            (height.is_some(), inputs.saturating_sub(outputs), *txid)
        })
        .collect();
    best_first.sort_unstable_by(|a, b| b.cmp(a));

    // Children of dropped transactions, which take no coin from another one.
    let mut orphans = BTreeSet::<Txid>::new();
    loop {
        let mut spent = HashSet::<OutPoint>::new();
        let mut dropped = orphans.clone();
        for (_, _, txid) in &best_first {
            if orphans.contains(txid) {
                continue;
            }
            // A coinbase input spends nothing.
            let coins = || {
                let inputs = scan.transactions[txid].0.input.iter();
                inputs
                    .map(|input| input.previous_output)
                    .filter(|coin| !coin.is_null())
            };
            if coins().any(|coin| spent.contains(&coin)) {
                dropped.insert(*txid);
            } else {
                spent.extend(coins());
            }
        }
        let found: Vec<Txid> = scan
            .transactions
            .iter()
            .filter(|(txid, _)| !dropped.contains(*txid))
            .filter(|(_, (tx, _))| {
                tx.input
                    .iter()
                    .any(|input| dropped.contains(&input.previous_output.txid))
            })
            .map(|(txid, _)| *txid)
            .collect();
        if found.is_empty() {
            scan.transactions.retain(|txid, _| !dropped.contains(txid));
            return;
        }
        orphans.extend(found);
    }
}

fn fetch_transactions(
    client: &impl ElectrumApi,
    txids: &[Txid],
) -> Result<HashMap<Txid, Arc<Transaction>>, ScanError> {
    if txids.is_empty() {
        return Ok(HashMap::new());
    }
    let fetched: HashMap<Txid, Arc<Transaction>> = client
        .batch_transaction_get(txids.iter())?
        .into_iter()
        .map(|tx| (tx.compute_txid(), Arc::new(tx)))
        .collect();
    if txids.iter().any(|txid| !fetched.contains_key(txid)) {
        return Err(ScanError::Misbehaving);
    }
    Ok(fetched)
}
