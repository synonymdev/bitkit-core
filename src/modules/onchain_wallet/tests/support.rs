//! A stand-in for an Electrum server, and helpers to open wallets on it.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex};

use bdk_chain::spk_client::{FullScanRequest, FullScanResponse, SyncRequest, SyncResponse};
use bdk_chain::{BlockId, CheckPoint, ConfirmationBlockTime, TxUpdate};
use bdk_wallet::KeychainKind;
use bitcoin::absolute::LockTime;
use bitcoin::blockdata::constants::genesis_block;
use bitcoin::hashes::Hash;
use bitcoin::transaction::Version;
use bitcoin::{
    Address, Amount, BlockHash, Network, OutPoint, Script, ScriptBuf, Transaction, TxIn, TxOut,
    Txid,
};

use super::super::batching::StillWanted;
use super::super::descriptors::Seed;
use super::super::electrum::{BroadcastReply, Broadcaster, ChainSource, Connector};
use super::super::errors::OnchainWalletError;
use super::super::types::{OnchainAddressType, OnchainBroadcastRejection, OnchainWalletConfig};
use super::super::wallet::OnchainWallet;

pub(super) const MNEMONIC: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
pub(super) const OTHER_MNEMONIC: &str =
    "legal winner thank year wave sausage worth useful legal winner thank yellow";
pub(super) const SERVER: &str = "tcp://127.0.0.1:60001";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Call {
    FullScan { stop_gap: usize },
    Incremental,
}

/// What the fake server does with the next transaction handed to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FakeBroadcast {
    /// Takes it into the mempool unless a confirmed transaction spends one of its inputs.
    Accept,
    /// Takes it, but the answer is lost on the way back.
    AcceptAndLoseReply,
    /// Refuses it.
    Reject(OnchainBroadcastRejection),
    /// Never gets it.
    Lose,
    /// The client code blows up while sending.
    Panic,
}

/// A chain the tests write, served through [`ChainSource`].
pub(super) struct FakeChain {
    me: std::sync::Weak<FakeChain>,
    blocks: Mutex<Vec<BlockHash>>,
    txs: Mutex<Txs>,
    pub calls: Mutex<Vec<Call>>,
    /// The confirmed transactions the wallet had when the last sync began, with their height.
    pub known_blocks: Mutex<Vec<(Txid, u32)>>,
    /// What the last sync gave to ask whether it is still wanted.
    pub sync_wanted: Mutex<Option<StillWanted>>,
    pub connects: AtomicUsize,
    /// One entry per coming scan call: `Some` fails that call.
    pub failures: Mutex<Vec<Option<OnchainWalletError>>>,
    pub connect_failure: Mutex<Option<OnchainWalletError>>,
    /// Set to make the next scan call report it started, then wait to be released.
    pub pause: Mutex<Option<(SyncSender<()>, Receiver<()>)>>,
    next_tx: AtomicUsize,
    /// Makes a full scan report a payment at every script it is asked about, with a short
    /// wait per script, like a server that never lets a scan reach its stop gap.
    pub every_script_used: AtomicBool,
    /// Scripts full scans asked about.
    pub scripts_asked: AtomicUsize,
    /// Sends the outputs a transaction spends along with it, as bdk_electrum does, so fees
    /// are known. Each is worth `PREVOUT_SATS`.
    pub send_prevouts: AtomicBool,
    /// The time the next sync reports as "seen" and "evicted". Ahead of the real clock, as
    /// a sync is always later than the broadcasts before it.
    clock: AtomicU64,
    pub first_sync_time: u64,
    /// Every transaction handed to the server, in order.
    pub broadcasts: Mutex<Vec<Transaction>>,
    /// What to do with the coming broadcasts; [`FakeBroadcast::Accept`] when empty.
    pub broadcast_plan: Mutex<VecDeque<FakeBroadcast>>,
    /// Set to make the next broadcast report it started, then wait to be released.
    pub broadcast_pause: Mutex<Option<(SyncSender<()>, Receiver<()>)>>,
    pub pings: AtomicUsize,
    /// One entry per coming ping: `Some` fails it.
    pub ping_failures: Mutex<VecDeque<Option<OnchainWalletError>>>,
    /// Makes the client code blow up in the next ping.
    pub ping_panic: AtomicBool,
    /// BTC per 1000 vbytes by confirmation target.
    pub fee_estimates: Mutex<HashMap<u16, f64>>,
    pub fee_failure: Mutex<Option<OnchainWalletError>>,
    pub fee_calls: AtomicUsize,
    /// The transactions the wallet asked the server for by txid.
    pub lookups: Mutex<Vec<Txid>>,
    pub lookup_failure: Mutex<Option<OnchainWalletError>>,
    /// Makes lookups say the server has a transaction it dropped.
    pub lookup_says_known: AtomicBool,
    /// Makes lookups answer without saying, as for a history too long to judge by.
    pub lookup_cannot_tell: AtomicBool,
    /// The connection fails once this many more lookups were answered.
    pub lookups_before_failure: Mutex<Option<usize>>,
}

pub(super) const PREVOUT_SATS: u64 = 1_000_000;

/// The chain's transactions with the height that confirmed each, found by txid and by the
/// scripts they pay.
#[derive(Default)]
struct Txs {
    list: Vec<(Arc<Transaction>, Txid, Option<u32>)>,
    by_txid: HashMap<Txid, usize>,
    by_script: HashMap<ScriptBuf, Vec<usize>>,
    /// The transaction that spends an output, as a server lists it in the history of the
    /// spent output's script.
    spends: HashMap<OutPoint, usize>,
    /// Transactions that left the mempool: replaced, or dropped by the test.
    dropped: HashSet<usize>,
}

impl Txs {
    fn add(&mut self, tx: Arc<Transaction>) -> usize {
        let txid = tx.compute_txid();
        let position = self.list.len();
        for output in &tx.output {
            let positions = self
                .by_script
                .entry(output.script_pubkey.clone())
                .or_default();
            if !positions.contains(&position) {
                positions.push(position);
            }
        }
        for input in &tx.input {
            self.spends.insert(input.previous_output, position);
        }
        self.list.push((tx, txid, None));
        self.by_txid.insert(txid, position);
        position
    }

    /// Takes a transaction and everything that spends its outputs out of the mempool.
    fn drop_with_descendants(&mut self, position: usize) {
        if !self.dropped.insert(position) {
            return;
        }
        let (tx, txid, _) = self.list[position].clone();
        for input in &tx.input {
            if self.spends.get(&input.previous_output) == Some(&position) {
                self.spends.remove(&input.previous_output);
            }
        }
        for vout in 0..tx.output.len() {
            if let Some(child) = self.spends.get(&OutPoint::new(txid, vout as u32)).copied() {
                self.drop_with_descendants(child);
            }
        }
    }

    fn live(&self, txid: &Txid) -> Option<usize> {
        self.by_txid
            .get(txid)
            .copied()
            .filter(|position| !self.dropped.contains(position))
    }
}

impl FakeChain {
    pub(super) fn new() -> Arc<Self> {
        let first_sync_time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 100_000;
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            lookup_cannot_tell: AtomicBool::new(false),
            lookups_before_failure: Mutex::new(None),
            blocks: Mutex::new(vec![genesis_block(Network::Regtest).block_hash()]),
            txs: Mutex::new(Txs::default()),
            calls: Mutex::new(Vec::new()),
            known_blocks: Mutex::default(),
            sync_wanted: Mutex::default(),
            connects: AtomicUsize::new(0),
            failures: Mutex::new(Vec::new()),
            connect_failure: Mutex::new(None),
            pause: Mutex::new(None),
            next_tx: AtomicUsize::new(1),
            every_script_used: AtomicBool::new(false),
            scripts_asked: AtomicUsize::new(0),
            send_prevouts: AtomicBool::new(false),
            clock: AtomicU64::new(first_sync_time),
            first_sync_time,
            broadcasts: Mutex::new(Vec::new()),
            broadcast_plan: Mutex::new(VecDeque::new()),
            broadcast_pause: Mutex::new(None),
            ping_panic: AtomicBool::new(false),
            pings: AtomicUsize::new(0),
            ping_failures: Mutex::new(VecDeque::new()),
            fee_estimates: Mutex::new(HashMap::new()),
            fee_failure: Mutex::new(None),
            fee_calls: AtomicUsize::new(0),
            lookups: Mutex::new(Vec::new()),
            lookup_failure: Mutex::new(None),
            lookup_says_known: AtomicBool::new(false),
        })
    }

    pub(super) fn connector(self: &Arc<Self>) -> Connector {
        let chain = Arc::clone(self);
        Arc::new(move |_url, _network| {
            chain.connects.fetch_add(1, Ordering::SeqCst);
            if let Some(error) = chain.connect_failure.lock().unwrap().clone() {
                return Err(error);
            }
            Ok(Arc::clone(&chain) as Arc<dyn ChainSource>)
        })
    }

    /// Adds a block and returns its height.
    pub(super) fn mine(&self) -> u32 {
        let mut blocks = self.blocks.lock().unwrap();
        let height = blocks.len() as u32;
        let mut bytes = [0xb1u8; 32];
        bytes[..4].copy_from_slice(&height.to_le_bytes());
        blocks.push(BlockHash::from_byte_array(bytes));
        height
    }

    /// Pays `sats` to `address` in an unconfirmed transaction.
    pub(super) fn receive(&self, address: &str, sats: u64) -> Txid {
        self.receive_outputs(address, &[sats])
    }

    pub(super) fn receive_outputs(&self, address: &str, outputs: &[u64]) -> Txid {
        let script = address
            .parse::<Address<_>>()
            .unwrap()
            .assume_checked()
            .script_pubkey();
        let n = self.next_tx.fetch_add(1, Ordering::SeqCst);
        let mut prev = [0x7au8; 32];
        prev[..8].copy_from_slice(&(n as u64).to_le_bytes());
        let tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array(prev), 0),
                ..Default::default()
            }],
            output: outputs
                .iter()
                .map(|sats| TxOut {
                    value: Amount::from_sat(*sats),
                    script_pubkey: script.clone(),
                })
                .collect(),
        };
        let txid = tx.compute_txid();
        let mut txs = self.txs.lock().unwrap();
        let position = txs.list.len();
        txs.list.push((Arc::new(tx), txid, None));
        txs.by_txid.insert(txid, position);
        txs.by_script.entry(script).or_default().push(position);
        txid
    }

    /// Spends `outpoint` to `outputs` (address, sats) in an unconfirmed transaction.
    pub(super) fn spend(&self, outpoint: OutPoint, outputs: &[(&str, u64)]) -> Txid {
        let outputs: Vec<TxOut> = outputs
            .iter()
            .map(|(address, sats)| TxOut {
                value: Amount::from_sat(*sats),
                script_pubkey: address
                    .parse::<Address<_>>()
                    .unwrap()
                    .assume_checked()
                    .script_pubkey(),
            })
            .collect();
        let tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: outpoint,
                ..Default::default()
            }],
            output: outputs.clone(),
        };
        let txid = tx.compute_txid();
        let mut txs = self.txs.lock().unwrap();
        let position = txs.list.len();
        txs.list.push((Arc::new(tx), txid, None));
        txs.by_txid.insert(txid, position);
        for output in outputs {
            txs.by_script
                .entry(output.script_pubkey)
                .or_default()
                .push(position);
        }
        txs.spends.insert(outpoint, position);
        txid
    }

    /// Replaces the blocks from `height` on with as many others, which hold none of the
    /// transactions the old ones confirmed: those are back in the mempool.
    pub(super) fn reorg_from(&self, height: u32) {
        let mut blocks = self.blocks.lock().unwrap();
        for at in height as usize..blocks.len() {
            let mut bytes = [0xb2u8; 32];
            bytes[..4].copy_from_slice(&(at as u32).to_le_bytes());
            blocks[at] = BlockHash::from_byte_array(bytes);
        }
        let mut txs = self.txs.lock().unwrap();
        for entry in txs.list.iter_mut() {
            if entry.2.is_some_and(|confirmed| confirmed >= height) {
                entry.2 = None;
            }
        }
    }

    /// Confirms `txid` in a new block.
    pub(super) fn confirm(&self, txid: Txid) -> u32 {
        let height = self.mine();
        self.confirm_at(txid, height);
        height
    }

    /// Confirms `txid` in the block at `height`, which must exist.
    pub(super) fn confirm_at(&self, txid: Txid, height: u32) {
        let mut txs = self.txs.lock().unwrap();
        if let Some(position) = txs.by_txid.get(&txid).copied() {
            txs.list[position].2 = Some(height);
        }
    }

    pub(super) fn receive_confirmed(&self, address: &str, sats: u64) -> Txid {
        let txid = self.receive(address, sats);
        self.confirm(txid);
        txid
    }

    /// Sets the time the next sync reports, as a device whose clock was changed does.
    pub(super) fn set_clock(&self, at: u64) {
        self.clock.store(at, Ordering::SeqCst);
    }

    pub(super) fn clock(&self) -> u64 {
        self.clock.load(Ordering::SeqCst)
    }

    pub(super) fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    /// Plans what the server does with the coming broadcasts, in order.
    pub(super) fn plan_broadcasts(&self, plan: &[FakeBroadcast]) {
        self.broadcast_plan
            .lock()
            .unwrap()
            .extend(plan.iter().copied());
    }

    pub(super) fn broadcast_count(&self) -> usize {
        self.broadcasts.lock().unwrap().len()
    }

    pub(super) fn last_broadcast(&self) -> Transaction {
        self.broadcasts.lock().unwrap().last().cloned().unwrap()
    }

    /// Whether the transaction is in the server's mempool or a block.
    pub(super) fn has_tx(&self, txid: Txid) -> bool {
        self.txs.lock().unwrap().live(&txid).is_some()
    }

    /// Takes a transaction out of the server's mempool, as an expiry or a full mempool does.
    pub(super) fn drop_tx(&self, txid: Txid) {
        let mut txs = self.txs.lock().unwrap();
        if let Some(position) = txs.live(&txid) {
            txs.drop_with_descendants(position);
        }
    }

    /// [`Self::drop_tx`] for a transaction that is in no block, with nothing in a block
    /// that spends from it: a server does not lose a confirmed one without a reorg.
    pub(super) fn drop_unconfirmed(&self, txid: Txid) {
        let mut txs = self.txs.lock().unwrap();
        let Some(position) = txs.live(&txid) else {
            return;
        };
        let mut queue = vec![position];
        let mut seen = HashSet::new();
        while let Some(at) = queue.pop() {
            if !seen.insert(at) {
                continue;
            }
            let (tx, txid, confirmed) = txs.list[at].clone();
            if confirmed.is_some() {
                return;
            }
            for vout in 0..tx.output.len() {
                if let Some(child) = txs.spends.get(&OutPoint::new(txid, vout as u32)) {
                    queue.push(*child);
                }
            }
        }
        txs.drop_with_descendants(position);
    }

    /// Puts a transaction into the server's mempool without a broadcast from the wallet.
    pub(super) fn add_tx(&self, tx: Transaction) -> Txid {
        let txid = tx.compute_txid();
        self.txs.lock().unwrap().add(Arc::new(tx));
        txid
    }

    /// Hands a transaction to the server as another node relays it: taken with the same
    /// checks as a broadcast, in place of what it conflicts with in the mempool.
    pub(super) fn relay(&self, tx: &Transaction) -> bool {
        self.accept(tx) == BroadcastReply::Accepted
    }

    /// The height of the last block.
    pub(super) fn tip(&self) -> u32 {
        self.blocks.lock().unwrap().len() as u32 - 1
    }

    /// The confirmed transaction that spends `outpoint`, with its height.
    pub(super) fn confirmed_spender(&self, outpoint: OutPoint) -> Option<(Txid, u32)> {
        let txs = self.txs.lock().unwrap();
        let position = txs.spends.get(&outpoint).copied()?;
        if txs.dropped.contains(&position) {
            return None;
        }
        txs.list[position]
            .2
            .map(|height| (txs.list[position].1, height))
    }

    /// The height of the block `txid` is in.
    pub(super) fn confirmed_height(&self, txid: Txid) -> Option<u32> {
        let txs = self.txs.lock().unwrap();
        txs.live(&txid).and_then(|position| txs.list[position].2)
    }

    pub(super) fn is_confirmed(&self, txid: Txid) -> bool {
        let txs = self.txs.lock().unwrap();
        txs.live(&txid)
            .is_some_and(|position| txs.list[position].2.is_some())
    }

    /// A miner that has `tx` confirms it, with the unconfirmed transactions it spends
    /// from, whatever the server's mempool holds. `false` when a confirmed transaction
    /// spends one of the coins, or one of its parents is not known.
    pub(super) fn mine_tx(&self, tx: &Transaction, known: &[Transaction]) -> bool {
        for input in &tx.input {
            let parent = input.previous_output.txid;
            if self.is_confirmed(parent) {
                continue;
            }
            let Some(parent) = known.iter().find(|other| other.compute_txid() == parent) else {
                return false;
            };
            if !self.mine_tx(parent, known) {
                return false;
            }
        }
        if !self.relay(tx) {
            return false;
        }
        let txid = tx.compute_txid();
        if !self.is_confirmed(txid) {
            self.confirm(txid);
        }
        true
    }

    pub(super) fn tx(&self, txid: Txid) -> Option<Arc<Transaction>> {
        let txs = self.txs.lock().unwrap();
        txs.live(&txid)
            .map(|position| Arc::clone(&txs.list[position].0))
    }

    /// The server's own check of a transaction handed to it.
    fn accept(&self, tx: &Transaction) -> BroadcastReply {
        let txid = tx.compute_txid();
        let mut txs = self.txs.lock().unwrap();
        if txs.live(&txid).is_some() {
            return BroadcastReply::Accepted;
        }
        let mut replaced = Vec::new();
        for input in &tx.input {
            // An output of a transaction the mempool dropped, or that the server never
            // got, does not exist.
            match txs.by_txid.get(&input.previous_output.txid) {
                Some(parent) if !txs.dropped.contains(parent) => {}
                _ => return BroadcastReply::Rejected(OnchainBroadcastRejection::MissingInputs),
            }
            if let Some(spender) = txs.spends.get(&input.previous_output).copied() {
                if txs.list[spender].2.is_some() {
                    return BroadcastReply::Rejected(OnchainBroadcastRejection::MissingInputs);
                }
                replaced.push(spender);
            }
        }
        for position in replaced {
            txs.drop_with_descendants(position);
        }
        txs.add(Arc::new(tx.clone()));
        BroadcastReply::Accepted
    }

    fn checkpoint(&self) -> CheckPoint {
        let blocks = self.blocks.lock().unwrap();
        CheckPoint::from_block_ids(blocks.iter().enumerate().map(|(height, hash)| BlockId {
            height: height as u32,
            hash: *hash,
        }))
        .unwrap()
    }

    fn begin_call(&self, call: Call) -> Result<(), OnchainWalletError> {
        self.calls.lock().unwrap().push(call);
        let pause = self.pause.lock().unwrap().take();
        if let Some((started, release)) = pause {
            started.send(()).unwrap();
            release.recv().unwrap();
        }
        let mut failures = self.failures.lock().unwrap();
        if failures.is_empty() {
            return Ok(());
        }
        match failures.remove(0) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// The history of a script: the live transactions that pay it or spend its outputs.
    fn history(txs: &Txs, script: &Script) -> Vec<usize> {
        let mut positions = txs.by_script.get(script).cloned().unwrap_or_default();
        for position in positions.clone() {
            let (tx, txid, _) = &txs.list[position];
            for vout in 0..tx.output.len() {
                if tx.output[vout].script_pubkey != *script {
                    continue;
                }
                let spent = OutPoint::new(*txid, vout as u32);
                if let Some(spender) = txs.spends.get(&spent) {
                    if !positions.contains(spender) {
                        positions.push(*spender);
                    }
                }
            }
        }
        positions.retain(|position| !txs.dropped.contains(position));
        positions
    }

    fn add_txs_paying(
        &self,
        script: &ScriptBuf,
        update: &mut TxUpdate<ConfirmationBlockTime>,
        now: u64,
        listed: &mut HashSet<Txid>,
    ) -> bool {
        let blocks = self.blocks.lock().unwrap();
        let txs = self.txs.lock().unwrap();
        let positions = Self::history(&txs, script);
        for position in &positions {
            let (tx, txid, confirmed) = &txs.list[*position];
            let txid = *txid;
            listed.insert(txid);
            update.txs.push(Arc::clone(tx));
            if self.send_prevouts.load(Ordering::SeqCst) {
                for input in &tx.input {
                    update.txouts.insert(
                        input.previous_output,
                        TxOut {
                            value: Amount::from_sat(PREVOUT_SATS),
                            script_pubkey: ScriptBuf::new(),
                        },
                    );
                }
            }
            match confirmed {
                Some(height) => {
                    update.anchors.insert((
                        ConfirmationBlockTime {
                            block_id: BlockId {
                                height: *height,
                                hash: blocks[*height as usize],
                            },
                            confirmation_time: 1_700_000_000 + u64::from(*height),
                        },
                        txid,
                    ));
                }
                None => {
                    update.seen_ats.insert((txid, now));
                }
            }
        }
        !positions.is_empty()
    }
}

/// One broadcast's connection to the fake server.
struct FakeBroadcaster {
    chain: Arc<FakeChain>,
}

impl Broadcaster for FakeBroadcaster {
    fn broadcast(self: Box<Self>, tx: &Transaction) -> BroadcastReply {
        let chain = &self.chain;
        chain.broadcasts.lock().unwrap().push(tx.clone());
        let pause = chain.broadcast_pause.lock().unwrap().take();
        if let Some((started, release)) = pause {
            started.send(()).unwrap();
            release.recv().unwrap();
        }
        let plan = chain
            .broadcast_plan
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(FakeBroadcast::Accept);
        match plan {
            FakeBroadcast::Accept => chain.accept(tx),
            FakeBroadcast::AcceptAndLoseReply => {
                chain.accept(tx);
                BroadcastReply::Unknown
            }
            FakeBroadcast::Reject(reason) => BroadcastReply::Rejected(reason),
            FakeBroadcast::Lose => BroadcastReply::Unknown,
            FakeBroadcast::Panic => panic!("the connection blew up"),
        }
    }
}

impl ChainSource for FakeChain {
    fn begin_sync(
        &self,
        _txs: Vec<Arc<Transaction>>,
        blocks: Vec<(Txid, ConfirmationBlockTime)>,
        wanted: StillWanted,
    ) {
        *self.sync_wanted.lock().unwrap() = Some(wanted);
        *self.known_blocks.lock().unwrap() = blocks
            .into_iter()
            .map(|(txid, block)| (txid, block.block_id.height))
            .collect();
    }

    fn full_scan(
        &self,
        mut request: FullScanRequest<KeychainKind>,
        stop_gap: usize,
    ) -> Result<FullScanResponse<KeychainKind>, OnchainWalletError> {
        self.begin_call(Call::FullScan { stop_gap })?;
        let now = self.clock.fetch_add(10, Ordering::SeqCst);
        let mut response = FullScanResponse::default();
        let mut last_active = BTreeMap::new();
        for keychain in request.keychains() {
            // As bdk_electrum: unused scripts count towards the stop gap only past the last
            // revealed one.
            let last_revealed = request.last_revealed(&keychain);
            let mut unused = 0;
            for (index, script) in request.iter_spks(keychain) {
                self.scripts_asked.fetch_add(1, Ordering::SeqCst);
                let every = self.every_script_used.load(Ordering::SeqCst);
                if every {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                let mut listed = HashSet::new();
                if self.add_txs_paying(&script, &mut response.tx_update, now, &mut listed) || every
                {
                    last_active.insert(keychain, index);
                    unused = 0;
                } else if last_revealed.is_none_or(|last| index > last) {
                    unused += 1;
                    if unused >= stop_gap {
                        break;
                    }
                }
            }
        }
        response.last_active_indices = last_active;
        response.chain_update = Some(self.checkpoint());
        Ok(response)
    }

    fn sync(
        &self,
        mut request: SyncRequest<(KeychainKind, u32)>,
    ) -> Result<SyncResponse, OnchainWalletError> {
        self.begin_call(Call::Incremental)?;
        let now = self.clock.fetch_add(10, Ordering::SeqCst);
        let mut response = SyncResponse::default();
        for spk in request.iter_spks_with_expected_txids() {
            let mut listed = HashSet::new();
            self.add_txs_paying(&spk.spk, &mut response.tx_update, now, &mut listed);
            // As bdk_electrum: a transaction the wallet expects in a script's history that
            // the server does not list has left the mempool.
            for txid in spk.expected_txids {
                if !listed.contains(&txid) {
                    response.tx_update.evicted_ats.insert((txid, now));
                }
            }
        }
        response.chain_update = Some(self.checkpoint());
        Ok(response)
    }

    fn open_broadcast(&self) -> Result<Box<dyn Broadcaster>, OnchainWalletError> {
        self.pings.fetch_add(1, Ordering::SeqCst);
        if self.ping_panic.swap(false, Ordering::SeqCst) {
            panic!("the connection blew up in a ping");
        }
        match self.ping_failures.lock().unwrap().pop_front() {
            Some(Some(error)) => Err(error),
            _ => Ok(Box::new(FakeBroadcaster {
                chain: self.me.upgrade().unwrap(),
            })),
        }
    }

    fn transaction_listed(
        &self,
        txid: Txid,
        script: &Script,
    ) -> Result<Option<bool>, OnchainWalletError> {
        self.lookups.lock().unwrap().push(txid);
        if let Some(error) = self.lookup_failure.lock().unwrap().clone() {
            return Err(error);
        }
        if self.lookup_cannot_tell.load(Ordering::SeqCst) {
            return Ok(None);
        }
        if let Some(left) = self.lookups_before_failure.lock().unwrap().as_mut() {
            if *left == 0 {
                return Err(OnchainWalletError::SyncFailed {
                    reason: "the request timed out".into(),
                });
            }
            *left -= 1;
        }
        if self.lookup_says_known.load(Ordering::SeqCst) {
            return Ok(Some(true));
        }
        let txs = self.txs.lock().unwrap();
        let listed = Self::history(&txs, script)
            .into_iter()
            .any(|position| txs.list[position].1 == txid);
        Ok(Some(listed))
    }

    fn estimate_fees(&self, targets: &[u16]) -> Result<Vec<Option<f64>>, OnchainWalletError> {
        self.fee_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.fee_failure.lock().unwrap().clone() {
            return Err(error);
        }
        let estimates = self.fee_estimates.lock().unwrap();
        Ok(targets
            .iter()
            .map(|target| estimates.get(target).copied())
            .collect())
    }
}

pub(super) fn config(address_type: OnchainAddressType) -> OnchainWalletConfig {
    OnchainWalletConfig {
        address_type,
        address_types_to_monitor: Vec::new(),
        onchain_wallet_accounts: Vec::new(),
        include_untrusted_pending_in_spendable: false,
    }
}

pub(super) fn seed(mnemonic: &str, passphrase: Option<&str>) -> Seed {
    Seed::from_mnemonic(mnemonic, passphrase).unwrap()
}

pub(super) fn open_with(
    dir: &Path,
    chain: &Arc<FakeChain>,
    mnemonic: &str,
    network: Network,
    config: OnchainWalletConfig,
) -> Result<Arc<OnchainWallet>, OnchainWalletError> {
    OnchainWallet::open_with_seed(
        seed(mnemonic, None),
        network,
        config,
        SERVER.to_string(),
        dir.to_str().unwrap().to_string(),
        chain.connector(),
    )
    .inspect(|wallet| {
        // Most tests drop a transaction with one sync. The ones about the second sync
        // set this back.
        wallet.set_misses_before_drop_for_test(1);
    })
    .map(Arc::new)
}

/// A regtest native segwit wallet on the test mnemonic.
pub(super) fn open(dir: &Path, chain: &Arc<FakeChain>) -> Arc<OnchainWallet> {
    open_with(
        dir,
        chain,
        MNEMONIC,
        Network::Regtest,
        config(OnchainAddressType::NativeSegwit),
    )
    .unwrap()
}
