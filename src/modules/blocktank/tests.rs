//const STAGING_SERVER: &str = "https://api1.blocktank.to/api";
//const STAGING_SERVER: &str = "https://api.stag.blocktank.to/api";
const STAGING_SERVER: &str = "https://api.stag0.blocktank.to/blocktank/api/v2";

#[cfg(test)]
mod tests {
    #![allow(clippy::print_stdout)]

    use super::*;
    use crate::modules::blocktank::{BlocktankDB, BlocktankError};
    use rust_blocktank_client::*;

    /// bitkit-rates' `/api/info` body (synonymdev/bitkit-rates, src/api.rs).
    const BITKIT_RATES_INFO: &str =
        r#"{"onchain":{"network":"mainnet","feeRates":{"fast":12,"mid":5,"slow":4}}}"#;

    /// Serves one HTTP response to `GET /api/info` on a local port (any other request gets a 404)
    /// and returns the base URL to reach it.
    async fn serve_once(status_line: &'static str, body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let read = stream.read(&mut request).await.unwrap();
            let (status_line, body) = if request[..read].starts_with(b"GET /api/info HTTP/1.1\r\n")
            {
                (status_line, body)
            } else {
                ("404 Not Found", "")
            };
            let response = format!(
                "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                status_line,
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        format!("http://{}/api", address)
    }

    #[tokio::test]
    async fn test_fetch_and_store_info_reads_only_fee_rates() {
        let url = serve_once("200 OK", BITKIT_RATES_INFO).await;
        let db = BlocktankDB::new(":memory:", Some(&url)).await.unwrap();

        let fetched = db.fetch_and_store_info().await.unwrap();
        assert_eq!(fetched.network, BitcoinNetworkEnum::Mainnet);
        assert_eq!(
            (
                fetched.fee_rates.fast,
                fetched.fee_rates.mid,
                fetched.fee_rates.slow
            ),
            (12, 5, 4)
        );

        let stored = db.get_info().await.unwrap().unwrap();
        assert_eq!(stored.fee_rates.fast, 12);
    }

    #[tokio::test]
    async fn test_fetch_and_store_info_ignores_blocktank_fields() {
        // Blocktank's full `/api/info`, as api1.blocktank.to serves it.
        const BLOCKTANK_INFO: &str = r#"{"version":2,"nodes":[{"alias":"lsp","pubkey":"02aa","connectionStrings":[],"readonly":false}],"options":{"minChannelSizeSat":0,"maxChannelSizeSat":0,"minExpiryWeeks":2,"maxExpiryWeeks":12,"minPaymentConfirmations":1,"minHighRiskPaymentConfirmations":1,"max0ConfClientBalanceSat":0,"maxClientBalanceSat":0},"versions":{"http":"1","btc":"1","ln2":"1"},"onchain":{"network":"mainnet","feeRates":{"fast":20,"mid":10,"slow":3}}}"#;
        let url = serve_once("200 OK", BLOCKTANK_INFO).await;
        let mut db = BlocktankDB::new(":memory:", Some("http://invalid-url"))
            .await
            .unwrap();
        db.update_blocktank_url(&format!("{}/", url)).await.unwrap();

        let fetched = db.fetch_and_store_info().await.unwrap();
        assert_eq!(fetched.fee_rates.fast, 20);
    }

    /// The node list has no set length and must not keep the fee rates from being read.
    #[tokio::test]
    async fn test_fetch_and_store_info_takes_a_long_node_list() {
        let node = format!(
            r#"{{"alias":"lsp","pubkey":"{}","connectionStrings":[],"readonly":false}}"#,
            "02".repeat(33)
        );
        let nodes = vec![node; 2_000].join(",");
        let info = BITKIT_RATES_INFO.replacen('{', &format!(r#"{{"nodes":[{nodes}],"#), 1);
        let url = serve_once("200 OK", info.leak()).await;
        let db = BlocktankDB::new(":memory:", Some(&url)).await.unwrap();

        let fetched = db.fetch_and_store_info().await.unwrap();

        assert_eq!(fetched.fee_rates.fast, 12);
    }

    #[tokio::test]
    async fn test_fetch_and_store_info_reports_unavailable_status() {
        let url = serve_once(
            "503 Service Unavailable",
            r#"{"error":"Fee rates are not available yet."}"#,
        )
        .await;
        let db = BlocktankDB::new(":memory:", Some(&url)).await.unwrap();

        match db.fetch_and_store_info().await {
            Err(BlocktankError::DataError { error_details }) => assert!(
                error_details.starts_with(
                    "Failed to fetch info from Blocktank: Request failed with status 503 Service Unavailable:"
                ),
                "{}",
                error_details
            ),
            other => panic!("Expected DataError, got {:?}", other.map(|_| ())),
        }
        assert!(db.get_info().await.unwrap().is_none());
    }

    /// An answer that never ends fails the call, and a refusal keeps the status the apps match.
    #[tokio::test]
    async fn test_fetch_and_store_info_refuses_an_endless_answer() {
        use crate::http_body::tests::{endless_server, ends_early};
        for (status, expected) in [
            (200, "Failed to read response: the response exceeds"),
            (503, "Request failed with status 503 Service Unavailable:"),
        ] {
            let url = endless_server(status).await;
            let db = BlocktankDB::new(":memory:", Some(&url)).await.unwrap();

            let error = ends_early(db.fetch_and_store_info()).await.unwrap_err();

            assert!(
                matches!(&error, BlocktankError::DataError { error_details }
                if error_details.starts_with(
                    &format!("Failed to fetch info from Blocktank: {expected}")
                )),
                "{error:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_fetch_and_store_info_error_handling() {
        // Initialize with invalid URL to test error handling
        let db = BlocktankDB::new(":memory:", Some("http://invalid-url"))
            .await
            .unwrap();

        let result = db.fetch_and_store_info().await;
        match result {
            Err(BlocktankError::DataError { error_details }) => {
                assert!(error_details.contains("Failed to fetch info from Blocktank"));
            }
            _ => panic!("Expected DataError"),
        }

        let conn = db.conn.lock().await;
        let count: u32 = conn
            .query_row("SELECT COUNT(*) FROM info", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0, "No data should be stored when fetch fails");
    }

    #[tokio::test]
    async fn test_get_info_reads_a_row_saved_from_blocktank() {
        let db = BlocktankDB::new(":memory:", Some(STAGING_SERVER))
            .await
            .unwrap();
        assert!(db.get_info().await.unwrap().is_none());

        // A row saved from Blocktank's full `/api/info` before this change.
        {
            let conn = db.conn.lock().await;
            conn.execute(
                "INSERT INTO info (version, nodes, options, versions, onchain, is_current) VALUES (
                    2,
                    '[{\"alias\":\"lsp\",\"pubkey\":\"02aa\",\"connectionStrings\":[]}]',
                    '{\"minChannelSizeSat\":0}',
                    '{\"http\":\"1\",\"btc\":\"1\",\"ln2\":\"1\"}',
                    '{\"network\":\"testnet\",\"feeRates\":{\"fast\":10,\"mid\":5,\"slow\":1}}',
                    1
                )",
                [],
            )
            .unwrap();
        }
        let stored = db.get_info().await.unwrap().unwrap();
        assert_eq!(stored.network, BitcoinNetworkEnum::Testnet);
        assert_eq!(stored.fee_rates.mid, 5);

        // Saving new fee rates replaces it as the current row, and saving again replaces them.
        db.upsert_info(&create_test_info()).await.unwrap();
        let mut newer = create_test_info();
        newer.fee_rates.fast = 30;
        db.upsert_info(&newer).await.unwrap();
        let current = db.get_info().await.unwrap().unwrap();
        assert_eq!(current.network, BitcoinNetworkEnum::Mainnet);
        assert_eq!(current.fee_rates.fast, 30);
        let conn = db.conn.lock().await;
        let current_rows: u32 = conn
            .query_row(
                "SELECT COUNT(*) FROM info WHERE is_current = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(current_rows, 1);
    }

    #[tokio::test]
    async fn test_upsert_order() {
        let db = BlocktankDB::new(":memory:", Some(STAGING_SERVER))
            .await
            .unwrap();

        // Get current timestamp in ISO 8601 format
        let now = chrono::Utc::now();
        let future = now + chrono::Duration::days(30);

        let test_order = IBtOrder {
            id: "test_order_1".to_string(),
            state: BtOrderState::Created,
            state2: Some(BtOrderState2::Created),
            fee_sat: 1000,
            network_fee_sat: 500,
            service_fee_sat: 500,
            lsp_balance_sat: 10000,
            client_balance_sat: 5000,
            zero_conf: false,
            zero_reserve: false,
            client_node_id: Some("client123".to_string()),
            channel_expiry_weeks: 2,
            channel_expires_at: future.to_rfc3339(), // Changed from integer to ISO string
            order_expires_at: future.to_rfc3339(),   // Changed from integer to ISO string
            channel: None,
            lsp_node: Some(ILspNode {
                alias: "test_node".to_string(),
                pubkey: "test_pubkey".to_string(),
                connection_strings: vec!["test_connection".to_string()],
                readonly: None,
            }),
            lnurl: None,
            payment: Some(IBtPayment {
                state: BtPaymentState::Created,
                state2: Some(BtPaymentState2::Created),
                paid_sat: 0,
                bolt11_invoice: Some(IBtBolt11Invoice {
                    request: "lnbc...".to_string(),
                    state: BtBolt11InvoiceState::Pending,
                    expires_at: future.to_rfc3339(), // Changed from integer to ISO string
                    updated_at: now.to_rfc3339(),    // Changed from integer to ISO string
                }),
                onchain: Some(IBtOnchainTransactions {
                    address: "bc1...".to_string(),
                    confirmed_sat: 0,
                    required_confirmations: 3,
                    transactions: vec![],
                }),
                is_manually_paid: None,
                manual_refunds: None,
            }),
            coupon_code: None,
            source: None,
            discount: None,
            updated_at: now.to_rfc3339(), // Changed from integer to ISO string
            created_at: now.to_rfc3339(), // Changed from integer to ISO string
        };

        // Test initial insert
        let result = db.upsert_order(&test_order).await;
        assert!(result.is_ok(), "Failed to insert order: {:?}", result.err());

        // Verify the insert
        {
            let conn = db.conn.lock().await;
            let row = conn
                .query_row(
                    "SELECT id, state, fee_sat FROM orders WHERE id = ?1",
                    [&test_order.id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, u64>(2)?,
                        ))
                    },
                )
                .unwrap();

            assert_eq!(row.0, test_order.id);
            assert_eq!(row.1, format!("{:?}", test_order.state));
            assert_eq!(row.2, test_order.fee_sat);

            // Verify JSON serialization
            let lsp_node_json: String = conn
                .query_row(
                    "SELECT lsp_node_data FROM orders WHERE id = ?1",
                    [&test_order.id],
                    |row| row.get(0),
                )
                .unwrap();

            let stored_lsp_node: ILspNode = serde_json::from_str(&lsp_node_json).unwrap();
            assert_eq!(
                stored_lsp_node.alias,
                test_order.lsp_node.as_ref().unwrap().alias.clone()
            );
            assert_eq!(
                stored_lsp_node.pubkey,
                test_order.lsp_node.as_ref().unwrap().pubkey.clone()
            );
        }

        // Test update
        let mut updated_order = test_order.clone();
        updated_order.fee_sat = 2000;
        updated_order.state = BtOrderState::Open;
        updated_order.updated_at = chrono::Utc::now().to_rfc3339(); // Update timestamp

        let result = db.upsert_order(&updated_order).await;
        assert!(result.is_ok(), "Failed to update order: {:?}", result.err());

        // Verify the update
        {
            let conn = db.conn.lock().await;
            let row = conn
                .query_row(
                    "SELECT state, fee_sat FROM orders WHERE id = ?1",
                    [&updated_order.id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?)),
                )
                .unwrap();

            assert_eq!(row.0, format!("{:?}", updated_order.state));
            assert_eq!(row.1, updated_order.fee_sat);
        }
    }

    #[tokio::test]
    async fn test_upsert_orders() {
        let db = BlocktankDB::new(":memory:", Some(STAGING_SERVER))
            .await
            .unwrap();

        // Create multiple test orders
        let mut orders = Vec::new();
        for i in 1..=5 {
            let mut order = create_test_order(&format!("bulk_order_{}", i));
            order.fee_sat = 1000 * i as u64;
            order.lsp_balance_sat = 10000 * i as u64;
            orders.push(order);
        }

        // Test bulk insert
        let result = db.upsert_orders(&orders).await;
        assert!(
            result.is_ok(),
            "Failed to bulk insert orders: {:?}",
            result.err()
        );

        // Verify all orders were inserted
        let stored_orders = db.get_orders(None, None).await.unwrap();
        assert_eq!(stored_orders.len(), 5, "Should have inserted 5 orders");

        // Verify each order's data is correct
        for i in 1..=5 {
            let order_id = format!("bulk_order_{}", i);
            let stored_order = stored_orders
                .iter()
                .find(|o| o.id == order_id)
                .expect(&format!("Order {} not found", order_id));

            assert_eq!(stored_order.fee_sat, 1000 * i as u64);
            assert_eq!(stored_order.lsp_balance_sat, 10000 * i as u64);
            assert_eq!(stored_order.state, BtOrderState::Created);

            // Verify JSON fields are stored correctly
            assert!(stored_order.lsp_node.is_some());
            assert_eq!(stored_order.lsp_node.as_ref().unwrap().alias, "test_node");
            assert!(stored_order.payment.is_some());
        }

        // Test bulk update - modify some orders
        let mut updated_orders = orders.clone();
        updated_orders[0].fee_sat = 9999; // Update first order
        updated_orders[1].state = BtOrderState::Open; // Update second order
        updated_orders[1].state2 = Some(BtOrderState2::Executed);
        updated_orders[2].lsp_balance_sat = 99999; // Update third order
        updated_orders[2].updated_at = chrono::Utc::now().to_rfc3339();

        // Bulk update
        let result = db.upsert_orders(&updated_orders).await;
        assert!(
            result.is_ok(),
            "Failed to bulk update orders: {:?}",
            result.err()
        );

        // Verify updates were applied
        let stored_orders_after = db.get_orders(None, None).await.unwrap();
        assert_eq!(stored_orders_after.len(), 5, "Should still have 5 orders");

        let updated_order_1 = stored_orders_after
            .iter()
            .find(|o| o.id == "bulk_order_1")
            .expect("Order 1 not found");
        assert_eq!(updated_order_1.fee_sat, 9999);

        let updated_order_2 = stored_orders_after
            .iter()
            .find(|o| o.id == "bulk_order_2")
            .expect("Order 2 not found");
        assert_eq!(updated_order_2.state, BtOrderState::Open);
        assert_eq!(updated_order_2.state2, Some(BtOrderState2::Executed));

        let updated_order_3 = stored_orders_after
            .iter()
            .find(|o| o.id == "bulk_order_3")
            .expect("Order 3 not found");
        assert_eq!(updated_order_3.lsp_balance_sat, 99999);

        // Verify other orders weren't affected
        let updated_order_4 = stored_orders_after
            .iter()
            .find(|o| o.id == "bulk_order_4")
            .expect("Order 4 not found");
        assert_eq!(updated_order_4.fee_sat, 4000);
        assert_eq!(updated_order_4.lsp_balance_sat, 40000);
    }

    #[tokio::test]
    async fn test_upsert_orders_empty() {
        let db = BlocktankDB::new(":memory:", Some(STAGING_SERVER))
            .await
            .unwrap();

        // Test with empty vector
        let result = db.upsert_orders(&[]).await;
        assert!(result.is_ok(), "Should handle empty vector gracefully");

        // Verify no orders were inserted
        let stored_orders = db.get_orders(None, None).await.unwrap();
        assert_eq!(stored_orders.len(), 0);
    }

    #[tokio::test]
    async fn test_upsert_orders_large_batch() {
        let db = BlocktankDB::new(":memory:", Some(STAGING_SERVER))
            .await
            .unwrap();

        // Create a larger batch of orders to test performance
        let mut orders = Vec::new();
        for i in 1..=50 {
            let mut order = create_test_order(&format!("large_batch_order_{}", i));
            order.fee_sat = 500 * i as u64;
            orders.push(order);
        }

        // Bulk insert
        let start = std::time::Instant::now();
        let result = db.upsert_orders(&orders).await;
        let bulk_duration = start.elapsed();
        assert!(
            result.is_ok(),
            "Failed to bulk insert orders: {:?}",
            result.err()
        );

        // Verify all orders were inserted
        let stored_orders = db.get_orders(None, None).await.unwrap();
        assert_eq!(stored_orders.len(), 50, "Should have inserted 50 orders");

        // Verify a sample of orders
        for i in (1..=50).step_by(10) {
            let order_id = format!("large_batch_order_{}", i);
            let stored_order = stored_orders
                .iter()
                .find(|o| o.id == order_id)
                .expect(&format!("Order {} not found", order_id));
            assert_eq!(stored_order.fee_sat, 500 * i as u64);
        }

        println!("Bulk insert of 50 orders took: {:?}", bulk_duration);
    }

    /// A saved order whose state this version does not know used to panic in `get_orders`
    /// (`parse().unwrap()`), for every later read of the orders.
    #[tokio::test]
    async fn test_get_orders_reports_an_unknown_saved_state() {
        let db = BlocktankDB::new(":memory:", Some(STAGING_SERVER))
            .await
            .unwrap();
        db.upsert_order(&create_test_order("known")).await.unwrap();
        assert_eq!(db.get_orders(None, None).await.unwrap().len(), 1);

        for column in ["state", "state2"] {
            // Start from a valid order each time, so only `column` holds an unknown value.
            db.upsert_order(&create_test_order("known")).await.unwrap();
            let unknown = format!("FromALaterVersion_{column}");
            {
                let conn = db.conn.lock().await;
                // `state` references `order_states`, which a restored or damaged file may not honour.
                conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
                conn.execute(&format!("UPDATE orders SET {column} = ?1"), [&unknown])
                    .unwrap();
            }
            match db.get_orders(None, None).await {
                Err(BlocktankError::DatabaseError { error_details }) => {
                    assert!(error_details.contains(&unknown), "{error_details}")
                }
                Err(other) => panic!("expected a database error for {column}, got {other:?}"),
                Ok(orders) => panic!(
                    "expected an error for {column}, got {} orders",
                    orders.len()
                ),
            }
        }

        // An empty `state2` is a saved order without a second state, not an unknown one.
        db.upsert_order(&create_test_order("known")).await.unwrap();
        db.conn
            .lock()
            .await
            .execute("UPDATE orders SET state2 = ''", [])
            .unwrap();
        let orders = db.get_orders(None, None).await.unwrap();
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].state2, None);
    }

    #[tokio::test]
    async fn test_get_orders() {
        let db = BlocktankDB::new(":memory:", Some(STAGING_SERVER))
            .await
            .unwrap();

        // Get current timestamp and future timestamp as integers
        let now = chrono::Utc::now();
        let future = now + chrono::Duration::days(30);
        let now_unix = now.timestamp();
        let future_unix = future.timestamp();

        // Create multiple test orders with different states
        let test_order1 = IBtOrder {
            id: "test_order_1".to_string(),
            state: BtOrderState::Created,
            state2: Some(BtOrderState2::Created),
            fee_sat: 1000,
            network_fee_sat: 500,
            service_fee_sat: 500,
            lsp_balance_sat: 10000,
            client_balance_sat: 5000,
            zero_conf: false,
            zero_reserve: false,
            client_node_id: Some("client123".to_string()),
            channel_expiry_weeks: 2,
            channel_expires_at: future_unix.to_string(),
            order_expires_at: future_unix.to_string(),
            channel: None,
            lsp_node: Some(ILspNode {
                alias: "test_node".to_string(),
                pubkey: "test_pubkey".to_string(),
                connection_strings: vec!["test_connection".to_string()],
                readonly: None,
            }),
            lnurl: None,
            payment: Some(IBtPayment {
                state: BtPaymentState::Created,
                state2: Some(BtPaymentState2::Created),
                paid_sat: 0,
                bolt11_invoice: Some(IBtBolt11Invoice {
                    request: "lnbc...".to_string(),
                    state: BtBolt11InvoiceState::Pending,
                    expires_at: future_unix.to_string(),
                    updated_at: now_unix.to_string(),
                }),
                onchain: Some(IBtOnchainTransactions {
                    address: "bc1...".to_string(),
                    confirmed_sat: 0,
                    required_confirmations: 3,
                    transactions: vec![],
                }),
                is_manually_paid: None,
                manual_refunds: None,
            }),
            coupon_code: None,
            source: None,
            discount: None,
            updated_at: now_unix.to_string(),
            created_at: now_unix.to_string(),
        };

        let mut test_order2 = test_order1.clone();
        test_order2.id = "test_order_2".to_string();
        test_order2.state = BtOrderState::Open;
        test_order2.state2 = Some(BtOrderState2::Executed);
        test_order2.fee_sat = 2000;

        let mut test_order3 = test_order1.clone();
        test_order3.id = "test_order_3".to_string();
        test_order3.state = BtOrderState::Closed;
        test_order3.state2 = Some(BtOrderState2::Paid);
        test_order3.fee_sat = 3000;

        // Insert test orders
        db.upsert_order(&test_order1).await.unwrap();
        db.upsert_order(&test_order2).await.unwrap();
        db.upsert_order(&test_order3).await.unwrap();

        // Test 1: Get all orders
        let all_orders = db.get_orders(None, None).await.unwrap();
        assert_eq!(all_orders.len(), 3, "Should retrieve all 3 orders");

        // Test 2: Get specific orders by ID
        let specific_orders = db
            .get_orders(
                Some(&vec![test_order1.id.clone(), test_order2.id.clone()]),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            specific_orders.len(),
            2,
            "Should retrieve 2 specific orders"
        );
        assert!(specific_orders.iter().any(|o| o.id == test_order1.id));
        assert!(specific_orders.iter().any(|o| o.id == test_order2.id));

        // Test 3: Filter by state
        let paid_orders = db
            .get_orders(None, Some(BtOrderState2::Paid))
            .await
            .unwrap();
        assert_eq!(paid_orders.len(), 1, "Should retrieve 1 paid order");
        assert_eq!(paid_orders[0].id, test_order3.id);

        // Test 4: Verify complex fields deserialization
        let order = &all_orders[0];
        assert!(!order
            .lsp_node
            .as_ref()
            .unwrap()
            .connection_strings
            .is_empty());
        assert_eq!(
            order.payment.as_ref().unwrap().state,
            test_order1.payment.as_ref().unwrap().state
        );
        assert_eq!(
            order
                .payment
                .as_ref()
                .unwrap()
                .bolt11_invoice
                .as_ref()
                .unwrap()
                .state,
            test_order1
                .payment
                .as_ref()
                .unwrap()
                .bolt11_invoice
                .as_ref()
                .unwrap()
                .state
        );

        // Test 5: Test with non-existent order IDs
        let non_existent = db
            .get_orders(Some(&vec!["non_existent_id".to_string()]), None)
            .await
            .unwrap();
        assert_eq!(
            non_existent.len(),
            0,
            "Should return empty vector for non-existent IDs"
        );

        // Test 6: Test with invalid state filter
        let executed_orders = db
            .get_orders(None, Some(BtOrderState2::Executed))
            .await
            .unwrap();
        assert_eq!(executed_orders.len(), 1, "Should retrieve 1 executed order");
        assert_eq!(executed_orders[0].id, test_order2.id);
    }

    #[tokio::test]
    async fn test_upsert_cjit_entry() {
        let db = BlocktankDB::new(":memory:", Some(STAGING_SERVER))
            .await
            .unwrap();

        // Get current timestamp in ISO 8601 format
        let now = chrono::Utc::now();
        let future = now + chrono::Duration::days(30);

        let test_entry = ICJitEntry {
            id: "test_cjit_1".to_string(),
            state: CJitStateEnum::Created,
            fee_sat: 1000,
            network_fee_sat: 500,
            service_fee_sat: 500,
            channel_size_sat: 100000,
            channel_expiry_weeks: 4,
            channel_open_error: None,
            node_id: "node123".to_string(),
            coupon_code: "TEST".to_string(),
            source: Some("test".to_string()),
            expires_at: future.to_rfc3339(),
            invoice: IBtBolt11Invoice {
                request: "lnbc...".to_string(),
                state: BtBolt11InvoiceState::Pending,
                expires_at: future.to_rfc3339(),
                updated_at: now.to_rfc3339(),
            },
            channel: None,
            lsp_node: ILspNode {
                alias: "test_node".to_string(),
                pubkey: "test_pubkey".to_string(),
                connection_strings: vec!["test_connection".to_string()],
                readonly: None,
            },
            discount: None,
            updated_at: now.to_rfc3339(),
            created_at: now.to_rfc3339(),
        };

        // Test initial insert
        let result = db.upsert_cjit_entry(&test_entry).await;
        assert!(
            result.is_ok(),
            "Failed to insert CJIT entry: {:?}",
            result.err()
        );

        // Verify the insert
        {
            let conn = db.conn.lock().await;
            let row = conn
                .query_row(
                    "SELECT id, state, fee_sat FROM cjit_entries WHERE id = ?1",
                    [&test_entry.id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, u64>(2)?,
                        ))
                    },
                )
                .unwrap();

            assert_eq!(row.0, test_entry.id);
            assert_eq!(row.1, format!("{:?}", test_entry.state));
            assert_eq!(row.2, test_entry.fee_sat);

            // Verify JSON serialization
            let lsp_node_json: String = conn
                .query_row(
                    "SELECT lsp_node_data FROM cjit_entries WHERE id = ?1",
                    [&test_entry.id],
                    |row| row.get(0),
                )
                .unwrap();

            let stored_lsp_node: ILspNode = serde_json::from_str(&lsp_node_json).unwrap();
            assert_eq!(stored_lsp_node.alias, test_entry.lsp_node.alias);
            assert_eq!(stored_lsp_node.pubkey, test_entry.lsp_node.pubkey);
        }

        // Test update
        let mut updated_entry = test_entry.clone();
        updated_entry.fee_sat = 2000;
        updated_entry.state = CJitStateEnum::Completed;
        updated_entry.updated_at = chrono::Utc::now().to_rfc3339();

        let result = db.upsert_cjit_entry(&updated_entry).await;
        assert!(
            result.is_ok(),
            "Failed to update CJIT entry: {:?}",
            result.err()
        );

        // Verify the update
        {
            let conn = db.conn.lock().await;
            let row = conn
                .query_row(
                    "SELECT state, fee_sat FROM cjit_entries WHERE id = ?1",
                    [&updated_entry.id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?)),
                )
                .unwrap();

            assert_eq!(row.0, format!("{:?}", updated_entry.state));
            assert_eq!(row.1, updated_entry.fee_sat);
        }
    }

    #[tokio::test]
    async fn test_upsert_cjit_entries() {
        let db = BlocktankDB::new(":memory:", Some(STAGING_SERVER))
            .await
            .unwrap();

        // Create multiple test CJIT entries
        let mut entries = Vec::new();
        for i in 1..=5 {
            let mut entry = create_test_cjit_entry(&format!("bulk_cjit_{}", i));
            entry.fee_sat = 1000 * i as u64;
            entry.channel_size_sat = 10000 * i as u64;
            entries.push(entry);
        }

        // Test bulk insert
        let result = db.upsert_cjit_entries(&entries).await;
        assert!(
            result.is_ok(),
            "Failed to bulk insert CJIT entries: {:?}",
            result.err()
        );

        // Verify all entries were inserted
        let stored_entries = db.get_cjit_entries(None, None).await.unwrap();
        assert_eq!(stored_entries.len(), 5, "Should have inserted 5 entries");

        // Verify each entry's data is correct
        for i in 1..=5 {
            let entry_id = format!("bulk_cjit_{}", i);
            let stored_entry = stored_entries
                .iter()
                .find(|e| e.id == entry_id)
                .expect(&format!("Entry {} not found", entry_id));

            assert_eq!(stored_entry.fee_sat, 1000 * i as u64);
            assert_eq!(stored_entry.channel_size_sat, 10000 * i as u64);
            assert_eq!(stored_entry.state, CJitStateEnum::Created);

            // Verify JSON fields are stored correctly
            assert_eq!(stored_entry.lsp_node.alias, "test_node");
            assert_eq!(stored_entry.invoice.state, BtBolt11InvoiceState::Pending);
        }

        // Test bulk update - modify some entries
        let mut updated_entries = entries.clone();
        updated_entries[0].fee_sat = 9999; // Update first entry
        updated_entries[1].state = CJitStateEnum::Completed; // Update second entry
        updated_entries[2].channel_size_sat = 99999; // Update third entry
        updated_entries[2].updated_at = chrono::Utc::now().to_rfc3339();

        // Bulk update
        let result = db.upsert_cjit_entries(&updated_entries).await;
        assert!(
            result.is_ok(),
            "Failed to bulk update CJIT entries: {:?}",
            result.err()
        );

        // Verify updates were applied
        let stored_entries_after = db.get_cjit_entries(None, None).await.unwrap();
        assert_eq!(stored_entries_after.len(), 5, "Should still have 5 entries");

        let updated_entry_1 = stored_entries_after
            .iter()
            .find(|e| e.id == "bulk_cjit_1")
            .expect("Entry 1 not found");
        assert_eq!(updated_entry_1.fee_sat, 9999);

        let updated_entry_2 = stored_entries_after
            .iter()
            .find(|e| e.id == "bulk_cjit_2")
            .expect("Entry 2 not found");
        assert_eq!(updated_entry_2.state, CJitStateEnum::Completed);

        let updated_entry_3 = stored_entries_after
            .iter()
            .find(|e| e.id == "bulk_cjit_3")
            .expect("Entry 3 not found");
        assert_eq!(updated_entry_3.channel_size_sat, 99999);

        // Verify other entries weren't affected
        let updated_entry_4 = stored_entries_after
            .iter()
            .find(|e| e.id == "bulk_cjit_4")
            .expect("Entry 4 not found");
        assert_eq!(updated_entry_4.fee_sat, 4000);
        assert_eq!(updated_entry_4.channel_size_sat, 40000);
    }

    #[tokio::test]
    async fn test_upsert_cjit_entries_empty() {
        let db = BlocktankDB::new(":memory:", Some(STAGING_SERVER))
            .await
            .unwrap();

        // Test with empty vector
        let result = db.upsert_cjit_entries(&[]).await;
        assert!(result.is_ok(), "Should handle empty vector gracefully");

        // Verify no entries were inserted
        let stored_entries = db.get_cjit_entries(None, None).await.unwrap();
        assert_eq!(stored_entries.len(), 0);
    }

    #[tokio::test]
    async fn test_get_cjit_entries() {
        let db = BlocktankDB::new(":memory:", Some(STAGING_SERVER))
            .await
            .unwrap();

        // Get current timestamp and future timestamp
        let now = chrono::Utc::now();
        let future = now + chrono::Duration::days(30);

        // Create multiple test entries with different states
        let test_entry1 = ICJitEntry {
            id: "test_cjit_1".to_string(),
            state: CJitStateEnum::Created,
            fee_sat: 1000,
            network_fee_sat: 500,
            service_fee_sat: 500,
            channel_size_sat: 100000,
            channel_expiry_weeks: 4,
            channel_open_error: None,
            node_id: "node123".to_string(),
            coupon_code: "TEST1".to_string(),
            source: Some("test".to_string()),
            expires_at: future.to_rfc3339(),
            invoice: IBtBolt11Invoice {
                request: "lnbc...".to_string(),
                state: BtBolt11InvoiceState::Pending,
                expires_at: future.to_rfc3339(),
                updated_at: now.to_rfc3339(),
            },
            channel: None,
            lsp_node: ILspNode {
                alias: "test_node".to_string(),
                pubkey: "test_pubkey".to_string(),
                connection_strings: vec!["test_connection".to_string()],
                readonly: None,
            },
            discount: None,
            updated_at: now.to_rfc3339(),
            created_at: now.to_rfc3339(),
        };

        let mut test_entry2 = test_entry1.clone();
        test_entry2.id = "test_cjit_2".to_string();
        test_entry2.state = CJitStateEnum::Completed;
        test_entry2.fee_sat = 2000;
        test_entry2.coupon_code = "TEST2".to_string();

        let mut test_entry3 = test_entry1.clone();
        test_entry3.id = "test_cjit_3".to_string();
        test_entry3.state = CJitStateEnum::Failed;
        test_entry3.fee_sat = 3000;
        test_entry3.coupon_code = "TEST3".to_string();

        // Insert test entries
        db.upsert_cjit_entry(&test_entry1).await.unwrap();
        db.upsert_cjit_entry(&test_entry2).await.unwrap();
        db.upsert_cjit_entry(&test_entry3).await.unwrap();

        // Test 1: Get all entries
        let all_entries = db.get_cjit_entries(None, None).await.unwrap();
        assert_eq!(all_entries.len(), 3, "Should retrieve all 3 entries");

        // Test 2: Get specific entries by ID
        let specific_entries = db
            .get_cjit_entries(
                Some(&vec![test_entry1.id.clone(), test_entry2.id.clone()]),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            specific_entries.len(),
            2,
            "Should retrieve 2 specific entries"
        );
        assert!(specific_entries.iter().any(|e| e.id == test_entry1.id));
        assert!(specific_entries.iter().any(|e| e.id == test_entry2.id));

        // Test 3: Filter by state
        let created_entries = db
            .get_cjit_entries(None, Some(CJitStateEnum::Created))
            .await
            .unwrap();
        assert_eq!(created_entries.len(), 1, "Should retrieve 1 created entry");
        assert_eq!(created_entries[0].id, test_entry1.id);

        // Test 4: Verify complex fields deserialization
        let entry = &all_entries[0];
        assert!(!entry.lsp_node.connection_strings.is_empty());
        assert_eq!(entry.invoice.state, test_entry1.invoice.state);

        // Test 5: Test with non-existent entry IDs
        let non_existent = db
            .get_cjit_entries(Some(&vec!["non_existent_id".to_string()]), None)
            .await
            .unwrap();
        assert_eq!(
            non_existent.len(),
            0,
            "Should return empty vector for non-existent IDs"
        );

        // Test 6: Test with completed state filter
        let completed_entries = db
            .get_cjit_entries(None, Some(CJitStateEnum::Completed))
            .await
            .unwrap();
        assert_eq!(
            completed_entries.len(),
            1,
            "Should retrieve 1 completed entry"
        );
        assert_eq!(completed_entries[0].id, test_entry2.id);

        // Test 7: Verify all fields are correctly loaded for a specific entry
        let specific_entry = &created_entries[0];
        assert_eq!(specific_entry.fee_sat, test_entry1.fee_sat);
        assert_eq!(specific_entry.network_fee_sat, test_entry1.network_fee_sat);
        assert_eq!(specific_entry.service_fee_sat, test_entry1.service_fee_sat);
        assert_eq!(
            specific_entry.channel_size_sat,
            test_entry1.channel_size_sat
        );
        assert_eq!(
            specific_entry.channel_expiry_weeks,
            test_entry1.channel_expiry_weeks
        );
        assert_eq!(specific_entry.node_id, test_entry1.node_id);
        assert_eq!(specific_entry.coupon_code, test_entry1.coupon_code);
        assert_eq!(specific_entry.source, test_entry1.source);
    }

    #[tokio::test]
    async fn test_wipe_all() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp directory");
        let db_path = format!("{}/test_blocktank.db", temp_dir.path().display());

        let db = BlocktankDB::new(&db_path, None)
            .await
            .expect("Failed to create BlocktankDB");

        // Insert various types of data
        let order1 = create_test_order("order_1");
        let order2 = create_test_order("order_2");
        db.upsert_order(&order1)
            .await
            .expect("Failed to insert order");
        db.upsert_order(&order2)
            .await
            .expect("Failed to insert order");

        let entry1 = create_test_cjit_entry("cjit_1");
        let entry2 = create_test_cjit_entry("cjit_2");
        db.upsert_cjit_entry(&entry1)
            .await
            .expect("Failed to insert entry");
        db.upsert_cjit_entry(&entry2)
            .await
            .expect("Failed to insert entry");

        let info = create_test_info();
        db.upsert_info(&info).await.expect("Failed to insert info");

        // Verify all data exists
        let orders = db
            .get_orders(None, None)
            .await
            .expect("Failed to get orders");
        assert_eq!(orders.len(), 2);
        let entries = db
            .get_cjit_entries(None, None)
            .await
            .expect("Failed to get entries");
        assert_eq!(entries.len(), 2);
        let info_check = db.get_info().await.expect("Failed to get info");
        assert!(info_check.is_some());

        // Wipe all data
        db.wipe_all().await.expect("Failed to wipe all");

        // Verify everything is deleted
        let orders_after = db
            .get_orders(None, None)
            .await
            .expect("Failed to get orders");
        assert_eq!(orders_after.len(), 0);
        let entries_after = db
            .get_cjit_entries(None, None)
            .await
            .expect("Failed to get entries");
        assert_eq!(entries_after.len(), 0);
        let info_after = db.get_info().await.expect("Failed to get info");
        assert!(info_after.is_none());

        // Verify we can still insert new data after wipe
        let new_order = create_test_order("new_order");
        db.upsert_order(&new_order)
            .await
            .expect("Failed to insert new order");
        let orders_new = db
            .get_orders(None, None)
            .await
            .expect("Failed to get orders");
        assert_eq!(orders_new.len(), 1);
    }

    // Helper function to create test orders
    fn create_test_order(id: &str) -> IBtOrder {
        let now = chrono::Utc::now();
        let future = now + chrono::Duration::days(7);

        IBtOrder {
            id: id.to_string(),
            state: BtOrderState::Created,
            state2: Some(BtOrderState2::Created),
            fee_sat: 1000,
            network_fee_sat: 500,
            service_fee_sat: 500,
            lsp_balance_sat: 100000,
            client_balance_sat: 50000,
            zero_conf: true,
            zero_reserve: false,
            client_node_id: Some("test_node_id".to_string()),
            channel_expiry_weeks: 4,
            channel_expires_at: future.to_rfc3339(),
            order_expires_at: future.to_rfc3339(),
            channel: None,
            lsp_node: Some(ILspNode {
                alias: "test_node".to_string(),
                pubkey: "test_pubkey".to_string(),
                connection_strings: vec!["test_connection".to_string()],
                readonly: None,
            }),
            lnurl: None,
            payment: Some(IBtPayment {
                state: BtPaymentState::Created,
                state2: Some(BtPaymentState2::Created),
                paid_sat: 0,
                bolt11_invoice: Some(IBtBolt11Invoice {
                    request: "lnbc...".to_string(),
                    state: BtBolt11InvoiceState::Pending,
                    expires_at: future.to_rfc3339(),
                    updated_at: now.to_rfc3339(),
                }),
                onchain: Some(IBtOnchainTransactions {
                    address: "bc1...".to_string(),
                    confirmed_sat: 0,
                    required_confirmations: 3,
                    transactions: vec![],
                }),
                is_manually_paid: None,
                manual_refunds: None,
            }),
            coupon_code: None,
            source: Some("test".to_string()),
            discount: None,
            updated_at: now.to_rfc3339(),
            created_at: now.to_rfc3339(),
        }
    }

    // Helper function to create test CJIT entries
    fn create_test_cjit_entry(id: &str) -> ICJitEntry {
        let now = chrono::Utc::now();
        let future = now + chrono::Duration::days(1);

        ICJitEntry {
            id: id.to_string(),
            state: CJitStateEnum::Created,
            fee_sat: 1000,
            network_fee_sat: 500,
            service_fee_sat: 500,
            channel_size_sat: 150000,
            channel_expiry_weeks: 4,
            channel_open_error: None,
            node_id: "test_node_id".to_string(),
            coupon_code: "test_coupon".to_string(),
            source: Some("test".to_string()),
            expires_at: future.to_rfc3339(),
            invoice: IBtBolt11Invoice {
                request: "lnbc...".to_string(),
                state: BtBolt11InvoiceState::Pending,
                expires_at: future.to_rfc3339(),
                updated_at: now.to_rfc3339(),
            },
            channel: None,
            lsp_node: ILspNode {
                alias: "test_node".to_string(),
                pubkey: "test_pubkey".to_string(),
                connection_strings: vec!["test_connection".to_string()],
                readonly: None,
            },
            discount: None,
            updated_at: now.to_rfc3339(),
            created_at: now.to_rfc3339(),
        }
    }

    // Helper function to create test fee rates
    fn create_test_info() -> IBtInfoOnchain {
        IBtInfoOnchain {
            network: BitcoinNetworkEnum::Mainnet,
            fee_rates: FeeRates {
                fast: 10,
                mid: 5,
                slow: 2,
            },
        }
    }
}
