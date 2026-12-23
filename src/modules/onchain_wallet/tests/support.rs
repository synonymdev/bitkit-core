//! A stand-in for an Electrum server, and helpers to open wallets on it.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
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
    txs: Mutex<Vec<(Arc<Transaction>, Option<u32>)>>,
    pub calls: Mutex<Vec<Call>>,
    pub connects: AtomicUsize,
    /// One entry per coming scan call: `Some` fails that call.
    pub failures: Mutex<Vec<Option<OnchainWalletError>>>,
    pub connect_failure: Mutex<Option<OnchainWalletError>>,
    /// Set to make the next scan call report it started, then wait to be released.
    pub pause: Mutex<Option<(SyncSender<()>, Receiver<()>)>>,
    next_tx: AtomicUsize,
}

impl FakeChain {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            blocks: Mutex::new(vec![genesis_block(Network::Regtest).block_hash()]),
            txs: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
            connects: AtomicUsize::new(0),
            failures: Mutex::new(Vec::new()),
            connect_failure: Mutex::new(None),
            pause: Mutex::new(None),
            next_tx: AtomicUsize::new(1),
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
        self.txs.lock().unwrap().push((Arc::new(tx), None));
        txid
    }

    /// Confirms `txid` in a new block.
    pub(super) fn confirm(&self, txid: Txid) -> u32 {
        let height = self.mine();
        for (tx, confirmed) in self.txs.lock().unwrap().iter_mut() {
            if tx.compute_txid() == txid {
                *confirmed = Some(height);
            }
        }
        height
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
        let mut found = false;
        for (tx, confirmed) in self.txs.lock().unwrap().iter() {
            if !tx
                .output
                .iter()
                .any(|output| &output.script_pubkey == script)
            {
                continue;
            }
            found = true;
            let txid = tx.compute_txid();
            update.txs.push(Arc::clone(tx));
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
        found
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
            let mut unused = 0;
            for (index, script) in request.iter_spks(keychain) {
                if self.add_txs_paying(&script, &mut response.tx_update) {
                    last_active.insert(keychain, index);
                    unused = 0;
                } else {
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
