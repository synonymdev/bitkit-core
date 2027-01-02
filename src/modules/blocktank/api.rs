use crate::http_body::read_body;
use crate::modules::blocktank::{BlocktankDB, BlocktankError};
use rust_blocktank_client::IBtInfoOnchain;
use serde::Deserialize;

/// The most read of an `/info` answer. The fee rates take about 100 bytes, but Blocktank's own
/// answer also lists its nodes, as many as it has.
const MAX_INFO_BYTES: usize = 4 * 1024 * 1024;

/// The part of the fee service's `/info` body Bitkit reads.
#[derive(Deserialize)]
struct InfoResponse {
    onchain: IBtInfoOnchain,
}

impl BlocktankDB {
    /// Fetches the on-chain fee rates from the fee service's `/info` and stores them.
    /// Any other fields in the response are ignored.
    pub async fn fetch_and_store_info(&self) -> Result<IBtInfoOnchain, BlocktankError> {
        let onchain =
            self.fetch_info()
                .await
                .map_err(|error_details| BlocktankError::DataError {
                    error_details: format!(
                        "Failed to fetch info from Blocktank: {}",
                        error_details
                    ),
                })?;

        self.upsert_info(&onchain).await?;
        Ok(onchain)
    }

    async fn fetch_info(&self) -> Result<IBtInfoOnchain, String> {
        let url = self
            .base_url
            .join("info")
            .map_err(|e| format!("Failed to build URL: {}", e))?;
        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| format!("Request failed: {}", e))?;
        let status = response.status();
        if !status.is_success() {
            // The apps match this prefix to fall back to saved fee rates on a 502 or 503,
            // so the status is reported even when the body can't be read.
            let body = read_body(response, MAX_INFO_BYTES)
                .await
                .unwrap_or_default();
            return Err(format!(
                "Request failed with status {}: {}",
                status,
                String::from_utf8_lossy(&body)
            ));
        }
        let body = read_body(response, MAX_INFO_BYTES)
            .await
            .map_err(|e| format!("Failed to read response: {}", e))?;
        let body = String::from_utf8_lossy(&body);
        serde_json::from_str::<InfoResponse>(&body)
            .map(|info| info.onchain)
            .map_err(|e| format!("Failed to decode response: {}. Response: {}", e, body))
    }
}
