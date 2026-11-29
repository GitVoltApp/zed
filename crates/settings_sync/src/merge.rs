use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Bound;

use crate::classifier::DocumentClassifier;
use crate::sync_path::SyncPath;
use anyhow::{Context as _, Result};
use cloud_api_client::SyncedSettingsPathProvenance;
use serde_json::{Map, Number, Value};
use settings_content::{PlatformOverrides, ReleaseChannelOverrides};
use settings_json::{
    infer_json_indent_size, parse_json_with_comments, replace_object_value_in_json_text,
};

pub type PathMap = BTreeMap<SyncPath, Value>;

pub const SETTINGS_SYNC_KEY: &str = "settings_sync";
pub const SETTINGS_SYNC_ENABLED_KEY: &str = "enabled";
pub const SETTINGS_SYNC_EXCLUDE_KEY: &str = "exclude";
pub const MAX_EXCLUSIONS: usize = 1024;

pub(crate) const BUILT_IN_EXCLUSIONS: &[&[&str]] = &[
    &[SETTINGS_SYNC_KEY, SETTINGS_SYNC_ENABLED_KEY],
    &["proxy"],
    &["edit_predictions", "copilot", "proxy"],
    &["edit_predictions", "copilot", "proxy_no_verify"],
    &["server_url"],
    &["credentials_url"],
    &["ssh_connections"],
    &["wsl_connections"],
    &["dev_container_connections"],
    &["audio", "experimental.input_audio_device"],
    &["audio", "experimental.output_audio_device"],
    &["terminal", "env"],
    &["lsp", "*", "binary", "env"],
    &["dap", "*", "env"],
    &["context_servers", "*", "env"],
    &["context_servers", "*", "command", "env"],
    &["context_servers", "*", "headers"],
    &["context_servers", "*", "oauth"],
    &["context_servers", "*", "settings"],
    &["agent_servers", "*", "env"],
    &["language_models", "lmstudio", "api_key"],
    &["language_models", "*", "custom_headers"],
    &[
        "language_models",
        "openai_compatible",
        "*",
        "custom_headers",
    ],
    &[
        "language_models",
        "anthropic_compatible",
        "*",
        "custom_headers",
    ],
];

const EXCLUSION_LIST_PATH: [&str; 2] = [SETTINGS_SYNC_KEY, SETTINGS_SYNC_EXCLUDE_KEY];
const POINTER_EDGE_WHITESPACE: [char; 4] = [' ', '\t', '\r', '\n'];

pub fn flatten_doc(classifier: &DocumentClassifier, doc: &Value) -> PathMap {
    let mut paths = PathMap::new();
    if let Value::Object(object) = doc {
        let root_view = classifier.container_view(classifier.root_schema());
        for (key, value) in object {
            let child_schema = root_view.as_ref().and_then(|view| view.child_schema(key));
            flatten_value(
                classifier,
                child_schema,
                SyncPath::root().join(key),
                value,
                &mut paths,
            );
        }
    }
    paths
}

pub fn unflatten(paths: &PathMap) -> Value {
    let mut doc = Value::Object(Map::new());
    for (path, value) in paths {
        set_at_path(&mut doc, path, value.clone());
    }
    doc
}

pub fn value_under(paths: &PathMap, path: &SyncPath) -> Option<Value> {
    if let Some(value) = paths.get(path) {
        return Some(value.clone());
    }
    let depth = path.segments().len();
    let descendants = paths
        .range(path.clone()..)
        .take_while(|(descendant, _)| descendant.starts_with(path))
        .map(|(descendant, value)| {
            (
                SyncPath::from_segments(descendant.segments().iter().skip(depth).cloned()),
                value.clone(),
            )
        })
        .collect::<PathMap>();
    (!descendants.is_empty()).then(|| unflatten(&descendants))
}

pub fn invalid_exclusion_list(doc: &Value) -> Option<String> {
    let root = doc.as_object()?;
    let list_path = exclusion_list_path();
    if let Some(settings_sync) = root.get(SETTINGS_SYNC_KEY) {
        if !settings_sync.is_object() {
            return Some(format!("/{SETTINGS_SYNC_KEY} must be an object"));
        }
        match settings_sync.get(SETTINGS_SYNC_EXCLUDE_KEY) {
            None => {}
            Some(Value::Array(pointers)) => {
                if let Some(pointer) = pointers
                    .iter()
                    .find(|pointer| !pointer.as_str().is_some_and(is_valid_exclusion_pointer))
                {
                    return Some(format!(
                        "{list_path} holds {pointer}, which is not a valid exclusion"
                    ));
                }
            }
            Some(_) => return Some(format!("{list_path} must be a list of exclusions")),
        }
    }
    let override_blocks = ReleaseChannelOverrides::OVERRIDE_KEYS
        .iter()
        .chain(PlatformOverrides::OVERRIDE_KEYS)
        .filter_map(|key| Some((SyncPath::root().join(key), root.get(*key)?)));
    let profile_blocks = root
        .get("profiles")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(name, profile)| {
            let block_path = SyncPath::from_segments(["profiles", name.as_str(), "settings"]);
            Some((block_path, profile.get("settings")?))
        });
    override_blocks
        .chain(profile_blocks)
        .find_map(|(block_path, block)| {
            block
                .get(SETTINGS_SYNC_KEY)?
                .get(SETTINGS_SYNC_EXCLUDE_KEY)?;
            Some(format!(
                "{block_path} holds a list of sync exclusions, move its entries to {list_path}"
            ))
        })
}

pub fn partial_exclusion(classifier: &DocumentClassifier, doc: &Value) -> Option<String> {
    let list_path = exclusion_list_path();
    let built_in = ExclusionSet::built_in();
    value_at_path(doc, &list_path)?
        .as_array()?
        .iter()
        .find_map(|pointer| {
            let pointer_str = pointer.as_str()?;
            if pointer_str == "/" {
                return None;
            }
            let path = SyncPath::parse(pointer_str)?;
            if built_in.is_excluded(&path) {
                return None;
            }
            let covering = Value::String(classifier.setting_split_by(&path)?.to_string());
            Some(format!(
                "{list_path} holds {pointer}, which excludes only a part of a setting; exclude the whole setting with {covering} instead"
            ))
        })
}

pub fn is_valid_exclusion_pointer(pointer: &str) -> bool {
    pointer == "/"
        || pointer
            .strip_prefix('/')
            .unwrap_or(pointer)
            .split('/')
            .all(is_valid_exclusion_segment)
}

pub struct ThreeWayMerge {
    pub merged: PathMap,
    pub conflicts: Vec<SyncPath>,
}

pub fn merge_three_way(base: &PathMap, local: &PathMap, remote: &PathMap) -> ThreeWayMerge {
    let mut paths = BTreeSet::new();
    paths.extend(base.keys());
    paths.extend(local.keys());
    paths.extend(remote.keys());

    let mut merged = PathMap::new();
    let mut conflicts = BTreeSet::new();
    for path in paths {
        let base_value = base.get(path);
        let local_value = local.get(path);
        let remote_value = remote.get(path);

        if is_exclusion_list(path) {
            if let Some(exclusion_list) =
                merge_exclusion_lists(base_value, local_value, remote_value)
            {
                merged.insert(path.clone(), exclusion_list);
            }
            continue;
        }

        let winner = if local_value == remote_value {
            local_value
        } else if local_value == base_value {
            remote_value
        } else if remote_value == base_value {
            local_value
        } else {
            conflicts.insert(path.clone());
            remote_value
        };
        if let Some(value) = winner {
            merged.insert(path.clone(), value.clone());
        }
    }

    resolve_structural_overlaps(remote, &mut merged, &mut conflicts);
    ThreeWayMerge {
        merged,
        conflicts: conflicts.into_iter().collect(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SyncOp {
    Set { path: SyncPath, value: Value },
    Delete { path: SyncPath },
}

pub fn diff_paths(current: &PathMap, target: &PathMap) -> Vec<SyncOp> {
    let mut paths = BTreeSet::new();
    paths.extend(current.keys());
    paths.extend(target.keys());

    let mut deletions = Vec::new();
    let mut updates = Vec::new();
    for path in paths {
        match (current.get(path), target.get(path)) {
            (Some(current_value), Some(target_value)) if current_value == target_value => {}
            (_, Some(target_value)) => updates.push(SyncOp::Set {
                path: path.clone(),
                value: target_value.clone(),
            }),
            (Some(_), None) => deletions.push(SyncOp::Delete { path: path.clone() }),
            (None, None) => {}
        }
    }
    deletions.extend(updates);
    deletions
}

pub fn apply_target_to_text(
    classifier: &DocumentClassifier,
    text: &str,
    current: &PathMap,
    target: &PathMap,
) -> Result<String> {
    let ops = diff_paths(current, target)
        .into_iter()
        .filter(|op| match op {
            SyncOp::Delete { path } => {
                !(is_empty_object(current.get(path)) && has_strict_descendant(target, path))
            }
            SyncOp::Set { path, value } => {
                !(is_empty_object(Some(value)) && has_strict_descendant(current, path))
            }
        })
        .flat_map(|op| match op {
            SyncOp::Set { path, value } => match current.get(&path) {
                Some(current_value) => object_edits(path, current_value, value),
                None => Vec::from([SyncOp::Set { path, value }]),
            },
            delete @ SyncOp::Delete { .. } => Vec::from([delete]),
        })
        .collect::<Vec<_>>();
    if ops.is_empty() {
        return Ok(text.to_string());
    }
    let tab_size = infer_json_indent_size(text);
    let mut new_text = apply_ops_to_text(text, &ops, tab_size);
    let mut applied = parse_json_with_comments::<Value>(&new_text)
        .context("applying synced settings produced unparsable text")?;
    let target_doc = unflatten(target);
    for op in &ops {
        let SyncOp::Delete { path } = op else {
            continue;
        };
        let segments = path.segments();
        for ancestor_len in (1..segments.len()).rev() {
            let ancestor = SyncPath::from_segments(segments.iter().take(ancestor_len).cloned());
            let target_keeps_ancestor = value_at_path(&target_doc, &ancestor).is_some();
            if target_keeps_ancestor || !is_empty_object(value_at_path(&applied, &ancestor)) {
                break;
            }
            let (range, replacement) =
                replace_object_value_in_json_text(&new_text, ancestor.segments(), tab_size, None);
            new_text.replace_range(range, &replacement);
            remove_at_path(&mut applied, &ancestor);
        }
    }

    let applied = parse_json_with_comments::<Value>(&new_text)
        .context("applying synced settings produced unparsable text")?;
    let applied_paths = flatten_doc(classifier, &applied);
    if applied_paths != *target {
        let mismatched = applied_paths
            .keys()
            .chain(target.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|path| applied_paths.get(*path) != target.get(*path))
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        anyhow::bail!(
            "applying synced settings produced unexpected values at {}",
            mismatched.join(", ")
        );
    }
    Ok(new_text)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExclusionPattern(Vec<PatternSegment>);

impl ExclusionPattern {
    pub fn parse(pointer: &str) -> Option<Self> {
        if pointer == "/" {
            return Some(Self(Vec::new()));
        }
        SyncPath::parse(pointer)
            .map(|path| Self::from_segments(path.segments().iter().map(String::as_str)))
    }

    pub fn from_segments<'a>(segments: impl IntoIterator<Item = &'a str>) -> Self {
        Self(
            segments
                .into_iter()
                .map(|segment| match segment {
                    "*" => PatternSegment::AnyOne,
                    _ => PatternSegment::Literal(segment.to_owned()),
                })
                .collect(),
        )
    }

    fn covers(&self, path: &SyncPath) -> bool {
        self.0.len() <= path.segments().len() && self.matches_prefix_of(path)
    }

    fn remainder_below(&self, path: &SyncPath) -> Option<&[PatternSegment]> {
        let remainder = self.0.get(path.segments().len()..)?;
        (!remainder.is_empty() && self.matches_prefix_of(path)).then_some(remainder)
    }

    fn matches_prefix_of(&self, path: &SyncPath) -> bool {
        self.0
            .iter()
            .zip(path.segments())
            .all(|(segment, key)| segment.matches(key))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExclusionSet {
    patterns: BTreeSet<ExclusionPattern>,
}

impl ExclusionSet {
    pub fn built_in() -> Self {
        let mut exclusions = Self::built_in_root();
        for exclusion in BUILT_IN_EXCLUSIONS {
            for override_key in ReleaseChannelOverrides::OVERRIDE_KEYS
                .iter()
                .chain(PlatformOverrides::OVERRIDE_KEYS)
            {
                exclusions.insert(ExclusionPattern::from_segments(
                    std::iter::once(*override_key).chain(exclusion.iter().copied()),
                ));
            }
            exclusions.insert(ExclusionPattern::from_segments(
                ["profiles", "*", "settings"]
                    .into_iter()
                    .chain(exclusion.iter().copied()),
            ));
        }
        exclusions
    }

    pub fn built_in_root() -> Self {
        let mut exclusions = Self::default();
        for exclusion in BUILT_IN_EXCLUSIONS {
            exclusions.insert(ExclusionPattern::from_segments(exclusion.iter().copied()));
        }
        exclusions
    }

    pub fn insert(&mut self, pattern: ExclusionPattern) {
        self.patterns.insert(pattern);
    }

    pub fn extend_from_pointers<'a>(&mut self, pointers: impl IntoIterator<Item = &'a str>) {
        self.patterns
            .extend(pointers.into_iter().filter_map(ExclusionPattern::parse));
    }

    pub fn extend_from_doc(&mut self, doc: &Value) {
        if let Some(exclusion_list) = doc
            .get(SETTINGS_SYNC_KEY)
            .and_then(|settings_sync| settings_sync.get(SETTINGS_SYNC_EXCLUDE_KEY))
        {
            self.extend_from_list(exclusion_list);
        }
    }

    pub fn extend_from_list(&mut self, exclusion_list: &Value) {
        if let Value::Array(pointers) = exclusion_list {
            self.extend_from_pointers(pointers.iter().filter_map(Value::as_str));
        }
    }

    pub fn is_excluded(&self, path: &SyncPath) -> bool {
        !is_exclusion_list(path) && self.patterns.iter().any(|pattern| pattern.covers(path))
    }

    pub fn pointers(&self) -> Vec<String> {
        self.patterns
            .iter()
            .map(|pattern| {
                if pattern.0.is_empty() {
                    return "/".to_string();
                }
                pattern
                    .0
                    .iter()
                    .map(|segment| match segment {
                        PatternSegment::AnyOne => "/*".to_string(),
                        PatternSegment::Literal(literal) => {
                            SyncPath::from_segments([literal.as_str()]).to_string()
                        }
                    })
                    .collect::<String>()
            })
            .collect()
    }

    pub fn strip(&self, paths: &mut PathMap) {
        paths.retain(|path, value| !self.redact_entry(path, value));
    }

    pub fn restore_reporting_drops(
        &self,
        local: &PathMap,
        merged: &PathMap,
    ) -> (PathMap, Vec<SyncPath>) {
        let mut restored = merged.clone();
        let mut dropped = Vec::new();
        for (path, local_value) in local {
            if self.is_excluded(path) {
                if let Some(ancestor) = blocking_ancestor(&restored, path) {
                    log::warn!(
                        "settings sync: dropping local excluded {path}, the synced value at {ancestor} has no room for it"
                    );
                    if !dropped.contains(&ancestor) {
                        dropped.push(ancestor);
                    }
                } else {
                    restore_excluded_entry(&mut restored, path, local_value.clone());
                }
                continue;
            }
            if is_exclusion_list(path) {
                continue;
            }
            let Some(excluded_parts) = self.excluded_parts(path, local_value) else {
                continue;
            };
            match restored.get_mut(path) {
                Some(restored_value) if is_empty_object(Some(restored_value)) => {
                    *restored_value = excluded_parts;
                }
                Some(restored_value) => {
                    if !merge_keeping(restored_value, excluded_parts) {
                        log::warn!(
                            "settings sync: dropping local excluded parts of {path}, the synced value has no room for them"
                        );
                        dropped.push(path.clone());
                    }
                }
                None if self.redact_entry(path, &mut local_value.clone()) => {
                    if let Some(ancestor) = blocking_ancestor(&restored, path) {
                        log::warn!(
                            "settings sync: dropping local excluded parts of {path}, the synced value at {ancestor} has no room for them"
                        );
                        if !dropped.contains(&ancestor) {
                            dropped.push(ancestor);
                        }
                    } else {
                        restore_excluded_entry(&mut restored, path, excluded_parts);
                    }
                }
                None => {
                    log::warn!(
                        "settings sync: dropping local excluded parts of {path}, the synced settings no longer hold it"
                    );
                    dropped.push(path.clone());
                }
            }
        }
        (restored, dropped)
    }

    pub(crate) fn strip_remote(&self, paths: &mut PathMap) {
        paths.retain(|path, value| !self.removes_entry(path, value));
    }

    pub(crate) fn strip_doc_for_migration(
        &self,
        classifier: &DocumentClassifier,
        doc: &Value,
    ) -> Value {
        let mut paths = flatten_doc(classifier, doc);
        self.strip(&mut paths);
        let mut stripped = unflatten(&paths);
        if let Some(exclusion_list) = value_at_path(doc, &exclusion_list_path()) {
            set_at_path(
                &mut stripped,
                &exclusion_list_path(),
                exclusion_list.clone(),
            );
        }
        stripped
    }

    pub(crate) fn local_view<'a>(
        &self,
        local: &PathMap,
        synced_paths: impl IntoIterator<Item = &'a SyncPath>,
    ) -> PathMap {
        let mut view = local.clone();
        self.strip(&mut view);
        for path in synced_paths {
            if holds_at_or_below(local, path) && !holds_at_or_below(&view, path) {
                view.insert(path.clone(), Value::Object(Map::new()));
            }
        }
        view
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn has_pattern_below(&self, path: &SyncPath) -> bool {
        self.patterns
            .iter()
            .any(|pattern| pattern.remainder_below(path).is_some())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn remove_from_doc(&self, doc: &mut Value) {
        let exclusion_list = value_at_path(doc, &exclusion_list_path()).cloned();
        for pattern in &self.patterns {
            if pattern.0.is_empty() {
                *doc = Value::Object(Map::new());
            } else {
                remove_matching(doc, &pattern.0);
            }
        }
        if let Some(exclusion_list) = exclusion_list {
            set_at_path(doc, &exclusion_list_path(), exclusion_list);
        }
    }

    pub(crate) fn upload_differences(
        &self,
        classifier: &DocumentClassifier,
        doc: &Value,
        reference: &Value,
    ) -> Vec<SyncPath> {
        let upload = |doc: &Value| {
            let mut paths = flatten_doc(classifier, doc);
            self.strip(&mut paths);
            unflatten(&paths)
        };
        let mut differences = Vec::new();
        collect_differences(
            Some(&upload(doc)),
            Some(&upload(reference)),
            SyncPath::root(),
            &mut differences,
        );
        differences
    }

    pub(crate) fn excluded_parts(&self, path: &SyncPath, value: &Value) -> Option<Value> {
        if is_exclusion_list(path) {
            return None;
        }
        self.patterns
            .iter()
            .filter_map(|pattern| pattern.remainder_below(path))
            .filter_map(|remainder| extract_matching(value, remainder))
            .reduce(|mut parts, part| {
                merge_keeping(&mut parts, part);
                parts
            })
    }

    fn removes_entry(&self, path: &SyncPath, value: &mut Value) -> bool {
        self.redact_entry(path, value) && (self.is_excluded(path) || !is_empty_object(Some(value)))
    }

    pub(crate) fn redact_entry(&self, path: &SyncPath, value: &mut Value) -> bool {
        if self.is_excluded(path) {
            return true;
        }
        if is_exclusion_list(path) {
            return false;
        }
        self.patterns.iter().any(|pattern| {
            pattern
                .remainder_below(path)
                .is_some_and(|remainder| redact_matching(value, remainder))
        })
    }
}

pub(crate) fn is_valid_exclusion_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "*"
        && segment != "**"
        && !segment.contains('\0')
        && !segment.starts_with(POINTER_EDGE_WHITESPACE)
        && !segment.ends_with(POINTER_EDGE_WHITESPACE)
}

pub(crate) fn merged_exclusion_list(
    base: Option<&PathMap>,
    local: &PathMap,
    remote: &PathMap,
) -> Option<Value> {
    let list_path = exclusion_list_path();
    merge_exclusion_lists(
        base.and_then(|base| base.get(&list_path)),
        local.get(&list_path),
        remote.get(&list_path),
    )
}

pub(crate) fn union_exclusion_list(merged: &mut PathMap, local: &PathMap, remote: &PathMap) {
    let list_path = exclusion_list_path();
    if let Some(exclusion_list) =
        merge_exclusion_lists(None, local.get(&list_path), remote.get(&list_path))
    {
        merged.retain(|path, _| !list_path.starts_with(path) || *path == list_path);
        merged.insert(list_path, exclusion_list);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PatternSegment {
    Literal(String),
    AnyOne,
}

impl PatternSegment {
    fn matches(&self, key: &str) -> bool {
        match self {
            Self::AnyOne => true,
            Self::Literal(literal) => literal == key,
        }
    }
}

fn apply_ops_to_text(text: &str, ops: &[SyncOp], tab_size: usize) -> String {
    let mut text = text.to_string();
    for op in ops {
        let (path, new_value) = match op {
            SyncOp::Set { path, value } => (path, Some(value)),
            SyncOp::Delete { path } => (path, None),
        };
        let (range, replacement) =
            replace_object_value_in_json_text(&text, path.segments(), tab_size, new_value);
        text.replace_range(range, &replacement);
    }
    text
}

fn flatten_value(
    classifier: &DocumentClassifier,
    schema: Option<&Value>,
    path: SyncPath,
    value: &Value,
    paths: &mut PathMap,
) {
    if let Value::Object(object) = value
        && let Some(view) = schema.and_then(|schema| classifier.container_view(schema))
    {
        if object.is_empty() {
            paths.insert(path, Value::Object(Map::new()));
            return;
        }
        for (key, child) in object {
            flatten_value(
                classifier,
                view.child_schema(key),
                path.join(key),
                child,
                paths,
            );
        }
    } else {
        let mut value = value.clone();
        normalize_numbers(&mut value);
        paths.insert(path, value);
    }
}

fn normalize_numbers(value: &mut Value) {
    match value {
        Value::Number(number) => {
            if let Some(float) = number.as_f64()
                && number.is_f64()
            {
                if float == 0.0 {
                    *number = Number::from(0u64);
                } else if float.abs() >= 1e16
                    && let Some(integer) =
                        float.to_string().parse().ok().and_then(Number::from_i128)
                {
                    *number = integer;
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize_numbers),
        Value::Object(object) => object.values_mut().for_each(normalize_numbers),
        _ => {}
    }
}

fn set_at_path(doc: &mut Value, path: &SyncPath, value: Value) {
    let mut current = doc;
    let segments = path.segments();
    let Some((leaf_key, parents)) = segments.split_last() else {
        return;
    };
    for segment in parents {
        let Value::Object(object) = current else {
            return;
        };
        current = object
            .entry(segment.clone())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    if let Some(object) = current.as_object_mut() {
        object.insert(leaf_key.clone(), value);
    }
}

fn remove_at_path(doc: &mut Value, path: &SyncPath) {
    let Some((leaf_key, parents)) = path.segments().split_last() else {
        return;
    };
    let mut current = doc;
    for segment in parents {
        let Some(child) = current
            .as_object_mut()
            .and_then(|object| object.get_mut(segment))
        else {
            return;
        };
        current = child;
    }
    if let Some(object) = current.as_object_mut() {
        object.remove(leaf_key);
    }
}

fn resolve_structural_overlaps(
    remote: &PathMap,
    merged: &mut PathMap,
    conflicts: &mut BTreeSet<SyncPath>,
) {
    let paths = merged.keys().cloned().collect::<Vec<_>>();
    let mut compatible_markers = BTreeSet::new();
    let mut losers = BTreeSet::new();
    for (index, ancestor) in paths.iter().enumerate() {
        let ancestor_is_empty_marker = is_empty_object(merged.get(ancestor));
        for descendant in paths
            .iter()
            .skip(index + 1)
            .take_while(|path| path.starts_with(ancestor))
        {
            if ancestor_is_empty_marker {
                compatible_markers.insert(ancestor.clone());
            } else if remote.contains_key(descendant) {
                losers.insert(ancestor.clone());
            } else {
                losers.insert(descendant.clone());
            }
        }
    }

    for marker in compatible_markers {
        merged.remove(&marker);
    }
    for loser in losers {
        merged.remove(&loser);
        merged.extend(
            remote
                .range(loser.clone()..)
                .take_while(|(path, _)| path.starts_with(&loser))
                .map(|(path, value)| (path.clone(), value.clone())),
        );
        let covered_conflicts = conflicts
            .range(loser.clone()..)
            .take_while(|conflict| conflict.starts_with(&loser))
            .cloned()
            .collect::<Vec<_>>();
        for conflict in covered_conflicts {
            conflicts.remove(&conflict);
        }
        conflicts.insert(loser);
    }
}

fn merge_exclusion_lists(
    base: Option<&Value>,
    local: Option<&Value>,
    remote: Option<&Value>,
) -> Option<Value> {
    let base_items = base.and_then(Value::as_array);
    let local_items = local.and_then(Value::as_array);
    let remote_items = remote.and_then(Value::as_array);
    let [base_set, local_set, remote_set] = [base_items, local_items, remote_items]
        .map(|items| items.into_iter().flatten().collect::<HashSet<_>>());
    let mut merged = Vec::new();
    let mut merged_set = HashSet::new();
    for item in remote_items.into_iter().chain(local_items).flatten() {
        let kept =
            !base_set.contains(item) || (local_set.contains(item) && remote_set.contains(item));
        if kept && merged_set.insert(item) {
            merged.push(item.clone());
        }
    }
    if merged.is_empty() {
        let (base_present, local_present, remote_present) = (
            base_items.is_some(),
            local_items.is_some(),
            remote_items.is_some(),
        );
        let present = if local_present == base_present {
            remote_present
        } else {
            local_present
        };
        return present.then(|| Value::Array(Vec::new()));
    }
    let verbatim = local_items
        .filter(|local_items| Some(*local_items) != base_items && local_set == merged_set)
        .or(remote_items.filter(|_| remote_set == merged_set))
        .cloned();
    Some(Value::Array(verbatim.unwrap_or(merged)))
}

fn object_edits(path: SyncPath, current: &Value, target: Value) -> Vec<SyncOp> {
    match (current, target) {
        (Value::Object(current), Value::Object(target)) => {
            let mut ops = current
                .keys()
                .filter(|key| !target.contains_key(*key))
                .map(|key| SyncOp::Delete {
                    path: path.join(key),
                })
                .collect::<Vec<_>>();
            for (key, target_value) in target {
                match current.get(&key) {
                    Some(current_value) if *current_value == target_value => {}
                    Some(current_value) => {
                        ops.extend(object_edits(path.join(&key), current_value, target_value))
                    }
                    None => ops.push(SyncOp::Set {
                        path: path.join(&key),
                        value: target_value,
                    }),
                }
            }
            ops
        }
        (_, target) => Vec::from([SyncOp::Set {
            path,
            value: target,
        }]),
    }
}

fn is_empty_object(value: Option<&Value>) -> bool {
    value.and_then(Value::as_object).is_some_and(Map::is_empty)
}

fn holds_at_or_below(paths: &PathMap, path: &SyncPath) -> bool {
    paths
        .range(path.clone()..)
        .next()
        .is_some_and(|(descendant, _)| descendant.starts_with(path))
}

fn has_strict_descendant(paths: &PathMap, path: &SyncPath) -> bool {
    paths
        .range(path.clone()..)
        .take_while(|(descendant, _)| descendant.starts_with(path))
        .any(|(descendant, _)| descendant != path)
}

fn value_at_path<'a>(doc: &'a Value, path: &SyncPath) -> Option<&'a Value> {
    let mut current = doc;
    for segment in path.segments() {
        current = current.as_object()?.get(segment)?;
    }
    Some(current)
}

fn exclusion_list_path() -> SyncPath {
    SyncPath::from_segments(EXCLUSION_LIST_PATH)
}

fn is_exclusion_list(path: &SyncPath) -> bool {
    path.segments() == EXCLUSION_LIST_PATH
}

fn blocking_ancestor(restored: &PathMap, path: &SyncPath) -> Option<SyncPath> {
    let segments = path.segments();
    for ancestor_len in (1..segments.len()).rev() {
        let ancestor = SyncPath::from_segments(segments[..ancestor_len].iter().cloned());
        if let Some(value) = restored.get(&ancestor)
            && !is_empty_object(Some(value))
        {
            return Some(ancestor);
        }
    }
    None
}

fn restore_excluded_entry(restored: &mut PathMap, path: &SyncPath, value: Value) {
    restored.retain(|restored_path, restored_value| {
        let overlaps = restored_path.starts_with(path) || path.starts_with(restored_path);
        if overlaps && !is_empty_object(Some(restored_value)) {
            log::warn!(
                "settings sync: keeping local excluded {path}, it replaces synced {restored_path}"
            );
        }
        !overlaps
    });
    restored.insert(path.clone(), value);
}

fn redact_matching(value: &mut Value, segments: &[PatternSegment]) -> bool {
    let Some((first, rest)) = segments.split_first() else {
        return true;
    };
    match value {
        Value::Array(_) => true,
        Value::Object(object) => {
            let was_empty = object.is_empty();
            object.retain(|key, child| {
                !(first.matches(key)
                    && (is_empty_object(Some(child)) || redact_matching(child, rest)))
            });
            !was_empty && object.is_empty()
        }
        _ => false,
    }
}

pub(crate) fn merged_exclusion_list_from_docs(
    base: Option<&Value>,
    local: &Value,
    remote: Option<&Value>,
) -> Option<Value> {
    let list_path = exclusion_list_path();
    merge_exclusion_lists(
        base.and_then(|doc| value_at_path(doc, &list_path)),
        value_at_path(local, &list_path),
        remote.and_then(|doc| value_at_path(doc, &list_path)),
    )
}

pub(crate) fn has_missing_base_leaf(base: &PathMap, remote: &PathMap) -> bool {
    base.iter()
        .any(|(path, base_value)| value_has_missing_leaf(base_value, remote.get(path)))
}

pub(crate) fn has_ambiguous_missing_base_leaf(
    base: &PathMap,
    remote: &PathMap,
    local: &PathMap,
    provenance: &BTreeMap<String, SyncedSettingsPathProvenance>,
    base_server_version: u64,
) -> bool {
    base.iter().any(|(path, base_value)| {
        let local_value = local.get(path);
        if local_value.is_none() {
            return false;
        }
        let remote_value = remote.get(path);
        if remote_value.is_none()
            && has_explicitly_deleted_absent_ancestor(remote, provenance, path, base_server_version)
        {
            return false;
        }
        value_has_ambiguous_missing_leaf(
            path,
            base_value,
            remote_value,
            local_value,
            provenance,
            base_server_version,
        )
    })
}

pub(crate) fn strip_redacted_from_base(
    base: &PathMap,
    remote: &PathMap,
    provenance: &BTreeMap<String, SyncedSettingsPathProvenance>,
    base_server_version: u64,
) -> PathMap {
    base.iter()
        .filter_map(|(path, base_value)| {
            let remote_value = remote.get(path);
            if remote_value.is_none()
                && has_explicitly_deleted_absent_ancestor(
                    remote,
                    provenance,
                    path,
                    base_server_version,
                )
            {
                return Some((path.clone(), base_value.clone()));
            }
            let adjusted = strip_redacted_from_value(
                path,
                base_value,
                remote_value,
                provenance,
                base_server_version,
            )?;
            Some((path.clone(), adjusted))
        })
        .collect()
}

fn value_has_missing_leaf(base: &Value, remote: Option<&Value>) -> bool {
    match (base, remote) {
        (Value::Object(base_object), Some(Value::Object(remote_object)))
            if !base_object.is_empty() =>
        {
            base_object
                .iter()
                .any(|(key, child)| value_has_missing_leaf(child, remote_object.get(key)))
        }
        (Value::Object(base_object), Some(_)) if !base_object.is_empty() => false,
        (_, None) => true,
        (_, Some(_)) => false,
    }
}

fn value_has_ambiguous_missing_leaf(
    path: &SyncPath,
    base: &Value,
    remote: Option<&Value>,
    local: Option<&Value>,
    provenance: &BTreeMap<String, SyncedSettingsPathProvenance>,
    base_server_version: u64,
) -> bool {
    let Some(local) = local else {
        return false;
    };
    if remote.is_none() && is_path_tombstoned(provenance, path, base_server_version) {
        return false;
    }
    match (base, remote) {
        (Value::Object(base_object), Some(Value::Object(remote_object)))
            if !base_object.is_empty() =>
        {
            base_object.iter().any(|(key, child)| {
                let local_child = local
                    .as_object()
                    .map_or(Some(local), |object| object.get(key));
                value_has_ambiguous_missing_leaf(
                    &path.join(key),
                    child,
                    remote_object.get(key),
                    local_child,
                    provenance,
                    base_server_version,
                )
            })
        }
        (Value::Object(base_object), None) if !base_object.is_empty() => {
            base_object.iter().any(|(key, child)| {
                let local_child = local
                    .as_object()
                    .map_or(Some(local), |object| object.get(key));
                value_has_ambiguous_missing_leaf(
                    &path.join(key),
                    child,
                    None,
                    local_child,
                    provenance,
                    base_server_version,
                )
            })
        }
        (Value::Object(base_object), Some(_)) if !base_object.is_empty() => false,
        (_, None) => !has_tombstoned_descendant(provenance, path, base_server_version),
        (_, Some(_)) => false,
    }
}

fn strip_redacted_from_value(
    path: &SyncPath,
    base: &Value,
    remote: Option<&Value>,
    provenance: &BTreeMap<String, SyncedSettingsPathProvenance>,
    base_server_version: u64,
) -> Option<Value> {
    if remote.is_none() && is_path_tombstoned(provenance, path, base_server_version) {
        return Some(base.clone());
    }
    if let Value::Object(base_object) = base
        && !base_object.is_empty()
    {
        let remote_object = match remote {
            Some(Value::Object(remote_object)) => Some(remote_object),
            None => None,
            Some(_) => return Some(base.clone()),
        };
        let mut adjusted = Map::new();
        for (key, child) in base_object {
            let child_remote = remote_object.and_then(|object| object.get(key));
            if let Some(kept) = strip_redacted_from_value(
                &path.join(key),
                child,
                child_remote,
                provenance,
                base_server_version,
            ) {
                adjusted.insert(key.clone(), kept);
            }
        }
        if adjusted.is_empty() {
            return remote_object.map(|_| Value::Object(Map::new()));
        }
        return Some(Value::Object(adjusted));
    }

    if remote.is_none() {
        has_tombstoned_descendant(provenance, path, base_server_version).then(|| base.clone())
    } else {
        Some(base.clone())
    }
}

fn has_explicitly_deleted_absent_ancestor(
    remote: &PathMap,
    provenance: &BTreeMap<String, SyncedSettingsPathProvenance>,
    path: &SyncPath,
    base_server_version: u64,
) -> bool {
    let segments = path.segments();
    for ancestor_len in (1..segments.len()).rev() {
        let ancestor = SyncPath::from_segments(segments[..ancestor_len].iter().cloned());
        if holds_at_or_below(remote, &ancestor) {
            break;
        }
        if is_path_tombstoned(provenance, &ancestor, base_server_version) {
            return true;
        }
    }
    false
}

fn is_path_tombstoned(
    provenance: &BTreeMap<String, SyncedSettingsPathProvenance>,
    path: &SyncPath,
    base_server_version: u64,
) -> bool {
    provenance
        .get(&path.to_string())
        .is_some_and(|entry| entry.deleted && entry.version > base_server_version)
}

fn has_tombstoned_descendant(
    provenance: &BTreeMap<String, SyncedSettingsPathProvenance>,
    path: &SyncPath,
    base_server_version: u64,
) -> bool {
    let prefix = format!("{path}/");
    provenance
        .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
        .take_while(|(key, _)| key.starts_with(&prefix))
        .any(|(_, entry)| entry.deleted && entry.version > base_server_version)
}

#[cfg(any(test, feature = "test-support"))]
fn remove_matching(value: &mut Value, segments: &[PatternSegment]) {
    let (Value::Object(object), Some((first, rest))) = (value, segments.split_first()) else {
        return;
    };
    object.retain(|key, child| !(first.matches(key) && (rest.is_empty() || child.is_array())));
    for (key, child) in object {
        if first.matches(key) {
            remove_matching(child, rest);
        }
    }
}

fn collect_differences(
    value: Option<&Value>,
    reference: Option<&Value>,
    path: SyncPath,
    differences: &mut Vec<SyncPath>,
) {
    match (value, reference) {
        (Some(Value::Object(object)), _) if !object.is_empty() => {
            let reference_object = reference.and_then(Value::as_object);
            for (key, child) in object {
                let reference = reference_object.and_then(|reference| reference.get(key));
                collect_differences(Some(child), reference, path.join(key), differences);
            }
            for (key, child) in reference_object.into_iter().flatten() {
                if !object.contains_key(key) {
                    collect_differences(None, Some(child), path.join(key), differences);
                }
            }
            if reference.is_some() && reference_object.is_none() {
                differences.push(path);
            }
        }
        (None, Some(Value::Object(reference))) => {
            for (key, child) in reference {
                collect_differences(None, Some(child), path.join(key), differences);
            }
        }
        (value, reference) if value == reference => {}
        _ => differences.push(path),
    }
}

fn extract_matching(value: &Value, segments: &[PatternSegment]) -> Option<Value> {
    let Some((first, rest)) = segments.split_first() else {
        return Some(value.clone());
    };
    match value {
        Value::Array(_) => Some(value.clone()),
        Value::Object(object) => {
            let extracted = object
                .iter()
                .filter(|(key, _)| first.matches(key))
                .filter_map(|(key, child)| {
                    let extracted = if is_empty_object(Some(child)) {
                        child.clone()
                    } else {
                        extract_matching(child, rest)?
                    };
                    Some((key.clone(), extracted))
                })
                .collect::<Map<_, _>>();
            (!extracted.is_empty()).then_some(Value::Object(extracted))
        }
        _ => None,
    }
}

fn merge_keeping(target: &mut Value, source: Value) -> bool {
    match (target, source) {
        (Value::Object(target), Value::Object(source)) => {
            let mut fits = true;
            for (key, value) in source {
                match target.get_mut(&key) {
                    Some(existing) => fits &= merge_keeping(existing, value),
                    None => {
                        target.insert(key, value);
                    }
                }
            }
            fits
        }
        (target, source) => *target == source,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn invalid_exclusion_list_rejects_null_settings_sync_and_exclude() {
        assert_eq!(
            invalid_exclusion_list(&json!({ "settings_sync": null })),
            Some(String::from("/settings_sync must be an object"))
        );
        assert_eq!(
            invalid_exclusion_list(&json!({ "settings_sync": { "exclude": null } })),
            Some(String::from(
                "/settings_sync/exclude must be a list of exclusions"
            ))
        );
    }

    #[test]
    fn invalid_exclusion_list_ignores_unknown_root_objects() {
        let doc = json!({
            "future_extension": {
                "settings_sync": {
                    "exclude": ["not-a-control"]
                }
            }
        });
        assert_eq!(invalid_exclusion_list(&doc), None);
    }

    #[test]
    fn invalid_exclusion_list_rejects_misplaced_exclusions_in_override_scopes() {
        for scope in [
            "macos", "linux", "windows", "preview", "nightly", "stable", "dev",
        ] {
            let doc = json!({
                scope: {
                    "settings_sync": {
                        "exclude": ["/tab_size"]
                    }
                }
            });
            assert_eq!(
                invalid_exclusion_list(&doc),
                Some(format!(
                    "/{scope} holds a list of sync exclusions, move its entries to /settings_sync/exclude"
                ))
            );
        }

        let profile_doc = json!({
            "profiles": {
                "work": {
                    "settings": {
                        "settings_sync": {
                            "exclude": ["/tab_size"]
                        }
                    }
                }
            }
        });
        assert_eq!(
            invalid_exclusion_list(&profile_doc),
            Some(String::from(
                "/profiles/work/settings holds a list of sync exclusions, move its entries to /settings_sync/exclude"
            ))
        );
    }

    #[test]
    fn built_in_root_matches_root_patterns_of_built_in() {
        let root = ExclusionSet::built_in_root();
        let full = ExclusionSet::built_in();
        let expected_root = BUILT_IN_EXCLUSIONS
            .iter()
            .map(|segments| format!("/{}", segments.join("/")))
            .collect::<BTreeSet<_>>();
        let actual_root = root.pointers();
        assert_eq!(actual_root.len(), expected_root.len());
        assert_eq!(
            actual_root.iter().cloned().collect::<BTreeSet<_>>(),
            expected_root
        );
        assert!(!root.is_excluded(&SyncPath::from_segments(["macos", "proxy"])));
        assert!(full.is_excluded(&SyncPath::from_segments(["macos", "proxy"])));
        assert!(full.is_excluded(&SyncPath::from_segments(["preview", "proxy"])));
        assert!(full.is_excluded(&SyncPath::from_segments([
            "profiles", "work", "settings", "proxy",
        ])));
        for pointer in root.pointers() {
            let path = SyncPath::parse(&pointer).unwrap();
            assert!(full.is_excluded(&path));
        }
    }
}
