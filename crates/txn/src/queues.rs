//! Leases on queue messages that receive queries handed out (Cloud Spanner's behaviour; the
//! emulator keeps leases per stream only). The SQL engine decides who gets a message; this only
//! keeps the state, per database, outside its versions: a lease is not data.

use std::collections::HashMap;

use spanbolt_storage::Timestamp;

/// A message out on lease.
#[derive(Debug, Clone)]
pub struct Lease {
    pub token: String,
    /// When the lease ends (`SpannerLeaseExpirationTimestamp`).
    pub expires: Timestamp,
}

/// The database's leases, keyed by queue (lowercase name) and message (its key and delivery
/// time, so a message sent again under the same key is a new one).
#[derive(Debug, Default)]
pub struct QueueLeases {
    pub leases: HashMap<(String, String), Lease>,
    /// Tokens handed out so far.
    pub issued: u64,
}
