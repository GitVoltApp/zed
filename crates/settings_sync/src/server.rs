use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use client::Client;
use cloud_api_client::{
    ClientApiError, GetSyncedSettingsResponse, GetSyncedSettingsRevisionResponse,
    JoinSyncedSettingsGroupBody, ListSyncedSettingsHistoryResponse, SyncedSettingsErasureScope,
    SyncedSettingsHost, UpdateSyncedSettingsBody, UpdateSyncedSettingsHostBody,
    UpdateSyncedSettingsResult,
};
use futures::stream::BoxStream;
use http_client::StatusCode;
use serde::Deserialize;

#[cfg(test)]
pub use fake::{FAKE_ACCOUNT_ID, FakeRequest};
#[cfg(any(test, feature = "test-support"))]
pub use fake::{FakeSettingsSyncBackend, FakeSettingsSyncServer};

#[derive(Debug, thiserror::Error)]
#[error("Zed Cloud does not serve settings sync for this account")]
pub struct SyncNotImplementedError;

#[async_trait]
pub trait SettingsSyncServer: Send + Sync {
    fn account_id(&self) -> Option<u32>;
    fn system_id(&self) -> Option<String>;
    fn is_websocket_connected(&self) -> bool {
        true
    }
    fn websocket_status_updates(&self) -> Option<BoxStream<'static, bool>> {
        None
    }
    async fn fetch(
        &self,
        account_id: u32,
        kind: &str,
        check_version: Option<u64>,
    ) -> Result<GetSyncedSettingsResponse>;
    async fn push(
        &self,
        account_id: u32,
        body: UpdateSyncedSettingsBody,
    ) -> Result<UpdateSyncedSettingsResult>;
    async fn list_hosts(&self, account_id: u32) -> Result<Vec<SyncedSettingsHost>>;
    async fn join_group(
        &self,
        account_id: u32,
        body: JoinSyncedSettingsGroupBody,
    ) -> Result<SyncedSettingsHost>;
    async fn update_host(
        &self,
        account_id: u32,
        host_system_id: &str,
        body: UpdateSyncedSettingsHostBody,
    ) -> Result<SyncedSettingsHost>;
    async fn delete_host(
        &self,
        account_id: u32,
        host_system_id: &str,
        expected_device_id: &str,
        expected_current_group_id: &str,
    ) -> Result<()>;
    async fn list_history(
        &self,
        account_id: u32,
        kind: &str,
        limit: u32,
    ) -> Result<ListSyncedSettingsHistoryResponse>;
    async fn get_revision(
        &self,
        account_id: u32,
        kind: &str,
        version: u64,
    ) -> Result<GetSyncedSettingsRevisionResponse>;
    async fn erase(
        &self,
        account_id: u32,
        scope: SyncedSettingsErasureScope,
        expected_group_id: Option<String>,
    ) -> Result<()>;

    fn is_ready(&self) -> bool {
        self.account_id().is_some() && self.system_id().is_some()
    }
}

pub struct CloudSettingsSyncServer {
    client: Arc<Client>,
}

impl CloudSettingsSyncServer {
    pub fn new(client: Arc<Client>) -> Self {
        Self { client }
    }
}

#[async_trait]
impl SettingsSyncServer for CloudSettingsSyncServer {
    fn account_id(&self) -> Option<u32> {
        self.client.cloud_client().user_id()
    }

    fn system_id(&self) -> Option<String> {
        self.client
            .telemetry()
            .system_id()
            .map(|system_id| system_id.to_string())
    }

    fn is_websocket_connected(&self) -> bool {
        self.client.is_cloud_websocket_connected()
    }

    fn websocket_status_updates(&self) -> Option<BoxStream<'static, bool>> {
        Some(Box::pin(self.client.cloud_websocket_connected()))
    }

    async fn fetch(
        &self,
        account_id: u32,
        kind: &str,
        check_version: Option<u64>,
    ) -> Result<GetSyncedSettingsResponse> {
        self.client
            .cloud_client()
            .get_synced_settings(account_id, self.system_id(), kind, check_version)
            .await
            .map_err(map_server_error)
    }

    async fn push(
        &self,
        account_id: u32,
        body: UpdateSyncedSettingsBody,
    ) -> Result<UpdateSyncedSettingsResult> {
        self.client
            .cloud_client()
            .update_synced_settings(account_id, self.system_id(), body)
            .await
            .map_err(map_push_error)
    }

    async fn list_hosts(&self, account_id: u32) -> Result<Vec<SyncedSettingsHost>> {
        let response = self
            .client
            .cloud_client()
            .list_synced_settings_hosts(account_id, self.system_id())
            .await
            .map_err(map_server_error)?;
        Ok(response.hosts)
    }

    async fn join_group(
        &self,
        account_id: u32,
        body: JoinSyncedSettingsGroupBody,
    ) -> Result<SyncedSettingsHost> {
        self.client
            .cloud_client()
            .join_synced_settings_group(account_id, self.system_id(), body)
            .await
            .map_err(map_server_error)
    }

    async fn update_host(
        &self,
        account_id: u32,
        host_system_id: &str,
        body: UpdateSyncedSettingsHostBody,
    ) -> Result<SyncedSettingsHost> {
        self.client
            .cloud_client()
            .update_synced_settings_host(account_id, self.system_id(), host_system_id, body)
            .await
            .map_err(map_server_error)
    }

    async fn delete_host(
        &self,
        account_id: u32,
        host_system_id: &str,
        expected_device_id: &str,
        expected_current_group_id: &str,
    ) -> Result<()> {
        self.client
            .cloud_client()
            .delete_synced_settings_host(
                account_id,
                self.system_id(),
                host_system_id,
                expected_device_id,
                expected_current_group_id,
            )
            .await
            .map_err(map_server_error)
    }

    async fn list_history(
        &self,
        account_id: u32,
        kind: &str,
        limit: u32,
    ) -> Result<ListSyncedSettingsHistoryResponse> {
        self.client
            .cloud_client()
            .list_synced_settings_history(account_id, self.system_id(), kind, limit)
            .await
            .map_err(map_server_error)
    }

    async fn get_revision(
        &self,
        account_id: u32,
        kind: &str,
        version: u64,
    ) -> Result<GetSyncedSettingsRevisionResponse> {
        self.client
            .cloud_client()
            .get_synced_settings_revision(account_id, self.system_id(), kind, version)
            .await
            .map_err(map_server_error)
    }

    async fn erase(
        &self,
        account_id: u32,
        scope: SyncedSettingsErasureScope,
        expected_group_id: Option<String>,
    ) -> Result<()> {
        match self
            .client
            .cloud_client()
            .erase_synced_settings(account_id, self.system_id(), scope, expected_group_id)
            .await
        {
            Ok(()) => Ok(()),
            Err(ClientApiError::ServerError { status, .. }) if status == StatusCode::CONFLICT => {
                Err(anyhow::anyhow!(
                    "this device moved to another sync group, review the sync status and try again"
                ))
            }
            Err(error) => Err(map_server_error(error)),
        }
    }
}

pub(crate) fn map_server_error(error: ClientApiError) -> anyhow::Error {
    let ClientApiError::ServerError { status, body, .. } = &error else {
        return anyhow::Error::from(error);
    };
    match serde_json::from_str::<ServerErrorResponse>(body) {
        Ok(response) => {
            let message = response.message.trim_end_matches('.').to_string();
            anyhow::Error::from(error).context(message)
        }
        Err(_) if *status == StatusCode::NOT_FOUND => anyhow::Error::new(SyncNotImplementedError),
        Err(_) => anyhow::Error::from(error),
    }
}

pub(crate) fn map_push_error(error: ClientApiError) -> anyhow::Error {
    match &error {
        ClientApiError::ServerError { status, body, .. }
            if *status == StatusCode::PAYLOAD_TOO_LARGE
                && serde_json::from_str::<ServerErrorResponse>(body).is_err() =>
        {
            anyhow::Error::from(error).context("the synced settings are too large for the cloud")
        }
        _ => map_server_error(error),
    }
}

#[derive(Deserialize)]
struct ServerErrorResponse {
    message: String,
}

#[cfg(any(test, feature = "test-support"))]
mod fake {
    use std::collections::{BTreeMap, BTreeSet, HashMap};
    use std::ops::Bound;

    use anyhow::anyhow;
    use cloud_api_client::{
        CheckedVersionStatus, SyncedSettings, SyncedSettingsGroupTarget,
        SyncedSettingsPathProvenance, SyncedSettingsRevision, SyncedSettingsRevisionSummary,
        Timestamp, UpdateSyncedSettingsResponse,
    };
    use futures::channel::{mpsc, oneshot};
    use parking_lot::Mutex;
    use serde_json::{Map, Number, Value};

    use super::*;
    use crate::merge::{
        ExclusionSet, MAX_EXCLUSIONS, SETTINGS_SYNC_EXCLUDE_KEY, SETTINGS_SYNC_KEY,
    };
    use crate::sync_path::SyncPath;

    pub const FAKE_ACCOUNT_ID: u32 = 1;
    const MAX_FAKE_REVISIONS: usize = 50;

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    pub enum FakeRequest {
        Fetch,
        Push,
        ListHosts,
        EraseOrJoin,
        History,
    }

    #[derive(Default)]
    pub struct FakeSettingsSyncBackend {
        state: Mutex<BackendState>,
    }

    impl FakeSettingsSyncBackend {
        pub fn list_history_calls(&self) -> usize {
            self.state.lock().list_history_calls
        }
    }

    pub struct FakeSettingsSyncServer {
        backend: Arc<FakeSettingsSyncBackend>,
        system_id: String,
        account_id: Mutex<Option<u32>>,
        websocket_connected: Mutex<bool>,
        websocket_status_senders: Mutex<Vec<mpsc::UnboundedSender<bool>>>,
    }

    impl FakeSettingsSyncServer {
        pub fn new() -> Arc<Self> {
            Self::in_group(Arc::new(FakeSettingsSyncBackend::default()), "fake-group")
        }

        pub fn in_group(backend: Arc<FakeSettingsSyncBackend>, group_id: &str) -> Arc<Self> {
            Self::with_group(backend, Some(group_id))
        }

        pub fn unregistered(backend: Arc<FakeSettingsSyncBackend>) -> Arc<Self> {
            Self::with_group(backend, None)
        }

        fn with_group(backend: Arc<FakeSettingsSyncBackend>, group_id: Option<&str>) -> Arc<Self> {
            let mut state = backend.state.lock();
            let system_id = format!("system-{}", state.next_device);
            state.next_device += 1;
            if let Some(group_id) = group_id {
                let id = state.next_host_id();
                state
                    .hosts
                    .entry(FAKE_ACCOUNT_ID)
                    .or_default()
                    .push(SyncedSettingsHost {
                        id,
                        system_id: system_id.clone(),
                        label: system_id.clone(),
                        group_id: group_id.to_string(),
                        last_synced_at: None,
                        last_synced_version: None,
                    });
            }
            drop(state);
            Arc::new(Self {
                backend,
                system_id,
                account_id: Mutex::new(Some(FAKE_ACCOUNT_ID)),
                websocket_connected: Mutex::new(true),
                websocket_status_senders: Mutex::new(Vec::new()),
            })
        }

        pub fn group_id(&self) -> Option<String> {
            let account_id = (*self.account_id.lock())?;
            self.account_group(account_id)
        }

        pub fn doc(&self) -> Option<SyncedSettings> {
            let group_id = self.group_id()?;
            self.backend.state.lock().docs.get(&group_id).cloned()
        }

        pub fn set_doc(&self, doc: SyncedSettings) {
            let group_id = self.group_id().expect("the fake device is in no group");
            self.set_doc_in(&group_id, doc);
        }

        pub fn set_doc_in(&self, group_id: &str, doc: SyncedSettings) {
            let mut state = self.backend.state.lock();
            state.provenance_meta.remove(group_id);
            state.store_head(group_id, doc, None);
        }

        pub fn push_remote_doc(&self, doc: Value) {
            let group_id = self.group_id().expect("the fake device is in no group");
            let mut state = self.backend.state.lock();
            let previous = state
                .docs
                .get(&group_id)
                .cloned()
                .expect("the fake group has no document yet");
            let version = previous.version + 1;
            let schema_epoch = previous.schema_epoch;
            let system_id = previous.updated_by_system_id.clone();
            let mut applied_exclusions = ExclusionSet::built_in_root();
            applied_exclusions.extend_from_doc(&doc);
            let previous_exclusions = state.exclusions.get(&group_id).cloned().unwrap_or_default();
            let current_exclusions = applied_exclusions
                .pointers()
                .into_iter()
                .collect::<BTreeSet<_>>();
            let added_exclusions = current_exclusions
                .difference(&previous_exclusions)
                .cloned()
                .collect::<Vec<_>>();
            let purge_before_schema_epoch = (!added_exclusions.is_empty()).then_some(schema_epoch);
            let previous_provenance_meta = state
                .provenance_meta
                .get(&group_id)
                .cloned()
                .unwrap_or_default();
            let (provenance, new_provenance_meta, last_redaction_version, tombstone_floor_version) =
                compute_fake_provenance(FakeProvenanceParams {
                    previous: Some(&previous),
                    previous_meta: &previous_provenance_meta,
                    doc: &doc,
                    version,
                    schema_epoch,
                    system_id: &system_id,
                    exclusions: &applied_exclusions,
                    purge_before_schema_epoch,
                });
            state
                .provenance_meta
                .insert(group_id.clone(), new_provenance_meta);
            state
                .exclusions
                .insert(group_id.clone(), current_exclusions);
            if let Some(purge_epoch) = purge_before_schema_epoch
                && let Some(revisions) = state.revisions.get_mut(&group_id)
            {
                revisions.retain(|entry| entry.revision.schema_epoch >= purge_epoch);
            }
            if !added_exclusions.is_empty()
                && let Some(revisions) = state.revisions.get_mut(&group_id)
            {
                let mut added_set = ExclusionSet::default();
                added_set.extend_from_pointers(added_exclusions.iter().map(String::as_str));
                for entry in revisions {
                    added_set.remove_from_doc(&mut entry.revision.doc);
                }
            }
            state.store_head(
                &group_id,
                SyncedSettings {
                    version,
                    schema_epoch,
                    doc,
                    updated_by_system_id: system_id,
                    provenance,
                    last_redaction_version,
                    tombstone_floor_version,
                },
                Some(uuid::Uuid::new_v4().to_string()),
            );
        }

        pub fn set_websocket_connected(&self, connected: bool) {
            *self.websocket_connected.lock() = connected;
            self.websocket_status_senders
                .lock()
                .retain(|sender| sender.unbounded_send(connected).is_ok());
        }

        pub fn set_revision(&self, revision: SyncedSettingsRevision) {
            let group_id = self.group_id().expect("the fake device is in no group");
            let mut state = self.backend.state.lock();
            let revisions = state.revisions.entry(group_id).or_default();
            if let Some(existing) = revisions
                .iter_mut()
                .rev()
                .find(|entry| entry.revision.version == revision.version)
            {
                existing.revision = revision;
            } else {
                revisions.push(StoredRevision {
                    revision,
                    operation_id: None,
                });
            }
        }

        pub fn prune_revisions_before(&self, min_version: u64) {
            let group_id = self.group_id().expect("the fake device is in no group");
            let mut state = self.backend.state.lock();
            if let Some(revisions) = state.revisions.get_mut(&group_id) {
                revisions.retain(|entry| entry.revision.version >= min_version);
            }
        }

        pub fn set_account(&self, account_id: Option<u32>, group_id: Option<&str>) {
            *self.account_id.lock() = account_id;
            let Some(account_id) = account_id else {
                return;
            };
            let mut state = self.backend.state.lock();
            match group_id {
                Some(group_id) => {
                    if let Some(host) = state
                        .hosts
                        .entry(account_id)
                        .or_default()
                        .iter_mut()
                        .find(|host| host.system_id == self.system_id)
                    {
                        host.group_id = group_id.to_string();
                    } else {
                        let id = state.next_host_id();
                        state
                            .hosts
                            .entry(account_id)
                            .or_default()
                            .push(SyncedSettingsHost {
                                id,
                                system_id: self.system_id.clone(),
                                label: self.system_id.clone(),
                                group_id: group_id.to_string(),
                                last_synced_at: None,
                                last_synced_version: None,
                            });
                    }
                }
                None => {
                    if let Some(hosts) = state.hosts.get_mut(&account_id) {
                        hosts.retain(|host| host.system_id != self.system_id);
                    }
                }
            }
        }

        pub fn fetch_count(&self) -> usize {
            self.backend.state.lock().fetch_count
        }

        pub fn push_count(&self) -> usize {
            self.backend.state.lock().push_count
        }

        pub fn history_count(&self) -> usize {
            self.backend.state.lock().history_count
        }

        pub fn list_history_calls(&self) -> usize {
            self.backend.list_history_calls()
        }

        pub fn queue_racing_doc(&self, doc: SyncedSettings) {
            let group_id = self.group_id().expect("the fake device is in no group");
            self.backend.state.lock().racing_docs.insert(group_id, doc);
        }

        pub fn other_devices_win_the_next_pushes(&self, count: usize) {
            self.backend.state.lock().racing_pushes = count;
        }

        pub fn answer_busy_to_pushes(&self, count: usize) {
            self.backend.state.lock().busy_pushes = count;
        }

        pub fn set_unimplemented(&self, unimplemented: bool) {
            self.backend.state.lock().unimplemented = unimplemented;
        }

        pub fn set_fetch_failure(&self, status: Option<StatusCode>) {
            self.backend.state.lock().fetch_failure = status;
        }

        pub fn set_push_failure(&self, status: Option<StatusCode>) {
            self.backend.state.lock().push_failure = status;
        }

        pub fn set_push_connection_failure(&self, fail: bool) {
            self.backend.state.lock().push_connection_failure = fail;
        }

        pub fn lose_next_push_response(&self) {
            self.backend.state.lock().lose_next_push_response = true;
        }

        pub fn gate_next(&self, request: FakeRequest) -> oneshot::Sender<()> {
            let (tx, rx) = oneshot::channel();
            self.backend.state.lock().gates.insert(request, rx);
            tx
        }

        async fn wait_at_gate(&self, request: FakeRequest) {
            let gate = self.backend.state.lock().gates.remove(&request);
            if let Some(gate) = gate {
                gate.await.ok();
            }
        }

        fn check_account(&self, account_id: u32) -> Result<()> {
            if *self.account_id.lock() == Some(account_id) {
                Ok(())
            } else {
                Err(anyhow::Error::from(ClientApiError::NotSignedIn))
            }
        }

        fn account_group(&self, account_id: u32) -> Option<String> {
            self.backend
                .state
                .lock()
                .host_group(account_id, &self.system_id)
        }
    }

    #[async_trait]
    impl SettingsSyncServer for FakeSettingsSyncServer {
        fn account_id(&self) -> Option<u32> {
            *self.account_id.lock()
        }

        fn system_id(&self) -> Option<String> {
            Some(self.system_id.clone())
        }

        fn is_websocket_connected(&self) -> bool {
            *self.websocket_connected.lock()
        }

        fn websocket_status_updates(&self) -> Option<BoxStream<'static, bool>> {
            let (tx, rx) = mpsc::unbounded();
            self.websocket_status_senders.lock().push(tx);
            Some(Box::pin(rx))
        }

        async fn fetch(
            &self,
            account_id: u32,
            _kind: &str,
            check_version: Option<u64>,
        ) -> Result<GetSyncedSettingsResponse> {
            self.check_account(account_id)?;
            self.wait_at_gate(FakeRequest::Fetch).await;
            let group_id = self.account_group(account_id);
            let mut state = self.backend.state.lock();
            if state.unimplemented {
                return Err(anyhow::Error::new(SyncNotImplementedError));
            }
            if let Some(status) = state.fetch_failure {
                return Err(server_error(status));
            }
            state.fetch_count += 1;
            let synced_settings = group_id
                .as_ref()
                .and_then(|group_id| state.docs.get(group_id))
                .cloned();
            let checked_version = match (&group_id, check_version) {
                (Some(group_id), Some(version)) => {
                    if synced_settings
                        .as_ref()
                        .is_none_or(|head| head.version < version)
                    {
                        Some(CheckedVersionStatus::NotReached)
                    } else if let Some(stored) =
                        state.revisions.get(group_id).and_then(|revisions| {
                            revisions
                                .iter()
                                .rev()
                                .find(|entry| entry.revision.version == version)
                        })
                    {
                        Some(CheckedVersionStatus::Found {
                            operation_id: stored.operation_id.clone(),
                        })
                    } else {
                        Some(CheckedVersionStatus::Pruned)
                    }
                }
                _ => None,
            };
            Ok(GetSyncedSettingsResponse {
                group_id,
                synced_settings,
                checked_version,
            })
        }

        async fn push(
            &self,
            account_id: u32,
            body: UpdateSyncedSettingsBody,
        ) -> Result<UpdateSyncedSettingsResult> {
            self.check_account(account_id)?;
            self.wait_at_gate(FakeRequest::Push).await;
            let group_id = self.account_group(account_id);
            let mut state = self.backend.state.lock();
            if state.unimplemented {
                return Err(anyhow::Error::new(SyncNotImplementedError));
            }
            state.push_count += 1;
            if state.push_connection_failure {
                return Err(anyhow::Error::from(ClientApiError::ConnectionFailed {
                    host: "fake".to_string(),
                    source: anyhow!("connection dropped"),
                }));
            }
            if let Some(status) = state.push_failure {
                return Err(server_error(status));
            }
            if state.busy_pushes > 0 {
                state.busy_pushes -= 1;
                return Ok(UpdateSyncedSettingsResult::Busy);
            }
            let Some(group_id) = group_id else {
                return Ok(UpdateSyncedSettingsResult::HostNotRegistered);
            };
            if body.expected_group_id == group_id
                && let Some(racing_doc) = state.racing_docs.remove(&group_id)
            {
                state.store_head(&group_id, racing_doc, None);
            }
            if state.racing_pushes > 0 {
                state.racing_pushes -= 1;
                if let Some(mut head) = state.docs.get(&group_id).cloned() {
                    head.version += 1;
                    state.store_head(&group_id, head, Some(uuid::Uuid::new_v4().to_string()));
                }
            }
            let previous = state.docs.get(&group_id).cloned();
            let current = previous.as_ref().map(|head| head.version);
            if body.expected_group_id != group_id || body.base_version != current {
                return Ok(UpdateSyncedSettingsResult::Conflict);
            }
            if previous
                .as_ref()
                .is_some_and(|head| head.schema_epoch > body.schema_epoch)
            {
                return Ok(UpdateSyncedSettingsResult::Conflict);
            }
            anyhow::ensure!(
                body.exclusions.len() <= MAX_EXCLUSIONS,
                "the push sends more exclusions than the cloud accepts"
            );
            let mut applied_exclusions = ExclusionSet::default();
            applied_exclusions.extend_from_pointers(body.exclusions.iter().map(String::as_str));
            let mut stored_exclusions = applied_exclusions.clone();
            stored_exclusions.extend_from_doc(&body.doc);
            anyhow::ensure!(
                stored_exclusions == applied_exclusions,
                "the pushed settings list exclusions that the push did not apply"
            );
            let mut stripped_doc = body.doc.clone();
            applied_exclusions.remove_from_doc(&mut stripped_doc);
            anyhow::ensure!(
                stripped_doc == body.doc,
                "the pushed settings hold values that the push excludes"
            );
            let version = current.map_or(1, |version| version + 1);
            let previous_exclusions = state.exclusions.get(&group_id).cloned().unwrap_or_default();
            let current_exclusions = applied_exclusions
                .pointers()
                .into_iter()
                .collect::<BTreeSet<_>>();
            let added_exclusions = if previous.is_some() {
                current_exclusions
                    .difference(&previous_exclusions)
                    .cloned()
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            let schema_epoch_advanced = previous
                .as_ref()
                .is_some_and(|previous| previous.schema_epoch < body.schema_epoch);
            let purge_before_schema_epoch = (!added_exclusions.is_empty()
                || (schema_epoch_advanced && !current_exclusions.is_empty()))
            .then_some(body.schema_epoch);
            let previous_provenance_meta = state
                .provenance_meta
                .get(&group_id)
                .cloned()
                .unwrap_or_default();
            let (provenance, new_provenance_meta, last_redaction_version, tombstone_floor_version) =
                compute_fake_provenance(FakeProvenanceParams {
                    previous: previous.as_ref(),
                    previous_meta: &previous_provenance_meta,
                    doc: &body.doc,
                    version,
                    schema_epoch: body.schema_epoch,
                    system_id: &self.system_id,
                    exclusions: &applied_exclusions,
                    purge_before_schema_epoch,
                });
            state
                .provenance_meta
                .insert(group_id.clone(), new_provenance_meta);
            state
                .exclusions
                .insert(group_id.clone(), current_exclusions);
            if let Some(purge_epoch) = purge_before_schema_epoch
                && let Some(revisions) = state.revisions.get_mut(&group_id)
            {
                revisions.retain(|entry| entry.revision.schema_epoch >= purge_epoch);
            }
            if !added_exclusions.is_empty()
                && let Some(revisions) = state.revisions.get_mut(&group_id)
            {
                let mut added_set = ExclusionSet::default();
                added_set.extend_from_pointers(added_exclusions.iter().map(String::as_str));
                for entry in revisions {
                    added_set.remove_from_doc(&mut entry.revision.doc);
                }
            }

            state.store_head(
                &group_id,
                SyncedSettings {
                    version,
                    schema_epoch: body.schema_epoch,
                    doc: body.doc,
                    updated_by_system_id: self.system_id.clone(),
                    provenance,
                    last_redaction_version,
                    tombstone_floor_version,
                },
                Some(body.operation_id),
            );
            if std::mem::take(&mut state.lose_next_push_response) {
                return Err(server_error(StatusCode::GATEWAY_TIMEOUT));
            }
            Ok(UpdateSyncedSettingsResult::Written(
                UpdateSyncedSettingsResponse { version },
            ))
        }

        async fn list_hosts(&self, account_id: u32) -> Result<Vec<SyncedSettingsHost>> {
            self.check_account(account_id)?;
            self.wait_at_gate(FakeRequest::ListHosts).await;
            Ok(self
                .backend
                .state
                .lock()
                .hosts
                .get(&account_id)
                .cloned()
                .unwrap_or_default())
        }

        async fn join_group(
            &self,
            account_id: u32,
            body: JoinSyncedSettingsGroupBody,
        ) -> Result<SyncedSettingsHost> {
            self.wait_at_gate(FakeRequest::EraseOrJoin).await;
            self.check_account(account_id)?;
            let mut state = self.backend.state.lock();
            let current_group = state.host_group(account_id, &self.system_id);
            if current_group != body.expected_current_group_id {
                return Err(server_error(StatusCode::CONFLICT));
            }
            let group_id = match body.group {
                SyncedSettingsGroupTarget::Existing { group_id } => group_id,
                SyncedSettingsGroupTarget::New => {
                    state.next_group += 1;
                    format!("group-{}", state.next_group)
                }
            };
            let existing_id = state.hosts.get_mut(&account_id).and_then(|hosts| {
                let index = hosts
                    .iter()
                    .position(|host| host.system_id == self.system_id)?;
                Some(hosts.remove(index).id)
            });
            let id = existing_id.unwrap_or_else(|| state.next_host_id());
            let host = SyncedSettingsHost {
                id,
                system_id: self.system_id.clone(),
                label: body.label,
                group_id,
                last_synced_at: None,
                last_synced_version: None,
            };
            state
                .hosts
                .entry(account_id)
                .or_default()
                .push(host.clone());
            Ok(host)
        }

        async fn update_host(
            &self,
            account_id: u32,
            host_system_id: &str,
            body: UpdateSyncedSettingsHostBody,
        ) -> Result<SyncedSettingsHost> {
            self.check_account(account_id)?;
            if body.group.is_some() && body.expected_current_group_id.is_none() {
                return Err(server_error(StatusCode::BAD_REQUEST));
            }
            let mut state = self.backend.state.lock();
            let host = state
                .hosts
                .get_mut(&account_id)
                .and_then(|hosts| {
                    hosts
                        .iter_mut()
                        .find(|host| host.system_id == host_system_id)
                })
                .ok_or_else(|| anyhow!("unknown host {host_system_id}"))?;
            if body
                .expected_current_group_id
                .as_deref()
                .is_some_and(|expected_group_id| host.group_id != expected_group_id)
            {
                return Err(server_error(StatusCode::CONFLICT));
            }
            anyhow::ensure!(
                body.group.is_none(),
                "the fake server does not move devices"
            );
            if let Some(label) = body.label {
                host.label = label;
            }
            Ok(host.clone())
        }

        async fn delete_host(
            &self,
            account_id: u32,
            host_system_id: &str,
            expected_device_id: &str,
            expected_current_group_id: &str,
        ) -> Result<()> {
            self.check_account(account_id)?;
            let mut state = self.backend.state.lock();
            let Some(hosts) = state.hosts.get_mut(&account_id) else {
                return Ok(());
            };
            let Some(index) = hosts
                .iter()
                .position(|host| host.system_id == host_system_id)
            else {
                return Ok(());
            };
            let host = &hosts[index];
            if host.id != expected_device_id || host.group_id != expected_current_group_id {
                return Err(server_error(StatusCode::CONFLICT));
            }
            hosts.remove(index);
            Ok(())
        }

        async fn list_history(
            &self,
            account_id: u32,
            _kind: &str,
            limit: u32,
        ) -> Result<ListSyncedSettingsHistoryResponse> {
            self.check_account(account_id)?;
            self.wait_at_gate(FakeRequest::History).await;
            let group_id = self.account_group(account_id);
            let mut state = self.backend.state.lock();
            if let Some(status) = state.fetch_failure {
                return Err(server_error(status));
            }
            state.history_count += 1;
            state.list_history_calls += 1;
            let revisions = group_id
                .as_ref()
                .and_then(|group_id| state.revisions.get(group_id))
                .map(|revisions| {
                    revisions
                        .iter()
                        .rev()
                        .take(limit as usize)
                        .map(|entry| SyncedSettingsRevisionSummary {
                            version: entry.revision.version,
                            created_at: entry.revision.created_at,
                            system_id: entry.revision.system_id.clone(),
                            schema_epoch: entry.revision.schema_epoch,
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            Ok(ListSyncedSettingsHistoryResponse {
                group_id,
                revisions,
            })
        }

        async fn get_revision(
            &self,
            account_id: u32,
            _kind: &str,
            version: u64,
        ) -> Result<GetSyncedSettingsRevisionResponse> {
            self.check_account(account_id)?;
            self.wait_at_gate(FakeRequest::History).await;
            let group_id = self
                .account_group(account_id)
                .ok_or_else(|| server_error(StatusCode::PRECONDITION_FAILED))?;
            let mut state = self.backend.state.lock();
            if let Some(status) = state.fetch_failure {
                return Err(server_error(status));
            }
            state.history_count += 1;
            let revision = state
                .revisions
                .get(&group_id)
                .and_then(|revisions| {
                    revisions
                        .iter()
                        .rev()
                        .find(|entry| entry.revision.version == version)
                })
                .map(|entry| entry.revision.clone())
                .ok_or_else(|| server_error(StatusCode::NOT_FOUND))?;
            Ok(GetSyncedSettingsRevisionResponse { group_id, revision })
        }

        async fn erase(
            &self,
            account_id: u32,
            scope: SyncedSettingsErasureScope,
            expected_group_id: Option<String>,
        ) -> Result<()> {
            self.wait_at_gate(FakeRequest::EraseOrJoin).await;
            self.check_account(account_id)?;
            let mut state = self.backend.state.lock();
            let group_id = state.host_group(account_id, &self.system_id);
            match scope {
                SyncedSettingsErasureScope::Group => {
                    let Some(group_id) =
                        group_id.filter(|group_id| expected_group_id.as_ref() == Some(group_id))
                    else {
                        return Err(anyhow!("this device moved to another sync group"));
                    };
                    state.docs.remove(&group_id);
                    state.revisions.remove(&group_id);
                    state.exclusions.remove(&group_id);
                    state.provenance_meta.remove(&group_id);
                    state.next_group += 1;
                    let rotated_group_id = format!("group-{}", state.next_group);
                    if let Some(hosts) = state.hosts.get_mut(&account_id) {
                        for host in hosts {
                            if host.group_id == group_id {
                                host.group_id = rotated_group_id.clone();
                            }
                        }
                    }
                }
                SyncedSettingsErasureScope::Account => {
                    state.docs.clear();
                    state.revisions.clear();
                    state.exclusions.clear();
                    state.provenance_meta.clear();
                    state.hosts.remove(&account_id);
                }
            }
            Ok(())
        }
    }

    #[derive(Clone)]
    struct StoredRevision {
        revision: SyncedSettingsRevision,
        operation_id: Option<String>,
    }

    #[derive(Clone, Copy)]
    struct FakeProvenanceMeta {
        strips_below: bool,
        schema_epoch: u64,
    }

    #[derive(Default)]
    struct BackendState {
        docs: HashMap<String, SyncedSettings>,
        revisions: HashMap<String, Vec<StoredRevision>>,
        exclusions: HashMap<String, BTreeSet<String>>,
        provenance_meta: HashMap<String, BTreeMap<String, FakeProvenanceMeta>>,
        hosts: HashMap<u32, Vec<SyncedSettingsHost>>,
        racing_docs: HashMap<String, SyncedSettings>,
        next_group: usize,
        next_device: usize,
        next_host_id: usize,
        fetch_count: usize,
        push_count: usize,
        history_count: usize,
        list_history_calls: usize,
        racing_pushes: usize,
        busy_pushes: usize,
        unimplemented: bool,
        fetch_failure: Option<StatusCode>,
        push_failure: Option<StatusCode>,
        push_connection_failure: bool,
        lose_next_push_response: bool,
        gates: HashMap<FakeRequest, oneshot::Receiver<()>>,
    }

    impl BackendState {
        fn next_host_id(&mut self) -> String {
            self.next_host_id += 1;
            format!("host-{}", self.next_host_id)
        }

        fn host_group(&self, account_id: u32, system_id: &str) -> Option<String> {
            self.hosts
                .get(&account_id)?
                .iter()
                .find(|host| host.system_id == system_id)
                .map(|host| host.group_id.clone())
        }

        fn store_head(
            &mut self,
            group_id: &str,
            head: SyncedSettings,
            operation_id: Option<String>,
        ) {
            let revisions = self.revisions.entry(group_id.to_string()).or_default();
            revisions.retain(|entry| entry.revision.version != head.version);
            revisions.push(StoredRevision {
                revision: SyncedSettingsRevision {
                    version: head.version,
                    created_at: Timestamp(std::time::UNIX_EPOCH.into()),
                    system_id: head.updated_by_system_id.clone(),
                    schema_epoch: head.schema_epoch,
                    doc: head.doc.clone(),
                },
                operation_id,
            });
            let min_version = (head.version + 1).saturating_sub(MAX_FAKE_REVISIONS as u64);
            revisions.retain(|entry| entry.revision.version >= min_version);
            self.docs.insert(group_id.to_string(), head);
        }
    }

    fn collect_fake_leaves<'a>(
        value: &'a Value,
        path: SyncPath,
        leaves: &mut BTreeMap<String, &'a Value>,
    ) {
        match value {
            Value::Object(object) if !object.is_empty() || path.segments().is_empty() => {
                for (key, child) in object {
                    collect_fake_leaves(child, path.join(key), leaves);
                }
            }
            leaf => {
                leaves.insert(path.to_string(), leaf);
            }
        }
    }

    struct FakeProvenanceParams<'a> {
        previous: Option<&'a SyncedSettings>,
        previous_meta: &'a BTreeMap<String, FakeProvenanceMeta>,
        doc: &'a Value,
        version: u64,
        schema_epoch: u64,
        system_id: &'a str,
        exclusions: &'a ExclusionSet,
        purge_before_schema_epoch: Option<u64>,
    }

    fn compute_fake_provenance(
        params: FakeProvenanceParams<'_>,
    ) -> (
        BTreeMap<String, SyncedSettingsPathProvenance>,
        BTreeMap<String, FakeProvenanceMeta>,
        u64,
        u64,
    ) {
        let FakeProvenanceParams {
            previous,
            previous_meta,
            doc,
            version,
            schema_epoch,
            system_id,
            exclusions,
            purge_before_schema_epoch,
        } = params;
        let mut previous_leaves = BTreeMap::new();
        if let Some(previous) = previous {
            collect_fake_leaves(&previous.doc, SyncPath::root(), &mut previous_leaves);
        }
        let mut leaves = BTreeMap::new();
        collect_fake_leaves(doc, SyncPath::root(), &mut leaves);

        let previous_schema_epoch = previous.map_or(schema_epoch, |previous| previous.schema_epoch);
        let mut new_meta = BTreeMap::new();
        let mut paths = BTreeMap::new();
        for (path, value) in &leaves {
            let strips_below = value.is_array() || value.as_object().is_some_and(Map::is_empty);
            let unchanged = previous_leaves
                .get(path)
                .is_some_and(|previous_value| json_values_equal(previous_value, value));
            let (entry, entry_schema_epoch) = previous
                .filter(|_| unchanged)
                .and_then(|previous| previous.provenance.get(path).cloned())
                .map(|mut entry| {
                    entry.deleted = false;
                    let entry_schema_epoch = previous_meta
                        .get(path)
                        .map_or(previous_schema_epoch, |meta| meta.schema_epoch);
                    (entry, entry_schema_epoch)
                })
                .unwrap_or_else(|| {
                    (
                        SyncedSettingsPathProvenance {
                            version,
                            system_id: system_id.to_string(),
                            deleted: false,
                        },
                        schema_epoch,
                    )
                });
            new_meta.insert(
                path.clone(),
                FakeProvenanceMeta {
                    strips_below,
                    schema_epoch: entry_schema_epoch,
                },
            );
            paths.insert(path.clone(), entry);
        }

        let mut last_redaction_version =
            previous.map_or(0, |previous| previous.last_redaction_version);
        let mut tombstone_floor_version =
            previous.map_or(0, |previous| previous.tombstone_floor_version);

        let mut tombstones = Vec::new();
        for (path, prev_value) in &previous_leaves {
            if !paths.contains_key(path) && !has_strict_descendant(&paths, path) {
                tombstones.push((
                    path.clone(),
                    SyncedSettingsPathProvenance {
                        version,
                        system_id: system_id.to_string(),
                        deleted: true,
                    },
                    FakeProvenanceMeta {
                        strips_below: prev_value.is_array()
                            || prev_value.as_object().is_some_and(Map::is_empty),
                        schema_epoch: previous_schema_epoch,
                    },
                    false,
                ));
            }
        }
        for (path, entry) in previous
            .into_iter()
            .flat_map(|previous| &previous.provenance)
        {
            if previous_leaves.contains_key(path)
                || paths.contains_key(path)
                || has_strict_descendant(&paths, path)
            {
                continue;
            }
            if entry.version.saturating_add(MAX_FAKE_REVISIONS as u64) <= version {
                tombstone_floor_version = tombstone_floor_version.max(entry.version);
                continue;
            }
            let mut entry = entry.clone();
            entry.deleted = true;
            let meta = previous_meta
                .get(path)
                .copied()
                .unwrap_or(FakeProvenanceMeta {
                    strips_below: false,
                    schema_epoch: previous_schema_epoch,
                });
            tombstones.push((path.clone(), entry, meta, true));
        }

        let mut any_redaction = false;
        for (path, entry, meta, is_retained) in tombstones {
            let sync_path = SyncPath::parse(&path).unwrap_or_else(SyncPath::root);
            let is_exclusion_list =
                sync_path.segments() == [SETTINGS_SYNC_KEY, SETTINGS_SYNC_EXCLUDE_KEY];
            let excluded = !is_exclusion_list
                && (exclusions.is_excluded(&sync_path)
                    || (meta.strips_below && exclusions.has_pattern_below(&sync_path)));
            if excluded {
                if is_retained {
                    tombstone_floor_version = tombstone_floor_version.max(entry.version);
                }
                any_redaction = true;
                continue;
            }
            if purge_before_schema_epoch.is_some_and(|epoch| meta.schema_epoch < epoch) {
                tombstone_floor_version = tombstone_floor_version.max(entry.version);
                any_redaction = true;
                continue;
            }
            new_meta.insert(path.clone(), meta);
            paths.insert(path, entry);
        }
        if any_redaction {
            last_redaction_version = version;
        }
        (
            paths,
            new_meta,
            last_redaction_version,
            tombstone_floor_version,
        )
    }

    fn has_strict_descendant(
        paths: &BTreeMap<String, SyncedSettingsPathProvenance>,
        path: &str,
    ) -> bool {
        let prefix = format!("{path}/");
        paths
            .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
            .next()
            .is_some_and(|(key, _)| key.starts_with(&prefix))
    }

    fn json_values_equal(left: &Value, right: &Value) -> bool {
        match (left, right) {
            (Value::Number(left), Value::Number(right)) => json_numbers_equal(left, right),
            (Value::Array(left), Value::Array(right)) => {
                left.len() == right.len()
                    && left
                        .iter()
                        .zip(right)
                        .all(|(left_item, right_item)| json_values_equal(left_item, right_item))
            }
            (Value::Object(left), Value::Object(right)) => {
                left.len() == right.len()
                    && left.iter().all(|(key, left_value)| {
                        right
                            .get(key)
                            .is_some_and(|right_value| json_values_equal(left_value, right_value))
                    })
            }
            _ => left == right,
        }
    }

    fn json_numbers_equal(left: &Number, right: &Number) -> bool {
        if left == right {
            return true;
        }
        match (number_to_exact_i128(left), number_to_exact_i128(right)) {
            (Some(left), Some(right)) => left == right,
            (None, None) => left.as_f64() == right.as_f64(),
            _ => false,
        }
    }

    fn number_to_exact_i128(number: &Number) -> Option<i128> {
        if let Some(integer) = number.as_i64() {
            return Some(i128::from(integer));
        }
        if let Some(unsigned) = number.as_u64() {
            return Some(i128::from(unsigned));
        }
        let float = number.as_f64()?;
        if float.is_finite()
            && float.fract() == 0.0
            && (-9223372036854775808.0..18446744073709551616.0).contains(&float)
        {
            Some(float as i128)
        } else {
            None
        }
    }

    fn server_error(status: StatusCode) -> anyhow::Error {
        anyhow::Error::from(ClientApiError::ServerError {
            host: "fake".to_string(),
            status,
            body: String::new(),
        })
    }
}
