# Activity Module

The Activity module is responsible for storing and managing transaction/activity history for both Bitcoin and Lightning Network payments.

## Features
- Activity Tracking
  - Bitcoin & Lightning Network transactions
    - [`OnchainActivity`](#onchainactivity-fields): On-chain Bitcoin transactions
    - [`LightningActivity`](#lightningactivity-fields): Lightning Network transactions
- Tags
  - Add or remove tags from activities and filter activities by tags.
- Pre-activity metadata
  - Store pending metadata before an activity exists, scoped by wallet.

## Available Methods

```rust
// Apply the events of an OnchainWallet (list_pending_events) to the on-chain activities
// of a wallet, in order and in one transaction. Returns the ids of the activities it created.
fn apply_onchain_wallet_events(
  wallet_id: String,
  events: Vec<OnchainWalletEvent>
) -> Result<Vec<String>, ActivityError>

// Initialize the database with a specified path
fn init_db(base_path: String) -> Result<String, DbError>

// Get the default wallet ID for the built-in Bitkit wallet
fn get_default_wallet_id() -> String

// Get activities with optional wallet, filter, tx_type, tags, search, min_date, max_date, limit, and sort direction
fn get_activities(
  wallet_id: Option<String>,
  filter: Option<ActivityFilter>,
  tx_type: Option<PaymentType>,
  tags: Option<Vec<String>>,
  search: Option<String>,
  min_date: Option<u64>,
  max_date: Option<u64>,
  limit: Option<u32>,
  sort_direction: Option<SortDirection>
) -> Result<Vec<Activity>, ActivityError>

// Get activities by tag with optional wallet, limit, and sort direction
fn get_activities_by_tag(
  wallet_id: Option<String>,
  tag: String,
  limit: Option<u32>,
  sort_direction: Option<SortDirection>
) -> Result<Vec<Activity>, ActivityError>

// Insert a new activity
fn insert_activity(activity: Activity) -> Result<(), ActivityError>

// Update an existing activity
fn update_activity(activity_id: String, activity: Activity) -> Result<(), ActivityError>

// Insert or update an activity
fn upsert_activity(activity: Activity) -> Result<(), ActivityError>

// Record a successful RBF result atomically (does not broadcast a transaction)
fn record_rbf_boost(
  wallet_id: String,
  original_activity_id: String,
  replacement_tx_id: String,
  fee_rate: u64
) -> Result<(), ActivityError>

// Merge a sync/event snapshot without replacing a known rate for the same wallet and txid
fn upsert_onchain_activity_preserving_fee_rate(activity: OnchainActivity) -> Result<(), ActivityError>

// Get a specific activity by wallet ID and activity ID
fn get_activity_by_id(wallet_id: String, activity_id: String) -> Result<Option<Activity>, ActivityError>

// Get a specific onchain activity by wallet ID and transaction ID
fn get_activity_by_tx_id(wallet_id: String, tx_id: String) -> Result<Option<OnchainActivity>, ActivityError>

// Delete an activity by wallet ID and activity ID
fn delete_activity_by_id(wallet_id: String, activity_id: String) -> Result<bool, ActivityError>

// Delete all activity data for a wallet
fn delete_activities_by_wallet_id(wallet_id: String) -> Result<u32, ActivityError>

// Mark an activity as seen
fn mark_activity_as_seen(wallet_id: String, activity_id: String, seen_at: u64) -> Result<(), ActivityError>

// Tag management
fn add_tags(wallet_id: String, activity_id: String, tags: Vec<String>) -> Result<(), ActivityError>
fn remove_tags(wallet_id: String, activity_id: String, tags: Vec<String>) -> Result<(), ActivityError>
fn get_tags(wallet_id: String, activity_id: String) -> Result<Vec<String>, ActivityError>
fn get_all_unique_tags() -> Result<Vec<String>, ActivityError>
fn get_all_activities_tags() -> Result<Vec<ActivityTags>, ActivityError>
// Wallet-scoped tag read; `None` returns every wallet scope
fn get_activities_tags(wallet_id: Option<String>) -> Result<Vec<ActivityTags>, ActivityError>

// Pre-activity metadata
fn add_pre_activity_metadata(pre_activity_metadata: PreActivityMetadata) -> Result<(), ActivityError>
fn add_pre_activity_metadata_tags(wallet_id: String, payment_id: String, tags: Vec<String>) -> Result<(), ActivityError>
fn remove_pre_activity_metadata_tags(wallet_id: String, payment_id: String, tags: Vec<String>) -> Result<(), ActivityError>
fn reset_pre_activity_metadata_tags(wallet_id: String, payment_id: String) -> Result<(), ActivityError>
fn delete_pre_activity_metadata(wallet_id: String, payment_id: String) -> Result<(), ActivityError>
fn upsert_pre_activity_metadata(pre_activity_metadata: Vec<PreActivityMetadata>) -> Result<(), ActivityError>
fn get_pre_activity_metadata(
  wallet_id: String,
  search_key: String,
  search_by_address: bool
) -> Result<Option<PreActivityMetadata>, ActivityError>
fn get_all_pre_activity_metadata() -> Result<Vec<PreActivityMetadata>, ActivityError>
// Wallet-scoped metadata read; `None` returns every wallet scope
fn get_pre_activity_metadata_list(wallet_id: Option<String>) -> Result<Vec<PreActivityMetadata>, ActivityError>

// Transaction details
fn upsert_transaction_details(details_list: Vec<TransactionDetails>) -> Result<(), ActivityError>
fn get_transaction_details(wallet_id: String, tx_id: String) -> Result<Option<TransactionDetails>, ActivityError>
fn get_all_transaction_details() -> Result<Vec<TransactionDetails>, ActivityError>
fn delete_transaction_details(wallet_id: String, tx_id: String) -> Result<bool, ActivityError>
fn wipe_all_transaction_details() -> Result<(), ActivityError>

// Database wipe
fn activity_wipe_all() -> Result<(), ActivityError>
```

### On-chain wallet events

`apply_onchain_wallet_events` is the one write an app needs for the events of
`OnchainWallet`. Applying an event again changes nothing more, so call it, then
`acknowledge_events`, and repeat both after a crash between the two.

- An activity is found by its txid, whatever its id. A new one has the txid as its id and
  takes the pre-activity metadata of its address or txid, as `upsert_onchain_activities`
  does.
- `Received` and `Confirmed` store the transaction details and create or update the
  activity. `value` and `fee` are what ldk-node's payments gave: a payment's value is
  what left the wallet less the fee (0 for a payment to an own address or a CPFP child),
  an incoming one's is what arrived, and an unknown fee is 0. `Confirmed` sets
  `confirmed`, `confirm_timestamp` (the block's time) and `does_exist`. `Received` sets
  `does_exist` and clears the confirmation: the transaction is unconfirmed.
- An existing activity keeps its id, contact, tags, transfer flag, channel id, transfer
  txid, seen time, boost list, timestamp (lowered to the block time when that is
  earlier), an address other than `Loading...`, a fee rate above 0 and a value larger
  than the event's. So the activity of a channel open or close keeps what the app stored.
  One value is lowered: the one stored for a payment while its fee was unknown, once the
  fee is known.
- `Replaced` sets the old activity's `does_exist` and `is_boosted` to false. Each
  replacement that has an activity and does not list the old txid in `boost_tx_ids` gets
  it there, `is_boosted`, the old contact when it has none, and the old tags. This happens
  once, so tags the user removes afterwards stay removed.
- `Reorged` clears `confirmed` and `confirm_timestamp`. `Evicted` clears `does_exist`.
- React Native stored a CPFP as one activity with the parent's txid as its id and the
  child's as its txid. That activity follows the child's events. The parent's events find
  the id taken by another transaction, make no activity and change none, as on iOS today.
  An incoming payment boosted that way stays incoming.
- A payment to somebody else stays a payment, with its value, its address and the details
  stored for it, when its address type or account was turned off before the event. The event
  then counts only what the app still sees, which is the change.
- Only a database error or a blank wallet id fails the call. Nothing an activity or an
  event holds does, so a batch does not fail for good. A row of pre-activity metadata that
  cannot be read counts as a database error; core does not write one.
- Call it from one place at a time and with the events in the order they were read. A
  single old event applied after a later one can undo it.
- It returns the ids of the activities it created. Whether to announce one is the event's
  `own` and `history` flags.

### RBF fee rates and linkage

`record_rbf_boost` stores the selected fee rate only for the replacement txid. It
marks a still-pending original as boosted but leaves that transaction's own fee
and fee rate unchanged, so its history remains accurate if the original confirms.

For outgoing RBF transactions, `boost_tx_ids` on the replacement lists the original
transactions it replaces. This is not a bidirectional link: consumers populate it
from replacement events, and `record_rbf_boost` does not append the replacement
txid to the original's list.

`upsert_onchain_activity_preserving_fee_rate` preserves the stored rate for the
same wallet and txid while merging the snapshot's other fields. The caller must
supply the absolute `fee` for that txid, not the fee of a different transaction in
the RBF chain. A stale or fallback snapshot rate does not overwrite the recorded
rate; explicit corrections still use the generic update/upsert APIs.

## Usage Examples

### iOS (Swift)
```swift
import BitkitCore

func manageActivities() {
    do {
        // Initialize database
        try initDb(basePath: "/path/to/data")  // Creates /path/to/data/activity.db
        
        // Create and store an onchain activity
        let onchainActivity = OnchainActivity(
            walletId: "bitkit",
            id: "tx123",
            txType: .sent,
            txId: "abc123",
            value: 50000,
            fee: 500,
            feeRate: 1,
            address: "bc1q...",
            confirmed: true,
            timestamp: 1234567890,
            isBoosted: false,
            boostTxIds: [],
            isTransfer: false,
            doesExist: true,
            confirmTimestamp: 1234568890,
            channelId: nil,
            transferTxId: nil,
            contact: nil,
            createdAt: nil,
            updatedAt: nil,
            seenAt: nil
        )
        
        // Wrap in Activity enum and insert
        let activity = Activity.onchain(onchainActivity)
        try insertActivity(activity: activity)
        
        // Retrieve activities with advanced filtering
        let filteredActivities = try getActivities(
            walletId: "bitkit",
            filter: .all,
            txType: .sent,
            tags: ["coffee", "food"],
            search: "bc1q",
            minDate: 1234567890,
            maxDate: 1234667890,
            limit: 10,
            sortDirection: .desc
        )
        
        // Simple query (all parameters are optional)
        let simpleQuery = try getActivities(
            walletId: nil,
            filter: .all,
            txType: nil,
            tags: nil,
            search: nil,
            minDate: nil,
            maxDate: nil,
            limit: 10,
            sortDirection: .desc
        )
        
        // Get specific activity
        if let foundActivity = try getActivityById(walletId: "bitkit", activityId: "tx123") {
            switch foundActivity {
            case .onchain(let onchain):
                print("Found onchain activity: \(onchain.txId)")
            case .lightning(let lightning):
                print("Found lightning activity: \(lightning.preimage ?? "")")
            }
        }
        
        // Update activity
        let updatedActivity = Activity.onchain(onchainActivity)
        try updateActivity(activityId: "tx123", activity: updatedActivity)
        
        // Tag operations
        try addTags(walletId: "bitkit", activityId: "tx123", tags: ["payment", "coffee"])
        let tags = try getTags(walletId: "bitkit", activityId: "tx123")
        let taggedActivities = try getActivitiesByTag(
            walletId: "bitkit",
            tag: "coffee",
            limit: 5,
            sortDirection: .desc
        )
        
        // Get all unique tags
        let allUniqueTags = try getAllUniqueTags()  // ["coffee", "food", "payment"]
        
        try removeTags(walletId: "bitkit", activityId: "tx123", tags: ["payment"])
        
        // Delete activity
        let deleted = try deleteActivityById(walletId: "bitkit", activityId: "tx123")

        // Wipe all activity data (use with caution!)
        try activityWipeAll()

    } catch {
        print("Error: \(error)")
    }
}
```

### Android (Kotlin)
```kotlin
import com.synonym.bitkitcore.*

fun manageActivities() {
    try {
        // Initialize database
        initDb("/path/to/data")  // Creates /path/to/data/activity.db
        
        // Create and store a lightning activity
        val lightningActivity = LightningActivity(
            walletId = "bitkit",
            id = "ln456",
            txType = PaymentType.RECEIVED,
            status = PaymentState.SUCCEEDED,
            value = 10000uL,
            fee = 1uL,
            invoice = "lnbc...",
            message = "Payment for coffee",
            timestamp = 1234567890uL,
            preimage = "def456",
            contact = null,
            createdAt = null,
            updatedAt = null,
            seenAt = null
        )

        // Wrap in Activity enum and insert
        val activity = Activity.Lightning(lightningActivity)
        insertActivity(activity)
        
        // Retrieve activities with advanced filtering
        val filteredActivities = getActivities(
            walletId = "bitkit",
            filter = ActivityFilter.ALL,
            txType = PaymentType.SENT,
            tags = listOf("coffee", "food"),
            search = "bc1q",
            minDate = 1234567890uL,
            maxDate = 1234667890uL,
            limit = 20u,
            sortDirection = SortDirection.DESC
        )
        
        // Simple query (all parameters are optional)
        val simpleQuery = getActivities(
            walletId = null,
            filter = ActivityFilter.ALL,
            txType = null,
            tags = null,
            search = null,
            minDate = null,
            maxDate = null,
            limit = 20u,
            sortDirection = SortDirection.DESC
        )
        
        // Filter by specific criteria
        val sentPayments = getActivities(
            walletId = "bitkit",
            filter = ActivityFilter.ALL,
            txType = PaymentType.SENT,
            tags = null,
            search = null,
            minDate = null,
            maxDate = null,
            limit = 20u,
            sortDirection = SortDirection.DESC
        )
        
        val recentLightning = getActivities(
            walletId = "bitkit",
            filter = ActivityFilter.LIGHTNING,
            txType = null,
            tags = null,
            search = null,
            minDate = ((System.currentTimeMillis() / 1000) - 86400).toULong(),
            maxDate = null,
            limit = 20u,
            sortDirection = SortDirection.DESC
        )
        
        val taggedPayments = getActivities(
            walletId = "bitkit",
            filter = ActivityFilter.ALL,
            txType = null,
            tags = listOf("coffee"),
            search = null,
            minDate = null,
            maxDate = null,
            limit = 20u,
            sortDirection = SortDirection.DESC
        )
        
        // Get specific activity
        getActivityById(walletId = "bitkit", activityId = "ln456")?.let { foundActivity ->
            when (foundActivity) {
                is Activity.Onchain -> println("Found onchain activity: ${foundActivity.v1.txId}")
                is Activity.Lightning -> println("Found lightning activity: ${foundActivity.v1.preimage}")
            }
        }
        
        // Update activity
        val updatedActivity = Activity.Lightning(lightningActivity)
        updateActivity(activityId = "ln456", activity = updatedActivity)
        
        // Tag operations
        addTags(walletId = "bitkit", activityId = "ln456", tags = listOf("income", "coffee"))
        val tags = getTags(walletId = "bitkit", activityId = "ln456")
        val taggedActivities = getActivitiesByTag(
            walletId = "bitkit",
            tag = "coffee",
            limit = 5u,
            sortDirection = SortDirection.DESC
        )
        
        // Get all unique tags
        val allUniqueTags = getAllUniqueTags()  // ["coffee", "food", "payment"]

        removeTags(walletId = "bitkit", activityId = "ln456", tags = listOf("income"))
        
        // Delete activity
        val deleted = deleteActivityById(walletId = "bitkit", activityId = "ln456")

        // Wipe all activity data (use with caution!)
        activityWipeAll()

    } catch (e: Exception) {
        println("Error: $e")
    }
}
```

### Python
```python
import time
from bitkitcore import *

try:
    # Initialize database
    init_db("/path/to/data")  # Creates /path/to/data/activity.db
    
    # Create and store an onchain activity
    onchain_activity = OnchainActivity(
        wallet_id="bitkit",
        id="tx123",
        tx_type=PaymentType.SENT,
        tx_id="abc123",
        value=50000,
        fee=500,
        fee_rate=1,
        address="bc1q...",
        confirmed=True,
        timestamp=1234567890,
        is_boosted=False,
        boost_tx_ids=[],
        is_transfer=False,
        does_exist=True,
        confirm_timestamp=1234568890,
        channel_id=None,
        transfer_tx_id=None,
        contact=None,
        created_at=None,
        updated_at=None,
        seen_at=None
    )

    # Wrap in Activity enum and insert
    activity = Activity.ONCHAIN(onchain_activity)
    insert_activity(activity)
    
    # Retrieve activities with advanced filtering
    filtered_activities = get_activities(
        wallet_id="bitkit",
        filter=ActivityFilter.ALL,
        tx_type=PaymentType.SENT,
        tags=["coffee", "food"],
        search="bc1q",
        min_date=1234567890,
        max_date=1234667890,
        limit=10,
        sort_direction=SortDirection.DESC
    )
    
    # Simple query (all parameters are optional)
    simple_query = get_activities(
        wallet_id=None,
        filter=ActivityFilter.ALL,
        tx_type=None,
        tags=None,
        search=None,
        min_date=None,
        max_date=None,
        limit=10,
        sort_direction=SortDirection.DESC
    )
    
    # Filter by specific criteria
    sent_payments = get_activities(
        wallet_id="bitkit",
        filter=ActivityFilter.ALL,
        tx_type=PaymentType.SENT,
        tags=None,
        search=None,
        min_date=None,
        max_date=None,
        limit=10,
        sort_direction=SortDirection.DESC
    )
    
    recent_lightning = get_activities(
        wallet_id="bitkit",
        filter=ActivityFilter.LIGHTNING,
        tx_type=None,
        tags=None,
        search=None,
        min_date=int(time.time()) - 86400,  # Last 24 hours
        max_date=None,
        limit=10,
        sort_direction=SortDirection.DESC
    )
    
    tagged_payments = get_activities(
        wallet_id="bitkit",
        filter=ActivityFilter.ALL,
        tx_type=None,
        tags=["coffee"],
        search=None,
        min_date=None,
        max_date=None,
        limit=10,
        sort_direction=SortDirection.DESC
    )
    
    # Get specific activity
    if found_activity := get_activity_by_id("bitkit", "tx123"):
        if isinstance(found_activity, Activity.ONCHAIN):
            print(f"Found onchain activity: {found_activity[0].tx_id}")
        elif isinstance(found_activity, Activity.LIGHTNING):
            print(f"Found lightning activity: {found_activity[0].preimage}")
            
    # Update activity
    updated_activity = Activity.ONCHAIN(onchain_activity)
    update_activity(activity_id="tx123", activity=updated_activity)
    
    # Tag operations
    add_tags("bitkit", "tx123", ["payment", "coffee"])
    tags = get_tags("bitkit", "tx123")
    tagged_activities = get_activities_by_tag(
        wallet_id="bitkit",
        tag="coffee",
        limit=5,
        sort_direction=SortDirection.DESC
    )
    
    # Get all unique tags with optional sorting
    all_unique_tags = get_all_unique_tags()  # ["coffee", "food", "payment"]
    
    remove_tags("bitkit", "tx123", ["payment"])

    # Delete activity
    deleted = delete_activity_by_id("bitkit", "tx123")

    # Wipe all activity data (use with caution!)
    activity_wipe_all()

except Exception as e:
    print(f"Error: {e}")
```

## Supported Types

### ActivityType:
- `Onchain`: On-chain Bitcoin transactions
- `Lightning`: Lightning Network transactions
  
### PaymentType
- `Sent`: Outgoing payments
- `Received`: Incoming payments

### PaymentState
- `Pending`: Payment is in progress
- `Succeeded`: Payment completed successfully
- `Failed`: Payment failed

### OnchainActivity Fields
- `wallet_id`: String - Wallet identifier
- `id`: String - Unique identifier
- `tx_type`: PaymentType - Type of transaction (Sent/Received)
- `tx_id`: String - Transaction ID
- `value`: u64 - Amount in satoshis
- `fee`: u64 - Transaction fee in satoshis
- `fee_rate`: u64 - Fee rate in sat/vB
- `address`: String - Bitcoin address
- `confirmed`: bool - Confirmation status
- `timestamp`: u64 - Transaction timestamp in seconds since epoch
- `is_boosted`: bool - RBF status
- `boost_tx_ids`: Vec<String> - List of boost transaction IDs for boosted transactions (empty if not boosted)
- `is_transfer`: bool - Internal transfer flag
- `does_exist`: bool - Transaction existence flag
- `confirm_timestamp`: Option<u64> - Confirmation timestamp (optional)
- `channel_id`: Option<String> - Associated channel ID (optional)
- `transfer_tx_id`: Option<String> - Related transfer transaction ID (optional)
- `created_at`: Option<u64> - Creation timestamp (optional)
- `updated_at`: Option<u64> - Last update timestamp (optional)

### LightningActivity Fields
- `wallet_id`: String - Wallet identifier
- `id`: String - Unique identifier
- `tx_type`: PaymentType - Type of transaction (Sent/Received)
- `status`: PaymentState - Payment state (Pending/Succeeded/Failed)
- `value`: u64 - Amount in satoshis
- `fee`: Option<u64> - Payment fee in satoshis (optional)
- `invoice`: String - Lightning invoice
- `message`: String - Payment message
- `timestamp`: u64 - Transaction timestamp in seconds since epoch
- `preimage`: Option<String> - Payment preimage (optional)
- `created_at`: Option<u64> - Creation timestamp (optional)
- `updated_at`: Option<u64> - Last update timestamp (optional)

### PreActivityMetadata Fields
- `wallet_id`: String - Wallet identifier
- `payment_id`: String - Pending payment identifier
- `tags`: Vec<String> - Tags to attach when the activity is created
- `payment_hash`: Option<String> - Lightning payment hash (optional)
- `tx_id`: Option<String> - On-chain transaction ID (optional)
- `address`: Option<String> - Bitcoin address used for lookup (optional)
- `is_receive`: bool - Whether this metadata is for a receive flow
- `fee_rate`: u64 - Fee rate to apply when transferred
- `is_transfer`: bool - Internal transfer flag to apply when transferred
- `channel_id`: Option<String> - Associated channel ID (optional)
- `created_at`: u64 - Creation timestamp

## Activity Types and Data Structures

### Activity Filters
```rust
pub enum ActivityFilter {
    All,        // Get all activities
    Lightning,  // Get only lightning activities
    Onchain,    // Get only onchain activities
}
```
```rust
pub enum SortDirection {
    Asc,     // Sort in ascending order
    Desc,    // Sort in descending order
}
```
Note: When no sort direction is specified (sort_direction = None), activities are returned in
descending order (newest first) by default.

## Error Handling

The module uses the `ActivityError` enum which includes:
- `InitializationError`: Database setup and initialization failures
- `ConnectionError`: Database connection issues
- `DataError`: Issues with data format or constraints
- `InsertError`: Failures during insert operations
- `RetrievalError`: Failures during data retrieval
- `UpdateError`: Failures during update operations
