use crate::modules::blocktank::{BlocktankDB, BlocktankError};
use rust_blocktank_client::IBtInfoOnchain;
use serde::Deserialize;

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
            let body = response.text().await.unwrap_or_default();
            return Err(format!("Request failed with status {}: {}", status, body));
        }
        let body = response
            .text()
            .await
            .map_err(|e| format!("Failed to read response: {}", e))?;
        serde_json::from_str::<InfoResponse>(&body)
            .map(|info| info.onchain)
            .map_err(|e| format!("Failed to decode response: {}. Response: {}", e, body))
    }
}
