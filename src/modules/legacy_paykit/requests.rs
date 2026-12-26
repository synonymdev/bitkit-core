//! The payment requests of one direction, by the counterparty and their ID.
use std::collections::HashMap;

use serde::Deserialize;

use super::archive::Request;

#[derive(Deserialize)]
struct Id {
    payment_request_id: String,
}

/// `None` stands for a request that came in two versions.
type Versions<'a> = HashMap<String, Option<&'a str>>;

pub(super) struct Requests<'a>(HashMap<&'a str, Versions<'a>>);

impl<'a> Requests<'a> {
    pub fn new(messages: Vec<Request<'a>>) -> Self {
        let mut requests: HashMap<_, Versions> = HashMap::new();
        for Request { peer, json } in messages {
            let Ok(Id { payment_request_id }) = serde_json::from_str(json) else {
                continue;
            };
            requests
                .entry(peer)
                .or_default()
                .entry(payment_request_id)
                // A peer sends a request again as it was until it is confirmed.
                .and_modify(|first| *first = first.filter(|first| *first == json))
                .or_insert(Some(json));
        }
        Self(requests)
    }

    /// The request, unless there are two versions of it.
    pub fn get(&self, peer: &str, id: &str) -> Option<&'a str> {
        *self.0.get(peer)?.get(id)?
    }
}
