use crate::client::{NangoClient, append_query, check_response, parse_response};
use crate::common_derives;

common_derives! {
    pub struct StartSyncRequest {
        pub provider_config_key: String,
        pub syncs: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub connection_id: Option<String>,
    }
}

common_derives! {
    pub struct PauseSyncRequest {
        pub provider_config_key: String,
        pub syncs: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub connection_id: Option<String>,
    }
}

common_derives! {
    pub struct SyncStatusParams {
        #[serde(skip)]
        pub provider_config_key: String,
        #[serde(skip)]
        pub syncs: String,
        #[serde(skip)]
        pub connection_id: Option<String>,
    }
}

common_derives! {
    pub struct SyncStatusResponse {
        pub syncs: Vec<SyncStatus>,
    }
}

common_derives! {
    pub struct SyncStatus {
        pub id: String,
        pub name: String,
        pub status: String,
        pub r#type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub frequency: Option<String>,
        #[serde(rename = "finishedAt")]
        #[serde(skip_serializing_if = "Option::is_none")]
        pub finished_at: Option<String>,
        #[serde(rename = "nextScheduledSyncAt")]
        #[serde(skip_serializing_if = "Option::is_none")]
        pub next_scheduled_sync_at: Option<String>,
        #[serde(rename = "latestResult")]
        #[serde(skip_serializing_if = "Option::is_none")]
        pub latest_result: Option<serde_json::Value>,
    }
}

impl NangoClient {
    pub async fn start_sync(&self, req: StartSyncRequest) -> Result<(), crate::Error> {
        let mut url = self.api_base.clone();
        url.set_path("/sync/start");

        let response = self.client.post(url).json(&req).send().await?;
        check_response(response).await?;
        Ok(())
    }

    pub async fn pause_sync(&self, req: PauseSyncRequest) -> Result<(), crate::Error> {
        let mut url = self.api_base.clone();
        url.set_path("/sync/pause");

        let response = self.client.post(url).json(&req).send().await?;
        check_response(response).await?;
        Ok(())
    }

    pub async fn sync_status(
        &self,
        params: SyncStatusParams,
    ) -> Result<SyncStatusResponse, crate::Error> {
        let mut url = self.api_base.clone();
        url.set_path("/sync/status");

        append_query(&mut url, "provider_config_key", &params.provider_config_key);
        append_query(&mut url, "syncs", &params.syncs);
        if let Some(ref v) = params.connection_id {
            append_query(&mut url, "connection_id", v);
        }

        let response = self.client.get(url).send().await?;
        parse_response(response).await
    }
}
