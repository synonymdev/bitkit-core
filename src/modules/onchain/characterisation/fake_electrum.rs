//! A scripted Electrum server over TCP for the tests of this module.
//!
//! It serves a chain the test builds (blocks, a mempool, every transaction by id) and pushes
//! script and header notifications when that chain changes. It is written on `bitcoin` 0.32 and
//! JSON only, so it says nothing about the wallet library under test.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use bitcoin::absolute::LockTime;
use bitcoin::block::{Header, Version as BlockVersion};
use bitcoin::consensus::encode::{deserialize, serialize_hex};
use bitcoin::hashes::{sha256, Hash};
use bitcoin::transaction::Version;
use bitcoin::{
    Amount, BlockHash, CompactTarget, OutPoint, ScriptBuf, Sequence, Transaction, TxIn,
    TxMerkleNode, TxOut, Txid, Witness,
};
use serde_json::{json, Value};

#[derive(Default)]
struct Chain {
    /// Transactions per block; the index is the height.
    blocks: Vec<Vec<Txid>>,
    mempool: Vec<Txid>,
    /// Every transaction the server can return, also parents no script of a test owns.
    txs: HashMap<Txid, Transaction>,
    headers: Vec<Header>,
    revision: u64,
    broadcasts: Vec<String>,
    refuse_broadcast: Option<String>,
    /// A method the server answers with an error.
    failing: Option<String>,
    offline: bool,
    requests: Vec<String>,
    next_foreign: u32,
}

impl Chain {
    fn changed(&mut self) {
        self.revision += 1;
        self.headers.clear();
        let mut prev = BlockHash::all_zeros();
        for (height, txids) in self.blocks.iter().enumerate() {
            let mut merkle = [0u8; 32];
            merkle[..4].copy_from_slice(&(height as u32).to_le_bytes());
            if let Some(first) = txids.first() {
                merkle[4..].copy_from_slice(&first.to_byte_array()[4..]);
            }
            let header = Header {
                version: BlockVersion::TWO,
                prev_blockhash: prev,
                merkle_root: TxMerkleNode::from_byte_array(merkle),
                time: 1_700_000_000 + height as u32 * 600,
                bits: CompactTarget::from_consensus(0x207f_ffff),
                nonce: txids.len() as u32,
            };
            prev = header.block_hash();
            self.headers.push(header);
        }
    }

    fn tip(&self) -> Value {
        let height = self.headers.len() - 1;
        json!({ "height": height, "hex": serialize_hex(&self.headers[height]) })
    }

    fn pays(&self, tx: &Transaction, script: &ScriptBuf) -> bool {
        tx.output.iter().any(|out| &out.script_pubkey == script)
    }

    fn spends(&self, tx: &Transaction, script: &ScriptBuf) -> bool {
        tx.input.iter().any(|input| {
            self.txs
                .get(&input.previous_output.txid)
                .and_then(|prev| prev.output.get(input.previous_output.vout as usize))
                .is_some_and(|out| &out.script_pubkey == script)
        })
    }

    /// Listed transactions that touch `script`: confirmed by height, then the mempool.
    fn history(&self, script: &ScriptBuf) -> Vec<(Txid, i64)> {
        let touches = |txid: &Txid| {
            let tx = &self.txs[txid];
            self.pays(tx, script) || self.spends(tx, script)
        };
        let mut listed = Vec::new();
        for (height, txids) in self.blocks.iter().enumerate() {
            for txid in txids.iter().filter(|txid| touches(txid)) {
                listed.push((*txid, height as i64));
            }
        }
        for txid in self.mempool.iter().filter(|txid| touches(txid)) {
            listed.push((*txid, 0));
        }
        listed
    }

    fn unspent(&self, script: &ScriptBuf) -> Vec<Value> {
        let listed: Vec<Txid> = self
            .blocks
            .iter()
            .flatten()
            .chain(self.mempool.iter())
            .copied()
            .collect();
        let spent: HashSet<OutPoint> = listed
            .iter()
            .flat_map(|txid| self.txs[txid].input.iter().map(|i| i.previous_output))
            .collect();
        let mut unspent = Vec::new();
        for (txid, height) in self.history(script) {
            for (vout, out) in self.txs[&txid].output.iter().enumerate() {
                let outpoint = OutPoint::new(txid, vout as u32);
                if &out.script_pubkey == script && !spent.contains(&outpoint) {
                    unspent.push(json!({
                        "tx_hash": txid.to_string(),
                        "tx_pos": vout,
                        "height": height,
                        "value": out.value.to_sat(),
                    }));
                }
            }
        }
        unspent
    }

    fn status(&self, script: &ScriptBuf) -> Value {
        let history = self.history(script);
        if history.is_empty() {
            return Value::Null;
        }
        let text: String = history
            .iter()
            .map(|(txid, height)| format!("{txid}:{height}:"))
            .collect();
        json!(sha256::Hash::hash(text.as_bytes()).to_string())
    }
}

/// The scripts a test told the server about, by the hash a client asks with.
type Scripts = HashMap<String, ScriptBuf>;

pub(crate) struct FakeElectrum {
    chain: Arc<Mutex<Chain>>,
    scripts: Arc<Mutex<Scripts>>,
    stop: Arc<AtomicBool>,
    url: String,
}

impl Drop for FakeElectrum {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

pub(crate) fn script_hash(script: &ScriptBuf) -> String {
    let mut hash = sha256::Hash::hash(script.as_bytes()).to_byte_array();
    hash.reverse();
    hex::encode(hash)
}

impl FakeElectrum {
    /// A server whose chain has `height + 1` empty blocks.
    pub(crate) fn start(height: usize) -> Self {
        let mut chain = Chain {
            blocks: vec![Vec::new(); height + 1],
            ..Chain::default()
        };
        chain.changed();
        let chain = Arc::new(Mutex::new(chain));
        let scripts = Arc::new(Mutex::new(Scripts::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("tcp://{}", listener.local_addr().unwrap());
        {
            let (chain, scripts, stop) = (chain.clone(), scripts.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let (chain, scripts, stop) =
                                (chain.clone(), scripts.clone(), stop.clone());
                            std::thread::spawn(move || serve(stream, chain, scripts, stop));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });
        }
        Self {
            chain,
            scripts,
            stop,
            url,
        }
    }

    pub(crate) fn url(&self) -> String {
        self.url.clone()
    }

    fn chain(&self) -> MutexGuard<'_, Chain> {
        self.chain.lock().unwrap()
    }

    /// Scripts are looked up by hash, so the server has to know each one a test cares about.
    pub(crate) fn know(&self, script: &ScriptBuf) {
        self.scripts
            .lock()
            .unwrap()
            .insert(script_hash(script), script.clone());
    }

    fn remember(&self, tx: &Transaction) -> Txid {
        for out in &tx.output {
            self.know(&out.script_pubkey);
        }
        let txid = tx.compute_txid();
        self.chain().txs.insert(txid, tx.clone());
        txid
    }

    /// A transaction that spends `inputs` and pays `outputs`. It is not signed: the server does
    /// not check, and the wallet under test only reads it.
    pub(crate) fn tx(inputs: &[OutPoint], outputs: &[(ScriptBuf, u64)]) -> Transaction {
        Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: inputs
                .iter()
                .map(|outpoint| TxIn {
                    previous_output: *outpoint,
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                    witness: Witness::new(),
                })
                .collect(),
            output: outputs
                .iter()
                .map(|(script, sats)| TxOut {
                    value: Amount::from_sat(*sats),
                    script_pubkey: script.clone(),
                })
                .collect(),
        }
    }

    /// A coin of somebody else worth `sats`, for a test transaction to spend.
    pub(crate) fn foreign_coin(&self, sats: u64) -> OutPoint {
        let n = {
            let mut chain = self.chain();
            chain.next_foreign += 1;
            chain.next_foreign
        };
        let script = ScriptBuf::from_bytes([&[0x00, 0x14][..], &[n as u8; 20][..]].concat());
        let mut parent = Self::tx(&[OutPoint::null()], &[(script, sats)]);
        // Unique per coin, and not a coinbase for anything that looks at its inputs.
        parent.lock_time = LockTime::from_consensus(n);
        parent.input[0].previous_output.vout = n;
        OutPoint::new(self.remember(&parent), 0)
    }

    /// A transaction paying `outputs` from somebody else's coin, with a 1,000 sat fee.
    pub(crate) fn payment(&self, outputs: &[(ScriptBuf, u64)]) -> Transaction {
        let total: u64 = outputs.iter().map(|(_, sats)| sats).sum();
        Self::tx(&[self.foreign_coin(total + 1_000)], outputs)
    }

    pub(crate) fn coinbase(outputs: &[(ScriptBuf, u64)], unique: u32) -> Transaction {
        let mut tx = Self::tx(&[OutPoint::null()], outputs);
        tx.input[0].sequence = Sequence::MAX;
        tx.input[0].script_sig = ScriptBuf::from_bytes(unique.to_le_bytes().to_vec());
        tx
    }

    /// Puts `tx` into the block at `height`, which has to exist.
    pub(crate) fn confirm_at(&self, height: usize, tx: &Transaction) -> Txid {
        let txid = self.remember(tx);
        let mut chain = self.chain();
        chain.mempool.retain(|listed| listed != &txid);
        chain.blocks[height].push(txid);
        chain.changed();
        txid
    }

    /// Adds a block on top that holds `txs`.
    pub(crate) fn mine(&self, txs: &[Transaction]) -> usize {
        let txids: Vec<Txid> = txs.iter().map(|tx| self.remember(tx)).collect();
        let mut chain = self.chain();
        chain.mempool.retain(|listed| !txids.contains(listed));
        chain.blocks.push(txids);
        chain.changed();
        chain.blocks.len() - 1
    }

    pub(crate) fn to_mempool(&self, tx: &Transaction) -> Txid {
        let txid = self.remember(tx);
        let mut chain = self.chain();
        chain.mempool.push(txid);
        chain.changed();
        txid
    }

    /// Stops listing a transaction, in the mempool or in a block. It can still be fetched by id.
    pub(crate) fn unlist(&self, txid: &Txid) {
        let mut chain = self.chain();
        chain.mempool.retain(|listed| listed != txid);
        for block in &mut chain.blocks {
            block.retain(|listed| listed != txid);
        }
        chain.changed();
    }

    pub(crate) fn transaction(&self, txid: &Txid) -> Option<Transaction> {
        self.chain().txs.get(txid).cloned()
    }

    /// Every later broadcast is refused with `reason`.
    pub(crate) fn refuse_broadcasts(&self, reason: &str) {
        self.chain().refuse_broadcast = Some(reason.to_string());
    }

    pub(crate) fn broadcasts(&self) -> Vec<Transaction> {
        self.chain()
            .broadcasts
            .iter()
            .map(|raw| deserialize(&hex::decode(raw).unwrap()).unwrap())
            .collect()
    }

    /// Answers `method` with an error until `None`.
    pub(crate) fn fail(&self, method: Option<&str>) {
        self.chain().failing = method.map(str::to_string);
    }

    /// While offline, open connections are closed and new ones are closed at once.
    pub(crate) fn set_offline(&self, offline: bool) {
        self.chain().offline = offline;
    }

    /// The methods asked for so far, in order.
    pub(crate) fn requests(&self) -> Vec<String> {
        self.chain().requests.clone()
    }

    pub(crate) fn count(&self, method: &str) -> usize {
        self.requests().iter().filter(|m| *m == method).count()
    }
}

fn error(id: &Value, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": 1, "message": message } })
}

fn answer(
    chain: &mut Chain,
    scripts: &Scripts,
    subscribed: &mut BTreeMap<String, Value>,
    headers: &mut Option<usize>,
    request: &Value,
) -> Value {
    let id = &request["id"];
    let method = request["method"].as_str().unwrap_or_default();
    let params = &request["params"];
    chain.requests.push(method.to_string());
    if chain.failing.as_deref() == Some(method) {
        return error(id, "the test server fails this call");
    }
    let script = || {
        params[0]
            .as_str()
            .and_then(|hash| scripts.get(hash))
            .cloned()
            // A script the test never paid: no history.
            .unwrap_or_else(|| ScriptBuf::from_bytes(vec![0x6a]))
    };
    let result = match method {
        "server.version" => json!(["FakeElectrum 1", "1.4"]),
        "server.ping" => Value::Null,
        "blockchain.headers.subscribe" => {
            *headers = Some(chain.headers.len());
            chain.tip()
        }
        "blockchain.block.header" => {
            match chain
                .headers
                .get(params[0].as_u64().unwrap_or(u64::MAX) as usize)
            {
                Some(header) => json!(serialize_hex(header)),
                None => return error(id, "no such block"),
            }
        }
        "blockchain.block.headers" => {
            let start = params[0].as_u64().unwrap_or(0) as usize;
            let count = params[1].as_u64().unwrap_or(0) as usize;
            let listed: Vec<&Header> = chain.headers.iter().skip(start).take(count).collect();
            json!({
                "count": listed.len(),
                "hex": listed.iter().map(|h| serialize_hex(*h)).collect::<String>(),
                "max": 2016,
            })
        }
        "blockchain.scripthash.get_history" => chain
            .history(&script())
            .iter()
            .map(|(txid, height)| json!({ "tx_hash": txid.to_string(), "height": height }))
            .collect(),
        "blockchain.scripthash.listunspent" => json!(chain.unspent(&script())),
        "blockchain.scripthash.subscribe" => {
            let status = chain.status(&script());
            subscribed.insert(
                params[0].as_str().unwrap_or_default().to_string(),
                status.clone(),
            );
            status
        }
        "blockchain.scripthash.unsubscribe" => {
            json!(subscribed
                .remove(params[0].as_str().unwrap_or_default())
                .is_some())
        }
        "blockchain.transaction.get" => {
            let txid = params[0]
                .as_str()
                .and_then(|txid| txid.parse::<Txid>().ok());
            match txid.and_then(|txid| chain.txs.get(&txid)) {
                Some(tx) => json!(serialize_hex(tx)),
                None => return error(id, "no such transaction"),
            }
        }
        "blockchain.transaction.broadcast" => {
            let raw = params[0].as_str().unwrap_or_default().to_string();
            if let Some(reason) = &chain.refuse_broadcast {
                return error(id, reason);
            }
            let tx: Transaction = match hex::decode(&raw).ok().and_then(|b| deserialize(&b).ok()) {
                Some(tx) => tx,
                None => return error(id, "TX decode failed"),
            };
            let txid = tx.compute_txid();
            chain.broadcasts.push(raw);
            chain.txs.insert(txid, tx);
            chain.mempool.push(txid);
            chain.changed();
            json!(txid.to_string())
        }
        _ => return error(id, &format!("unknown method {method}")),
    };
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn serve(
    stream: TcpStream,
    chain: Arc<Mutex<Chain>>,
    scripts: Arc<Mutex<Scripts>>,
    stop: Arc<AtomicBool>,
) {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    let mut subscribed = BTreeMap::<String, Value>::new();
    let mut headers = Option::<usize>::None;
    let mut seen_revision = 0;
    let mut line = String::new();
    loop {
        if stop.load(Ordering::SeqCst) || chain.lock().unwrap().offline {
            let _ = writer.shutdown(Shutdown::Both);
            return;
        }
        match reader.read_line(&mut line) {
            Ok(0) => return,
            Ok(_) => {
                let request: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                let reply = {
                    let mut chain = chain.lock().unwrap();
                    let scripts = scripts.lock().unwrap();
                    answer(
                        &mut chain,
                        &scripts,
                        &mut subscribed,
                        &mut headers,
                        &request,
                    )
                };
                if writeln!(writer, "{reply}").is_err() {
                    return;
                }
            }
            // A timeout can leave part of a line in `line`; the next read appends to it.
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return,
        }

        let mut pushes = Vec::new();
        {
            let chain = chain.lock().unwrap();
            if chain.revision == seen_revision {
                continue;
            }
            seen_revision = chain.revision;
            let scripts = scripts.lock().unwrap();
            if headers.is_some_and(|count| count != chain.headers.len()) {
                headers = Some(chain.headers.len());
                pushes.push(json!({
                    "jsonrpc": "2.0",
                    "method": "blockchain.headers.subscribe",
                    "params": [chain.tip()],
                }));
            }
            for (hash, status) in subscribed.iter_mut() {
                let now = scripts
                    .get(hash)
                    .map_or(Value::Null, |script| chain.status(script));
                if &now != status {
                    *status = now.clone();
                    pushes.push(json!({
                        "jsonrpc": "2.0",
                        "method": "blockchain.scripthash.subscribe",
                        "params": [hash, now],
                    }));
                }
            }
        }
        for push in pushes {
            if writeln!(writer, "{push}").is_err() {
                return;
            }
        }
    }
}
