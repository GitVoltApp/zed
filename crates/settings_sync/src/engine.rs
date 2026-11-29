use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use cloud_api_client::{
    CheckedVersionStatus, ClientApiError, GetSyncedSettingsResponse, JoinSyncedSettingsGroupBody,
    SYNCED_SETTINGS_KIND_SETTINGS, SyncedSettings, SyncedSettingsErasureScope,
    SyncedSettingsGroupTarget, SyncedSettingsHost, SyncedSettingsRevisionSummary,
    UpdateSyncedSettingsBody, UpdateSyncedSettingsHostBody, UpdateSyncedSettingsResponse,
    UpdateSyncedSettingsResult,
};
use feature_flags::{FeatureFlagAppExt as _, FeatureFlagStore, SettingsSyncFeatureFlag};
use fs::{FileLockKind, Fs, RenameOptions};
use futures::channel::{mpsc, oneshot};
#[cfg(test)]
use futures::future::LocalBoxFuture;
use futures::lock::Mutex;
use futures::{FutureExt as _, StreamExt};
use gpui::{App, AppContext as _, AsyncApp, Context, EventEmitter, Subscription, Task, WeakEntity};
use http_client::StatusCode;
use rand::Rng as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use settings::{SettingsStore, watch_config_file};
use settings_json::parse_json_with_comments;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::merge::{
    ExclusionSet, MAX_EXCLUSIONS, PathMap, SETTINGS_SYNC_ENABLED_KEY, SETTINGS_SYNC_KEY, SyncOp,
    ThreeWayMerge, diff_paths, has_ambiguous_missing_base_leaf, has_missing_base_leaf,
    invalid_exclusion_list, merge_three_way, merged_exclusion_list,
    merged_exclusion_list_from_docs, strip_redacted_from_base, unflatten, union_exclusion_list,
    value_under,
};
use crate::server::{SettingsSyncServer, SyncNotImplementedError};
use crate::strategy::{SettingsJsonStrategy, SyncStrategy};
use crate::sync_path::SyncPath;
use crate::{set_sync_enabled, sync_enabled};

pub(crate) const MAX_PUSH_ATTEMPTS: usize = 3;
pub(crate) const MAX_PENDING_PUSHES: usize = 16;
pub(crate) const SYNC_DEBOUNCE: Duration = Duration::from_secs(1);
pub(crate) const SYNC_RETRY_INITIAL_DELAY: Duration = Duration::from_secs(10);
pub(crate) const WS_DISCONNECTED_POLL_INTERVAL: Duration = Duration::from_secs(60);
const HISTORY_LIMIT: u32 = 20;
const SYNC_RETRY_MAX_DELAY: Duration = Duration::from_secs(600);
const PUSH_RETRY_BACKOFF: Duration = Duration::from_millis(500);
const PUSH_RETRY_MAX_JITTER_MILLIS: u64 = 250;

const SYNC_STATE_FORMAT_VERSION: u64 = 1;
const MAX_STATE_WRITE_ATTEMPTS: usize = 3;
const PRE_APPLY_BACKUP_SLOTS: usize = 3;
const PRE_APPLY_BACKUP_LOCK_FILE: &str = "settings_pre_apply_backup.lock";
const OTHER_ACCOUNT_ERROR: &str =
    "no longer signed into the account these devices belong to, not changing settings sync";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "SyncStateOnDisk")]
pub struct SyncState {
    pub format_version: u64,
    pub user_id: Option<u32>,
    #[serde(default)]
    pub consented: bool,
    pub group_id: Option<String>,
    pub base: Option<SyncBase>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_pushes: Vec<PendingPush>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_apply: Option<PendingApply>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingPush {
    pub operation_id: String,
    pub group_id: String,
    pub expected_version: u64,
    pub base: SyncBase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_unix_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApply {
    pub group_id: String,
    pub expected_settings_hash: String,
    pub target_settings_hash: String,
    pub next_base: SyncBase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncBase {
    pub server_version: u64,
    pub schema_epoch: u64,
    pub doc: Value,
}

pub struct SyncedDocument {
    pub kind: &'static str,
    pub file_path: PathBuf,
    pub build_strategy: fn() -> Arc<dyn SyncStrategy>,
}

impl SyncedDocument {
    pub fn user_settings() -> Self {
        Self {
            kind: SYNCED_SETTINGS_KIND_SETTINGS,
            file_path: paths::settings_file().clone(),
            build_strategy: SettingsJsonStrategy::user_settings,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstSyncChoice {
    Merge,
    ReplaceLocal,
    ReplaceRemote,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstSyncFullDiff {
    pub local_before: String,
    pub local_after: String,
    pub remote_before: String,
    pub remote_after: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FirstSyncPreview {
    pub account_id: u32,
    pub group_id: String,
    pub remote_version: Option<u64>,
    pub local: PathMap,
    pub remote: PathMap,
}

impl FirstSyncPreview {
    pub fn choices(&self) -> Vec<FirstSyncChoice> {
        if self.remote_version.is_none() {
            return Vec::from([FirstSyncChoice::ReplaceRemote]);
        }
        Vec::from([
            FirstSyncChoice::Merge,
            FirstSyncChoice::ReplaceLocal,
            FirstSyncChoice::ReplaceRemote,
        ])
    }

    pub fn changes(&self, choice: FirstSyncChoice) -> (Vec<SyncOp>, Vec<SyncOp>) {
        let merged = self.merge(choice).merged;
        (
            diff_paths(&self.local, &merged),
            diff_paths(&self.remote, &merged),
        )
    }

    pub fn full_diff(&self, choice: FirstSyncChoice) -> FirstSyncFullDiff {
        let format_paths = |paths: &PathMap| {
            let mut text = serde_json::to_string_pretty(&unflatten(paths))
                .unwrap_or_else(|_| String::from("{}"));
            text.push('\n');
            text
        };
        let merged = self.merge(choice).merged;
        let merged_text = format_paths(&merged);
        FirstSyncFullDiff {
            local_before: format_paths(&self.local),
            local_after: merged_text.clone(),
            remote_before: format_paths(&self.remote),
            remote_after: merged_text,
        }
    }

    pub(crate) fn merge(&self, choice: FirstSyncChoice) -> ThreeWayMerge {
        first_sync_merge(&self.local, &self.remote, choice)
    }
}

pub struct SyncedSettingsHistory {
    pub account_id: u32,
    pub group_id: Option<String>,
    pub revisions: Vec<SyncedSettingsRevisionSummary>,
}

pub struct SyncedSettingsHosts {
    pub account_id: u32,
    pub hosts: Vec<SyncedSettingsHost>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PendingDecision {
    Consent,
    JoinGroup {
        account_id: u32,
        hosts: Vec<SyncedSettingsHost>,
    },
    FirstSync(FirstSyncPreview),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Conflict {
    pub path: SyncPath,
    pub local: Option<Value>,
    pub local_unredacted: Option<Value>,
    pub remote: Option<Value>,
    pub changed_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConflictBatch {
    pub account_id: u32,
    pub group_id: String,
    pub conflicts: Vec<Conflict>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncActivity {
    Off,
    FeatureUnavailable,
    SignedOut,
    Paused,
    WaitingForDecision,
    Failing,
    On,
}

#[derive(Debug, Clone)]
pub enum SettingsSyncEvent {
    ConflictsResolved,
    Paused,
    UpdateRequired,
    MigrationRequired,
    DecisionRequired,
    SyncFailed,
    Erased,
}

#[derive(Default)]
pub struct SettingsSyncStatus {
    pub last_error: Option<String>,
    last_synced: BTreeMap<u32, SystemTime>,
}

pub struct SettingsSyncEngine {
    fs: Arc<dyn Fs>,
    server: Arc<dyn SettingsSyncServer>,
    document: SyncedDocument,
    state_file_path: PathBuf,
    strategy: Option<Arc<dyn SyncStrategy>>,
    state: Option<SyncState>,
    last_seen_text: Option<String>,
    paused: bool,
    pending_decision: Option<PendingDecision>,
    approved_first_sync: Option<ApprovedFirstSync>,
    recent_conflicts: Option<ConflictBatch>,
    unannounced_conflict_paths: BTreeSet<SyncPath>,
    status: SettingsSyncStatus,
    update_required_notified: bool,
    migration_required_notified: bool,
    cloud_unavailable: bool,
    flag_gate_notified: bool,
    syncing_account: Option<u32>,
    websocket_connected: bool,
    failure_notified: bool,
    hosts_revision: u64,
    state_generation: u64,
    state_write_lock: Arc<Mutex<()>>,
    erase_in_flight: bool,
    state_load_task: Task<()>,
    membership_changes_in_flight: usize,
    owned_tasks: BTreeMap<usize, Task<()>>,
    next_owned_task_id: usize,
    sync_tx: mpsc::UnboundedSender<SyncTrigger>,
    #[cfg(test)]
    before_apply_write_hook: Option<Box<dyn FnOnce() -> LocalBoxFuture<'static, ()>>>,
    #[cfg(test)]
    after_pending_push_persist_hook: Option<Box<dyn FnOnce() -> LocalBoxFuture<'static, ()>>>,
    _tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SettingsSyncEvent> for SettingsSyncEngine {}

impl SettingsSyncEngine {
    pub fn retry(&mut self, cx: &mut Context<Self>) {
        self.failure_notified = false;
        self.update_required_notified = false;
        self.migration_required_notified = false;
        self.sync_now();
        cx.notify();
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    #[cfg(test)]
    pub(crate) fn set_before_apply_write_hook(
        &mut self,
        hook: impl FnOnce() -> LocalBoxFuture<'static, ()> + 'static,
    ) {
        self.before_apply_write_hook = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn set_after_pending_push_persist_hook(
        &mut self,
        hook: impl FnOnce() -> LocalBoxFuture<'static, ()> + 'static,
    ) {
        self.after_pending_push_persist_hook = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn state_write_lock(&self) -> Arc<Mutex<()>> {
        self.state_write_lock.clone()
    }

    pub fn is_websocket_connected(&self) -> bool {
        self.websocket_connected
    }

    pub fn update_required_notified(&self) -> bool {
        self.update_required_notified
    }

    pub fn migration_required_notified(&self) -> bool {
        self.migration_required_notified
    }

    pub fn state(&self) -> Option<&SyncState> {
        let account_id = self.server.account_id()?;
        self.state
            .as_ref()
            .filter(|state| state.user_id == Some(account_id))
    }

    pub fn ensure_state_loaded(&mut self, cx: &mut Context<Self>) {
        if self.state.is_some() {
            return;
        }
        let fs = self.fs.clone();
        let state_file_path = self.state_file_path.clone();
        let generation = self.state_generation;
        self.state_load_task = cx.spawn(async move |engine, cx| {
            let loaded_state = match load_state_file(fs.as_ref(), &state_file_path).await {
                Ok(loaded_state) => loaded_state,
                Err(error) => {
                    log::warn!("settings sync: failed to load the sync state: {error:#}");
                    return;
                }
            };
            let state = match loaded_state {
                LoadedStateFile::Present { state, .. } => Some(state),
                LoadedStateFile::Missing => Some(SyncState::default()),
                LoadedStateFile::Corrupt { .. } => None,
                LoadedStateFile::UpdateRequired => return,
            };
            engine
                .update(cx, |engine, cx| {
                    if engine.state.is_none() && engine.state_generation == generation {
                        engine.state = state;
                        cx.notify();
                    }
                })
                .ok();
        });
    }

    pub fn status(&self) -> &SettingsSyncStatus {
        &self.status
    }

    pub fn last_synced_at(&self) -> Option<SystemTime> {
        let account_id = self.server.account_id()?;
        self.status.last_synced.get(&account_id).copied()
    }

    pub fn activity(&self, cx: &App) -> SyncActivity {
        if !sync_enabled(cx) {
            SyncActivity::Off
        } else if !cx.has_flag::<SettingsSyncFeatureFlag>() || self.cloud_unavailable {
            SyncActivity::FeatureUnavailable
        } else if !self.server.is_ready() {
            SyncActivity::SignedOut
        } else if self.paused {
            SyncActivity::Paused
        } else if self.pending_decision.is_some() {
            SyncActivity::WaitingForDecision
        } else if self.status.last_error.is_some() {
            SyncActivity::Failing
        } else {
            SyncActivity::On
        }
    }

    pub fn pending_decision(&self) -> Option<&PendingDecision> {
        self.pending_decision.as_ref()
    }

    pub fn recent_conflicts(&self) -> Option<&ConflictBatch> {
        self.recent_conflicts
            .as_ref()
            .filter(|recent| self.in_group(recent.account_id, &recent.group_id))
    }

    pub fn this_system_id(&self) -> Option<String> {
        self.server.system_id()
    }

    pub fn account_id(&self) -> Option<u32> {
        self.server.account_id()
    }

    pub fn hosts_revision(&self) -> u64 {
        self.hosts_revision
    }

    pub fn accept_consent(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        let Some(account_id) = self.server.account_id() else {
            return Task::ready(Err(anyhow::anyhow!("not signed in")));
        };
        let fs = self.fs.clone();
        let state_file_path = self.state_file_path.clone();
        let state_write_lock = self.state_write_lock.clone();
        self.spawn_owned(cx, async move |engine, cx| {
            let _state_write_guard = state_write_lock.lock().await;
            let state = update_state(fs.as_ref(), &state_file_path, |state| {
                if state.user_id != Some(account_id) {
                    *state = SyncState {
                        user_id: Some(account_id),
                        ..SyncState::default()
                    };
                }
                state.format_version = SYNC_STATE_FORMAT_VERSION;
                state.consented = true;
                true
            })
            .await?
            .context("settings sync state is unavailable")?;
            engine.update(cx, |engine, cx| {
                engine.state_generation += 1;
                engine.state = Some(state);
                engine.pending_decision = None;
                cx.notify();
                engine.sync_now();
            })
        })
    }

    pub fn choose_first_sync(
        &mut self,
        preview: FirstSyncPreview,
        choice: FirstSyncChoice,
        cx: &mut Context<Self>,
    ) {
        self.approved_first_sync = Some(ApprovedFirstSync { preview, choice });
        self.pending_decision = None;
        cx.notify();
        self.sync_now();
    }

    pub fn join_group(
        &mut self,
        account_id: u32,
        group: SyncedSettingsGroupTarget,
        label: String,
        expected_current_group_id: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<SyncedSettingsHost>> {
        if self.server.account_id() != Some(account_id) {
            return Task::ready(Err(anyhow::anyhow!(OTHER_ACCOUNT_ERROR)));
        }
        self.membership_changes_in_flight += 1;
        let server = self.server.clone();
        self.spawn_owned(cx, async move |engine, cx| {
            let result = server
                .join_group(
                    account_id,
                    JoinSyncedSettingsGroupBody {
                        label,
                        group,
                        expected_current_group_id,
                    },
                )
                .await;
            if result.is_ok() {
                engine.update(cx, |engine, cx| {
                    engine.state_generation += 1;
                    engine.bump_hosts_revision(cx)
                })?;
            }
            let new_group_id = result.as_ref().ok().map(|host| host.group_id.clone());
            Self::finish_membership_change(&engine, cx, account_id, new_group_id).await?;
            result
        })
    }

    pub fn list_hosts(&self, cx: &mut Context<Self>) -> Task<Result<SyncedSettingsHosts>> {
        let server = self.server.clone();
        cx.background_spawn(async move {
            let account_id = server.account_id().context("not signed in")?;
            let hosts = server.list_hosts(account_id).await?;
            Ok(SyncedSettingsHosts { account_id, hosts })
        })
    }

    pub fn update_host(
        &mut self,
        account_id: u32,
        host_system_id: String,
        body: UpdateSyncedSettingsHostBody,
        cx: &mut Context<Self>,
    ) -> Task<Result<SyncedSettingsHost>> {
        self.host_operation(account_id, cx, async move |server| {
            server.update_host(account_id, &host_system_id, body).await
        })
    }

    pub fn remove_host(
        &mut self,
        account_id: u32,
        host_system_id: String,
        expected_device_id: String,
        expected_current_group_id: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.host_operation(account_id, cx, async move |server| {
            server
                .delete_host(
                    account_id,
                    &host_system_id,
                    &expected_device_id,
                    &expected_current_group_id,
                )
                .await
        })
    }

    pub fn list_history(&self, cx: &mut Context<Self>) -> Task<Result<SyncedSettingsHistory>> {
        let server = self.server.clone();
        let kind = self.document.kind;
        cx.background_spawn(async move {
            let account_id = server.account_id().context("not signed in")?;
            let history = server.list_history(account_id, kind, HISTORY_LIMIT).await?;
            Ok(SyncedSettingsHistory {
                account_id,
                group_id: history.group_id,
                revisions: history.revisions,
            })
        })
    }

    pub fn restore_revision(
        &mut self,
        version: u64,
        account_id: u32,
        group_id: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if !self.in_group(account_id, &group_id) {
            return Task::ready(Err(anyhow::anyhow!(
                "this history belongs to another account or sync group, not restoring it"
            )));
        }
        let generation = self.state_generation;
        let server = self.server.clone();
        let kind = self.document.kind;
        self.spawn_owned(cx, async move |engine, cx| {
            let fetched = server.get_revision(account_id, kind, version).await?;
            anyhow::ensure!(
                fetched.group_id == group_id,
                "this history belongs to another sync group, not restoring it"
            );
            let revision = fetched.revision;
            Self::write_local_target(
                &engine,
                cx,
                generation,
                account_id,
                group_id,
                move |strategy, local_full, exclusions| {
                    anyhow::ensure!(
                        revision.schema_epoch <= strategy.schema_epoch(),
                        "version {} was saved by a newer version of Zed, update Zed to restore it",
                        revision.version
                    );
                    anyhow::ensure!(
                        revision.doc.is_object(),
                        "version {} is not a settings document, not restoring it",
                        revision.version
                    );
                    if let Some(problem) = invalid_exclusion_list(&revision.doc) {
                        anyhow::bail!(
                            "version {} is not valid, not restoring it: {problem}",
                            revision.version
                        );
                    }
                    let doc = if revision.schema_epoch < strategy.schema_epoch() {
                        let mut pre_migration_exclusions = exclusions.clone();
                        pre_migration_exclusions.extend_from_doc(&revision.doc);
                        let stripped = strategy
                            .strip_doc_for_migration(&revision.doc, &pre_migration_exclusions);
                        strategy.migrate_doc(&stripped)?
                    } else {
                        revision.doc
                    };
                    anyhow::ensure!(
                        doc.is_object(),
                        "version {} is not a settings document, not restoring it",
                        revision.version
                    );
                    if let Some(problem) =
                        invalid_exclusion_list(&doc).or_else(|| strategy.partial_exclusion(&doc))
                    {
                        anyhow::bail!(
                            "version {} is not valid, not restoring it: {problem}",
                            revision.version
                        );
                    }
                    let mut exclusions = exclusions.clone();
                    exclusions.extend_from_doc(&doc);
                    let mut revision_paths = strategy.flatten(&doc);
                    exclusions.strip_remote(&mut revision_paths);
                    let (mut target, dropped) =
                        exclusions.restore_reporting_drops(local_full, &revision_paths);
                    if let Some(path) = dropped.first() {
                        anyhow::bail!(
                            "version {} replaces or removes {path}, which holds settings excluded on this device, not restoring it",
                            revision.version
                        );
                    }
                    union_exclusion_list(&mut target, local_full, &revision_paths);
                    Ok(target)
                },
            )
            .await
        })
    }

    pub fn revert_conflicts(
        &mut self,
        paths: &[SyncPath],
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(recent) = &self.recent_conflicts else {
            return Task::ready(Ok(()));
        };
        if !self.in_group(recent.account_id, &recent.group_id) {
            return Task::ready(Err(anyhow::anyhow!(
                "these conflicts belong to another account or sync group, not reverting them"
            )));
        }
        let paths = paths.iter().collect::<BTreeSet<_>>();
        let conflicts = recent
            .conflicts
            .iter()
            .filter(|conflict| paths.contains(&conflict.path))
            .cloned()
            .collect::<Vec<_>>();
        let reverted_paths = conflicts
            .iter()
            .map(|conflict| conflict.path.clone())
            .collect::<BTreeSet<_>>();
        let (account_id, group_id) = (recent.account_id, recent.group_id.clone());
        let generation = self.state_generation;
        self.spawn_owned(cx, async move |engine, cx| {
            Self::write_local_target(
                &engine,
                cx,
                generation,
                account_id,
                group_id,
                move |_, local_full, exclusions| {
                    let kept_values = conflicts
                        .iter()
                        .filter_map(|conflict| {
                            Some((conflict.path.clone(), conflict.remote.clone()?))
                        })
                        .collect::<PathMap>();
                    let synced_local = exclusions.local_view(local_full, kept_values.keys());
                    for conflict in &conflicts {
                        let current = value_under(&synced_local, &conflict.path);
                        anyhow::ensure!(
                            current != conflict.local,
                            "the cloud value of {} is not applied on this device yet, not reverting it",
                            conflict.path
                        );
                        anyhow::ensure!(
                            current == conflict.remote,
                            "{} changed since the conflict, not reverting it",
                            conflict.path
                        );
                    }
                    let mut target = local_full.clone();
                    let mut excluded_source = local_full.clone();
                    for conflict in conflicts {
                        let overlaps = |path: &SyncPath| {
                            path.starts_with(&conflict.path) || conflict.path.starts_with(path)
                        };
                        target.retain(|path, _| !overlaps(path));
                        let local_was_deleted = conflict.local.is_none();
                        if let Some(value) = conflict.local {
                            target.insert(conflict.path.clone(), value);
                        }
                        let local_has_excluded_overlap = local_full.iter().any(|(path, value)| {
                            overlaps(path)
                                && (exclusions.is_excluded(path)
                                    || exclusions.excluded_parts(path, value).is_some())
                        });
                        let current = local_full.get(&conflict.path);
                        let excluded = if !local_has_excluded_overlap {
                            conflict.local_unredacted.filter(|unredacted| {
                                exclusions.is_excluded(&conflict.path)
                                    || exclusions
                                        .excluded_parts(&conflict.path, unredacted)
                                        .is_some()
                            })
                        } else if local_was_deleted
                            && conflict
                                .local_unredacted
                                .as_ref()
                                .is_some_and(|unredacted| {
                                    exclusions.redact_entry(&conflict.path, &mut unredacted.clone())
                                })
                        {
                            current.and_then(|current| {
                                exclusions.excluded_parts(&conflict.path, current)
                            })
                        } else {
                            None
                        };
                        if let Some(value) = excluded {
                            excluded_source.retain(|path, _| !overlaps(path));
                            excluded_source.insert(conflict.path.clone(), value);
                        }
                    }
                    exclusions.strip(&mut target);
                    let (restored, dropped) =
                        exclusions.restore_reporting_drops(&excluded_source, &target);
                    if let Some(path) = dropped.first() {
                        anyhow::bail!(
                            "reverting replaces or removes {path}, which holds settings excluded on this device, not reverting"
                        );
                    }
                    Ok(restored)
                },
            )
            .await?;
            engine.update(cx, |engine, cx| {
                if let Some(recent) = &mut engine.recent_conflicts {
                    recent
                        .conflicts
                        .retain(|conflict| !reverted_paths.contains(&conflict.path));
                    engine
                        .unannounced_conflict_paths
                        .retain(|path| !reverted_paths.contains(path));
                    if recent.conflicts.is_empty() {
                        engine.recent_conflicts = None;
                        engine.unannounced_conflict_paths.clear();
                    }
                }
                cx.notify();
            })
        })
    }

    pub fn erase_cloud_data(
        &mut self,
        scope: SyncedSettingsErasureScope,
        account_id: u32,
        expected_group_id: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if self.erase_in_flight {
            return Task::ready(Err(anyhow::anyhow!("an erase is already in progress")));
        }
        if self.server.account_id() != Some(account_id) {
            return Task::ready(Err(anyhow::anyhow!(OTHER_ACCOUNT_ERROR)));
        }
        if scope == SyncedSettingsErasureScope::Group && expected_group_id.is_none() {
            return Task::ready(Err(anyhow::anyhow!(
                "this device is not in a sync group, nothing to erase"
            )));
        }
        self.erase_in_flight = true;
        let server = self.server.clone();
        let fs = self.fs.clone();
        let state_file_path = self.state_file_path.clone();
        let state_write_lock = self.state_write_lock.clone();
        self.spawn_owned(cx, async move |engine, cx| {
            let result = async {
                server.erase(account_id, scope, expected_group_id).await?;
                let state = SyncState {
                    format_version: SYNC_STATE_FORMAT_VERSION,
                    user_id: Some(account_id),
                    ..SyncState::default()
                };
                {
                    let _state_write_guard = state_write_lock.lock().await;
                    persist_state(fs.as_ref(), &state_file_path, None, &state)
                        .await
                        .context(
                            "the cloud copy is erased, but the sync state could not be saved on this device",
                        )?;
                }
                let switched_off = engine.update(cx, |engine, cx| {
                    engine.state_generation += 1;
                    engine.state = Some(state);
                    engine.pending_decision = None;
                    engine.approved_first_sync = None;
                    engine.recent_conflicts = None;
                    engine.unannounced_conflict_paths.clear();
                    engine.status = SettingsSyncStatus::default();
                    cx.notify();
                    set_sync_enabled(false, fs.clone(), cx)
                })?;
                switched_off.await.context(
                    "the cloud copy is erased, but settings sync could not be turned off on this device",
                )?;
                engine.update(cx, |_, cx| cx.emit(SettingsSyncEvent::Erased))
            }
            .await;
            engine.update(cx, |engine, _| {
                engine.erase_in_flight = false;
                if result.is_err() {
                    engine.sync_now();
                }
            })?;
            result
        })
    }

    pub(crate) fn new(
        server: Arc<dyn SettingsSyncServer>,
        fs: Arc<dyn Fs>,
        document: SyncedDocument,
        state_file_path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Self {
        let (sync_tx, mut sync_rx) = mpsc::unbounded();

        let (mut document_file_rx, document_file_watcher) = watch_config_file(
            cx.background_executor(),
            fs.clone(),
            document.file_path.clone(),
        );
        let watch_task = cx.spawn(async move |engine, cx| {
            let _document_file_watcher = document_file_watcher;
            while let Some(content) = document_file_rx.next().await {
                let update_result = engine.update(cx, |engine, cx| {
                    if engine.see_text(&content) {
                        if engine.paused {
                            engine.paused = false;
                            cx.notify();
                        }
                        engine.schedule_sync();
                    }
                });
                if update_result.is_err() {
                    break;
                }
            }
        });

        let sync_task = cx.spawn(async move |engine, cx| {
            let mut retry_delay = None;
            loop {
                let mut triggers = match retry_delay {
                    Some(delay) => {
                        let mut retry_timer = cx.background_executor().timer(delay).fuse();
                        loop {
                            let trigger = futures::select_biased! {
                                trigger = sync_rx.next() => trigger,
                                _ = retry_timer => Some(SyncTrigger::Immediate),
                            };
                            let Some(trigger) = trigger else {
                                return;
                            };
                            let mut triggers = Vec::from([trigger]);
                            while let Ok(trigger) = sync_rx.try_recv() {
                                triggers.push(trigger);
                            }
                            if triggers
                                .iter()
                                .all(|trigger| *trigger == SyncTrigger::PollScheduleChanged)
                            {
                                continue;
                            }
                            break triggers;
                        }
                    }
                    None => {
                        let Ok(should_poll) = engine.read_with(cx, |engine, _| {
                            engine.syncing_account.is_some()
                                && !engine.paused
                                && engine.pending_decision.is_none()
                                && !engine.websocket_connected
                                && !engine.cloud_unavailable
                                && !engine.update_required_notified
                                && !engine.migration_required_notified
                                && engine.status.last_error.is_none()
                        }) else {
                            break;
                        };
                        let trigger = if should_poll {
                            let mut poll_timer = cx
                                .background_executor()
                                .timer(WS_DISCONNECTED_POLL_INTERVAL)
                                .fuse();
                            futures::select_biased! {
                                trigger = sync_rx.next() => trigger,
                                _ = poll_timer => Some(SyncTrigger::Immediate),
                            }
                        } else {
                            sync_rx.next().await
                        };
                        let Some(trigger) = trigger else {
                            break;
                        };
                        let mut triggers = Vec::from([trigger]);
                        while let Ok(trigger) = sync_rx.try_recv() {
                            triggers.push(trigger);
                        }
                        if triggers
                            .iter()
                            .all(|trigger| *trigger == SyncTrigger::PollScheduleChanged)
                        {
                            continue;
                        }
                        triggers
                    }
                };
                if !triggers.contains(&SyncTrigger::Immediate) {
                    cx.background_executor().timer(SYNC_DEBOUNCE).await;
                    while let Ok(trigger) = sync_rx.try_recv() {
                        triggers.push(trigger);
                    }
                }
                let Ok(already_synced) = engine.read_with(cx, |engine, _| {
                    triggers
                        .iter()
                        .all(|trigger| engine.already_synced(trigger))
                }) else {
                    break;
                };
                if already_synced {
                    continue;
                }
                let result = Self::run_sync(&engine, cx).await;
                retry_delay = match &result {
                    Err(error) if is_transient_failure(error) => Some(
                        retry_delay.map_or(SYNC_RETRY_INITIAL_DELAY, |previous_delay: Duration| {
                            (previous_delay * 2).min(SYNC_RETRY_MAX_DELAY)
                        }),
                    ),
                    _ => None,
                };
                if let Err(error) = &result {
                    log::error!("settings sync: sync cycle failed: {error:#}");
                }
                if engine
                    .update(cx, |engine, cx| engine.record_cycle_result(result, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        let websocket_connected = server.is_websocket_connected();
        let mut tasks = Vec::from([watch_task, sync_task]);
        if let Some(mut websocket_updates) = server.websocket_status_updates() {
            let websocket_task = cx.spawn(async move |engine, cx| {
                let mut was_connected = websocket_connected;
                while let Some(connected) = websocket_updates.next().await {
                    let update_result = engine.update(cx, |engine, cx| {
                        engine.websocket_connected = connected;
                        cx.notify();
                        if !was_connected && connected {
                            engine.sync_now();
                        } else if was_connected && !connected {
                            engine.send_trigger(SyncTrigger::PollScheduleChanged);
                        }
                    });
                    if update_result.is_err() {
                        break;
                    }
                    was_connected = connected;
                }
            });
            tasks.push(websocket_task);
        }

        let syncing_account = syncing_account(server.as_ref(), cx);
        Self {
            fs,
            server,
            document,
            state_file_path,
            strategy: None,
            state: None,
            last_seen_text: None,
            paused: false,
            pending_decision: None,
            approved_first_sync: None,
            recent_conflicts: None,
            unannounced_conflict_paths: BTreeSet::new(),
            status: SettingsSyncStatus::default(),
            update_required_notified: false,
            migration_required_notified: false,
            cloud_unavailable: false,
            flag_gate_notified: false,
            syncing_account,
            websocket_connected,
            failure_notified: false,
            hosts_revision: 0,
            state_generation: 0,
            state_write_lock: Arc::default(),
            erase_in_flight: false,
            state_load_task: Task::ready(()),
            membership_changes_in_flight: 0,
            owned_tasks: BTreeMap::new(),
            next_owned_task_id: 0,
            sync_tx,
            #[cfg(test)]
            before_apply_write_hook: None,
            #[cfg(test)]
            after_pending_push_persist_hook: None,
            _tasks: tasks,
            _subscriptions: Vec::from([
                cx.observe_global::<FeatureFlagStore>(Self::handle_inputs_changed),
                cx.observe_global::<SettingsStore>(Self::handle_inputs_changed),
            ]),
        }
    }

    pub(crate) fn handle_inputs_changed(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        let syncing_account = syncing_account(self.server.as_ref(), cx);
        if syncing_account == self.syncing_account {
            return;
        }
        if self.syncing_account.is_some() {
            self.state_generation += 1;
        }
        self.syncing_account = syncing_account;
        self.paused = false;
        self.approved_first_sync = None;
        self.pending_decision = None;
        self.clear_failure();
        if syncing_account.is_some() {
            self.schedule_sync();
        }
    }

    pub(crate) fn handle_remote_invalidated(&mut self, cx: &mut Context<Self>) {
        self.bump_hosts_revision(cx);
        self.schedule_sync();
    }

    pub(crate) fn schedule_sync(&mut self) {
        self.send_trigger(SyncTrigger::Debounced);
    }

    pub(crate) fn pause(&mut self, cx: &mut Context<Self>) {
        self.paused = true;
        cx.emit(SettingsSyncEvent::Paused);
        cx.notify();
    }

    pub(crate) fn handle_remote_changed(&mut self, group_id: &str, kind: &str, version: u64) {
        if kind != self.document.kind {
            return;
        }
        if self.state.as_ref().is_some_and(|state| {
            state
                .group_id
                .as_deref()
                .is_some_and(|our_group_id| our_group_id != group_id)
        }) {
            return;
        }
        self.send_trigger(SyncTrigger::RemoteChanged { version });
    }

    fn sync_now(&mut self) {
        self.send_trigger(SyncTrigger::Immediate);
    }

    fn host_operation<T: Send + 'static>(
        &mut self,
        account_id: u32,
        cx: &mut Context<Self>,
        request: impl AsyncFnOnce(Arc<dyn SettingsSyncServer>) -> Result<T> + 'static,
    ) -> Task<Result<T>> {
        if self.server.account_id() != Some(account_id) {
            return Task::ready(Err(anyhow::anyhow!(OTHER_ACCOUNT_ERROR)));
        }
        let server = self.server.clone();
        self.spawn_owned(cx, async move |engine, cx| {
            let result = request(server).await;
            if result.is_ok() {
                engine.update(cx, |engine, cx| engine.bump_hosts_revision(cx))?;
            }
            result
        })
    }

    fn bump_hosts_revision(&mut self, cx: &mut Context<Self>) {
        self.hosts_revision += 1;
        cx.notify();
    }

    fn already_synced(&self, trigger: &SyncTrigger) -> bool {
        match trigger {
            SyncTrigger::PollScheduleChanged => true,
            SyncTrigger::RemoteChanged { version } => self
                .state
                .as_ref()
                .filter(|state| state.pending_apply.is_none())
                .and_then(|state| state.base.as_ref())
                .is_some_and(|base| base.server_version >= *version),
            SyncTrigger::Debounced | SyncTrigger::Immediate => false,
        }
    }

    fn fence_holds(&self, generation: u64) -> bool {
        self.state_generation == generation
            && !self.erase_in_flight
            && self.membership_changes_in_flight == 0
    }

    fn cycle_may_proceed(&self, generation: u64, account_id: u32, cx: &App) -> bool {
        self.fence_holds(generation)
            && syncing_account(self.server.as_ref(), cx) == Some(account_id)
    }

    async fn finish_membership_change(
        engine: &WeakEntity<Self>,
        cx: &mut AsyncApp,
        account_id: u32,
        new_group_id: Option<String>,
    ) -> Result<()> {
        let (fs, server, state_file_path, state_write_lock) =
            engine.read_with(cx, |engine, _| {
                (
                    engine.fs.clone(),
                    engine.server.clone(),
                    engine.state_file_path.clone(),
                    engine.state_write_lock.clone(),
                )
            })?;
        let result = async {
            let Some(new_group_id) = new_group_id else {
                return Ok(());
            };
            let _state_write_guard = state_write_lock.lock().await;
            let Some(state) = update_state(fs.as_ref(), &state_file_path, |state| {
                if server.account_id() != Some(account_id) || state.user_id != Some(account_id) {
                    return false;
                }
                state.group_id = Some(new_group_id.clone());
                state.base = None;
                state.pending_pushes.clear();
                state.pending_apply = None;
                true
            })
            .await?
            else {
                return Ok(());
            };
            engine.update(cx, |engine, _| {
                engine.state = Some(state);
                engine.pending_decision = None;
                engine.approved_first_sync = None;
                engine.recent_conflicts = None;
                engine.unannounced_conflict_paths.clear();
            })
        }
        .await;
        engine.update(cx, |engine, cx| {
            engine.membership_changes_in_flight -= 1;
            cx.notify();
            engine.sync_now();
        })?;
        result
    }

    fn spawn_owned<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        operation: impl AsyncFnOnce(WeakEntity<Self>, &mut AsyncApp) -> Result<T> + 'static,
    ) -> Task<Result<T>> {
        let task_id = self.next_owned_task_id;
        self.next_owned_task_id += 1;
        let (result_tx, result_rx) = oneshot::channel();
        let task = cx.spawn(async move |engine, cx| {
            let result = operation(engine.clone(), cx).await;
            result_tx.send(result).ok();
            engine
                .update(cx, |engine, _| engine.owned_tasks.remove(&task_id))
                .ok();
        });
        self.owned_tasks.insert(task_id, task);
        cx.background_spawn(async move {
            result_rx
                .await
                .context("the settings sync operation was interrupted")?
        })
    }

    fn send_trigger(&mut self, trigger: SyncTrigger) {
        self.sync_tx.unbounded_send(trigger).ok();
    }

    fn record_cycle_result(&mut self, result: Result<CycleEnd>, cx: &mut Context<Self>) {
        match result {
            Ok(CycleEnd::Abandoned) => return,
            Ok(CycleEnd::Completed) => self.clear_failure(),
            Err(error) => {
                self.status.last_error = Some(format!("{error:#}"));
                self.cloud_unavailable = error.is::<SyncNotImplementedError>();
                let update_required = error.is::<UpdateRequired>();
                let migration_required = error.is::<MigrationRequired>();
                if update_required {
                    self.pending_decision = None;
                    if !self.update_required_notified {
                        cx.emit(SettingsSyncEvent::UpdateRequired);
                    }
                }
                if migration_required && !self.migration_required_notified {
                    cx.emit(SettingsSyncEvent::MigrationRequired);
                }
                self.update_required_notified = update_required;
                self.migration_required_notified = migration_required;
                let reported_elsewhere = self.cloud_unavailable
                    || update_required
                    || migration_required
                    || error.is::<InvalidLocalDocument>()
                    || error.downcast_ref::<ClientApiError>().is_some_and(|error| {
                        matches!(error, ClientApiError::ConnectionFailed { .. })
                    });
                if !self.failure_notified && !reported_elsewhere {
                    self.failure_notified = true;
                    cx.emit(SettingsSyncEvent::SyncFailed);
                }
            }
        }
        cx.notify();
    }

    fn see_text(&mut self, text: &str) -> bool {
        let is_new = self.last_seen_text.as_deref() != Some(text);
        if is_new {
            self.last_seen_text = Some(text.to_owned());
            self.failure_notified = false;
        }
        is_new
    }

    fn clear_failure(&mut self) {
        self.status.last_error = None;
        self.cloud_unavailable = false;
        self.failure_notified = false;
        self.update_required_notified = false;
        self.migration_required_notified = false;
    }

    async fn ensure_strategy(
        engine: &WeakEntity<Self>,
        cx: &mut AsyncApp,
    ) -> Result<Arc<dyn SyncStrategy>> {
        let (strategy, build_strategy) = engine.read_with(cx, |engine, _| {
            (engine.strategy.clone(), engine.document.build_strategy)
        })?;
        if let Some(strategy) = strategy {
            return Ok(strategy);
        }
        let strategy = cx.background_spawn(async move { build_strategy() }).await;
        engine.update(cx, |engine, _| {
            engine.strategy = Some(strategy.clone());
        })?;
        Ok(strategy)
    }

    async fn write_local_target(
        engine: &WeakEntity<Self>,
        cx: &mut AsyncApp,
        generation: u64,
        account_id: u32,
        group_id: String,
        build_target: impl 'static
        + Send
        + FnOnce(&dyn SyncStrategy, &PathMap, &ExclusionSet) -> Result<PathMap>,
    ) -> Result<()> {
        let strategy = Self::ensure_strategy(engine, cx).await?;
        let (fs, document_path) = engine.read_with(cx, |engine, _| {
            (engine.fs.clone(), engine.document.file_path.clone())
        })?;
        let text = fs
            .load(&document_path)
            .await
            .context("loading the settings file")?;
        let (text, new_text) = cx
            .background_spawn(async move {
                let local_doc = parse_local_document(&text)?;
                if let Some(problem) = invalid_exclusion_list(&local_doc)
                    .or_else(|| strategy.partial_exclusion(&local_doc))
                {
                    anyhow::bail!("{problem}, not changing the settings until it is fixed");
                }
                let local_full = strategy.flatten(&local_doc);
                let exclusions = exclusions_for(strategy.as_ref(), &local_doc);
                let target = build_target(strategy.as_ref(), &local_full, &exclusions)?;
                let new_text = strategy.apply(&text, &local_full, &target)?;
                anyhow::Ok((text, new_text))
            })
            .await?;
        if new_text != text {
            let expected_group_id = group_id.clone();
            anyhow::ensure!(
                Self::write_document_if_unchanged(
                    engine,
                    cx,
                    document_path,
                    text,
                    new_text,
                    account_id,
                    expected_group_id,
                    move |engine, _| {
                        engine.fence_holds(generation) && engine.in_group(account_id, &group_id)
                    }
                )
                .await?,
                "the settings file or the sync group changed while writing synced settings, try again"
            );
        }
        engine.update(cx, |engine, _| engine.sync_now())
    }

    async fn write_document_if_unchanged(
        engine: &WeakEntity<Self>,
        cx: &mut AsyncApp,
        document_path: PathBuf,
        expected_text: String,
        new_text: String,
        account_id: u32,
        group_id: String,
        still_valid: impl 'static + Fn(&Self, &App) -> bool,
    ) -> Result<bool> {
        let (fs, state_file_path, state_write_lock) = engine.read_with(cx, |engine, _| {
            (
                engine.fs.clone(),
                engine.state_file_path.clone(),
                engine.state_write_lock.clone(),
            )
        })?;
        let (result_tx, result_rx) = oneshot::channel();
        let engine = engine.clone();
        cx.update(|cx| {
            cx.global::<SettingsStore>()
                .enqueue_settings_file_job(move |mut cx| {
                    async move {
                        let result = async {
                            if !engine.read_with(&cx, |engine, cx| still_valid(engine, cx))? {
                                return Ok(false);
                            }
                            let settings_unchanged = fs
                                .load(&document_path)
                                .await
                                .is_ok_and(|text_on_disk| text_on_disk == expected_text);
                            if !settings_unchanged {
                                return Ok(false);
                            }
                            write_pre_apply_backup(fs.as_ref(), &state_file_path, &expected_text)
                                .await;
                            let _state_write_guard = state_write_lock.lock().await;
                            if !engine.read_with(&cx, |engine, cx| still_valid(engine, cx))? {
                                return Ok(false);
                            }
                            let (persisted_state, persisted_state_text) =
                                match load_state_file(fs.as_ref(), &state_file_path).await? {
                                    LoadedStateFile::Present { state, text } => (state, text),
                                    LoadedStateFile::Missing | LoadedStateFile::Corrupt { .. } => {
                                        return Ok(false);
                                    }
                                    LoadedStateFile::UpdateRequired => {
                                        return Err(anyhow::Error::new(UpdateRequired));
                                    }
                                };
                            if persisted_state.user_id != Some(account_id)
                                || !persisted_state.consented
                                || persisted_state.group_id.as_deref() != Some(group_id.as_str())
                                || persisted_state.pending_apply.is_some()
                            {
                                return Ok(false);
                            }
                            let written = fs
                                .write_if_unchanged_with_guard(
                                    document_path,
                                    expected_text,
                                    new_text.clone(),
                                    state_file_path,
                                    persisted_state_text,
                                )
                                .await
                                .context("writing the settings file")?;
                            if written {
                                engine.update(&mut cx, |engine, _| {
                                    engine.last_seen_text = Some(new_text);
                                })?;
                            }
                            Ok(written)
                        }
                        .await;
                        result_tx.send(result).ok();
                        Ok(())
                    }
                    .boxed_local()
                })
        });
        result_rx
            .await
            .context("the settings file write was dropped")?
    }

    async fn apply_document_and_commit_state(
        engine: &WeakEntity<Self>,
        cx: &mut AsyncApp,
        generation: u64,
        document_path: PathBuf,
        expected_settings_text: String,
        new_settings_text: String,
        expected_state_text: Option<String>,
        account_id: u32,
        group_id: String,
        staged_base_state: SyncState,
        next_base: SyncBase,
        still_valid: impl 'static + Fn(&Self, &App) -> bool,
    ) -> Result<LocalApplyOutcome> {
        let (fs, state_file_path, state_write_lock) = engine.read_with(cx, |engine, _| {
            (
                engine.fs.clone(),
                engine.state_file_path.clone(),
                engine.state_write_lock.clone(),
            )
        })?;
        let (result_tx, result_rx) = oneshot::channel();
        let engine = engine.clone();
        cx.update(|cx| {
            cx.global::<SettingsStore>()
                .enqueue_settings_file_job(move |mut cx| {
                    async move {
                        let result = async {
                            if !engine.read_with(&cx, |engine, cx| still_valid(engine, cx))? {
                                return Ok(LocalApplyOutcome::Aborted { rolled_back: None });
                            }
                            let settings_unchanged = fs
                                .load(&document_path)
                                .await
                                .is_ok_and(|text_on_disk| text_on_disk == expected_settings_text);
                            if !settings_unchanged {
                                return Ok(LocalApplyOutcome::Aborted { rolled_back: None });
                            }
                            write_pre_apply_backup(
                                fs.as_ref(),
                                &state_file_path,
                                &expected_settings_text,
                            )
                            .await;

                            let _state_write_guard = state_write_lock.lock().await;
                            if !engine.read_with(&cx, |engine, cx| still_valid(engine, cx))? {
                                return Ok(LocalApplyOutcome::Aborted { rolled_back: None });
                            }
                            let (persisted_state, persisted_text) =
                                match load_state_file(fs.as_ref(), &state_file_path).await? {
                                    LoadedStateFile::Present { state, text } => (state, text),
                                    LoadedStateFile::Missing | LoadedStateFile::Corrupt { .. } => {
                                        return Ok(LocalApplyOutcome::Aborted {
                                            rolled_back: None,
                                        });
                                    }
                                    LoadedStateFile::UpdateRequired => {
                                        return Err(anyhow::Error::new(UpdateRequired));
                                    }
                                };
                            if persisted_state.user_id != Some(account_id)
                                || !persisted_state.consented
                                || persisted_state.group_id.as_deref() != Some(group_id.as_str())
                                || expected_state_text.as_deref() != Some(persisted_text.as_str())
                                || persisted_state.pending_apply.is_some()
                            {
                                return Ok(LocalApplyOutcome::Aborted { rolled_back: None });
                            }
                            let settings_unchanged = fs
                                .load(&document_path)
                                .await
                                .is_ok_and(|text_on_disk| text_on_disk == expected_settings_text);
                            if !settings_unchanged {
                                return Ok(LocalApplyOutcome::Aborted { rolled_back: None });
                            }
                            let mut staged_state = staged_base_state;
                            staged_state.format_version = SYNC_STATE_FORMAT_VERSION;
                            staged_state.pending_apply = Some(PendingApply {
                                group_id: group_id.clone(),
                                expected_settings_hash: sha256_hex(&expected_settings_text),
                                target_settings_hash: sha256_hex(&new_settings_text),
                                next_base: next_base.clone(),
                            });
                            let staged_state_text = match persist_state(
                                fs.as_ref(),
                                &state_file_path,
                                Some(&persisted_text),
                                &staged_state,
                            )
                            .await
                            {
                                Ok(Some(staged_text)) => staged_text,
                                Ok(None) => {
                                    return Ok(LocalApplyOutcome::Aborted { rolled_back: None });
                                }
                                Err(error) => {
                                    return Ok(LocalApplyOutcome::StageFailed(
                                        error.context("persisting sync state"),
                                    ));
                                }
                            };
                            engine
                                .update(&mut cx, |engine, _| {
                                    if engine.state_generation == generation {
                                        engine.state = Some(staged_state.clone());
                                    }
                                })
                                .ok();

                            #[cfg(test)]
                            if let Some(hook) = engine
                                .update(&mut cx, |engine, _| engine.before_apply_write_hook.take())
                                .ok()
                                .flatten()
                            {
                                hook().await;
                            }

                            let written = fs
                                .write_if_unchanged_with_guard(
                                    document_path,
                                    expected_settings_text,
                                    new_settings_text.clone(),
                                    state_file_path.clone(),
                                    staged_state_text.clone(),
                                )
                                .await
                                .context("writing the settings file");
                            match written {
                                Ok(true) => {}
                                Ok(false) => {
                                    let mut rollback_state = staged_state;
                                    rollback_state.pending_apply = None;
                                    let rolled_back = match persist_state(
                                        fs.as_ref(),
                                        &state_file_path,
                                        Some(&staged_state_text),
                                        &rollback_state,
                                    )
                                    .await
                                    {
                                        Ok(Some(rolled_back_text)) => {
                                            engine
                                                .update(&mut cx, |engine, _| {
                                                    if engine.state_generation == generation {
                                                        engine.state =
                                                            Some(rollback_state.clone());
                                                    }
                                                })
                                                .ok();
                                            Some((rollback_state, rolled_back_text))
                                        }
                                        Ok(None) => None,
                                        Err(rollback_error) => {
                                            log::warn!(
                                                "settings sync: failed to roll back pending apply after settings file changed: {rollback_error:#}"
                                            );
                                            None
                                        }
                                    };
                                    return Ok(LocalApplyOutcome::Aborted { rolled_back });
                                }
                                Err(write_error) => {
                                    let mut rollback_state = staged_state;
                                    rollback_state.pending_apply = None;
                                    match persist_state(
                                        fs.as_ref(),
                                        &state_file_path,
                                        Some(&staged_state_text),
                                        &rollback_state,
                                    )
                                    .await
                                    {
                                        Ok(Some(_)) => {
                                            engine
                                                .update(&mut cx, |engine, _| {
                                                    if engine.state_generation == generation {
                                                        engine.state = Some(rollback_state);
                                                    }
                                                })
                                                .ok();
                                        }
                                        Ok(None) => {}
                                        Err(rollback_error) => {
                                            log::warn!(
                                                "settings sync: failed to roll back pending apply after settings write failed: {rollback_error:#}"
                                            );
                                        }
                                    }
                                    return Ok(LocalApplyOutcome::WriteFailed(write_error));
                                }
                            }

                            engine
                                .update(&mut cx, |engine, _| {
                                    engine.last_seen_text = Some(new_settings_text);
                                })
                                .ok();

                            let mut committed_state = staged_state;
                            committed_state.base = Some(next_base);
                            committed_state.pending_apply = None;
                            match persist_state(
                                fs.as_ref(),
                                &state_file_path,
                                Some(&staged_state_text),
                                &committed_state,
                            )
                            .await
                            {
                                Ok(Some(_)) => {
                                    engine
                                        .update(&mut cx, |engine, _| {
                                            if engine.state_generation == generation {
                                                engine.state = Some(committed_state);
                                            }
                                        })
                                        .ok();
                                    Ok(LocalApplyOutcome::Committed)
                                }
                                Ok(None) => Ok(LocalApplyOutcome::StateChangedAfterWrite),
                                Err(error) => Ok(LocalApplyOutcome::CommitFailed(
                                    error.context("persisting sync state"),
                                )),
                            }
                        }
                        .await;
                        result_tx.send(result).ok();
                        Ok(())
                    }
                    .boxed_local()
                })
        });
        result_rx
            .await
            .context("the settings file write was dropped")?
    }

    async fn reconcile_pending_apply(
        cycle_state: &mut CycleState<'_>,
        state: &mut SyncState,
        document_path: &Path,
        cx: &mut AsyncApp,
    ) -> Result<CycleEnd> {
        let Some(pending) = state.pending_apply.take() else {
            return Ok(CycleEnd::Completed);
        };
        if state.group_id.as_deref() != Some(pending.group_id.as_str()) {
            log::warn!("settings sync: discarding pending apply for another sync group");
        } else {
            let settings_text = match cycle_state.fs.load(document_path).await {
                Ok(text) => text,
                Err(error)
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
                {
                    String::new()
                }
                Err(error) => return Err(error).context("reading the settings file"),
            };
            let current_hash = sha256_hex(&settings_text);
            if current_hash == pending.target_settings_hash {
                log::info!(
                    "settings sync: recovered an applied settings change after interruption"
                );
                state.base = Some(pending.next_base);
                state.retain_active_pending_pushes();
            } else if current_hash == pending.expected_settings_hash {
                log::info!("settings sync: discarding an unapplied pending settings change");
            } else {
                log::warn!(
                    "settings sync: settings file diverged after an interrupted apply, asking before merging"
                );
                state.base = None;
                state.pending_pushes.clear();
            }
        }
        if !cycle_state.may_proceed(cx)? {
            return Ok(CycleEnd::Abandoned);
        }
        cycle_state.store_and_advance(cx, state.clone()).await
    }

    fn in_group(&self, account_id: u32, group_id: &str) -> bool {
        self.server.account_id() == Some(account_id)
            && self.state.as_ref().is_some_and(|state| {
                state.user_id == Some(account_id) && state.group_id.as_deref() == Some(group_id)
            })
    }

    async fn run_sync(engine: &WeakEntity<Self>, cx: &mut AsyncApp) -> Result<CycleEnd> {
        let (generation, enabled, paused, flag_enabled, account_id) =
            engine.read_with(cx, |engine, cx| {
                let generation = engine.state_generation;
                (
                    engine.fence_holds(generation).then_some(generation),
                    sync_enabled(cx),
                    engine.paused,
                    cx.has_flag::<SettingsSyncFeatureFlag>(),
                    syncing_account(engine.server.as_ref(), cx),
                )
            })?;
        let Some(generation) = generation else {
            return Ok(CycleEnd::Abandoned);
        };
        if !flag_enabled {
            if enabled {
                engine.update(cx, |engine, _| {
                    if !engine.flag_gate_notified {
                        engine.flag_gate_notified = true;
                        log::warn!(
                            "settings sync: enabled in settings, but the feature flag is off; \
                             not syncing"
                        );
                    }
                })?;
            }
            return Ok(CycleEnd::Completed);
        }
        if paused {
            return Ok(CycleEnd::Abandoned);
        }
        let Some(account_id) = account_id else {
            return Ok(CycleEnd::Completed);
        };
        match Self::run_cycle(engine, cx, generation, account_id).await {
            Err(error)
                if !engine.read_with(cx, |engine, cx| {
                    engine.cycle_may_proceed(generation, account_id, cx)
                })? =>
            {
                log::info!("settings sync: a cycle that may no longer proceed failed: {error:#}");
                Ok(CycleEnd::Abandoned)
            }
            result => result,
        }
    }

    async fn run_cycle(
        engine: &WeakEntity<Self>,
        cx: &mut AsyncApp,
        generation: u64,
        account_id: u32,
    ) -> Result<CycleEnd> {
        let (fs, server, state_file_path, document_kind, document_path) =
            engine.read_with(cx, |engine, _| {
                (
                    engine.fs.clone(),
                    engine.server.clone(),
                    engine.state_file_path.clone(),
                    engine.document.kind,
                    engine.document.file_path.clone(),
                )
            })?;
        let strategy = Self::ensure_strategy(engine, cx).await?;
        let schema_epoch = strategy.schema_epoch();

        let (stored_state, text_before_sync, state_file_was_corrupt) =
            match load_state_file(fs.as_ref(), &state_file_path).await? {
                LoadedStateFile::Present { state, text } => (state, Some(text), false),
                LoadedStateFile::Missing => (SyncState::default(), Some(String::new()), false),
                LoadedStateFile::Corrupt { text } => (SyncState::default(), text, true),
                LoadedStateFile::UpdateRequired => return Err(anyhow::Error::new(UpdateRequired)),
            };
        let mut state = stored_state.clone();
        let mut cycle_state = CycleState {
            engine,
            fs: fs.as_ref(),
            state_file_path: &state_file_path,
            state_before_sync: stored_state,
            text_before_sync,
            generation,
            account_id,
        };
        if state_file_was_corrupt && cycle_state.may_proceed(cx)? {
            engine.update(cx, |engine, _| {
                if engine.state_generation == generation {
                    engine.state = None;
                }
            })?;
        }
        if state.user_id != Some(account_id) {
            if state.user_id.is_some() {
                log::info!("settings sync: signed into another account, starting over");
            }
            state = SyncState {
                user_id: Some(account_id),
                ..SyncState::default()
            };
        }
        state.format_version = SYNC_STATE_FORMAT_VERSION;

        if !state.consented {
            return cycle_state.ask(cx, PendingDecision::Consent, state).await;
        }
        if state
            .base
            .as_ref()
            .is_some_and(|base| base.schema_epoch > schema_epoch)
        {
            return Err(anyhow::Error::new(UpdateRequired));
        }
        if state.pending_apply.is_some()
            && Self::reconcile_pending_apply(&mut cycle_state, &mut state, &document_path, cx)
                .await?
                == CycleEnd::Abandoned
        {
            return Ok(CycleEnd::Abandoned);
        }
        if state
            .base
            .as_ref()
            .is_some_and(|base| base.schema_epoch > schema_epoch)
        {
            return Err(anyhow::Error::new(UpdateRequired));
        }

        let local_text = fs.load(&document_path).await;
        engine.update(cx, |engine, _| match &local_text {
            Ok(local_text) => {
                engine.see_text(local_text);
            }
            Err(_) => engine.last_seen_text = None,
        })?;
        let local_text = local_text.context("reading the settings file")?;
        let local_doc = parse_local_document(&local_text).context(InvalidLocalDocument)?;
        let enabled_in_file = local_doc
            .get(SETTINGS_SYNC_KEY)
            .and_then(|settings_sync| settings_sync.get(SETTINGS_SYNC_ENABLED_KEY))
            == Some(&Value::Bool(true));
        if !enabled_in_file {
            return Ok(CycleEnd::Abandoned);
        }
        let migration_required = cx
            .background_spawn({
                let strategy = strategy.clone();
                let local_text = local_text.clone();
                async move { strategy.migrate(&local_text) }
            })
            .await
            .context("checking the settings file for deprecated settings")?
            .is_some();
        if migration_required {
            return Err(anyhow::Error::new(MigrationRequired));
        }
        if let Some(problem) =
            invalid_exclusion_list(&local_doc).or_else(|| strategy.partial_exclusion(&local_doc))
        {
            anyhow::bail!("{problem}, not syncing until it is fixed");
        }
        let local_full = Arc::new(strategy.flatten(&local_doc));

        let mut attempts = 0;
        let outcome = loop {
            state.retain_active_pending_pushes();
            let check_version = state
                .pending_pushes
                .iter()
                .map(|pending| pending.expected_version)
                .min();
            let GetSyncedSettingsResponse {
                group_id,
                synced_settings: remote,
                checked_version,
            } = server
                .fetch(account_id, document_kind, check_version)
                .await
                .context("fetching synced settings")?;
            if !cycle_state.may_proceed(cx)? {
                return Ok(CycleEnd::Abandoned);
            }
            let base_version = state.base.as_ref().map(|base| base.server_version);
            state.pending_pushes.retain(|pending| {
                group_id.as_deref() == Some(pending.group_id.as_str())
                    && base_version.is_none_or(|version| version < pending.expected_version)
            });
            if let Some(checked_expected_version) = check_version
                && state
                    .pending_pushes
                    .iter()
                    .any(|pending| pending.expected_version == checked_expected_version)
            {
                match checked_version {
                    Some(CheckedVersionStatus::Found { operation_id }) => {
                        if let Some(matched) = operation_id.as_deref().and_then(|operation_id| {
                            state.pending_pushes.iter().find(|pending| {
                                pending.expected_version == checked_expected_version
                                    && pending.operation_id == operation_id
                            })
                        }) {
                            log::info!("settings sync: the cloud holds a push that got no answer");
                            state.base = Some(matched.base.clone());
                        }
                        state
                            .pending_pushes
                            .retain(|pending| pending.expected_version > checked_expected_version);
                        if cycle_state.store_and_advance(cx, state.clone()).await?
                            == CycleEnd::Abandoned
                        {
                            return Ok(CycleEnd::Abandoned);
                        }
                        if !state.pending_pushes.is_empty() {
                            continue;
                        }
                    }
                    Some(CheckedVersionStatus::NotReached) => {}
                    Some(CheckedVersionStatus::Pruned) | None => {
                        log::warn!(
                            "settings sync: could not verify whether a prior push committed, asking before merging"
                        );
                        state.base = None;
                        state.pending_pushes.clear();
                        if cycle_state.store_and_advance(cx, state.clone()).await?
                            == CycleEnd::Abandoned
                        {
                            return Ok(CycleEnd::Abandoned);
                        }
                    }
                }
            }
            let cloud_copy_lost = match (&state.group_id, &group_id) {
                (Some(known_group_id), Some(group_id)) if known_group_id != group_id => true,
                _ => state.base.is_some() && (group_id.is_none() || remote.is_none()),
            };
            state.group_id.clone_from(&group_id);
            if cloud_copy_lost {
                log::warn!(
                    "settings sync: this device left its sync group or the cloud copy was erased, asking before syncing again"
                );
                state.base = None;
                state.pending_pushes.clear();
                state.pending_apply = None;
                state.consented = false;
                return cycle_state.ask(cx, PendingDecision::Consent, state).await;
            }
            let Some(group_id) = group_id else {
                let hosts = server
                    .list_hosts(account_id)
                    .await
                    .context("listing settings sync devices")?;
                return cycle_state
                    .ask(cx, PendingDecision::JoinGroup { account_id, hosts }, state)
                    .await;
            };

            if let Some(remote) = &remote {
                if remote.schema_epoch > schema_epoch {
                    cycle_state.store(cx, state).await?;
                    return Err(anyhow::Error::new(UpdateRequired));
                }
                anyhow::ensure!(
                    remote.doc.is_object(),
                    "the cloud copy of the settings is not a settings document, not syncing"
                );
                if let Some(problem) = invalid_exclusion_list(&remote.doc) {
                    anyhow::bail!(
                        "the cloud copy of the settings is not valid, erase it to sync again: {problem}"
                    );
                }
            }
            let remote_migrated = remote
                .as_ref()
                .is_some_and(|remote| remote.schema_epoch < schema_epoch);
            let needs_base_migration = state
                .base
                .as_ref()
                .is_some_and(|base| base.schema_epoch < schema_epoch);
            let (remote, remote_had_excluded) = match remote {
                Some(remote) if remote_migrated => {
                    let mut pre_migration_exclusions = strategy.built_in_exclusions();
                    if let Some(exclusion_list) = merged_exclusion_list_from_docs(
                        state.base.as_ref().map(|base| &base.doc),
                        &local_doc,
                        Some(&remote.doc),
                    ) {
                        pre_migration_exclusions.extend_from_list(&exclusion_list);
                    }
                    let (remote, had_excluded) =
                        migrate_remote(&strategy, remote, &pre_migration_exclusions, cx).await?;
                    (Some(remote), had_excluded)
                }
                remote => (remote, false),
            };
            if let Some(remote) = &remote {
                if remote_migrated {
                    anyhow::ensure!(
                        remote.doc.is_object(),
                        "the cloud copy of the settings is not a settings document, not syncing"
                    );
                }
                if let Some(problem) = invalid_exclusion_list(&remote.doc)
                    .or_else(|| strategy.partial_exclusion(&remote.doc))
                {
                    anyhow::bail!(
                        "the cloud copy of the settings is not valid, erase it to sync again: {problem}"
                    );
                }
            }

            let remote_full = remote
                .as_ref()
                .map(|remote| strategy.flatten(&remote.doc))
                .unwrap_or_default();
            let base_full =
                match &state.base {
                    Some(base) if needs_base_migration => Some(strategy.flatten(
                        &migrate_doc_in_background(&strategy, base.doc.clone(), cx).await?,
                    )),
                    Some(base) => Some(strategy.flatten(&base.doc)),
                    None => None,
                };
            let base_server_version = state.base.as_ref().map(|base| base.server_version);
            let (remote, remote_full, views) = cx
                .background_spawn({
                    let strategy = strategy.clone();
                    let local_full = local_full.clone();
                    async move {
                        let views = cycle_views(
                            strategy.as_ref(),
                            base_full.as_ref(),
                            base_server_version,
                            &local_full,
                            &remote_full,
                            remote.as_ref(),
                            remote_migrated,
                        );
                        (remote, remote_full, views)
                    }
                })
                .await;
            let CycleViews {
                exclusions,
                local: local_view,
                remote: remote_paths,
                base: base_paths,
            } = views;

            let needs_first_sync_choice = match &remote {
                Some(_) => local_view != remote_paths,
                None => !local_view.is_empty(),
            };
            let (merge, first_sync_choice) = match (&base_paths, &remote) {
                (Some(base_paths), _) => (
                    merge_three_way(base_paths, &local_view, &remote_paths),
                    None,
                ),
                (None, remote) if needs_first_sync_choice => {
                    let preview = FirstSyncPreview {
                        account_id,
                        group_id: group_id.clone(),
                        remote_version: remote.as_ref().map(|remote| remote.version),
                        local: local_view.clone(),
                        remote: remote_paths.clone(),
                    };
                    let choice = engine.update(cx, |engine, _| {
                        let approved = engine.approved_first_sync.as_ref()?;
                        (approved.preview == preview).then_some(approved.choice)
                    })?;
                    let Some(choice) = choice else {
                        engine.update(cx, |engine, _| engine.approved_first_sync = None)?;
                        return cycle_state
                            .ask(cx, PendingDecision::FirstSync(preview), state)
                            .await;
                    };
                    (preview.merge(choice), Some(choice))
                }
                (None, _) => (
                    merge_three_way(&PathMap::new(), &local_view, &remote_paths),
                    None,
                ),
            };
            set_pending_decision(engine, None, cx)?;

            let (target, dropped) = exclusions.restore_reporting_drops(&local_full, &merge.merged);
            if let Some(path) = dropped.first() {
                if base_paths.is_none() {
                    engine.update(cx, |engine, _| engine.approved_first_sync = None)?;
                }
                anyhow::bail!(
                    "the synced settings replace or remove {path}, which holds settings excluded on this device; exclude {path} or move the excluded settings before syncing"
                );
            }

            if let Some(current_remote) = &remote
                && !remote_had_excluded
                && remote_full == merge.merged
            {
                break CycleOutcome {
                    group_id,
                    new_base: base_from_remote(current_remote),
                    pushed: false,
                    remote,
                    local_view,
                    merged: merge.merged,
                    target,
                    conflicts: merge.conflicts,
                    exclusions,
                };
            }

            let pointers = exclusions.pointers();
            anyhow::ensure!(
                pointers.len() <= MAX_EXCLUSIONS,
                "the settings exclude {} paths from the sync, the built-in ones included, and the cloud accepts {MAX_EXCLUSIONS}; not uploading until some are removed",
                pointers.len()
            );
            if !cycle_state
                .inputs_unchanged(cx, &document_path, &local_text)
                .await?
            {
                log::info!("settings sync: inputs changed mid-cycle, skipping the push");
                cycle_state.reschedule(cx)?;
                return Ok(CycleEnd::Abandoned);
            }
            let doc = strategy.unflatten(&merge.merged);
            let expected_version = remote.as_ref().map_or(1, |remote| remote.version + 1);
            let empty_base = PathMap::new();
            let rebase_base = match base_paths.as_ref() {
                Some(base_paths) => base_paths,
                None if first_sync_choice == Some(FirstSyncChoice::ReplaceLocal) => &local_view,
                None => &empty_base,
            };
            let rebased = base_after_push(rebase_base, &local_view, &merge.merged);
            let rebased_version = if rebased == merge.merged {
                expected_version
            } else {
                state.base.as_ref().map_or(0, |base| base.server_version)
            };
            let rebased_doc = strategy.unflatten(&rebased);
            let pushed_base = SyncBase {
                server_version: rebased_version,
                schema_epoch,
                doc: rebased_doc,
            };
            let reused_operation_id = state
                .pending_pushes
                .iter()
                .find(|existing| {
                    existing.group_id == group_id
                        && existing.expected_version == expected_version
                        && existing.base == pushed_base
                })
                .map(|existing| existing.operation_id.clone());
            let newly_reserved = reused_operation_id.is_none();
            let operation_id = reused_operation_id.unwrap_or_else(|| Uuid::new_v4().to_string());
            if newly_reserved {
                let pending_push = PendingPush {
                    operation_id: operation_id.clone(),
                    group_id: group_id.clone(),
                    expected_version,
                    base: pushed_base,
                    created_at_unix_secs: now_unix_secs(),
                };
                match cycle_state
                    .store_pending_push(cx, &mut state, &document_path, &local_text, pending_push)
                    .await?
                {
                    PendingPushReservation::Reserved => {}
                    PendingPushReservation::ReconciliationRequired => {
                        engine.update(cx, |engine, _| engine.approved_first_sync = None)?;
                        continue;
                    }
                    PendingPushReservation::Abandoned => {
                        return Ok(CycleEnd::Abandoned);
                    }
                }
            }
            #[cfg(test)]
            if let Some(hook) = engine
                .update(cx, |engine, _| {
                    engine.after_pending_push_persist_hook.take()
                })
                .ok()
                .flatten()
            {
                hook().await;
            }
            if !cycle_state
                .inputs_unchanged(cx, &document_path, &local_text)
                .await?
            {
                log::info!("settings sync: inputs changed before push, skipping the push");
                if newly_reserved {
                    if let Err(remove_error) = cycle_state
                        .remove_unsent_pending_push(cx, &mut state, &operation_id)
                        .await
                    {
                        log::warn!(
                            "settings sync: failed to remove unsent pending push: {remove_error:#}"
                        );
                    }
                }
                if cycle_state.may_proceed(cx)? {
                    cycle_state.reschedule(cx)?;
                }
                return Ok(CycleEnd::Abandoned);
            }
            let push_result = match server
                .push(
                    account_id,
                    UpdateSyncedSettingsBody {
                        kind: document_kind.to_string(),
                        base_version: remote.as_ref().map(|remote| remote.version),
                        schema_epoch,
                        doc: doc.clone(),
                        expected_group_id: group_id.clone(),
                        exclusions: pointers,
                        operation_id: operation_id.clone(),
                    },
                )
                .await
            {
                Ok(push_result) => push_result,
                Err(error) => {
                    if newly_reserved && is_definitive_non_commit_error(&error) {
                        if let Err(remove_error) = cycle_state
                            .remove_pending_push(cx, &mut state, &operation_id)
                            .await
                        {
                            log::warn!(
                                "settings sync: failed to remove rejected pending push: {remove_error:#}"
                            );
                        }
                    }
                    return Err(error).context("pushing synced settings");
                }
            };

            match push_result {
                UpdateSyncedSettingsResult::Written(UpdateSyncedSettingsResponse { version }) => {
                    state
                        .pending_pushes
                        .retain(|pending| pending.expected_version > version);
                    break CycleOutcome {
                        group_id,
                        remote,
                        local_view,
                        merged: merge.merged,
                        target,
                        conflicts: merge.conflicts,
                        new_base: SyncBase {
                            server_version: version,
                            schema_epoch,
                            doc,
                        },
                        pushed: true,
                        exclusions,
                    };
                }
                UpdateSyncedSettingsResult::Conflict => {
                    if newly_reserved
                        && cycle_state
                            .remove_pending_push(cx, &mut state, &operation_id)
                            .await?
                            == CycleEnd::Abandoned
                    {
                        return Ok(CycleEnd::Abandoned);
                    }
                    wait_before_next_attempt(&mut attempts, cx).await?;
                }
                UpdateSyncedSettingsResult::HostNotRegistered => {
                    if newly_reserved
                        && cycle_state
                            .remove_pending_push(cx, &mut state, &operation_id)
                            .await?
                            == CycleEnd::Abandoned
                    {
                        return Ok(CycleEnd::Abandoned);
                    }
                    log::info!("settings sync: this device left its sync group, restarting");
                    cycle_state.reschedule(cx)?;
                    return Ok(CycleEnd::Abandoned);
                }
                UpdateSyncedSettingsResult::Busy => {
                    if newly_reserved
                        && cycle_state
                            .remove_pending_push(cx, &mut state, &operation_id)
                            .await?
                            == CycleEnd::Abandoned
                    {
                        return Ok(CycleEnd::Abandoned);
                    }
                    log::info!(
                        "settings sync: another change of the account is in progress, rescheduling"
                    );
                    cx.background_executor().timer(push_retry_jitter()).await;
                    cycle_state.reschedule(cx)?;
                    return Ok(CycleEnd::Abandoned);
                }
            }
        };

        let CycleOutcome {
            group_id,
            remote,
            local_view,
            merged,
            target,
            conflicts,
            new_base,
            pushed,
            exclusions,
        } = outcome;

        let conflicts = conflicts
            .into_iter()
            .filter(|path| local_view.get(path) != merged.get(path))
            .collect::<Vec<_>>();
        let mut host_labels = BTreeMap::new();
        if !conflicts.is_empty() {
            match server.list_hosts(account_id).await {
                Ok(hosts) => {
                    host_labels.extend(hosts.into_iter().map(|host| (host.system_id, host.label)))
                }
                Err(error) => {
                    log::warn!("settings sync: could not name the devices of a conflict: {error:#}")
                }
            }
            if let Some(this_system_id) = server.system_id() {
                host_labels.remove(&this_system_id);
            }
        }
        let conflicts = conflicts
            .into_iter()
            .map(|path| Conflict {
                local: local_view.get(&path).cloned(),
                local_unredacted: local_full.get(&path).cloned(),
                remote: value_under(&merged, &path),
                changed_by: remote
                    .as_ref()
                    .and_then(|remote| host_labels.get(conflict_author(remote, &path)).cloned()),
                path,
            })
            .collect::<Vec<_>>();

        let (synced_view, new_text) = cx
            .background_spawn({
                let strategy = strategy.clone();
                let local_text = local_text.clone();
                let merged = merged.clone();
                async move {
                    let new_text = if target == *local_full {
                        Ok(local_text)
                    } else {
                        strategy.apply(&local_text, &local_full, &target)
                    };
                    (exclusions.local_view(&target, merged.keys()), new_text)
                }
            })
            .await;
        let new_base_server_version = new_base.server_version;
        let applied_base = if synced_view == merged {
            new_base
        } else {
            SyncBase {
                schema_epoch,
                doc: strategy.unflatten(&synced_view),
                ..new_base
            }
        };
        let pushed_base = pushed.then(|| {
            let server_version = if local_view == merged {
                new_base_server_version
            } else {
                state.base.as_ref().map_or(0, |base| base.server_version)
            };
            SyncBase {
                server_version,
                schema_epoch,
                doc: strategy.unflatten(&local_view),
            }
        });
        let inputs_unchanged = cycle_state
            .inputs_unchanged(cx, &document_path, &local_text)
            .await?;
        let mut applied = false;
        let mut paused = false;
        let mut state_persisted = None;
        match new_text {
            Ok(new_text) if inputs_unchanged && new_text == local_text => {
                applied = true;
            }
            Ok(new_text) if inputs_unchanged => {
                let mut staged_base_state = state.clone();
                if let Some(pushed_base) = &pushed_base {
                    staged_base_state.base = Some(pushed_base.clone());
                }
                let outcome = Self::apply_document_and_commit_state(
                    engine,
                    cx,
                    generation,
                    document_path.clone(),
                    local_text,
                    new_text.clone(),
                    cycle_state.text_before_sync.clone(),
                    account_id,
                    group_id.clone(),
                    staged_base_state,
                    applied_base.clone(),
                    move |engine, cx| engine.cycle_may_proceed(generation, account_id, cx),
                )
                .await?;
                match outcome {
                    LocalApplyOutcome::Committed => {
                        applied = true;
                        state_persisted = Some(Ok(CycleEnd::Completed));
                    }
                    LocalApplyOutcome::CommitFailed(error) => {
                        applied = true;
                        state_persisted = Some(Err(error));
                    }
                    LocalApplyOutcome::StateChangedAfterWrite => {
                        applied = true;
                        log::info!(
                            "settings sync: another Zed process changed the sync state mid-cycle, rescheduling"
                        );
                        cycle_state.reschedule(cx)?;
                        state_persisted = Some(Ok(CycleEnd::Abandoned));
                    }
                    LocalApplyOutcome::StageFailed(error) => {
                        state_persisted = Some(Err(error));
                    }
                    LocalApplyOutcome::WriteFailed(error) => {
                        state_persisted = Some(Err(error));
                    }
                    LocalApplyOutcome::Aborted { rolled_back } => {
                        if let Some((rolled_back_state, rolled_back_text)) = rolled_back {
                            cycle_state.state_before_sync = rolled_back_state;
                            cycle_state.text_before_sync = Some(rolled_back_text);
                        }
                        if pushed
                            && fs
                                .load(&document_path)
                                .await
                                .is_ok_and(|text_on_disk| text_on_disk == new_text)
                        {
                            applied = true;
                        } else {
                            log::info!(
                                "settings sync: settings file or sync state changed mid-cycle, rescheduling"
                            );
                            cycle_state.reschedule(cx)?;
                        }
                    }
                }
            }
            Ok(new_text) => {
                if pushed
                    && fs
                        .load(&document_path)
                        .await
                        .is_ok_and(|text_on_disk| text_on_disk == new_text)
                {
                    applied = true;
                } else {
                    log::info!(
                        "settings sync: settings file or sync state changed mid-cycle, rescheduling"
                    );
                    cycle_state.reschedule(cx)?;
                }
            }
            Err(error) if inputs_unchanged => {
                log::error!("settings sync: pausing, could not apply synced settings: {error:#}");
                engine.update(cx, |engine, cx| engine.pause(cx))?;
                paused = true;
            }
            Err(_) => {
                log::info!("settings sync: inputs changed mid-cycle, skipping the apply");
                cycle_state.reschedule(cx)?;
            }
        }

        let stored = match state_persisted {
            Some(stored) => stored,
            None => {
                if applied {
                    state.base = Some(applied_base);
                } else if let Some(pushed_base) = pushed_base {
                    state.base = Some(pushed_base);
                }
                state.pending_apply = None;
                cycle_state.store(cx, state).await
            }
        };
        if !applied && !pushed {
            return if paused {
                stored
            } else {
                stored.map(|_| CycleEnd::Abandoned)
            };
        }
        let cycle_completed = stored.as_ref().ok() == Some(&CycleEnd::Completed);
        engine.update(cx, |engine, cx| {
            if engine.state_generation != generation {
                return;
            }
            if applied {
                engine.approved_first_sync = None;
                if cycle_completed {
                    engine
                        .status
                        .last_synced
                        .insert(account_id, SystemTime::now());
                }
            }
            let same_batch = engine.recent_conflicts.as_ref().is_some_and(|recent| {
                recent.account_id == account_id && recent.group_id == group_id
            });
            if !same_batch {
                engine.unannounced_conflict_paths.clear();
            }
            let mut retained = engine
                .recent_conflicts
                .take()
                .filter(|recent| recent.account_id == account_id && recent.group_id == group_id)
                .map(|recent| recent.conflicts)
                .unwrap_or_default();
            let conflict_paths = conflicts
                .iter()
                .map(|conflict| &conflict.path)
                .collect::<BTreeSet<_>>();
            retained.retain(|recent| {
                value_under(&merged, &recent.path) == recent.remote
                    && !conflict_paths.contains(&recent.path)
            });
            retained.extend(conflicts.iter().cloned());
            retained.sort_by(|left, right| left.path.cmp(&right.path));
            let retained_paths = retained
                .iter()
                .map(|conflict| &conflict.path)
                .collect::<BTreeSet<_>>();
            engine
                .unannounced_conflict_paths
                .retain(|path| retained_paths.contains(path));
            for conflict in &conflicts {
                engine
                    .unannounced_conflict_paths
                    .insert(conflict.path.clone());
            }
            if applied {
                let announced_paths = std::mem::take(&mut engine.unannounced_conflict_paths);
                if !announced_paths.is_empty() {
                    for conflict in retained
                        .iter()
                        .filter(|conflict| announced_paths.contains(&conflict.path))
                    {
                        log::warn!(
                            "settings sync: conflict at {}, kept the remote side from {}",
                            conflict.path,
                            conflict.changed_by.as_deref().unwrap_or("another device")
                        );
                    }
                    cx.emit(SettingsSyncEvent::ConflictsResolved);
                }
            }
            engine.recent_conflicts = (!retained.is_empty()).then(|| ConflictBatch {
                account_id,
                group_id,
                conflicts: retained,
            });
            cx.notify();
        })?;

        stored
    }
}

pub(crate) async fn write_pre_apply_backup(
    fs: &dyn Fs,
    state_file_path: &Path,
    settings_text: &str,
) {
    let Some(parent) = state_file_path.parent() else {
        return;
    };
    if !parent.as_os_str().is_empty()
        && let Err(error) = fs.create_dir(parent).await
    {
        log::warn!("settings sync: failed to create the backup directory: {error:#}");
        return;
    }
    let rotation_lock = fs
        .lock_file(
            &parent.join(PRE_APPLY_BACKUP_LOCK_FILE),
            FileLockKind::Exclusive,
        )
        .await;
    if let Err(error) = &rotation_lock {
        log::warn!("settings sync: rotating the pre-apply backups without a lock: {error:#}");
    }
    let newest_backup = parent.join(pre_apply_backup_file_name(0));
    if fs
        .load(&newest_backup)
        .await
        .is_ok_and(|backup| backup == settings_text)
    {
        return;
    }
    for slot in (1..PRE_APPLY_BACKUP_SLOTS).rev() {
        let source = parent.join(pre_apply_backup_file_name(slot - 1));
        let target = parent.join(pre_apply_backup_file_name(slot));
        if fs.is_file(&source).await
            && let Err(error) = fs
                .rename(
                    &source,
                    &target,
                    RenameOptions {
                        overwrite: true,
                        ..RenameOptions::default()
                    },
                )
                .await
        {
            log::warn!("settings sync: failed to rotate a pre-apply backup: {error:#}");
        }
    }
    if let Err(error) = fs
        .atomic_write(newest_backup, settings_text.to_string())
        .await
    {
        log::warn!("settings sync: failed to write the pre-apply backup: {error:#}");
    }
}

pub(crate) fn sha256_hex(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

#[derive(Debug, thiserror::Error)]
#[error("the settings file cannot be synced until it parses")]
struct InvalidLocalDocument;

#[derive(Debug, thiserror::Error)]
#[error("settings.json uses deprecated settings, update it to the current format to sync")]
struct MigrationRequired;

#[derive(Debug, thiserror::Error)]
#[error("the synced settings were saved by a newer version of Zed, update Zed to sync")]
struct UpdateRequired;

#[derive(Debug, thiserror::Error)]
#[error(
    "other devices changed the synced settings during {MAX_PUSH_ATTEMPTS} attempts in a row, trying again later"
)]
struct RepeatedConflicts;

enum LoadedStateFile {
    Present { state: SyncState, text: String },
    Missing,
    Corrupt { text: Option<String> },
    UpdateRequired,
}

enum LocalApplyOutcome {
    Committed,
    CommitFailed(anyhow::Error),
    StateChangedAfterWrite,
    StageFailed(anyhow::Error),
    WriteFailed(anyhow::Error),
    Aborted {
        rolled_back: Option<(SyncState, String)>,
    },
}

#[derive(PartialEq)]
enum SyncTrigger {
    Debounced,
    Immediate,
    PollScheduleChanged,
    RemoteChanged { version: u64 },
}

#[derive(PartialEq)]
enum CycleEnd {
    Completed,
    Abandoned,
}

enum PendingPushReservation {
    Reserved,
    ReconciliationRequired,
    Abandoned,
}

struct CycleState<'a> {
    engine: &'a WeakEntity<SettingsSyncEngine>,
    fs: &'a dyn Fs,
    state_file_path: &'a Path,
    state_before_sync: SyncState,
    text_before_sync: Option<String>,
    generation: u64,
    account_id: u32,
}

impl CycleState<'_> {
    fn may_proceed(&self, cx: &AsyncApp) -> Result<bool> {
        self.engine.read_with(cx, |engine, cx| {
            engine.cycle_may_proceed(self.generation, self.account_id, cx)
        })
    }

    fn generation_matches(&self, cx: &AsyncApp) -> Result<bool> {
        self.engine
            .read_with(cx, |engine, _| engine.state_generation == self.generation)
    }

    async fn inputs_unchanged(
        &self,
        cx: &AsyncApp,
        document_path: &Path,
        local_text: &str,
    ) -> Result<bool> {
        let settings_unchanged = self
            .fs
            .load(document_path)
            .await
            .is_ok_and(|text_on_disk| text_on_disk == local_text);
        let state_unchanged = read_state_text(self.fs, self.state_file_path)
            .await
            .is_ok_and(|text_on_disk| text_on_disk == self.text_before_sync);
        Ok(settings_unchanged && state_unchanged && self.may_proceed(cx)?)
    }

    fn reschedule(&self, cx: &mut AsyncApp) -> Result<()> {
        self.engine.update(cx, |engine, _| engine.schedule_sync())
    }

    async fn ask(
        &self,
        cx: &mut AsyncApp,
        decision: PendingDecision,
        state: SyncState,
    ) -> Result<CycleEnd> {
        if self.store(cx, state).await? == CycleEnd::Abandoned || !self.may_proceed(cx)? {
            return Ok(CycleEnd::Abandoned);
        }
        set_pending_decision(self.engine, Some(decision), cx)?;
        Ok(CycleEnd::Completed)
    }

    async fn store(&self, cx: &mut AsyncApp, state: SyncState) -> Result<CycleEnd> {
        match self.write_state(cx, state).await? {
            StateWrite::Unchanged | StateWrite::Written(_) => Ok(CycleEnd::Completed),
            StateWrite::Abandoned => Ok(CycleEnd::Abandoned),
        }
    }

    async fn store_and_advance(&mut self, cx: &mut AsyncApp, state: SyncState) -> Result<CycleEnd> {
        match self.write_state(cx, state.clone()).await? {
            StateWrite::Unchanged => Ok(CycleEnd::Completed),
            StateWrite::Written(written_text) => {
                self.state_before_sync = state;
                self.text_before_sync = Some(written_text);
                Ok(CycleEnd::Completed)
            }
            StateWrite::Abandoned => Ok(CycleEnd::Abandoned),
        }
    }

    async fn store_pending_push(
        &mut self,
        cx: &mut AsyncApp,
        state: &mut SyncState,
        document_path: &Path,
        local_text: &str,
        pending_push: PendingPush,
    ) -> Result<PendingPushReservation> {
        let state_write_lock = self
            .engine
            .read_with(cx, |engine, _| engine.state_write_lock.clone())?;
        let _state_write_guard = state_write_lock.lock().await;
        let mut base_state = state.clone();
        let mut expected_text = self.text_before_sync.clone();

        for attempt in 0..MAX_STATE_WRITE_ATTEMPTS {
            if !self.may_proceed(cx)? {
                return Ok(PendingPushReservation::Abandoned);
            }
            let settings_unchanged = self
                .fs
                .load(document_path)
                .await
                .is_ok_and(|text_on_disk| text_on_disk == local_text);
            if !self.may_proceed(cx)? {
                return Ok(PendingPushReservation::Abandoned);
            }
            if !settings_unchanged {
                log::info!("settings sync: inputs changed mid-cycle, skipping the push");
                self.reschedule(cx)?;
                return Ok(PendingPushReservation::Abandoned);
            }
            let mut candidate = base_state.clone();
            candidate.format_version = SYNC_STATE_FORMAT_VERSION;
            candidate.retain_active_pending_pushes();
            let mut requires_reconciliation = false;
            if !candidate
                .pending_pushes
                .iter()
                .any(|existing| existing.operation_id == pending_push.operation_id)
            {
                if candidate.pending_pushes.len() >= MAX_PENDING_PUSHES {
                    log::warn!(
                        "settings sync: too many unresolved prior pushes, asking before merging"
                    );
                    candidate.base = None;
                    candidate.pending_pushes.clear();
                    requires_reconciliation = true;
                } else {
                    candidate.pending_pushes.push(pending_push.clone());
                }
            }
            if attempt > 0 && candidate == base_state {
                self.engine.update(cx, |engine, _| {
                    if engine.state_generation == self.generation {
                        engine.state = Some(candidate.clone());
                    }
                })?;
                self.state_before_sync = candidate.clone();
                self.text_before_sync = expected_text;
                *state = candidate;
                return Ok(if requires_reconciliation {
                    PendingPushReservation::ReconciliationRequired
                } else {
                    PendingPushReservation::Reserved
                });
            }
            match persist_state(
                self.fs,
                self.state_file_path,
                expected_text.as_deref(),
                &candidate,
            )
            .await
            {
                Ok(Some(written_text)) => {
                    self.engine.update(cx, |engine, _| {
                        if engine.state_generation == self.generation {
                            engine.state = Some(candidate.clone());
                        }
                    })?;
                    self.state_before_sync = candidate.clone();
                    self.text_before_sync = Some(written_text);
                    *state = candidate;
                    return Ok(if requires_reconciliation {
                        PendingPushReservation::ReconciliationRequired
                    } else {
                        PendingPushReservation::Reserved
                    });
                }
                Ok(None) => {
                    let Some((disk_state, disk_text)) =
                        self.reload_state_if_same_context(cx, state).await?
                    else {
                        return Ok(PendingPushReservation::Abandoned);
                    };
                    base_state = disk_state;
                    expected_text = disk_text;
                }
                Err(error) => {
                    return Err(error).context("persisting sync state");
                }
            }
        }

        log::info!(
            "settings sync: another Zed process changed the sync state mid-cycle, rescheduling"
        );
        self.reschedule(cx)?;
        Ok(PendingPushReservation::Abandoned)
    }

    async fn remove_pending_push(
        &mut self,
        cx: &mut AsyncApp,
        state: &mut SyncState,
        operation_id: &str,
    ) -> Result<CycleEnd> {
        let state_write_lock = self
            .engine
            .read_with(cx, |engine, _| engine.state_write_lock.clone())?;
        let _state_write_guard = state_write_lock.lock().await;
        let mut base_state = state.clone();
        let mut expected_text = self.text_before_sync.clone();

        for attempt in 0..MAX_STATE_WRITE_ATTEMPTS {
            if !self.generation_matches(cx)? {
                return Ok(CycleEnd::Abandoned);
            }
            let mut candidate = base_state.clone();
            candidate.format_version = SYNC_STATE_FORMAT_VERSION;
            candidate
                .pending_pushes
                .retain(|pending| pending.operation_id != operation_id);
            if attempt > 0 && candidate == base_state {
                self.engine.update(cx, |engine, _| {
                    if engine.state_generation == self.generation {
                        engine.state = Some(candidate.clone());
                    }
                })?;
                self.state_before_sync = candidate.clone();
                self.text_before_sync = expected_text;
                *state = candidate;
                return Ok(CycleEnd::Completed);
            }
            match persist_state(
                self.fs,
                self.state_file_path,
                expected_text.as_deref(),
                &candidate,
            )
            .await
            {
                Ok(Some(written_text)) => {
                    self.engine.update(cx, |engine, _| {
                        if engine.state_generation == self.generation {
                            engine.state = Some(candidate.clone());
                        }
                    })?;
                    self.state_before_sync = candidate.clone();
                    self.text_before_sync = Some(written_text);
                    *state = candidate;
                    return Ok(CycleEnd::Completed);
                }
                Ok(None) => {
                    let Some((disk_state, disk_text)) =
                        self.reload_state_if_same_context(cx, state).await?
                    else {
                        return Ok(CycleEnd::Abandoned);
                    };
                    base_state = disk_state;
                    expected_text = disk_text;
                }
                Err(error) => {
                    return Err(error).context("persisting sync state");
                }
            }
        }

        log::info!(
            "settings sync: another Zed process changed the sync state mid-cycle, rescheduling"
        );
        self.reschedule(cx)?;
        Ok(CycleEnd::Abandoned)
    }

    async fn reload_state_if_same_context(
        &self,
        cx: &mut AsyncApp,
        state: &SyncState,
    ) -> Result<Option<(SyncState, Option<String>)>> {
        let (disk_state, disk_text) = match load_state_file(self.fs, self.state_file_path).await? {
            LoadedStateFile::Present { state, text } => (state, Some(text)),
            LoadedStateFile::Missing | LoadedStateFile::Corrupt { .. } => {
                log::info!(
                    "settings sync: another Zed process changed the sync state mid-cycle, rescheduling"
                );
                self.reschedule(cx)?;
                return Ok(None);
            }
            LoadedStateFile::UpdateRequired => {
                return Err(anyhow::Error::new(UpdateRequired));
            }
        };
        if !disk_state.same_context(state) {
            log::info!(
                "settings sync: another Zed process changed the sync state mid-cycle, rescheduling"
            );
            self.reschedule(cx)?;
            return Ok(None);
        }
        Ok(Some((disk_state, disk_text)))
    }

    async fn remove_unsent_pending_push(
        &mut self,
        cx: &mut AsyncApp,
        state: &mut SyncState,
        operation_id: &str,
    ) -> Result<()> {
        let state_write_lock = self
            .engine
            .read_with(cx, |engine, _| engine.state_write_lock.clone())?;
        let _state_write_guard = state_write_lock.lock().await;

        for _ in 0..MAX_STATE_WRITE_ATTEMPTS {
            let (mut disk_state, disk_text) =
                match load_state_file(self.fs, self.state_file_path).await? {
                    LoadedStateFile::Present { state, text } => (state, text),
                    LoadedStateFile::Missing
                    | LoadedStateFile::Corrupt { .. }
                    | LoadedStateFile::UpdateRequired => {
                        return Ok(());
                    }
                };
            let len_before = disk_state.pending_pushes.len();
            disk_state
                .pending_pushes
                .retain(|pending| pending.operation_id != operation_id);
            if disk_state.pending_pushes.len() == len_before {
                return Ok(());
            }
            disk_state.format_version = SYNC_STATE_FORMAT_VERSION;
            match persist_state(self.fs, self.state_file_path, Some(&disk_text), &disk_state).await
            {
                Ok(Some(written_text)) => {
                    self.engine.update(cx, |engine, _| {
                        if engine.state_generation == self.generation {
                            engine.state = Some(disk_state.clone());
                        } else if let Some(in_memory) = &mut engine.state {
                            in_memory
                                .pending_pushes
                                .retain(|pending| pending.operation_id != operation_id);
                        }
                    })?;
                    self.state_before_sync = disk_state.clone();
                    self.text_before_sync = Some(written_text);
                    *state = disk_state;
                    return Ok(());
                }
                Ok(None) => continue,
                Err(error) => return Err(error).context("persisting sync state"),
            }
        }
        Ok(())
    }

    async fn write_state(&self, cx: &mut AsyncApp, state: SyncState) -> Result<StateWrite> {
        let state_write_lock = self
            .engine
            .read_with(cx, |engine, _| engine.state_write_lock.clone())?;
        let _state_write_guard = state_write_lock.lock().await;
        if !self.generation_matches(cx)? {
            return Ok(StateWrite::Abandoned);
        }
        let stored = if state == self.state_before_sync {
            read_state_text(self.fs, self.state_file_path)
                .await
                .map(|text_on_disk| {
                    if text_on_disk == self.text_before_sync {
                        StateWrite::Unchanged
                    } else {
                        StateWrite::Abandoned
                    }
                })
        } else {
            persist_state(
                self.fs,
                self.state_file_path,
                self.text_before_sync.as_deref(),
                &state,
            )
            .await
            .map(|written_text| match written_text {
                Some(written_text) => StateWrite::Written(written_text),
                None => StateWrite::Abandoned,
            })
        };
        let write = match stored {
            Ok(StateWrite::Abandoned) => {
                log::info!(
                    "settings sync: another Zed process changed the sync state mid-cycle, rescheduling"
                );
                self.reschedule(cx)?;
                return Ok(StateWrite::Abandoned);
            }
            Ok(write) => write,
            Err(error) => {
                return Err(error).context("persisting sync state");
            }
        };
        self.engine.update(cx, |engine, _| {
            if engine.state_generation == self.generation {
                engine.state = Some(state);
            }
        })?;
        Ok(write)
    }
}

enum StateWrite {
    Unchanged,
    Written(String),
    Abandoned,
}

struct ApprovedFirstSync {
    preview: FirstSyncPreview,
    choice: FirstSyncChoice,
}

impl SyncState {
    fn same_context(&self, other: &Self) -> bool {
        self.user_id == other.user_id
            && self.consented == other.consented
            && self.group_id == other.group_id
            && self.base == other.base
            && self.pending_apply == other.pending_apply
    }

    fn retain_active_pending_pushes(&mut self) {
        let group_id = self.group_id.as_deref();
        let base_version = self.base.as_ref().map(|base| base.server_version);
        self.pending_pushes.retain(|pending| {
            group_id == Some(pending.group_id.as_str())
                && base_version.is_none_or(|version| version < pending.expected_version)
        });
    }
}

#[derive(Deserialize)]
struct SyncStateOnDisk {
    format_version: u64,
    user_id: Option<u32>,
    #[serde(default)]
    consented: bool,
    group_id: Option<String>,
    base: Option<SyncBase>,
    #[serde(default)]
    pending_pushes: Vec<PendingPush>,
    #[serde(default)]
    pending_push: Option<PendingPush>,
    #[serde(default)]
    pending_apply: Option<PendingApply>,
}

impl From<SyncStateOnDisk> for SyncState {
    fn from(disk: SyncStateOnDisk) -> Self {
        let mut pending_pushes = disk.pending_pushes;
        if let Some(legacy) = disk.pending_push
            && !pending_pushes
                .iter()
                .any(|pending| pending.operation_id == legacy.operation_id)
        {
            pending_pushes.push(legacy);
        }
        Self {
            format_version: disk.format_version,
            user_id: disk.user_id,
            consented: disk.consented,
            group_id: disk.group_id,
            base: disk.base,
            pending_pushes,
            pending_apply: disk.pending_apply,
        }
    }
}

struct CycleOutcome {
    group_id: String,
    remote: Option<SyncedSettings>,
    local_view: PathMap,
    merged: PathMap,
    target: PathMap,
    conflicts: Vec<SyncPath>,
    new_base: SyncBase,
    pushed: bool,
    exclusions: ExclusionSet,
}

struct CycleViews {
    exclusions: ExclusionSet,
    local: PathMap,
    remote: PathMap,
    base: Option<PathMap>,
}

async fn read_state_text(fs: &dyn Fs, state_file_path: &Path) -> Result<Option<String>> {
    match fs.load_bytes(state_file_path).await {
        Ok(bytes) => Ok(String::from_utf8(bytes).ok()),
        Err(error) => {
            let missing = error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound);
            if missing {
                Ok(Some(String::new()))
            } else {
                Err(error).context("reading the settings sync state file")
            }
        }
    }
}

async fn load_state_file(fs: &dyn Fs, state_file_path: &Path) -> Result<LoadedStateFile> {
    let text = read_state_text(fs, state_file_path).await?;
    match text {
        None => {
            log::warn!("settings sync: the state file is not valid UTF-8, starting fresh");
            Ok(LoadedStateFile::Corrupt { text: None })
        }
        Some(text) if text.is_empty() => Ok(LoadedStateFile::Missing),
        Some(text) => match serde_json::from_str::<SyncState>(&text) {
            Ok(state) if state.format_version <= SYNC_STATE_FORMAT_VERSION => {
                Ok(LoadedStateFile::Present { state, text })
            }
            Ok(state) => {
                log::warn!(
                    "settings sync: state file has a newer format ({}), not syncing",
                    state.format_version
                );
                Ok(LoadedStateFile::UpdateRequired)
            }
            Err(error) => {
                log::warn!("settings sync: failed to parse state file, starting fresh: {error:#}");
                Ok(LoadedStateFile::Corrupt { text: Some(text) })
            }
        },
    }
}

async fn update_state(
    fs: &dyn Fs,
    state_file_path: &Path,
    mut update: impl FnMut(&mut SyncState) -> bool,
) -> Result<Option<SyncState>> {
    for _ in 0..MAX_STATE_WRITE_ATTEMPTS {
        let (mut state, expected_text) = match load_state_file(fs, state_file_path).await? {
            LoadedStateFile::Present { state, text } => (state, Some(text)),
            LoadedStateFile::Missing => (SyncState::default(), Some(String::new())),
            LoadedStateFile::Corrupt { text } => (SyncState::default(), text),
            LoadedStateFile::UpdateRequired => return Err(anyhow::Error::new(UpdateRequired)),
        };
        if !update(&mut state) {
            return Ok(None);
        }
        if persist_state(fs, state_file_path, expected_text.as_deref(), &state)
            .await?
            .is_some()
        {
            return Ok(Some(state));
        }
    }
    anyhow::bail!("another Zed process kept changing the settings sync state, try again")
}

fn base_after_push(base: &PathMap, local_view: &PathMap, uploaded: &PathMap) -> PathMap {
    let mut rebased = base.clone();
    rebased.retain(|path, _| local_view.contains_key(path) || uploaded.contains_key(path));
    rebased.extend(
        uploaded
            .iter()
            .filter(|(path, value)| local_view.get(*path) == Some(*value))
            .map(|(path, value)| (path.clone(), value.clone())),
    );
    rebased
}

fn base_from_remote(remote: &SyncedSettings) -> SyncBase {
    SyncBase {
        server_version: remote.version,
        schema_epoch: remote.schema_epoch,
        doc: remote.doc.clone(),
    }
}

async fn migrate_doc_in_background(
    strategy: &Arc<dyn SyncStrategy>,
    doc: Value,
    cx: &AsyncApp,
) -> Result<Value> {
    let strategy = strategy.clone();
    cx.background_spawn(async move { strategy.migrate_doc(&doc) })
        .await
        .context("migrating a synced settings document")
}

async fn migrate_remote(
    strategy: &Arc<dyn SyncStrategy>,
    mut remote: SyncedSettings,
    exclusions: &ExclusionSet,
    cx: &AsyncApp,
) -> Result<(SyncedSettings, bool)> {
    if remote.schema_epoch < strategy.schema_epoch() {
        let (had_excluded, migrated_changed, migrated_doc) = cx
            .background_spawn({
                let strategy = strategy.clone();
                let doc = remote.doc.clone();
                let exclusions = exclusions.clone();
                async move {
                    let raw_paths = strategy.flatten(&doc);
                    let mut stripped_paths = raw_paths.clone();
                    exclusions.strip_remote(&mut stripped_paths);
                    let had_excluded = stripped_paths != raw_paths;
                    let stripped = strategy.strip_doc_for_migration(&doc, &exclusions);
                    let migrated = strategy.migrate_doc(&stripped)?;
                    let migrated_changed = migrated != stripped;
                    anyhow::Ok((had_excluded, migrated_changed, migrated))
                }
            })
            .await
            .context("migrating a synced settings document")?;
        if migrated_changed {
            remote.doc = migrated_doc;
            remote.schema_epoch = strategy.schema_epoch();
        }
        return Ok((remote, had_excluded));
    }
    Ok((remote, false))
}

async fn wait_before_next_attempt(attempts: &mut usize, cx: &AsyncApp) -> Result<()> {
    *attempts += 1;
    if *attempts >= MAX_PUSH_ATTEMPTS {
        return Err(anyhow::Error::new(RepeatedConflicts));
    }
    cx.background_executor()
        .timer(PUSH_RETRY_BACKOFF * *attempts as u32 + push_retry_jitter())
        .await;
    Ok(())
}

fn push_retry_jitter() -> Duration {
    Duration::from_millis(rand::rng().random_range(0..=PUSH_RETRY_MAX_JITTER_MILLIS))
}

fn is_transient_failure(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<ClientApiError>() {
        Some(ClientApiError::ConnectionFailed { .. } | ClientApiError::InvalidResponse(_)) => true,
        Some(ClientApiError::ServerError { status, .. }) => {
            status.is_server_error()
                || *status == StatusCode::TOO_MANY_REQUESTS
                || *status == StatusCode::REQUEST_TIMEOUT
        }
        _ => error.is::<RepeatedConflicts>(),
    }
}

fn is_definitive_non_commit_error(error: &anyhow::Error) -> bool {
    if error.is::<SyncNotImplementedError>() {
        return true;
    }
    match error.downcast_ref::<ClientApiError>() {
        Some(
            ClientApiError::Unauthorized
            | ClientApiError::NotSignedIn
            | ClientApiError::RequestBuildFailed(_),
        ) => true,
        Some(ClientApiError::ServerError { status, .. }) => {
            status.is_client_error() && *status != StatusCode::REQUEST_TIMEOUT
        }
        _ => false,
    }
}

fn now_unix_secs() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

fn conflict_author<'a>(remote: &'a SyncedSettings, path: &SyncPath) -> &'a str {
    let pointer = path.to_string();
    let descendant_prefix = format!("{pointer}/");
    let descendants = remote
        .provenance
        .range::<str, _>((
            Bound::Included(descendant_prefix.as_str()),
            Bound::Unbounded,
        ))
        .take_while(|(provenance_path, _)| provenance_path.starts_with(&descendant_prefix))
        .map(|(_, provenance)| provenance);
    let newest_at_or_below = remote
        .provenance
        .get(&pointer)
        .into_iter()
        .chain(descendants)
        .max_by_key(|provenance| provenance.version);
    let nearest_ancestor = || {
        let mut ancestor = pointer.as_str();
        while let Some((parent, _)) = ancestor.rsplit_once('/') {
            if let Some(provenance) = remote.provenance.get(parent) {
                return Some(provenance);
            }
            ancestor = parent;
        }
        None
    };
    newest_at_or_below
        .or_else(nearest_ancestor)
        .map_or(&remote.updated_by_system_id, |provenance| {
            &provenance.system_id
        })
}

fn parse_local_document(text: &str) -> Result<Value> {
    let doc = parse_json_with_comments::<Value>(text).context("settings file failed to parse")?;
    anyhow::ensure!(doc.is_object(), "settings file root is not an object");
    Ok(doc)
}

fn syncing_account(server: &dyn SettingsSyncServer, cx: &App) -> Option<u32> {
    let device_syncs =
        sync_enabled(cx) && cx.has_flag::<SettingsSyncFeatureFlag>() && server.is_ready();
    server.account_id().filter(|_| device_syncs)
}

fn exclusions_for(strategy: &dyn SyncStrategy, doc: &Value) -> ExclusionSet {
    let mut exclusions = strategy.built_in_exclusions();
    exclusions.extend_from_doc(doc);
    exclusions
}

fn cycle_views(
    strategy: &dyn SyncStrategy,
    base: Option<&PathMap>,
    base_server_version: Option<u64>,
    local: &PathMap,
    remote: &PathMap,
    remote_meta: Option<&SyncedSettings>,
    remote_migrated: bool,
) -> CycleViews {
    let mut exclusions = strategy.built_in_exclusions();
    if let Some(exclusion_list) = merged_exclusion_list(base, local, remote) {
        exclusions.extend_from_list(&exclusion_list);
    }
    let stripped = |paths: &PathMap| {
        let mut paths = paths.clone();
        exclusions.strip_remote(&mut paths);
        paths
    };
    let remote = stripped(remote);
    let mut base = base.map(stripped);
    if let (Some(base_stripped), Some(base_server_version), Some(remote_meta)) =
        (base.as_mut(), base_server_version, remote_meta)
        && remote_meta.last_redaction_version > base_server_version
        && has_missing_base_leaf(base_stripped, &remote)
    {
        let empty_provenance = BTreeMap::new();
        let provenance = if remote_migrated {
            &empty_provenance
        } else {
            &remote_meta.provenance
        };
        let ambiguous =
            (remote_migrated || remote_meta.tombstone_floor_version > base_server_version) && {
                let mut local_stripped = local.clone();
                exclusions.strip(&mut local_stripped);
                has_ambiguous_missing_base_leaf(
                    base_stripped,
                    &remote,
                    &local_stripped,
                    provenance,
                    base_server_version,
                )
            };
        if ambiguous {
            base = None;
        } else {
            *base_stripped =
                strip_redacted_from_base(base_stripped, &remote, provenance, base_server_version);
        }
    }
    let synced_paths = remote
        .keys()
        .filter(|path| base.as_ref().is_none_or(|base| base.contains_key(*path)));
    CycleViews {
        local: exclusions.local_view(local, synced_paths),
        remote,
        base,
        exclusions,
    }
}

fn first_sync_merge(local: &PathMap, remote: &PathMap, choice: FirstSyncChoice) -> ThreeWayMerge {
    let replaced_with = match choice {
        FirstSyncChoice::ReplaceRemote => local,
        FirstSyncChoice::ReplaceLocal => remote,
        FirstSyncChoice::Merge => return merge_three_way(&PathMap::new(), local, remote),
    };
    let mut merged = replaced_with.clone();
    union_exclusion_list(&mut merged, local, remote);
    ThreeWayMerge {
        merged,
        conflicts: Vec::new(),
    }
}

fn set_pending_decision(
    engine: &WeakEntity<SettingsSyncEngine>,
    decision: Option<PendingDecision>,
    cx: &mut AsyncApp,
) -> Result<()> {
    engine.update(cx, |engine, cx| {
        if engine.pending_decision != decision {
            let announce = decision.as_ref().is_some_and(|decision| {
                engine
                    .pending_decision
                    .as_ref()
                    .is_none_or(|pending| !same_decision_context(pending, decision))
            });
            engine.pending_decision = decision;
            if announce {
                cx.emit(SettingsSyncEvent::DecisionRequired);
            }
            cx.notify();
        }
    })
}

fn same_decision_context(left: &PendingDecision, right: &PendingDecision) -> bool {
    match (left, right) {
        (PendingDecision::Consent, PendingDecision::Consent) => true,
        (
            PendingDecision::JoinGroup {
                account_id: left, ..
            },
            PendingDecision::JoinGroup {
                account_id: right, ..
            },
        ) => left == right,
        (PendingDecision::FirstSync(left), PendingDecision::FirstSync(right)) => {
            left.account_id == right.account_id && left.group_id == right.group_id
        }
        _ => false,
    }
}

fn pre_apply_backup_file_name(slot: usize) -> String {
    if slot == 0 {
        "settings_pre_apply_backup.json".to_string()
    } else {
        format!("settings_pre_apply_backup.{slot}.json")
    }
}

async fn persist_state(
    fs: &dyn Fs,
    state_file_path: &Path,
    expected_text: Option<&str>,
    state: &SyncState,
) -> Result<Option<String>> {
    if let Some(parent) = state_file_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs.create_dir(parent).await?;
    }
    let text = serde_json::to_string_pretty(state)?;
    match expected_text {
        Some(expected_text) => {
            let written = fs
                .atomic_write_if_unchanged(
                    state_file_path.to_path_buf(),
                    expected_text.to_string(),
                    text.clone(),
                )
                .await?;
            Ok(written.then_some(text))
        }
        None => {
            fs.atomic_write(state_file_path.to_path_buf(), text.clone())
                .await?;
            Ok(Some(text))
        }
    }
}
