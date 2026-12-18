//! Bounded cache of completed request responses (tombstones) so transport-level
//! retries replay the recorded terminal outcome without re-executing
//! application side effects.

use std::collections::VecDeque;

use crate::message::Envelope;

use super::RequestKey;

const MAX_COMPLETED_CACHE_ENTRIES: usize = 256;
const MAX_COMPLETED_CACHE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug)]
struct CompletedResponse {
    key: RequestKey,
    response: Envelope,
    wire_bytes: usize,
}

#[derive(Debug, Default)]
pub(super) struct CompletedCache {
    queue: VecDeque<CompletedResponse>,
    total_bytes: usize,
}

impl CompletedCache {
    pub(super) fn remember(&mut self, key: RequestKey, response: Envelope) {
        let wire_bytes = serde_json::to_vec(&response)
            .map(|bytes| bytes.len())
            .unwrap_or(0);
        // Oversized responses would dominate the budget; skip caching them
        // rather than evicting everything else.
        if wire_bytes > MAX_COMPLETED_CACHE_BYTES {
            return;
        }
        while self.total_bytes + wire_bytes > MAX_COMPLETED_CACHE_BYTES
            || self.queue.len() >= MAX_COMPLETED_CACHE_ENTRIES
        {
            let Some(evicted) = self.queue.pop_front() else {
                break;
            };
            self.total_bytes -= evicted.wire_bytes;
        }
        self.total_bytes += wire_bytes;
        self.queue.push_back(CompletedResponse {
            key,
            response,
            wire_bytes,
        });
    }

    pub(super) fn replay(&self, key: &RequestKey) -> Option<Envelope> {
        self.queue
            .iter()
            .find(|entry| &entry.key == key)
            .map(|entry| entry.response.clone())
    }
}
