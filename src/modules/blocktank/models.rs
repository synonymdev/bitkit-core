use rusqlite::Connection;
use tokio::sync::Mutex;

pub struct BlocktankDB {
    pub(crate) conn: Mutex<Connection>,
    /// Base URL of the fee service, ending in a slash.
    pub(crate) base_url: reqwest::Url,
    pub(crate) http: reqwest::Client,
}

pub const CREATE_ENUM_TABLES: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS order_states (
        state TEXT PRIMARY KEY,
        description TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS payment_states (
        state TEXT PRIMARY KEY,
        description TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS cjit_states (
        state TEXT PRIMARY KEY,
        description TEXT NOT NULL
    )",
];

pub const CREATE_ORDERS_TABLE: &str = "
    CREATE TABLE IF NOT EXISTS orders (
        id TEXT PRIMARY KEY,
        state TEXT NOT NULL REFERENCES order_states(state),
        state2 TEXT NOT NULL,
        fee_sat INTEGER NOT NULL CHECK (fee_sat >= 0),
        network_fee_sat INTEGER NOT NULL CHECK (network_fee_sat >= 0),
        service_fee_sat INTEGER NOT NULL CHECK (service_fee_sat >= 0),
        lsp_balance_sat INTEGER NOT NULL CHECK (lsp_balance_sat > 0),
        client_balance_sat INTEGER NOT NULL CHECK (client_balance_sat >= 0),
        zero_conf BOOLEAN NOT NULL,
        zero_reserve BOOLEAN NOT NULL,
        client_node_id TEXT,
        channel_expiry_weeks INTEGER NOT NULL CHECK (channel_expiry_weeks > 0),
        channel_expires_at TEXT NOT NULL,
        order_expires_at TEXT NOT NULL,
        lnurl TEXT,
        coupon_code TEXT,
        source TEXT,
        updated_at TEXT,
        created_at TEXT,
        channel_data TEXT,  -- JSON for IBtChannel
        lsp_node_data TEXT NOT NULL,  -- JSON for ILspNode
        payment_data TEXT NOT NULL,  -- JSON for IBtPayment
        discount_data TEXT  -- JSON for IDiscount
    )";

pub const CREATE_INFO_TABLE: &str = "
    CREATE TABLE IF NOT EXISTS info (
        version INTEGER PRIMARY KEY,
        nodes TEXT NOT NULL,  -- unused: Blocktank's LSP nodes, kept for older rows
        options TEXT NOT NULL,  -- unused: Blocktank's order options, kept for older rows
        versions TEXT NOT NULL,  -- unused: Blocktank's versions, kept for older rows
        onchain TEXT NOT NULL,  -- JSON of IBtInfoOnchain
        updated_at TEXT,
        is_current BOOLEAN NOT NULL DEFAULT 1
    )";

pub const CREATE_CJIT_ENTRIES_TABLE: &str = "
    CREATE TABLE IF NOT EXISTS cjit_entries (
        id TEXT PRIMARY KEY,
        state TEXT NOT NULL REFERENCES cjit_states(state),
        fee_sat INTEGER NOT NULL CHECK (fee_sat >= 0),
        network_fee_sat INTEGER NOT NULL CHECK (network_fee_sat >= 0),
        service_fee_sat INTEGER NOT NULL CHECK (service_fee_sat >= 0),
        channel_size_sat INTEGER NOT NULL CHECK (channel_size_sat > 0),
        channel_expiry_weeks INTEGER NOT NULL CHECK (channel_expiry_weeks > 0),
        channel_open_error TEXT,
        node_id TEXT NOT NULL,
        coupon_code TEXT NOT NULL,
        source TEXT,
        expires_at TEXT NOT NULL,
        updated_at TEXT,
        created_at TEXT,
        invoice_data TEXT NOT NULL,  -- JSON for IBtBolt11Invoice
        channel_data TEXT,  -- JSON for IBtChannel
        lsp_node_data TEXT NOT NULL,  -- JSON for ILspNode
        discount_data TEXT  -- JSON for IDiscount
    )";

pub const INSERT_ORDER_SQL: &str = "
    INSERT OR REPLACE INTO orders (
        id, state, state2, fee_sat, network_fee_sat, service_fee_sat,
        lsp_balance_sat, client_balance_sat, zero_conf, zero_reserve,
        client_node_id, channel_expiry_weeks, channel_expires_at,
        order_expires_at, lnurl, coupon_code, source, channel_data,
        lsp_node_data, payment_data, discount_data,
        updated_at, created_at
    ) VALUES (
        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
        ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23
    )";

pub const INSERT_CJIT_SQL: &str = "
    INSERT OR REPLACE INTO cjit_entries (
        id, state, fee_sat, network_fee_sat, service_fee_sat,
        channel_size_sat, channel_expiry_weeks, channel_open_error,
        node_id, coupon_code, source, expires_at, invoice_data,
        channel_data, lsp_node_data, discount_data,
        updated_at, created_at
    ) VALUES (
        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
        ?13, ?14, ?15, ?16, ?17, ?18
    )";

/// Trigger statements for data management
pub const TRIGGER_STATEMENTS: &[&str] = &[
    // Ensure single current version trigger - INSERT
    "CREATE TRIGGER IF NOT EXISTS ensure_single_current_version_insert
     BEFORE INSERT ON info
     WHEN NEW.is_current = 1
     BEGIN
         UPDATE info SET is_current = 0;
     END",
    // Ensure single current version trigger - UPDATE
    "CREATE TRIGGER IF NOT EXISTS ensure_single_current_version
     BEFORE UPDATE ON info
     WHEN NEW.is_current = 1
     BEGIN
         UPDATE info SET is_current = 0
         WHERE version != NEW.version;
     END",
];

/// Database indexes for optimizing queries
pub const INDEX_STATEMENTS: &[&str] = &[
    // Orders indexes
    "CREATE INDEX IF NOT EXISTS idx_orders_state ON orders(state)",
    "CREATE INDEX IF NOT EXISTS idx_orders_state2 ON orders(state2)",
    "CREATE INDEX IF NOT EXISTS idx_orders_state_created ON orders(state, created_at DESC)",
    "CREATE INDEX IF NOT EXISTS idx_orders_node_id ON orders(client_node_id)
     WHERE client_node_id IS NOT NULL",
    "CREATE INDEX IF NOT EXISTS idx_orders_coupon ON orders(coupon_code)
     WHERE coupon_code IS NOT NULL",
    "CREATE INDEX IF NOT EXISTS idx_orders_created_at ON orders(created_at DESC)",
    "CREATE INDEX IF NOT EXISTS idx_orders_updated_at ON orders(updated_at DESC)",
    "CREATE INDEX IF NOT EXISTS idx_orders_expires_at ON orders(order_expires_at DESC)",
    // CJIT entries indexes
    "CREATE INDEX IF NOT EXISTS idx_cjit_state ON cjit_entries(state)",
    "CREATE INDEX IF NOT EXISTS idx_cjit_node_state ON cjit_entries(node_id, state)",
    "CREATE INDEX IF NOT EXISTS idx_cjit_expires_at ON cjit_entries(expires_at DESC)",
    "CREATE INDEX IF NOT EXISTS idx_cjit_created_at ON cjit_entries(created_at DESC)",
];
