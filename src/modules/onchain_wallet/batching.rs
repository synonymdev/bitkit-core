//! The Electrum connection as bdk_electrum sees it, with batches where bdk_electrum asks for
//! one thing at a time or for everything at once.
//!
//! bdk_electrum reads the histories of a few scripts and then every transaction in them, and
//! every transaction those spend from, with one round trip each. This client fetches these
//! transactions in batches while it reads the histories, and answers bdk_electrum from what
//! it fetched. It decides nothing: a transaction it did not get, bdk_electrum still asks for.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bdk_electrum::electrum_client::{
    Batch, BroadcastPackageRes, ElectrumApi, Error, EstimationMode, GetBalanceRes, GetHeadersRes,
    GetHistoryRes, GetMerkleRes, ListUnspentRes, MempoolInfoRes, Param, RawHeaderNotification,
    ScriptStatus, ServerFeaturesRes, TxidFromPosRes,
};
use bitcoin::{Script, Transaction, Txid};

use super::electrum::is_connection_error;
use crate::ffi_guard::lock_or_recover;

/// Requests in the first batch to a server. ldk-node's `BDK_ELECTRUM_CLIENT_BATCH_SIZE`,
/// which it never went above.
const FIRST_BATCH: usize = 5;
/// The most scripts or transactions in one batch.
pub(super) const MAX_BATCH: usize = 50;
/// The most block headers or proofs in one batch. Their answers are small. bdk_electrum asks
/// for those of all new transactions of an account at once.
const MAX_BLOCK_BATCH: usize = 200;
/// Some servers answer a batch only when all of it is ready, and the connection gives up
/// after [`super::electrum::ELECTRUM_TIMEOUT`]. A batch answered within this time may be
/// followed by one of twice the size.
const QUICK: Duration = Duration::from_secs(2);
/// A batch that took longer than this is followed by one of half the size.
const SLOW: Duration = Duration::from_secs(4);

/// Whether the sync that uses the connection is still wanted.
pub(super) type StillWanted = Arc<dyn Fn() -> bool + Send + Sync>;

/// How many requests of one kind the server gets at once.
struct BatchSize {
    size: AtomicUsize,
    /// What `size` may grow to: less for a while once the server did not take a batch.
    limit: AtomicUsize,
    max: usize,
    /// Whether `limit` went up since the last batch the server did not take.
    raised: AtomicBool,
    /// How many syncs wait before `limit` goes up again, and how many of them are left.
    pause: AtomicUsize,
    pause_left: AtomicUsize,
}

/// The most syncs that go by before a server that refused large batches is sent one again.
const MAX_PAUSE: usize = 64;

impl BatchSize {
    fn new(max: usize) -> Self {
        Self {
            size: AtomicUsize::new(FIRST_BATCH),
            limit: AtomicUsize::new(max),
            max,
            raised: AtomicBool::new(false),
            pause: AtomicUsize::new(1),
            pause_left: AtomicUsize::new(0),
        }
    }

    fn get(&self) -> usize {
        self.size.load(Ordering::Relaxed)
    }

    fn answered(&self, count: usize, took: Duration) {
        let size = self.get();
        let next = if took > SLOW && count == size {
            size / 2
        } else if took > SLOW {
            // A small batch is slow for another reason than its size, like a connection that
            // had to be opened again.
            (size / 2).max(FIRST_BATCH.min(size))
        } else if took < QUICK && count == size {
            (size * 2).min(self.limit.load(Ordering::Relaxed))
        } else {
            size
        };
        self.size.store(next.max(1), Ordering::Relaxed);
    }

    /// Goes back to [`FIRST_BATCH`], and to half the size at most for the rest of the sync.
    /// When a larger limit was just tried, the next try waits for twice as many syncs.
    fn too_large(&self) {
        let limit = (self.get() / 2).max(FIRST_BATCH);
        self.size.store(FIRST_BATCH, Ordering::Relaxed);
        self.limit.store(limit, Ordering::Relaxed);
        let mut pause = self.pause.load(Ordering::Relaxed);
        if self.raised.swap(false, Ordering::Relaxed) {
            pause = (pause * 2).min(MAX_PAUSE);
            self.pause.store(pause, Ordering::Relaxed);
        }
        self.pause_left.store(pause, Ordering::Relaxed);
    }

    /// Lets batches grow to twice the limit in the next sync, unless that failed lately. What
    /// looked like too large a batch may have been a moment without network, or a transaction
    /// that was just replaced.
    fn next_sync(&self) {
        let limit = self.limit.load(Ordering::Relaxed);
        if limit == self.max {
            // The sync before this one had no trouble with the largest batches.
            self.pause.store(1, Ordering::Relaxed);
            self.raised.store(false, Ordering::Relaxed);
            return;
        }
        let left = self.pause_left.load(Ordering::Relaxed).saturating_sub(1);
        self.pause_left.store(left, Ordering::Relaxed);
        if left == 0 {
            self.limit
                .store((limit * 2).min(self.max), Ordering::Relaxed);
            self.raised.store(true, Ordering::Relaxed);
        }
    }

    /// Sends `items` in batches and returns the answers in order.
    ///
    /// A batch above [`FIRST_BATCH`] that the server refuses, or that the connection breaks
    /// or times out on, is sent again in small ones: a server may take no more, and the sync
    /// would fail at the same place every time. The price is that a server that is gone is
    /// noticed after about four timeouts instead of two. A small one it refuses goes to
    /// `refused`, which ends the call with an error or leaves these items out.
    fn send<T, R>(
        &self,
        wanted: &dyn Fn() -> bool,
        items: &[T],
        mut call: impl FnMut(&[T]) -> Result<Vec<R>, Error>,
        mut refused: impl FnMut(Error) -> Result<(), Error>,
    ) -> Result<Vec<R>, Error> {
        let mut answers = Vec::with_capacity(items.len());
        let mut rest = items;
        while !rest.is_empty() {
            if !wanted() {
                // The sync sees for itself that it was ended, and says how.
                return Err(Error::Message("the sync was ended".into()));
            }
            let count = self.get().min(rest.len());
            let (batch, after) = rest.split_at(count);
            let started = Instant::now();
            match call(batch) {
                Ok(got) if got.len() == count => {
                    self.answered(count, started.elapsed());
                    answers.extend(got);
                }
                Ok(_) => {
                    return Err(Error::Message(
                        "the server sent another number of answers than asked for".into(),
                    ))
                }
                Err(Error::Protocol(_)) if count > FIRST_BATCH => {
                    self.too_large();
                    continue;
                }
                Err(error @ Error::Protocol(_)) => refused(error)?,
                Err(error) if count > FIRST_BATCH && is_connection_error(&error) => {
                    log::debug!("onchain wallet: a batch of {count} was lost: {error}");
                    self.too_large();
                    continue;
                }
                Err(error) => return Err(error),
            }
            rest = after;
        }
        Ok(answers)
    }
}

#[derive(Default)]
struct Transactions {
    /// The ones bdk_electrum has in its own cache, which cannot be read, each with the
    /// transactions it spends from.
    held: HashMap<Txid, Box<[Txid]>>,
    /// Fetched, and not asked for by bdk_electrum yet.
    ahead: HashMap<Txid, Transaction>,
}

pub(super) struct BatchingClient<C> {
    client: C,
    wanted: Mutex<StillWanted>,
    transactions: Mutex<Transactions>,
    history_batch: BatchSize,
    transaction_batch: BatchSize,
    header_batch: BatchSize,
    proof_batch: BatchSize,
}

/// The transactions `tx` spends from, each once.
fn parents(tx: &Transaction) -> Box<[Txid]> {
    if tx.is_coinbase() {
        return Box::default();
    }
    let parents: HashSet<Txid> = tx
        .input
        .iter()
        .map(|input| input.previous_output.txid)
        .collect();
    parents.into_iter().collect()
}

impl<C: ElectrumApi> BatchingClient<C> {
    pub(super) fn new(client: C) -> Self {
        Self {
            client,
            wanted: Mutex::new(Arc::new(|| true)),
            transactions: Mutex::default(),
            history_batch: BatchSize::new(MAX_BATCH),
            transaction_batch: BatchSize::new(MAX_BATCH),
            header_batch: BatchSize::new(MAX_BLOCK_BATCH),
            proof_batch: BatchSize::new(MAX_BLOCK_BATCH),
        }
    }

    fn transactions(&self) -> MutexGuard<'_, Transactions> {
        lock_or_recover(&self.transactions, "onchain wallet electrum transactions")
    }

    fn wanted(&self) -> StillWanted {
        Arc::clone(&lock_or_recover(
            &self.wanted,
            "onchain wallet electrum sync",
        ))
    }

    /// Starts a sync that goes on while `wanted` says so. bdk_electrum's cache has `txs`, so
    /// they are not fetched.
    pub(super) fn begin_sync(&self, txs: &[Arc<Transaction>], wanted: StillWanted) {
        *lock_or_recover(&self.wanted, "onchain wallet electrum sync") = wanted;
        for batch in [
            &self.history_batch,
            &self.transaction_batch,
            &self.header_batch,
            &self.proof_batch,
        ] {
            batch.next_sync();
        }
        let mut transactions = self.transactions();
        for tx in txs {
            let txid = tx.compute_txid();
            transactions.held.entry(txid).or_insert_with(|| parents(tx));
        }
    }

    /// Drops what was fetched for an account and bdk_electrum had no use for, like the
    /// transactions of scripts past the stop gap.
    pub(super) fn drop_unused(&self) {
        self.transactions().ahead.clear();
    }

    /// Fetches the transactions in `histories` and the ones they spend from. bdk_electrum
    /// asks for exactly these next: the latter hold the outputs that fees are counted from.
    fn fetch_ahead(&self, histories: &[Vec<GetHistoryRes>]) -> Result<(), Error> {
        let listed: HashSet<Txid> = histories
            .iter()
            .flatten()
            .map(|entry| entry.tx_hash)
            .collect();
        self.fetch_missing(&listed)?;
        let spent_from: HashSet<Txid> = {
            let transactions = self.transactions();
            let mut spent_from = HashSet::new();
            for txid in &listed {
                if let Some(parents) = transactions.held.get(txid) {
                    spent_from.extend(parents.iter().copied());
                } else if let Some(tx) = transactions.ahead.get(txid) {
                    spent_from.extend(parents(tx).iter().copied());
                }
            }
            spent_from
        };
        self.fetch_missing(&spent_from)
    }

    fn fetch_missing(&self, wanted: &HashSet<Txid>) -> Result<(), Error> {
        let missing: Vec<Txid> = {
            let transactions = self.transactions();
            wanted
                .iter()
                .filter(|txid| {
                    !transactions.held.contains_key(*txid)
                        && !transactions.ahead.contains_key(*txid)
                })
                .copied()
                .collect()
        };
        self.transaction_batch.send(
            &*self.wanted(),
            &missing,
            |txids| {
                let txs = self.client.batch_transaction_get(txids)?;
                let count = txs.len();
                let mut transactions = self.transactions();
                for (tx, txid) in txs.into_iter().zip(txids) {
                    if tx.compute_txid() != *txid {
                        return Err(Error::Message(
                            "the server sent another transaction than asked for".into(),
                        ));
                    }
                    transactions.ahead.insert(*txid, tx);
                }
                Ok(vec![(); count])
            },
            // One of them may have left the mempool since. bdk_electrum asks for each of
            // them itself and judges the answer.
            |error| {
                log::debug!("onchain wallet: transactions refused: {error}");
                Ok(())
            },
        )?;
        Ok(())
    }
}

impl<C: ElectrumApi> ElectrumApi for BatchingClient<C> {
    fn batch_script_get_history<'s, I>(&self, scripts: I) -> Result<Vec<Vec<GetHistoryRes>>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<&'s Script>,
    {
        let scripts: Vec<&Script> = scripts.into_iter().map(|script| *script.borrow()).collect();
        let histories = self.history_batch.send(
            &*self.wanted(),
            &scripts,
            |scripts| self.client.batch_script_get_history(scripts),
            Err,
        )?;
        self.fetch_ahead(&histories)?;
        Ok(histories)
    }

    fn transaction_get(&self, txid: &Txid) -> Result<Transaction, Error> {
        let fetched = self.transactions().ahead.remove(txid);
        let tx = match fetched {
            Some(tx) => tx,
            None => self.client.transaction_get(txid)?,
        };
        // bdk_electrum keeps what it gets, unless it is not what it asked for.
        if tx.compute_txid() == *txid {
            self.transactions().held.insert(*txid, parents(&tx));
        }
        Ok(tx)
    }

    /// A server may have to read a block for each proof.
    fn batch_transaction_get_merkle<I>(
        &self,
        txids_and_heights: I,
    ) -> Result<Vec<GetMerkleRes>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<(Txid, usize)>,
    {
        let asked: Vec<(Txid, usize)> = txids_and_heights
            .into_iter()
            .map(|asked| *asked.borrow())
            .collect();
        self.proof_batch.send(
            &*self.wanted(),
            &asked,
            |asked| self.client.batch_transaction_get_merkle(asked),
            Err,
        )
    }

    /// As the proofs, for the blocks they are in.
    fn batch_block_header_raw<I>(&self, heights: I) -> Result<Vec<Vec<u8>>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<u32>,
    {
        let asked: Vec<u32> = heights.into_iter().map(|height| *height.borrow()).collect();
        self.header_batch.send(
            &*self.wanted(),
            &asked,
            |asked| self.client.batch_block_header_raw(asked),
            Err,
        )
    }

    // The rest goes to the server as it is.

    fn raw_call(
        &self,
        method_name: &str,
        params: impl IntoIterator<Item = Param>,
    ) -> Result<serde_json::Value, Error> {
        self.client.raw_call(method_name, params)
    }

    fn batch_call(&self, batch: &Batch) -> Result<Vec<serde_json::Value>, Error> {
        self.client.batch_call(batch)
    }

    fn block_headers_subscribe_raw(&self) -> Result<RawHeaderNotification, Error> {
        self.client.block_headers_subscribe_raw()
    }

    fn block_headers_pop_raw(&self) -> Result<Option<RawHeaderNotification>, Error> {
        self.client.block_headers_pop_raw()
    }

    fn block_header_raw(&self, height: usize) -> Result<Vec<u8>, Error> {
        self.client.block_header_raw(height)
    }

    fn block_headers(&self, start_height: usize, count: usize) -> Result<GetHeadersRes, Error> {
        self.client.block_headers(start_height, count)
    }

    fn estimate_fee(&self, number: usize, mode: Option<EstimationMode>) -> Result<f64, Error> {
        self.client.estimate_fee(number, mode)
    }

    fn relay_fee(&self) -> Result<f64, Error> {
        self.client.relay_fee()
    }

    fn script_subscribe(&self, script: &Script) -> Result<Option<ScriptStatus>, Error> {
        self.client.script_subscribe(script)
    }

    fn batch_script_subscribe<'s, I>(&self, scripts: I) -> Result<Vec<Option<ScriptStatus>>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<&'s Script>,
    {
        self.client.batch_script_subscribe(scripts)
    }

    fn script_unsubscribe(&self, script: &Script) -> Result<bool, Error> {
        self.client.script_unsubscribe(script)
    }

    fn script_pop(&self, script: &Script) -> Result<Option<ScriptStatus>, Error> {
        self.client.script_pop(script)
    }

    fn script_get_balance(&self, script: &Script) -> Result<GetBalanceRes, Error> {
        self.client.script_get_balance(script)
    }

    fn batch_script_get_balance<'s, I>(&self, scripts: I) -> Result<Vec<GetBalanceRes>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<&'s Script>,
    {
        self.client.batch_script_get_balance(scripts)
    }

    fn script_get_history(&self, script: &Script) -> Result<Vec<GetHistoryRes>, Error> {
        self.client.script_get_history(script)
    }

    fn script_list_unspent(&self, script: &Script) -> Result<Vec<ListUnspentRes>, Error> {
        self.client.script_list_unspent(script)
    }

    fn batch_script_list_unspent<'s, I>(
        &self,
        scripts: I,
    ) -> Result<Vec<Vec<ListUnspentRes>>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<&'s Script>,
    {
        self.client.batch_script_list_unspent(scripts)
    }

    fn transaction_get_raw(&self, txid: &Txid) -> Result<Vec<u8>, Error> {
        self.client.transaction_get_raw(txid)
    }

    fn batch_transaction_get_raw<'t, I>(&self, txids: I) -> Result<Vec<Vec<u8>>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<&'t Txid>,
    {
        self.client.batch_transaction_get_raw(txids)
    }

    fn batch_estimate_fee<I>(&self, numbers: I) -> Result<Vec<f64>, Error>
    where
        I: IntoIterator + Clone,
        I::Item: Borrow<usize>,
    {
        self.client.batch_estimate_fee(numbers)
    }

    fn transaction_broadcast_raw(&self, raw_tx: &[u8]) -> Result<Txid, Error> {
        self.client.transaction_broadcast_raw(raw_tx)
    }

    fn transaction_broadcast_package_raw<T: AsRef<[u8]>>(
        &self,
        raw_txs: &[T],
    ) -> Result<BroadcastPackageRes, Error> {
        self.client.transaction_broadcast_package_raw(raw_txs)
    }

    fn transaction_get_merkle(&self, txid: &Txid, height: usize) -> Result<GetMerkleRes, Error> {
        self.client.transaction_get_merkle(txid, height)
    }

    fn txid_from_pos(&self, height: usize, tx_pos: usize) -> Result<Txid, Error> {
        self.client.txid_from_pos(height, tx_pos)
    }

    fn txid_from_pos_with_merkle(
        &self,
        height: usize,
        tx_pos: usize,
    ) -> Result<TxidFromPosRes, Error> {
        self.client.txid_from_pos_with_merkle(height, tx_pos)
    }

    fn server_features(&self) -> Result<ServerFeaturesRes, Error> {
        self.client.server_features()
    }

    fn mempool_get_info(&self) -> Result<MempoolInfoRes, Error> {
        self.client.mempool_get_info()
    }

    fn ping(&self) -> Result<(), Error> {
        self.client.ping()
    }

    fn calls_made(&self) -> Result<usize, Error> {
        self.client.calls_made()
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};

    use bdk_chain::spk_client::{FullScanRequest, SyncRequest};
    use bdk_electrum::{electrum_client, BdkElectrumClient};
    use bitcoin::consensus::encode::serialize_hex;
    use bitcoin::hashes::Hash;
    use bitcoin::{Amount, OutPoint, ScriptBuf, TxIn, TxOut};
    use serde_json::json;

    use super::*;

    fn refusal() -> Error {
        Error::Protocol(json!({"code": 1, "message": "too much"}))
    }

    fn go_on() -> bool {
        true
    }

    #[test]
    fn batches_grow_while_the_server_is_quick_and_shrink_when_it_is_slow() {
        let size = BatchSize::new(MAX_BATCH);
        let mut sizes = Vec::new();
        for _ in 0..6 {
            sizes.push(size.get());
            size.answered(size.get(), Duration::ZERO);
        }
        assert_eq!(sizes, [5, 10, 20, 40, 50, 50]);
        // The last batch of a call is often a small one, which says little.
        size.size.store(20, Ordering::Relaxed);
        size.answered(3, Duration::ZERO);
        assert_eq!(size.get(), 20);
        // Neither quick nor slow.
        size.answered(20, (QUICK + SLOW) / 2);
        assert_eq!(size.get(), 20);
        size.answered(20, SLOW * 2);
        assert_eq!(size.get(), 10);
        for _ in 0..3 {
            size.answered(1, SLOW * 2);
            assert_eq!(size.get(), FIRST_BATCH);
        }
        for expected in [2, 1, 1] {
            size.answered(size.get(), SLOW * 2);
            assert_eq!(size.get(), expected);
        }
        size.answered(1, Duration::ZERO);
        assert_eq!(size.get(), 2);
        // A batch of double the size of a quick one stays within the connection's timeout.
        assert!(QUICK * 2 <= SLOW && SLOW * 2 < super::super::electrum::ELECTRUM_TIMEOUT);
    }

    #[test]
    fn a_batch_the_server_refuses_is_sent_in_small_ones() {
        let items: Vec<usize> = (0..200).collect();
        let size = BatchSize::new(MAX_BATCH);
        let mut refusals = 0;
        let answers = size.send(
            &go_on,
            &items,
            |batch| match batch.len() {
                0..=12 => Ok(batch.to_vec()),
                _ => {
                    refusals += 1;
                    Err(refusal())
                }
            },
            Err,
        );
        assert_eq!(answers.unwrap(), items);
        assert_eq!((refusals, size.get()), (1, 10));

        // One item no batch can have: only the small batch around it is left out.
        let with_bad = |refused: fn(Error) -> Result<(), Error>| {
            BatchSize::new(MAX_BATCH).send(
                &go_on,
                &items,
                |batch| match batch.contains(&77) {
                    false => Ok(batch.to_vec()),
                    true => Err(refusal()),
                },
                refused,
            )
        };
        let answers = with_bad(|_| Ok(())).unwrap();
        assert!(!answers.contains(&77));
        assert!(answers.len() >= items.len() - FIRST_BATCH, "{answers:?}");
        assert!(matches!(with_bad(Err), Err(Error::Protocol(_))));

        let short = size.send(&go_on, &items, |batch| Ok(batch[1..].to_vec()), |_| Ok(()));
        assert!(matches!(short, Err(Error::Message(_))));
    }

    #[test]
    fn a_connection_that_breaks_on_large_batches_gets_small_ones() {
        let lost = || Error::AllAttemptsErrored(Vec::new());
        let items: Vec<usize> = (0..200).collect();
        let size = BatchSize::new(MAX_BATCH);
        let mut losses = 0;
        let mut call = |batch: &[usize]| {
            if batch.len() > 12 {
                losses += 1;
                return Err(lost());
            }
            Ok(batch.to_vec())
        };
        for _ in 0..2 {
            let answers = size.send(&go_on, &items, &mut call, Err);
            assert_eq!(answers.unwrap(), items);
        }
        assert_eq!((losses, size.get()), (1, 10));
        // Later syncs try larger ones again, a step at a time.
        for limit in [20, 40, MAX_BATCH, MAX_BATCH] {
            size.next_sync();
            assert_eq!(size.limit.load(Ordering::Relaxed), limit);
        }

        // A server that never takes more than 12 is tried less and less often.
        let size = BatchSize::new(MAX_BATCH);
        let mut lost_in = Vec::new();
        for sync in 0..40 {
            size.next_sync();
            let answers = size.send(
                &go_on,
                &items,
                |batch| {
                    if batch.len() > 12 {
                        lost_in.push(sync);
                        return Err(lost());
                    }
                    Ok(batch.to_vec())
                },
                Err,
            );
            assert_eq!(answers.unwrap(), items);
        }
        assert_eq!(lost_in, [0, 1, 3, 7, 15, 31]);

        // The small rest of a call says little about the size: half of 50, not of 7.
        let size = BatchSize::new(MAX_BATCH);
        size.size.store(MAX_BATCH, Ordering::Relaxed);
        let mut first = true;
        let answers = size.send(
            &go_on,
            &items[..7],
            |batch| {
                if std::mem::take(&mut first) {
                    return Err(lost());
                }
                Ok(batch.to_vec())
            },
            Err,
        );
        assert_eq!(answers.unwrap(), items[..7]);
        assert_eq!(size.limit.load(Ordering::Relaxed), MAX_BATCH / 2);

        // A connection that is gone ends the call at the first small batch.
        let size = BatchSize::new(MAX_BATCH);
        size.size.store(MAX_BATCH, Ordering::Relaxed);
        let mut sent = Vec::new();
        let gone = size.send(
            &go_on,
            &items,
            |batch| {
                sent.push(batch.len());
                Err::<Vec<()>, _>(lost())
            },
            |_| Ok(()),
        );
        assert!(matches!(gone, Err(Error::AllAttemptsErrored(_))));
        assert_eq!(sent, [MAX_BATCH, FIRST_BATCH]);
    }

    #[test]
    fn a_sync_that_is_no_longer_wanted_sends_no_further_batch() {
        let items: Vec<usize> = (0..200).collect();
        let sent = std::cell::Cell::new(0);
        let ended = BatchSize::new(MAX_BATCH).send(
            &|| sent.get() < 2,
            &items,
            |batch| {
                sent.set(sent.get() + 1);
                Ok(batch.to_vec())
            },
            Err,
        );
        assert!(matches!(ended, Err(Error::Message(_))));
        assert_eq!(sent.get(), 2);

        // For every request a sync makes in batches.
        let (histories, txs) = wallet();
        let listed = histories[1].1[0];
        let server = Server::start(histories, txs);
        let client = BatchingClient::new(server.client());
        client.begin_sync(&[], Arc::new(|| false));
        server.requests.lock().unwrap().clear();
        let script = script(1);
        assert!(client
            .batch_script_get_history([script.as_script()])
            .is_err());
        assert!(client.fetch_missing(&HashSet::from([listed.0])).is_err());
        assert!(client.batch_block_header([1_u32]).is_err());
        assert!(client
            .batch_transaction_get_merkle([(listed.0, 1)])
            .is_err());
        assert!(server.requests.lock().unwrap().is_empty());
    }

    fn script(number: u32) -> ScriptBuf {
        let mut bytes = [0; 20];
        bytes[..4].copy_from_slice(&number.to_be_bytes());
        ScriptBuf::new_p2wpkh(&bitcoin::WPubkeyHash::from_byte_array(bytes))
    }

    fn transaction(spends: &[OutPoint], pays: ScriptBuf, sats: u64) -> Transaction {
        Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: spends
                .iter()
                .map(|outpoint| TxIn {
                    previous_output: *outpoint,
                    ..TxIn::default()
                })
                .collect(),
            output: vec![TxOut {
                value: Amount::from_sat(sats),
                script_pubkey: pays,
            }],
        }
    }

    /// A script's history: transactions, each with the height of its block or 0.
    type History = Vec<(Txid, u32)>;

    /// An Electrum server on a local port. A block holds one transaction, so its Merkle root
    /// is the txid and the proof is empty.
    struct Server {
        url: String,
        /// The requests it read, as (method, first parameter).
        requests: Arc<Mutex<Vec<(String, String)>>>,
    }

    enum Trouble {
        None,
        Wait(Duration),
        Close,
    }

    impl Server {
        /// `histories` by script, `txs` by the txid it serves them under.
        fn start(histories: Vec<(ScriptBuf, History)>, txs: HashMap<Txid, Transaction>) -> Self {
            Self::start_with(histories, txs, |_, _| Trouble::None)
        }

        /// `trouble` says what happens to a request, by the number of its connection and
        /// its own on that connection, the handshake included.
        fn start_with(
            histories: Vec<(ScriptBuf, History)>,
            txs: HashMap<Txid, Transaction>,
            trouble: fn(usize, usize) -> Trouble,
        ) -> Self {
            let genesis = bitcoin::constants::genesis_block(bitcoin::Network::Regtest).header;
            let blocks: HashMap<String, String> = histories
                .iter()
                .flat_map(|(_, history)| history)
                .filter(|(_, height)| *height > 0)
                .map(|(txid, height)| (height.to_string(), serialize_hex(&header(*txid, *height))))
                .chain([("0".to_string(), serialize_hex(&genesis))])
                .collect();
            let histories: HashMap<String, serde_json::Value> = histories
                .into_iter()
                .map(|(script, history)| {
                    let entries: Vec<_> = history
                        .iter()
                        .map(
                            |(txid, height)| json!({"height": height, "tx_hash": txid.to_string()}),
                        )
                        .collect();
                    (script_hash(&script), json!(entries))
                })
                .collect();
            let txs: HashMap<String, String> = txs
                .into_iter()
                .map(|(txid, tx)| (txid.to_string(), serialize_hex(&tx)))
                .collect();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("tcp://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&requests);
            let served = Arc::new((histories, txs, blocks));
            std::thread::spawn(move || {
                for (connection, stream) in listener.incoming().enumerate() {
                    let stream = stream.unwrap();
                    let (served, seen) = (Arc::clone(&served), Arc::clone(&seen));
                    std::thread::spawn(move || {
                        let (histories, txs, blocks) = &*served;
                        let mut writer = stream.try_clone().unwrap();
                        for (count, line) in BufReader::new(stream).lines().enumerate() {
                            let Ok(line) = line else { return };
                            match trouble(connection, count) {
                                Trouble::None => (),
                                Trouble::Wait(time) => std::thread::sleep(time),
                                Trouble::Close => {
                                    let _ = writer.shutdown(std::net::Shutdown::Both);
                                    return;
                                }
                            }
                            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                            let method = request["method"].as_str().unwrap().to_string();
                            let param = match &request["params"][0] {
                                serde_json::Value::String(text) => text.clone(),
                                other => other.to_string(),
                            };
                            let answer = match method.as_str() {
                                "server.version" => Some(json!(["fake", "1.4"])),
                                "blockchain.scripthash.get_history" => {
                                    Some(histories.get(&param).cloned().unwrap_or(json!([])))
                                }
                                "blockchain.transaction.get" => txs.get(&param).map(|tx| json!(tx)),
                                "blockchain.block.header" => {
                                    blocks.get(&param).map(|header| json!(header))
                                }
                                "blockchain.transaction.get_merkle" => Some(json!({
                                    "block_height": request["params"][1],
                                    "pos": 0,
                                    "merkle": [],
                                })),
                                other => panic!("not expected: {other}"),
                            };
                            seen.lock().unwrap().push((method, param));
                            let reply = match answer {
                                Some(result) => json!({"id": request["id"], "result": result}),
                                None => json!({
                                    "id": request["id"],
                                    "error": {"code": 2, "message": "no such thing"},
                                }),
                            };
                            if writeln!(writer, "{reply}").is_err() {
                                return;
                            }
                        }
                    });
                }
            });
            Self { url, requests }
        }

        fn client(&self) -> electrum_client::Client {
            self.client_with(Duration::from_secs(20), 1)
        }

        fn client_with(&self, timeout: Duration, retries: u8) -> electrum_client::Client {
            let config = electrum_client::ConfigBuilder::new()
                .timeout(Some(timeout))
                .retry(retries)
                .build();
            electrum_client::Client::from_config(&self.url, config).unwrap()
        }

        /// The first parameters of the requests of one kind, since the last call.
        fn asked(&self, method: &str) -> Vec<String> {
            let mut requests = self.requests.lock().unwrap();
            let asked = requests
                .iter()
                .filter(|(asked, _)| asked == method)
                .map(|(_, param)| param.clone())
                .collect();
            requests.retain(|(asked, _)| asked != method);
            asked
        }
    }

    const HISTORY: &str = "blockchain.scripthash.get_history";
    const TRANSACTION: &str = "blockchain.transaction.get";
    const PROOF: &str = "blockchain.transaction.get_merkle";

    fn header(txid: Txid, height: u32) -> bitcoin::block::Header {
        bitcoin::block::Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: bitcoin::BlockHash::all_zeros(),
            merkle_root: txid.to_raw_hash().into(),
            time: 1_700_000_000 + height,
            bits: bitcoin::CompactTarget::from_consensus(0x207f_ffff),
            nonce: height,
        }
    }

    /// 120 scripts, every third without a payment, the others with one or more: each from a
    /// transaction the wallet never sees, and some spending the payment before. Every other
    /// payment is in a block of its own.
    fn wallet() -> (Vec<(ScriptBuf, History)>, HashMap<Txid, Transaction>) {
        let mut histories = Vec::new();
        let mut txs = HashMap::new();
        let mut payments = 0;
        for number in 0..120_u32 {
            let mut history = History::new();
            for payment in 0..number % 3 + u32::from(number % 12 == 1) {
                let foreign = OutPoint::new(Txid::from_byte_array([number as u8 + 1; 32]), payment);
                let parent = transaction(&[foreign], script(10_000 + number), 90_000);
                let mut spends = vec![OutPoint::new(parent.compute_txid(), 0)];
                spends.extend(history.last().map(|(txid, _)| OutPoint::new(*txid, 0)));
                let tx = transaction(&spends, script(number), 1_000 + u64::from(payment));
                payments += 1;
                history.push((
                    tx.compute_txid(),
                    if payments % 2 == 0 { payments } else { 0 },
                ));
                for tx in [parent, tx] {
                    txs.insert(tx.compute_txid(), tx);
                }
            }
            histories.push((script(number), history));
        }
        (histories, txs)
    }

    /// As Electrum names a script: its SHA-256, reversed.
    fn script_hash(script: &Script) -> String {
        let mut hash = bitcoin::hashes::sha256::Hash::hash(script.as_bytes()).to_byte_array();
        hash.reverse();
        hex::encode(hash)
    }

    type Found = bdk_chain::TxUpdate<bdk_chain::ConfirmationBlockTime>;

    fn assert_same(found: &Found, expected: &Found) {
        assert_eq!(found.txs, expected.txs);
        assert_eq!(found.txouts, expected.txouts);
        assert_eq!(found.anchors, expected.anchors);
        assert_eq!(found.seen_ats, expected.seen_ats);
        assert_eq!(found.evicted_ats, expected.evicted_ats);
    }

    fn own(histories: &[(ScriptBuf, History)]) -> Vec<Txid> {
        let entries = histories.iter().flat_map(|(_, history)| history);
        entries.map(|(txid, _)| *txid).collect()
    }

    fn sync_of(scripts: &[(ScriptBuf, History)]) -> SyncRequest {
        SyncRequest::builder_at(7)
            .spks(scripts.iter().map(|(script, _)| script.clone()))
            .build()
    }

    #[test]
    fn a_sync_finds_what_it_finds_without_batches_in_fewer_round_trips() {
        let (histories, txs) = wallet();
        let total = txs.len();
        let confirmed = own(&histories).len() / 2;
        let server = Server::start(histories.clone(), txs);
        // A transaction the wallet expects and the server does not list.
        let gone = Txid::from_byte_array([255; 32]);
        let sync = || {
            SyncRequest::<()>::builder_at(7)
                .spks(histories.iter().map(|(script, _)| script.clone()))
                .expected_spk_txids([(script(7), gone)])
                .build()
        };

        let plain = BdkElectrumClient::new(server.client());
        let expected = plain.sync(sync(), FIRST_BATCH, true).unwrap().tx_update;
        let plain_trips = plain.inner.calls_made().unwrap();
        assert!(plain_trips > total, "{plain_trips}");
        assert_eq!(expected.txs.len() * 2, total);
        assert_eq!(expected.anchors.len(), confirmed);
        assert!(expected.evicted_ats.contains(&(gone, 7)));

        server.requests.lock().unwrap().clear();
        let batching = BdkElectrumClient::new(BatchingClient::new(server.client()));
        let found = batching.sync(sync(), MAX_BATCH, true).unwrap().tx_update;
        assert_same(&found, &expected);
        let trips = batching.inner.calls_made().unwrap();
        assert!(trips * 6 < plain_trips, "{trips} against {plain_trips}");
        // Every transaction once, and none left over.
        let mut asked = server.asked(TRANSACTION);
        assert_eq!(asked.len(), total);
        asked.sort();
        asked.dedup();
        assert_eq!(asked.len(), total);
        assert!(batching.inner.transactions().ahead.is_empty());
        assert_eq!(server.asked(PROOF).len(), confirmed);

        // Again on the same connection: nothing is fetched twice.
        let again = batching.sync(sync(), MAX_BATCH, true).unwrap().tx_update;
        assert_same(&again, &expected);
        assert!(server.asked(TRANSACTION).is_empty());
        assert!(server.asked(PROOF).is_empty());
    }

    #[test]
    fn a_full_scan_ends_where_it_ends_without_batches() {
        let (mut histories, txs) = wallet();
        // Unused from 40 on, but for one payment a gap of 20 does not reach and one of 21 does.
        for (index, (_, history)) in histories.iter_mut().enumerate().skip(40) {
            if index != 59 {
                history.clear();
            }
        }
        assert!(!histories[59].1.is_empty() && !histories[38].1.is_empty());
        assert!(histories[39].1.is_empty());
        let server = Server::start(histories, txs);
        let scan = || {
            let scripts = (0_u32..).map(|number| (number, script(number)));
            FullScanRequest::builder_at(7)
                .spks_for_keychain(0, scripts)
                .build()
        };
        for (gap, last) in [(20, 38), (21, 59)] {
            let plain = BdkElectrumClient::new(server.client());
            let expected = plain.full_scan(scan(), gap, FIRST_BATCH, true).unwrap();
            assert_eq!(expected.last_active_indices.get(&0), Some(&last));
            let batching = BdkElectrumClient::new(BatchingClient::new(server.client()));
            let found = batching.full_scan(scan(), gap, MAX_BATCH, true).unwrap();
            assert_same(&found.tx_update, &expected.tx_update);
            assert_eq!(found.last_active_indices, expected.last_active_indices);
            batching.inner.drop_unused();
            assert!(batching.inner.transactions().ahead.is_empty());
        }
    }

    #[test]
    fn the_wallets_connection_keeps_no_leftovers_and_ends_when_not_wanted() {
        let (mut histories, txs) = wallet();
        // A scan with a gap of 20 fetches this one's transactions and does not use them.
        for (index, (_, history)) in histories.iter_mut().enumerate().skip(40) {
            if index != 59 {
                history.clear();
            }
        }
        let left_over = histories[59].1[0].0.to_string();
        let server = Server::start(histories, txs);
        let network = bitcoin::Network::Regtest;
        let source = super::super::electrum::connect_electrum(&server.url, network).unwrap();
        let wanted = Arc::new(AtomicBool::new(true));
        let still = Arc::clone(&wanted);
        let still = Arc::new(move || still.load(Ordering::Relaxed));
        source.begin_sync(Vec::new(), Vec::new(), still);

        let keychain = bdk_wallet::KeychainKind::External;
        let scripts = (0_u32..).map(|number| (number, script(number)));
        let scan = FullScanRequest::builder_at(7)
            .spks_for_keychain(keychain, scripts)
            .build();
        let _ = source.full_scan(scan, 20).unwrap();
        assert!(server.asked(TRANSACTION).contains(&left_over));
        let sync = || {
            SyncRequest::builder_at(7)
                .spks_with_indexes([((keychain, 59), script(59))])
                .build()
        };
        let _ = source.sync(sync()).unwrap();
        assert!(server.asked(TRANSACTION).contains(&left_over));

        server.asked(HISTORY);
        wanted.store(false, Ordering::Relaxed);
        assert!(source.sync(sync()).is_err());
        assert!(server.asked(HISTORY).is_empty());
    }

    #[test]
    fn after_a_restart_only_the_transactions_of_others_are_fetched_again() {
        let (histories, txs) = wallet();
        let own: HashSet<Txid> = own(&histories).into_iter().collect();
        let stored: Vec<Arc<Transaction>> =
            own.iter().map(|txid| Arc::new(txs[txid].clone())).collect();
        let others: HashSet<String> = txs
            .keys()
            .filter(|txid| !own.contains(*txid))
            .map(Txid::to_string)
            .collect();
        let server = Server::start(histories.clone(), txs);
        let before = BdkElectrumClient::new(BatchingClient::new(server.client()));
        let expected = before.sync(sync_of(&histories), MAX_BATCH, true).unwrap();
        server.requests.lock().unwrap().clear();

        let after = BdkElectrumClient::new(BatchingClient::new(server.client()));
        let blocks = expected.tx_update.anchors.iter();
        after.populate_anchor_cache(blocks.map(|(block, txid)| (*txid, [*block])));
        after.inner.begin_sync(&stored, Arc::new(go_on));
        after.populate_tx_cache(stored);
        let found = after.sync(sync_of(&histories), MAX_BATCH, true).unwrap();
        assert_same(&found.tx_update, &expected.tx_update);
        let asked = server.asked(TRANSACTION);
        assert_eq!(asked.len(), others.len());
        assert_eq!(asked.into_iter().collect::<HashSet<_>>(), others);
        assert!(server.asked(PROOF).is_empty());
    }

    #[test]
    fn a_stored_block_the_server_no_longer_has_is_not_used() {
        let (histories, txs) = wallet();
        let server = Server::start(histories.clone(), txs);
        let client = BdkElectrumClient::new(BatchingClient::new(server.client()));
        let stale = own(&histories).into_iter().map(|txid| {
            let block = bdk_chain::ConfirmationBlockTime {
                block_id: bdk_chain::BlockId {
                    height: 2,
                    hash: bitcoin::BlockHash::from_byte_array([3; 32]),
                },
                confirmation_time: 1,
            };
            (txid, [block])
        });
        client.populate_anchor_cache(stale);
        let found = client.sync(sync_of(&histories), MAX_BATCH, true).unwrap();
        let confirmed = own(&histories).len() / 2;
        assert_eq!(server.asked(PROOF).len(), confirmed);
        assert_eq!(found.tx_update.anchors.len(), confirmed);
        for (block, txid) in &found.tx_update.anchors {
            let expected = header(*txid, block.block_id.height).block_hash();
            assert_eq!(block.block_id.hash, expected);
        }
    }

    #[test]
    fn a_transaction_the_server_no_longer_has_ends_the_sync_as_without_batches() {
        let (histories, mut txs) = wallet();
        txs.remove(&own(&histories)[40]);
        let server = Server::start(histories.clone(), txs);
        let plain = BdkElectrumClient::new(server.client());
        let plain = plain.sync(sync_of(&histories), FIRST_BATCH, true);
        assert!(matches!(plain, Err(Error::Protocol(_))));
        let batching = BdkElectrumClient::new(BatchingClient::new(server.client()));
        let found = batching.sync(sync_of(&histories), MAX_BATCH, true);
        assert!(matches!(found, Err(Error::Protocol(_))));
        // The connection still matches answers to requests.
        let found = batching.sync(sync_of(&histories[1..3]), MAX_BATCH, true);
        assert_eq!(found.unwrap().tx_update.txs.len(), 4);
    }

    #[test]
    fn a_server_that_closes_the_connection_on_many_requests_is_synced_all_the_same() {
        // At most 16 requests on a connection, the handshake included. A batch of 20 never
        // gets through, not on a new connection either.
        let (histories, _) = wallet();
        let expected: Vec<History> = histories
            .iter()
            .map(|(_, history)| history.clone())
            .collect();
        let scripts: Vec<ScriptBuf> = histories.iter().map(|(script, _)| script.clone()).collect();
        let server = Server::start_with(histories, HashMap::new(), |_, count| match count {
            0..=15 => Trouble::None,
            _ => Trouble::Close,
        });
        let client = BatchingClient::new(server.client());
        let asked: Vec<&Script> = scripts[..40]
            .iter()
            .map(|script| script.as_script())
            .collect();
        let found = client.history_batch.send(
            &go_on,
            &asked,
            |scripts| client.client.batch_script_get_history(scripts),
            Err,
        );
        let found: Vec<History> = found
            .unwrap()
            .into_iter()
            .map(|history| {
                let entries = history.into_iter();
                entries
                    .map(|entry| (entry.tx_hash, entry.height as u32))
                    .collect()
            })
            .collect();
        assert_eq!(found, expected[..40]);
        assert_eq!(client.history_batch.limit.load(Ordering::Relaxed), 10);
    }

    #[test]
    fn answers_that_come_after_a_timeout_are_not_taken_for_others() {
        // The tenth request is answered late, so the batch of ten times out. It is sent again
        // on the same connection, where the late answers arrive first.
        let (histories, txs) = wallet();
        let server = Server::start_with(histories.clone(), txs.clone(), |_, count| match count {
            9 => Trouble::Wait(Duration::from_millis(2_300)),
            _ => Trouble::None,
        });
        let client = server.client_with(Duration::from_secs(2), 0);
        let late = BdkElectrumClient::new(BatchingClient::new(client));
        let found = late.sync(sync_of(&histories), MAX_BATCH, true).unwrap();
        let plain = BdkElectrumClient::new(Server::start(histories.clone(), txs).client());
        let expected = plain.sync(sync_of(&histories), FIRST_BATCH, true).unwrap();
        assert_same(&found.tx_update, &expected.tx_update);
        let limit = || late.inner.history_batch.limit.load(Ordering::Relaxed);
        assert_eq!(limit(), 10 / 2);
        late.inner.begin_sync(&[], Arc::new(go_on));
        assert_eq!(limit(), 10);
    }

    #[test]
    fn a_transaction_that_was_not_asked_for_is_an_error() {
        let (histories, mut txs) = wallet();
        let txids = own(&histories);
        let other = txs[&txids[1]].clone();
        txs.insert(txids[0], other);
        let server = Server::start(histories.clone(), txs);
        let client = BdkElectrumClient::new(BatchingClient::new(server.client()));
        let error = client
            .sync(sync_of(&histories), MAX_BATCH, true)
            .unwrap_err();
        assert!(matches!(error, Error::Message(_)), "{error}");
    }
}
