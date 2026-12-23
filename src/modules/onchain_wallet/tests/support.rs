//! A stand-in for an Electrum server, and helpers to open wallets on it.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
    Address, Amount, BlockHash, Network, OutPoint, ScriptBuf, Transaction, TxIn, TxOut, Txid,
};

use super::super::descriptors::Seed;
use super::super::electrum::{ChainSource, Connector};
use super::super::errors::OnchainWalletError;
use super::super::types::{OnchainAddressType, OnchainWalletConfig};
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

/// A chain the tests write, served through [`ChainSource`].
pub(super) struct FakeChain {
    blocks: Mutex<Vec<BlockHash>>,
    txs: Mutex<Txs>,
    pub calls: Mutex<Vec<Call>>,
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
}

impl FakeChain {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            blocks: Mutex::new(vec![genesis_block(Network::Regtest).block_hash()]),
            txs: Mutex::new(Txs::default()),
            calls: Mutex::new(Vec::new()),
            connects: AtomicUsize::new(0),
            failures: Mutex::new(Vec::new()),
            connect_failure: Mutex::new(None),
            pause: Mutex::new(None),
            next_tx: AtomicUsize::new(1),
            every_script_used: AtomicBool::new(false),
            scripts_asked: AtomicUsize::new(0),
            send_prevouts: AtomicBool::new(false),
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

    pub(super) fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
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

    fn add_txs_paying(
        &self,
        script: &ScriptBuf,
        update: &mut TxUpdate<ConfirmationBlockTime>,
    ) -> bool {
        let blocks = self.blocks.lock().unwrap();
        let txs = self.txs.lock().unwrap();
        let mut positions = txs.by_script.get(script).cloned().unwrap_or_default();
        // A script's history also has the transactions that spend its outputs.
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
        for position in &positions {
            let (tx, txid, confirmed) = &txs.list[*position];
            let txid = *txid;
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
                    update.seen_ats.insert((txid, 1_800_000_000));
                }
            }
        }
        !positions.is_empty()
    }
}

impl ChainSource for FakeChain {
    fn populate_tx_cache(&self, _txs: Vec<Arc<Transaction>>) {}

    fn full_scan(
        &self,
        mut request: FullScanRequest<KeychainKind>,
        stop_gap: usize,
    ) -> Result<FullScanResponse<KeychainKind>, OnchainWalletError> {
        self.begin_call(Call::FullScan { stop_gap })?;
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
                if self.add_txs_paying(&script, &mut response.tx_update) || every {
                    last_active.insert(keychain, index);
                    unused = 0;
                } else if last_revealed.map_or(true, |last| index > last) {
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
        let mut response = SyncResponse::default();
        for spk in request.iter_spks_with_expected_txids() {
            self.add_txs_paying(&spk.spk, &mut response.tx_update);
        }
        response.chain_update = Some(self.checkpoint());
        Ok(response)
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
