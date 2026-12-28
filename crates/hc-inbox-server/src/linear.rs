//! Optional Linear integration: triages inbox messages as Linear issues and acts on webhook
//! events when a watched issue moves to a completed or canceled state.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use hc_inbox_proto::{Answer, LinearIssue, Message, Question, ReviewRequest, Status};
use reqwest::Url;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::time::Instant;

use crate::config::{FeedConfig, Transport, env_var, read_secret};
use crate::store::{LinearRecord, Store, StoreError};

pub const LINEAR_API_TOKEN_ENV: &str = "LINEAR_API_TOKEN";
pub const LINEAR_API_URL: &str = "https://api.linear.app/graphql";
pub const MAX_REVIEW_BYTES: usize = 1024 * 1024;
pub const MAX_REVIEW_FILES: usize = 64;
pub const REVIEW_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_SUBPROCESS_STDERR_BYTES: usize = 64 * 1024;
const MAX_COMMAND_META_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy)]
pub(crate) struct ReviewLimits {
    pub max_bytes: usize,
    pub max_files: usize,
    pub timeout: Duration,
}

impl Default for ReviewLimits {
    fn default() -> Self {
        Self {
            max_bytes: MAX_REVIEW_BYTES,
            max_files: MAX_REVIEW_FILES,
            timeout: REVIEW_TIMEOUT,
        }
    }
}

#[derive(Debug, Default)]
struct TeamCache {
    team_id: Option<String>,
    states: HashMap<String, CachedTeamStates>,
}

#[derive(Debug, Clone)]
struct CachedTeamStates {
    triage: Option<String>,
    canceled: Option<String>,
}

impl CachedTeamStates {
    fn from_states(states: &[WorkflowState]) -> Self {
        Self {
            triage: state_of_type(states, "triage"),
            canceled: state_of_type(states, "canceled"),
        }
    }

    fn get(&self, kind: WorkflowStateKind) -> Option<&str> {
        match kind {
            WorkflowStateKind::Triage => self.triage.as_deref(),
            WorkflowStateKind::Canceled => self.canceled.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum WorkflowStateKind {
    Triage,
    Canceled,
}

impl WorkflowStateKind {
    fn missing_error(self) -> LinearError {
        let name = match self {
            WorkflowStateKind::Triage => "Triage",
            WorkflowStateKind::Canceled => "Canceled",
        };
        LinearError::Upstream(format!("the Linear team has no {name} workflow state"))
    }
}

struct LockCleanup<'a> {
    locks: &'a StdMutex<HashMap<String, Weak<Mutex<()>>>>,
    id: String,
}

impl Drop for LockCleanup<'_> {
    fn drop(&mut self) {
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        if locks
            .get(&self.id)
            .is_some_and(|weak| weak.strong_count() == 0)
        {
            locks.remove(&self.id);
            if locks.is_empty() && locks.capacity() > 64 {
                locks.shrink_to_fit();
            }
        }
    }
}

struct MessageLockGuard<'a> {
    // Dropped in declaration order so the Arc is released before LockCleanup checks strong_count.
    _guard: OwnedMutexGuard<()>,
    _cleanup: LockCleanup<'a>,
}

struct GraphqlError {
    message: String,
    may_be_stale_state: bool,
}

impl From<GraphqlError> for LinearError {
    fn from(err: GraphqlError) -> Self {
        LinearError::Upstream(err.message)
    }
}

/// `[linear]` in `server.toml`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinearConfig {
    /// The `hc-inbox-webhook` channel carrying Linear webhook events.
    pub channel: String,
    /// When several websocket feeds are configured, which feed carries `channel`.
    pub feed: Option<String>,
    /// Linear team key (such as `"ENG"`), name or id.
    pub team: String,
    /// Configured Linear projects (names, `slugId`s or ids) offered when picking a project.
    pub projects: Vec<String>,
    /// Default labels attached to every created ticket besides the message's own labels.
    pub labels: Vec<String>,
    /// File holding the Linear API key; takes precedence over `token_env`.
    pub token_file: Option<PathBuf>,
    /// Environment variable holding the Linear API key (default `LINEAR_API_TOKEN`).
    pub token_env: Option<String>,
    /// Linear GraphQL API endpoint. Defaults to `https://api.linear.app/graphql`.
    pub api_url: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum LinearError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("{0}")]
    Invalid(String),
    #[error("linear: {0}")]
    Upstream(String),
}

pub struct Linear {
    channel: String,
    feed: Option<String>,
    team: String,
    projects: Vec<String>,
    default_labels: Vec<String>,
    auth_header: String,
    webhook_secret_token: bool,
    api_url: Url,
    http: reqwest::Client,
    hc: PathBuf,
    store: Arc<Store>,
    team_cache: StdMutex<TeamCache>,
    locks: StdMutex<HashMap<String, Weak<Mutex<()>>>>,
    review_limits: ReviewLimits,
}

impl Linear {
    pub fn new(
        config: &LinearConfig,
        feeds: &[FeedConfig],
        http: reqwest::Client,
        hc: PathBuf,
        store: Arc<Store>,
    ) -> Result<Self> {
        Self::new_with_env(config, feeds, http, hc, store, env_var)
    }

    pub(crate) fn new_with_env(
        config: &LinearConfig,
        feeds: &[FeedConfig],
        http: reqwest::Client,
        hc: PathBuf,
        store: Arc<Store>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let channel = config.channel.trim();
        if channel.is_empty() || channel.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("linear.channel must be non-empty, without spaces");
        }
        let feed = match &config.feed {
            Some(name) => {
                let name = name.trim();
                if name.is_empty() {
                    bail!("linear.feed is empty");
                }
                let matched = feeds.iter().find(|f| f.name == name).ok_or_else(|| {
                    anyhow!("linear.feed names {name:?}, which is not a configured [[feed]]")
                })?;
                if matched.transport != Transport::Websocket || matched.ack == Some(false) {
                    bail!("linear.feed {name:?} must be an hc-inbox-webhook websocket feed");
                }
                Some(name.to_string())
            }
            None => None,
        };
        let team = config.team.trim();
        if team.is_empty() {
            bail!("linear.team is empty");
        }
        let mut projects: Vec<String> = Vec::new();
        for project in &config.projects {
            let trimmed = project.trim();
            if trimmed.is_empty() {
                bail!("linear.projects contains an empty project");
            }
            if !projects.iter().any(|p| p.eq_ignore_ascii_case(trimmed)) {
                projects.push(trimmed.to_string());
            }
        }
        let mut default_labels = Vec::with_capacity(config.labels.len());
        for label in &config.labels {
            let trimmed = label.trim();
            if trimmed.is_empty() {
                bail!("linear.labels contains an empty label");
            }
            default_labels.push(trimmed.to_string());
        }
        let env_name = config.token_env.as_deref().unwrap_or(LINEAR_API_TOKEN_ENV);
        let token = read_secret("token_file", config.token_file.as_deref(), Some(env_name), env)?
            .with_context(|| {
                format!(
                    "linear needs token_file, or the variable named by token_env (default {LINEAR_API_TOKEN_ENV})"
                )
            })?;
        let webhook_secret_token = token.trim().starts_with("lin_wh_");
        let auth_header = format_auth_header(&token);
        let raw_url = config.api_url.as_deref().unwrap_or(LINEAR_API_URL);
        let api_url = Url::parse(raw_url)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .with_context(|| format!("linear.api_url {raw_url:?} is not an http(s) URL"))?;

        Ok(Self {
            channel: channel.to_string(),
            feed,
            team: team.to_string(),
            projects,
            default_labels,
            auth_header,
            webhook_secret_token,
            api_url,
            http,
            hc,
            store,
            team_cache: StdMutex::new(TeamCache::default()),
            locks: StdMutex::new(HashMap::new()),
            review_limits: ReviewLimits::default(),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_review_limits(&mut self, limits: ReviewLimits) {
        self.review_limits = limits;
    }

    #[cfg(test)]
    pub(crate) fn lock_count(&self) -> usize {
        self.locks.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn projects(&self) -> &[String] {
        &self.projects
    }

    pub fn matches_item(&self, feed_name: &str, item_channel: Option<&str>) -> bool {
        if item_channel != Some(self.channel.as_str()) {
            return false;
        }
        self.feed
            .as_deref()
            .is_none_or(|expected| expected == feed_name)
    }

    async fn lock_message(&self, id: &str) -> MessageLockGuard<'_> {
        let cleanup = LockCleanup {
            locks: &self.locks,
            id: id.to_string(),
        };
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = locks.get(id).and_then(Weak::upgrade) {
                existing
            } else {
                let created = Arc::new(Mutex::new(()));
                locks.insert(id.to_string(), Arc::downgrade(&created));
                created
            }
        };
        let guard = lock.lock_owned().await;
        MessageLockGuard {
            _guard: guard,
            _cleanup: cleanup,
        }
    }

    /// Creates a Linear ticket for `id` (or moves its existing ticket back to Triage) and starts
    /// watching Linear webhook events for it.
    pub async fn track(
        &self,
        id: &str,
        if_version: Option<u64>,
        project: Option<&str>,
    ) -> Result<Message, LinearError> {
        let _guard = self.lock_message(id).await;

        let store = self.store.clone();
        let message_id = id.to_string();
        let (message, existing) = tokio::task::spawn_blocking(move || -> Result<_, StoreError> {
            let message = store.get(&message_id)?;
            if let Some(expected) = if_version
                && expected != message.version
            {
                return Err(StoreError::Conflict {
                    expected,
                    current: Box::new(message),
                });
            }
            let record = store.linear_record(&message_id)?;
            Ok((message, record))
        })
        .await
        .map_err(|err| LinearError::Upstream(format!("store task failed: {err}")))??;

        if message.status == Status::Done {
            return Err(LinearError::Invalid(
                "cannot track in Linear: the message is already done".into(),
            ));
        }
        if let Some(record) = existing {
            if record.issue.linked && project.is_none() {
                return Ok(message);
            }
            return self.retrack(&message, if_version, record, project).await;
        }
        let wanted_project = project.map(str::trim).filter(|s| !s.is_empty());
        self.create_and_track(&message, if_version, wanted_project)
            .await
    }

    async fn retrack(
        &self,
        message: &Message,
        if_version: Option<u64>,
        mut record: LinearRecord,
        project: Option<&str>,
    ) -> Result<Message, LinearError> {
        let project_update = match project.map(str::trim) {
            None => None,
            Some("") => Some(None),
            Some(want) => Some(Some(self.resolve_project_id(want).await?)),
        };
        self.update_issue_workflow_state(
            &record.team_id,
            &record.issue.id,
            WorkflowStateKind::Triage,
            project_update.as_ref().map(Option::as_deref),
        )
        .await?;

        for question in &message.questions {
            if !record.questions.contains_key(&question.id) {
                let comment_id = self
                    .create_comment(&record.issue.id, &format_question_comment(question))
                    .await?;
                record.questions.insert(question.id.clone(), comment_id);
            }
        }
        record.issue.linked = true;
        let store = self.store.clone();
        let message_id = message.id.clone();
        tokio::task::spawn_blocking(move || store.save_linear(&message_id, if_version, record))
            .await
            .map_err(|err| LinearError::Upstream(format!("store task failed: {err}")))?
            .map_err(LinearError::from)
    }

    async fn create_and_track(
        &self,
        message: &Message,
        if_version: Option<u64>,
        wanted_project: Option<&str>,
    ) -> Result<Message, LinearError> {
        let prepared_docs = match &message.review {
            Some(review) => self.prepare_review_documents(review).await?,
            None => Vec::new(),
        };

        let context = self
            .resolve_create_context(&message.labels, wanted_project)
            .await?;
        let title = single_line_title(&message.title);
        let mut input = json!({
            "teamId": context.team_id,
            "stateId": context.triage_state_id,
            "title": title,
            "description": message.body,
            "labelIds": context.label_ids,
        });
        if let Some(project_id) = &context.project_id {
            input["projectId"] = Value::String(project_id.clone());
        }

        #[derive(Deserialize)]
        struct IssueCreateData {
            #[serde(rename = "issueCreate")]
            issue_create: IssuePayload,
        }
        #[derive(Deserialize)]
        struct IssuePayload {
            issue: Option<CreatedIssue>,
        }
        #[derive(Deserialize)]
        struct CreatedIssue {
            id: String,
            identifier: String,
            url: String,
        }

        let created: IssueCreateData = self
            .graphql(
                "mutation CreateIssue($input: IssueCreateInput!) {
                    issueCreate(input: $input) {
                        success
                        issue { id identifier url }
                    }
                }",
                json!({ "input": input }),
            )
            .await?;
        let issue = created
            .issue_create
            .issue
            .ok_or_else(|| LinearError::Upstream("issueCreate returned no issue".into()))?;

        if let Some(url) = &message.url {
            self.attach_url(&issue.id, url).await?;
        }

        let mut documents = Vec::with_capacity(prepared_docs.len());
        for (doc_title, content) in prepared_docs {
            let doc_id = self
                .create_document(&issue.id, &doc_title, &content)
                .await?;
            documents.push((doc_id, doc_title));
        }

        let mut questions = BTreeMap::new();
        for question in &message.questions {
            let comment_id = self
                .create_comment(&issue.id, &format_question_comment(question))
                .await?;
            questions.insert(question.id.clone(), comment_id);
        }

        let record = LinearRecord {
            issue: LinearIssue {
                id: issue.id.clone(),
                identifier: issue.identifier,
                url: issue.url,
                linked: true,
            },
            team_id: context.team_id,
            questions,
            documents,
        };

        let store = self.store.clone();
        let message_id = message.id.clone();
        let saved =
            tokio::task::spawn_blocking(move || store.save_linear(&message_id, if_version, record))
                .await
                .map_err(|err| LinearError::Upstream(format!("store task failed: {err}")))?;
        match saved {
            Ok(updated) => Ok(updated),
            Err(err @ StoreError::Conflict { .. }) => {
                if let Some(canceled_id) = context.canceled_state_id {
                    let _ = self.update_issue_state(&issue.id, &canceled_id, None).await;
                }
                Err(LinearError::Store(err))
            }
            Err(err) => Err(LinearError::Store(err)),
        }
    }

    /// Unregisters the watcher for `id` and sets its Linear issue status to Canceled.
    pub async fn unlink(&self, id: &str, if_version: Option<u64>) -> Result<Message, LinearError> {
        let _guard = self.lock_message(id).await;

        let store = self.store.clone();
        let message_id = id.to_string();
        let record = tokio::task::spawn_blocking(move || -> Result<_, LinearError> {
            let message = store.get(&message_id)?;
            if let Some(expected) = if_version
                && expected != message.version
            {
                return Err(LinearError::Store(StoreError::Conflict {
                    expected,
                    current: Box::new(message),
                }));
            }
            let record = store
                .linear_record(&message_id)?
                .filter(|r| r.issue.linked)
                .ok_or_else(|| {
                    LinearError::Invalid("the message is not tracked in Linear".into())
                })?;
            Ok(record)
        })
        .await
        .map_err(|err| LinearError::Upstream(format!("store task failed: {err}")))??;

        self.update_issue_workflow_state(
            &record.team_id,
            &record.issue.id,
            WorkflowStateKind::Canceled,
            None,
        )
        .await?;

        let mut unlinked = record;
        unlinked.issue.linked = false;
        let store = self.store.clone();
        let message_id = id.to_string();
        tokio::task::spawn_blocking(move || store.save_linear(&message_id, if_version, unlinked))
            .await
            .map_err(|err| LinearError::Upstream(format!("store task failed: {err}")))?
            .map_err(LinearError::from)
    }

    /// Processes a Linear webhook payload delivered over `hc-inbox-webhook`. Malformed or
    /// unrelated events are ignored; transient Linear API or database errors return `Err` so the
    /// feed keeps the webhook unacknowledged for replay.
    pub async fn handle_webhook(&self, text: &str) -> Result<()> {
        #[derive(Deserialize)]
        struct Webhook {
            #[serde(default)]
            action: String,
            #[serde(default, rename = "type")]
            kind: String,
            #[serde(default)]
            data: Option<WebhookIssue>,
        }
        #[derive(Deserialize)]
        struct WebhookIssue {
            id: String,
            #[serde(default)]
            state: Option<WebhookState>,
        }
        #[derive(Deserialize)]
        struct WebhookState {
            #[serde(rename = "type")]
            kind: String,
        }

        let Ok(webhook) = serde_json::from_str::<Webhook>(text) else {
            tracing::warn!("linear webhook: ignoring non-JSON or unexpected payload");
            return Ok(());
        };
        if !webhook.kind.eq_ignore_ascii_case("issue") {
            return Ok(());
        }
        if !matches!(webhook.action.as_str(), "update" | "create") {
            return Ok(());
        }
        let Some(issue_data) = webhook.data else {
            return Ok(());
        };

        let store = self.store.clone();
        let issue_id = issue_data.id.clone();
        let found = tokio::task::spawn_blocking(move || store.linear_by_issue(&issue_id)).await??;
        let Some((message_id, _)) = found else {
            return Ok(());
        };

        let _guard = self.lock_message(&message_id).await;

        let store = self.store.clone();
        let mid = message_id.clone();
        let (message, record) = tokio::task::spawn_blocking(move || -> Result<_, StoreError> {
            Ok((store.get(&mid)?, store.linear_record(&mid)?))
        })
        .await??;
        let Some(record) = record.filter(|r| r.issue.linked && r.issue.id == issue_data.id) else {
            return Ok(());
        };
        if message.status == Status::Done {
            return Ok(());
        }

        let state_type = match issue_data.state {
            Some(state) => state.kind,
            None => self.fetch_issue_state_type(&issue_data.id).await?,
        };
        match state_type.as_str() {
            "canceled" => {
                let store = self.store.clone();
                let mid = message.id.clone();
                tokio::task::spawn_blocking(move || store.cancel_linear(&mid)).await??;
            }
            "completed" => {
                self.complete_from_linear(&message, &record).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn complete_from_linear(&self, message: &Message, record: &LinearRecord) -> Result<()> {
        let issue_comments = self.fetch_issue_comments(&record.issue.id).await?;
        let answers = extract_answers(&message.questions, &record.questions, &issue_comments);

        let mut unresolved_sections = Vec::new();
        let mut resolved_sections = Vec::new();
        let multi_docs = record.documents.len() > 1;
        for (doc_id, doc_title) in &record.documents {
            let comments = self.fetch_document_comments(doc_id).await?;
            let (unresolved, resolved) =
                extract_document_feedback(doc_title, multi_docs, &comments);
            if let Some(section) = unresolved {
                unresolved_sections.push(section);
            }
            if let Some(section) = resolved {
                resolved_sections.push(section);
            }
        }

        let request_changes = !unresolved_sections.is_empty();
        let review_notes = if request_changes {
            Some(unresolved_sections.join("\n\n"))
        } else if !resolved_sections.is_empty() {
            Some(resolved_sections.join("\n\n"))
        } else {
            None
        };

        let store = self.store.clone();
        let mid = message.id.clone();
        tokio::task::spawn_blocking(move || {
            store.complete_linear(&mid, answers, review_notes, request_changes)
        })
        .await??;
        Ok(())
    }

    async fn resolve_team_id(&self) -> Result<String, LinearError> {
        if let Some(cached) = self
            .team_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .team_id
            .clone()
        {
            return Ok(cached);
        }
        #[derive(Deserialize)]
        struct Data {
            teams: Nodes<TeamRef>,
        }
        #[derive(Deserialize)]
        struct TeamRef {
            id: String,
            key: String,
            name: String,
        }
        let data: Data = self
            .graphql(
                "query ResolveTeam {
                    teams(first: 100) {
                        nodes { id key name }
                    }
                }",
                json!({}),
            )
            .await?;
        let target = &self.team;
        let found = data
            .teams
            .nodes
            .into_iter()
            .find(|t| {
                t.id == *target
                    || t.key.eq_ignore_ascii_case(target)
                    || t.name.eq_ignore_ascii_case(target)
            })
            .ok_or_else(|| LinearError::Upstream(format!("no Linear team matches {target:?}")))?;
        self.team_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .team_id = Some(found.id.clone());
        Ok(found.id)
    }

    async fn resolve_create_context(
        &self,
        message_labels: &[String],
        wanted_project: Option<&str>,
    ) -> Result<CreateContext, LinearError> {
        let team_id = self.resolve_team_id().await?;

        #[derive(Deserialize)]
        struct Data {
            team: Option<TeamNode>,
            #[serde(default)]
            projects: Option<Nodes<ProjectNode>>,
            #[serde(rename = "issueLabels")]
            issue_labels: Nodes<LabelNode>,
        }
        #[derive(Deserialize)]
        struct TeamNode {
            id: String,
            key: String,
            states: Nodes<WorkflowState>,
        }
        #[derive(Deserialize)]
        struct LabelNode {
            id: String,
            name: String,
            #[serde(default, rename = "isGroup")]
            is_group: bool,
            team: Option<IdOnly>,
        }
        #[derive(Deserialize)]
        struct IdOnly {
            id: String,
        }

        let query = if wanted_project.is_some() {
            "query ResolveContext($teamId: String!) {
                team(id: $teamId) {
                    id key
                    states(first: 100) { nodes { id name type position } }
                }
                projects(first: 100) {
                    nodes { id name slugId }
                }
                issueLabels(first: 100) {
                    nodes { id name isGroup team { id } }
                }
            }"
        } else {
            "query ResolveContext($teamId: String!) {
                team(id: $teamId) {
                    id key
                    states(first: 100) { nodes { id name type position } }
                }
                issueLabels(first: 100) {
                    nodes { id name isGroup team { id } }
                }
            }"
        };
        let data: Data = self.graphql(query, json!({ "teamId": team_id })).await?;

        let team = match data.team {
            Some(team) => team,
            None => {
                let mut cache = self.team_cache.lock().unwrap_or_else(|e| e.into_inner());
                cache.team_id = None;
                cache.states.remove(&team_id);
                return Err(LinearError::Upstream(format!(
                    "Linear team {:?} not found",
                    self.team
                )));
            }
        };

        let cached_states = CachedTeamStates::from_states(&team.states.nodes);
        self.team_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .states
            .insert(team.id.clone(), cached_states.clone());
        let triage_state_id = cached_states.triage.ok_or_else(|| {
            LinearError::Upstream(format!(
                "Linear team {:?} has no Triage workflow state; enable Triage for the team in Linear",
                team.key
            ))
        })?;
        let canceled_state_id = cached_states.canceled;

        let project_id = match wanted_project {
            Some(want) => {
                let nodes = data.projects.map(|p| p.nodes).unwrap_or_default();
                Some(find_project_id(&nodes, want)?)
            }
            None => None,
        };

        let mut desired: Vec<String> = Vec::new();
        for label in self.default_labels.iter().chain(message_labels) {
            let trimmed = label.trim();
            if !trimmed.is_empty()
                && !desired
                    .iter()
                    .any(|seen| seen.eq_ignore_ascii_case(trimmed))
            {
                desired.push(trimmed.to_string());
            }
        }

        let available: Vec<LabelNode> = data
            .issue_labels
            .nodes
            .into_iter()
            .filter(|l| !l.is_group && l.team.as_ref().is_none_or(|t| t.id == team.id))
            .collect();

        let mut label_ids = Vec::with_capacity(desired.len());
        for name in desired {
            let existing = available
                .iter()
                .find(|l| l.team.is_some() && l.name.eq_ignore_ascii_case(&name))
                .or_else(|| {
                    available
                        .iter()
                        .find(|l| l.name.eq_ignore_ascii_case(&name))
                });
            match existing {
                Some(found) => label_ids.push(found.id.clone()),
                None => label_ids.push(self.create_label(&team.id, &name).await?),
            }
        }

        Ok(CreateContext {
            team_id: team.id,
            triage_state_id,
            canceled_state_id,
            project_id,
            label_ids,
        })
    }

    async fn resolve_project_id(&self, want: &str) -> Result<String, LinearError> {
        #[derive(Deserialize)]
        struct Data {
            projects: Nodes<ProjectNode>,
        }
        let data: Data = self
            .graphql(
                "query ResolveProject {
                    projects(first: 100) {
                        nodes { id name slugId }
                    }
                }",
                json!({}),
            )
            .await?;
        find_project_id(&data.projects.nodes, want)
    }

    async fn fetch_and_cache_team_states(
        &self,
        team_id: &str,
    ) -> Result<CachedTeamStates, LinearError> {
        #[derive(Deserialize)]
        struct Data {
            team: Option<TeamStates>,
        }
        #[derive(Deserialize)]
        struct TeamStates {
            states: Nodes<WorkflowState>,
        }
        let data: Data = self
            .graphql(
                "query TeamStates($id: String!) {
                    team(id: $id) {
                        states(first: 100) { nodes { id name type position } }
                    }
                }",
                json!({ "id": team_id }),
            )
            .await?;
        let Some(team) = data.team else {
            let mut cache = self.team_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.states.remove(team_id);
            if cache.team_id.as_deref() == Some(team_id) {
                cache.team_id = None;
            }
            return Err(LinearError::Upstream(format!(
                "Linear team {team_id:?} not found"
            )));
        };
        let cached = CachedTeamStates::from_states(&team.states.nodes);
        self.team_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .states
            .insert(team_id.to_string(), cached.clone());
        Ok(cached)
    }

    async fn workflow_state_id(
        &self,
        team_id: &str,
        kind: WorkflowStateKind,
    ) -> Result<(String, bool), LinearError> {
        if let Some(id) = self
            .team_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .states
            .get(team_id)
            .and_then(|states| states.get(kind))
            .map(str::to_string)
        {
            return Ok((id, true));
        }
        let fresh = self.fetch_and_cache_team_states(team_id).await?;
        let id = fresh
            .get(kind)
            .map(str::to_string)
            .ok_or_else(|| kind.missing_error())?;
        Ok((id, false))
    }

    async fn update_issue_workflow_state(
        &self,
        team_id: &str,
        issue_id: &str,
        kind: WorkflowStateKind,
        project_id: Option<Option<&str>>,
    ) -> Result<(), LinearError> {
        let (state_id, from_cache) = self.workflow_state_id(team_id, kind).await?;
        match self
            .update_issue_state_raw(issue_id, &state_id, project_id)
            .await
        {
            Ok(()) => Ok(()),
            Err(err) if from_cache && err.may_be_stale_state => {
                self.team_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .states
                    .remove(team_id);
                match self.fetch_and_cache_team_states(team_id).await {
                    Ok(fresh) => match fresh.get(kind) {
                        Some(new_id) if new_id != state_id => self
                            .update_issue_state_raw(issue_id, new_id, project_id)
                            .await
                            .map_err(Into::into),
                        None => Err(kind.missing_error()),
                        Some(_) => Err(err.into()),
                    },
                    Err(_) => Err(err.into()),
                }
            }
            Err(err) => Err(err.into()),
        }
    }

    async fn create_label(&self, team_id: &str, name: &str) -> Result<String, LinearError> {
        #[derive(Deserialize)]
        struct Data {
            #[serde(rename = "issueLabelCreate")]
            create: LabelPayload,
        }
        #[derive(Deserialize)]
        struct LabelPayload {
            #[serde(rename = "issueLabel")]
            issue_label: Option<CreatedId>,
        }
        let data: Data = self
            .graphql(
                "mutation CreateLabel($input: IssueLabelCreateInput!) {
                    issueLabelCreate(input: $input) {
                        success
                        issueLabel { id }
                    }
                }",
                json!({ "input": { "teamId": team_id, "name": name } }),
            )
            .await?;
        Ok(data
            .create
            .issue_label
            .ok_or_else(|| LinearError::Upstream(format!("failed to create label {name:?}")))?
            .id)
    }

    async fn attach_url(&self, issue_id: &str, url: &str) -> Result<(), LinearError> {
        #[derive(Deserialize)]
        struct Data {
            #[serde(rename = "attachmentCreate")]
            create: SuccessOnly,
        }
        let data: Data = self
            .graphql(
                "mutation AttachUrl($input: AttachmentCreateInput!) {
                    attachmentCreate(input: $input) { success }
                }",
                json!({
                    "input": {
                        "issueId": issue_id,
                        "url": url,
                        "title": url,
                    }
                }),
            )
            .await?;
        if !data.create.success {
            return Err(LinearError::Upstream("attachmentCreate failed".into()));
        }
        Ok(())
    }

    async fn create_document(
        &self,
        issue_id: &str,
        title: &str,
        content: &str,
    ) -> Result<String, LinearError> {
        #[derive(Deserialize)]
        struct Data {
            #[serde(rename = "documentCreate")]
            create: DocPayload,
        }
        #[derive(Deserialize)]
        struct DocPayload {
            document: Option<CreatedId>,
        }
        let data: Data = self
            .graphql(
                "mutation CreateDocument($input: DocumentCreateInput!) {
                    documentCreate(input: $input) {
                        success
                        document { id }
                    }
                }",
                json!({
                    "input": {
                        "issueId": issue_id,
                        "title": title,
                        "content": content,
                    }
                }),
            )
            .await?;
        Ok(data
            .create
            .document
            .ok_or_else(|| LinearError::Upstream("documentCreate returned no document".into()))?
            .id)
    }

    async fn create_comment(&self, issue_id: &str, body: &str) -> Result<String, LinearError> {
        #[derive(Deserialize)]
        struct Data {
            #[serde(rename = "commentCreate")]
            create: CommentPayload,
        }
        #[derive(Deserialize)]
        struct CommentPayload {
            comment: Option<CreatedId>,
        }
        let data: Data = self
            .graphql(
                "mutation CreateComment($input: CommentCreateInput!) {
                    commentCreate(input: $input) {
                        success
                        comment { id }
                    }
                }",
                json!({
                    "input": {
                        "issueId": issue_id,
                        "body": body,
                    }
                }),
            )
            .await?;
        Ok(data
            .create
            .comment
            .ok_or_else(|| LinearError::Upstream("commentCreate returned no comment".into()))?
            .id)
    }

    async fn update_issue_state(
        &self,
        issue_id: &str,
        state_id: &str,
        project_id: Option<Option<&str>>,
    ) -> Result<(), LinearError> {
        self.update_issue_state_raw(issue_id, state_id, project_id)
            .await
            .map_err(Into::into)
    }

    async fn update_issue_state_raw(
        &self,
        issue_id: &str,
        state_id: &str,
        project_id: Option<Option<&str>>,
    ) -> Result<(), GraphqlError> {
        #[derive(Deserialize)]
        struct Data {
            #[serde(rename = "issueUpdate")]
            update: SuccessOnly,
        }
        let mut input = json!({ "stateId": state_id });
        if let Some(project) = project_id {
            input["projectId"] = match project {
                Some(id) => Value::String(id.to_string()),
                None => Value::Null,
            };
        }
        let data: Data = self
            .graphql_raw(
                "mutation UpdateIssueState($id: String!, $input: IssueUpdateInput!) {
                    issueUpdate(id: $id, input: $input) { success }
                }",
                json!({
                    "id": issue_id,
                    "input": input,
                }),
            )
            .await?;
        if !data.update.success {
            return Err(GraphqlError {
                message: "issueUpdate failed".into(),
                may_be_stale_state: true,
            });
        }
        Ok(())
    }

    async fn fetch_issue_state_type(&self, issue_id: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Data {
            issue: Option<IssueState>,
        }
        #[derive(Deserialize)]
        struct IssueState {
            state: StateType,
        }
        #[derive(Deserialize)]
        struct StateType {
            #[serde(rename = "type")]
            kind: String,
        }
        let data: Data = self
            .graphql(
                "query IssueState($id: String!) {
                    issue(id: $id) { state { type } }
                }",
                json!({ "id": issue_id }),
            )
            .await
            .map_err(|err| anyhow!(err))?;
        Ok(data.issue.map(|issue| issue.state.kind).unwrap_or_default())
    }

    async fn fetch_issue_comments(&self, issue_id: &str) -> Result<Vec<CommentNode>> {
        #[derive(Deserialize)]
        struct Data {
            issue: Option<IssueComments>,
        }
        #[derive(Deserialize)]
        struct IssueComments {
            comments: Nodes<CommentNode>,
        }
        let data: Data = self
            .graphql(
                "query IssueComments($id: String!) {
                    issue(id: $id) {
                        comments(first: 100) {
                            nodes {
                                id body createdAt resolvedAt quotedText
                                parent { id }
                            }
                        }
                    }
                }",
                json!({ "id": issue_id }),
            )
            .await
            .map_err(|err| anyhow!(err))?;
        Ok(data
            .issue
            .map(|issue| issue.comments.nodes)
            .unwrap_or_default())
    }

    async fn fetch_document_comments(&self, doc_id: &str) -> Result<Vec<CommentNode>> {
        #[derive(Deserialize)]
        struct Data {
            comments: Nodes<CommentNode>,
        }
        let data: Data = self
            .graphql(
                "query DocumentComments($docId: ID!) {
                    comments(
                        first: 100,
                        filter: { documentContent: { document: { id: { eq: $docId } } } }
                    ) {
                        nodes {
                            id body createdAt resolvedAt quotedText
                            parent { id }
                        }
                    }
                }",
                json!({ "docId": doc_id }),
            )
            .await
            .map_err(|err| anyhow!(err))?;
        Ok(data.comments.nodes)
    }

    async fn prepare_review_documents(
        &self,
        review: &ReviewRequest,
    ) -> Result<Vec<(String, String)>, LinearError> {
        let limits = self.review_limits;
        match review {
            ReviewRequest::File { path, .. } => read_review_files(Path::new(path), limits).await,
            ReviewRequest::Diff {
                repo,
                base,
                commit,
                pr,
                staged,
                unstaged,
                uncommitted,
                terminal,
            } => {
                let deadline = Instant::now() + limits.timeout;
                let repo_dir = match repo.as_deref().filter(|s| !s.is_empty()) {
                    Some(dir) => PathBuf::from(dir),
                    None => self.terminal_cwd(terminal.as_deref(), deadline).await?,
                };
                let (title, patch) = generate_git_diff(
                    &repo_dir,
                    base.as_deref(),
                    commit.as_deref(),
                    *pr,
                    *staged,
                    *unstaged,
                    *uncommitted,
                    limits.max_bytes,
                    deadline,
                )
                .await?;
                Ok(vec![(title, fenced_block("diff", &patch))])
            }
        }
    }

    async fn terminal_cwd(
        &self,
        terminal: Option<&str>,
        deadline: Instant,
    ) -> Result<PathBuf, LinearError> {
        let terminal = terminal
            .filter(|s| !s.is_empty())
            .ok_or_else(|| LinearError::Invalid("diff review has no repo or terminal".into()))?;
        #[derive(Deserialize)]
        struct Info {
            cwd: Option<PathBuf>,
        }
        let mut command = Command::new(&self.hc);
        command.args(["get", "--json", "--", terminal]);
        let output =
            run_bounded_command(&mut command, "hc get", MAX_COMMAND_META_BYTES, deadline).await?;
        if !output.status.success() {
            return Err(LinearError::Invalid(format!(
                "cannot find repository for terminal {terminal}"
            )));
        }
        serde_json::from_slice::<Info>(&output.stdout)
            .ok()
            .and_then(|info| info.cwd)
            .ok_or_else(|| {
                LinearError::Invalid(format!("terminal {terminal} reported no working directory"))
            })
    }

    async fn graphql<T: DeserializeOwned>(
        &self,
        query: &str,
        variables: Value,
    ) -> Result<T, LinearError> {
        self.graphql_raw(query, variables).await.map_err(Into::into)
    }

    async fn graphql_raw<T: DeserializeOwned>(
        &self,
        query: &str,
        variables: Value,
    ) -> Result<T, GraphqlError> {
        if self.webhook_secret_token {
            return Err(GraphqlError {
                message: "token starts with lin_wh_ (a webhook signing secret); expected a Personal API key (lin_api_…)"
                    .into(),
                may_be_stale_state: false,
            });
        }

        #[derive(Deserialize)]
        struct Envelope<D> {
            data: Option<D>,
            #[serde(default)]
            errors: Vec<GraphError>,
        }
        #[derive(Deserialize)]
        struct GraphError {
            message: String,
        }

        let body = serde_json::to_vec(&json!({
            "query": query,
            "variables": variables,
        }))
        .map_err(|err| GraphqlError {
            message: err.to_string(),
            may_be_stale_state: false,
        })?;

        let response = self
            .http
            .post(self.api_url.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::AUTHORIZATION, &self.auth_header)
            .body(body)
            .send()
            .await
            .map_err(|err| GraphqlError {
                message: format!("POST {}: {err}", self.api_url),
                may_be_stale_state: false,
            })?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(|err| GraphqlError {
            message: format!("reading response: {err}"),
            may_be_stale_state: false,
        })?;
        if !status.is_success() {
            let detail = serde_json::from_slice::<Envelope<Value>>(&bytes)
                .ok()
                .filter(|env| !env.errors.is_empty())
                .map(|env| {
                    env.errors
                        .into_iter()
                        .map(|e| e.message)
                        .collect::<Vec<_>>()
                        .join("; ")
                })
                .unwrap_or_else(|| String::from_utf8_lossy(&bytes).trim().to_string());
            let message = if detail.is_empty() {
                format!("HTTP {status}")
            } else {
                format!("HTTP {status}: {detail}")
            };
            return Err(GraphqlError {
                message,
                may_be_stale_state: status.is_client_error()
                    && !matches!(status.as_u16(), 401 | 403 | 429),
            });
        }
        let envelope: Envelope<T> = serde_json::from_slice(&bytes).map_err(|err| GraphqlError {
            message: format!("unexpected GraphQL response: {err}"),
            may_be_stale_state: false,
        })?;
        if !envelope.errors.is_empty() {
            let messages: Vec<String> = envelope.errors.into_iter().map(|e| e.message).collect();
            return Err(GraphqlError {
                message: messages.join("; "),
                may_be_stale_state: true,
            });
        }
        envelope.data.ok_or_else(|| GraphqlError {
            message: "GraphQL response had no data".into(),
            may_be_stale_state: false,
        })
    }
}

struct CreateContext {
    team_id: String,
    triage_state_id: String,
    canceled_state_id: Option<String>,
    project_id: Option<String>,
    label_ids: Vec<String>,
}

#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

#[derive(Deserialize)]
struct ProjectNode {
    id: String,
    name: String,
    #[serde(rename = "slugId")]
    slug_id: String,
}

fn find_project_id(nodes: &[ProjectNode], want: &str) -> Result<String, LinearError> {
    nodes
        .iter()
        .find(|p| {
            p.id == want
                || p.slug_id.eq_ignore_ascii_case(want)
                || p.name.eq_ignore_ascii_case(want)
        })
        .map(|p| p.id.clone())
        .ok_or_else(|| LinearError::Upstream(format!("no Linear project matches {want:?}")))
}

#[derive(Deserialize)]
struct CreatedId {
    id: String,
}

#[derive(Deserialize)]
struct SuccessOnly {
    success: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowState {
    id: String,
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    position: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CommentNode {
    pub id: String,
    pub body: String,
    #[serde(default, rename = "createdAt")]
    pub created_at: String,
    #[serde(default, rename = "resolvedAt")]
    pub resolved_at: Option<String>,
    #[serde(default, rename = "quotedText")]
    pub quoted_text: Option<String>,
    #[serde(default)]
    pub parent: Option<ParentId>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ParentId {
    pub id: String,
}

/// Linear personal API keys (`lin_api_…`) must be sent without `Bearer `, while OAuth tokens take
/// `Bearer `.
fn format_auth_header(token: &str) -> String {
    let token = token.trim();
    if token.len() >= 7 && token[..7].eq_ignore_ascii_case("bearer ") {
        token.to_string()
    } else if token.starts_with("lin_oauth_") {
        format!("Bearer {token}")
    } else {
        token.to_string()
    }
}

fn state_of_type(states: &[WorkflowState], wanted_type: &str) -> Option<String> {
    let mut matching: Vec<&WorkflowState> = states
        .iter()
        .filter(|s| s.kind.eq_ignore_ascii_case(wanted_type))
        .collect();
    matching.sort_by(|a, b| {
        let exact_a = a.name.eq_ignore_ascii_case(wanted_type)
            || (wanted_type == "canceled" && a.name.eq_ignore_ascii_case("cancelled"));
        let exact_b = b.name.eq_ignore_ascii_case(wanted_type)
            || (wanted_type == "canceled" && b.name.eq_ignore_ascii_case("cancelled"));
        exact_b
            .cmp(&exact_a)
            .then_with(|| a.position.total_cmp(&b.position))
    });
    matching.first().map(|s| s.id.clone())
}

fn single_line_title(title: &str) -> String {
    let joined: Vec<&str> = title
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    joined.join(" ")
}

pub(crate) fn format_question_comment(question: &Question) -> String {
    let mut out = format!("**{}:** {}", question.id, question.prompt.trim());
    if question.multi {
        out.push_str(" _(select one or more)_");
    }
    if let Some(context) = question
        .context
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str("\n\n");
        out.push_str(context);
    }
    if question.choices.is_empty() {
        out.push_str("\n\n_Reply to this comment with your answer._");
    } else {
        out.push_str("\n\n");
        for (index, choice) in question.choices.iter().enumerate() {
            if index > 0 {
                out.push('\n');
            }
            out.push_str(&format!("{}. {}", index + 1, choice));
            if question.recommended.as_ref() == Some(choice) {
                out.push_str(" _(recommended)_");
            }
        }
        out.push_str("\n\n_Reply to this comment with the choice number or text._");
    }
    out
}

struct BoundedOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

enum ReadOutcome {
    Done(Vec<u8>),
    Exceeded,
}

async fn read_bounded(
    mut reader: impl AsyncRead + Unpin,
    max_bytes: usize,
) -> std::io::Result<ReadOutcome> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            return Ok(ReadOutcome::Done(buf));
        }
        if buf.len().saturating_add(n) > max_bytes {
            return Ok(ReadOutcome::Exceeded);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

async fn read_capped(
    mut reader: impl AsyncRead + Unpin,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            return Ok(buf);
        }
        let remaining = max_bytes.saturating_sub(buf.len());
        if remaining > 0 {
            buf.extend_from_slice(&chunk[..n.min(remaining)]);
        }
    }
}

async fn run_bounded_command(
    command: &mut Command,
    label: &str,
    max_stdout: usize,
    deadline: Instant,
) -> Result<BoundedOutput, LinearError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(LinearError::Invalid(format!("{label} timed out")));
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|err| LinearError::Invalid(format!("cannot run {label}: {err}")))?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");

    enum CommandOutcome {
        Ok(BoundedOutput),
        StdoutExceeded,
        Io(std::io::Error),
    }

    let run = async {
        let stdout_fut = async {
            match read_bounded(stdout, max_stdout).await {
                Ok(ReadOutcome::Done(bytes)) => Ok(bytes),
                Ok(ReadOutcome::Exceeded) => Err(CommandOutcome::StdoutExceeded),
                Err(err) => Err(CommandOutcome::Io(err)),
            }
        };
        let stderr_fut = async {
            read_capped(stderr, MAX_SUBPROCESS_STDERR_BYTES)
                .await
                .map_err(CommandOutcome::Io)
        };
        let (stdout_bytes, stderr_bytes) = match tokio::try_join!(stdout_fut, stderr_fut) {
            Ok(pair) => pair,
            Err(outcome) => return outcome,
        };
        match child.wait().await {
            Ok(status) => CommandOutcome::Ok(BoundedOutput {
                status,
                stdout: stdout_bytes,
                stderr: stderr_bytes,
            }),
            Err(err) => CommandOutcome::Io(err),
        }
    };

    match tokio::time::timeout(remaining, run).await {
        Ok(CommandOutcome::Ok(output)) => Ok(output),
        Ok(CommandOutcome::StdoutExceeded) => {
            let _ = child.kill().await;
            Err(LinearError::Invalid(format!(
                "{label} output exceeded limit of {max_stdout} bytes"
            )))
        }
        Ok(CommandOutcome::Io(err)) => {
            let _ = child.kill().await;
            Err(LinearError::Invalid(format!("{label}: {err}")))
        }
        Err(_) => {
            let _ = child.kill().await;
            Err(LinearError::Invalid(format!("{label} timed out")))
        }
    }
}

async fn read_review_files(
    path: &Path,
    limits: ReviewLimits,
) -> Result<Vec<(String, String)>, LinearError> {
    tokio::time::timeout(limits.timeout, read_review_files_inner(path, limits))
        .await
        .map_err(|_| {
            LinearError::Invalid(format!(
                "reading review path {} timed out after {:?}",
                path.display(),
                limits.timeout
            ))
        })?
}

async fn read_review_files_inner(
    path: &Path,
    limits: ReviewLimits,
) -> Result<Vec<(String, String)>, LinearError> {
    let metadata = tokio::fs::metadata(path).await.map_err(|err| {
        LinearError::Invalid(format!("cannot read review path {}: {err}", path.display()))
    })?;
    if metadata.is_file() {
        let (content, _) =
            read_review_file_content(path, limits.max_bytes, limits.max_bytes).await?;
        let title = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        return Ok(vec![(title, content)]);
    }
    if !metadata.is_dir() {
        return Err(LinearError::Invalid(format!(
            "review path {} is neither a file nor a folder",
            path.display()
        )));
    }
    let mut entries = tokio::fs::read_dir(path).await.map_err(|err| {
        LinearError::Invalid(format!(
            "cannot read review folder {}: {err}",
            path.display()
        ))
    })?;
    let mut files = Vec::new();
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|err| LinearError::Invalid(err.to_string()))?
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let file_type = entry
            .file_type()
            .await
            .map_err(|err| LinearError::Invalid(err.to_string()))?;
        if file_type.is_file() {
            if files.len() >= limits.max_files {
                return Err(LinearError::Invalid(format!(
                    "review folder {} exceeds limit of {} files",
                    path.display(),
                    limits.max_files
                )));
            }
            files.push((name, entry.path()));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    if files.is_empty() {
        return Err(LinearError::Invalid(format!(
            "review folder {} contains no files",
            path.display()
        )));
    }
    let mut docs = Vec::with_capacity(files.len());
    let mut remaining = limits.max_bytes;
    for (name, file_path) in files {
        let (content, raw_len) =
            read_review_file_content(&file_path, remaining, limits.max_bytes).await?;
        remaining = remaining.saturating_sub(raw_len);
        docs.push((name, content));
    }
    Ok(docs)
}

async fn read_review_file_content(
    path: &Path,
    remaining_bytes: usize,
    total_limit: usize,
) -> Result<(String, usize), LinearError> {
    let file = tokio::fs::File::open(path).await.map_err(|err| {
        LinearError::Invalid(format!("cannot read review file {}: {err}", path.display()))
    })?;
    let limit_err = || {
        if remaining_bytes < total_limit {
            LinearError::Invalid(format!(
                "review folder content exceeds limit of {total_limit} bytes (at {})",
                path.display()
            ))
        } else {
            LinearError::Invalid(format!(
                "review file {} exceeds limit of {total_limit} bytes",
                path.display()
            ))
        }
    };
    if let Ok(meta) = file.metadata().await
        && meta.len() > remaining_bytes as u64
    {
        return Err(limit_err());
    }
    let bytes = match read_bounded(file, remaining_bytes).await {
        Ok(ReadOutcome::Done(bytes)) => bytes,
        Ok(ReadOutcome::Exceeded) => return Err(limit_err()),
        Err(err) => {
            return Err(LinearError::Invalid(format!(
                "cannot read review file {}: {err}",
                path.display()
            )));
        }
    };
    let raw_len = bytes.len();
    let text = String::from_utf8(bytes).map_err(|err| {
        LinearError::Invalid(format!("cannot read review file {}: {err}", path.display()))
    })?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let formatted = if matches!(ext.as_str(), "md" | "markdown" | "mdx" | "txt" | "") {
        text
    } else {
        fenced_block(&ext, &text)
    };
    Ok((formatted, raw_len))
}

fn check_git_ref(value: &str, kind: &str) -> Result<(), LinearError> {
    if value.is_empty() || value.starts_with('-') {
        return Err(LinearError::Invalid(format!(
            "invalid {kind} {value:?} in diff review"
        )));
    }
    Ok(())
}

async fn run_git(
    repo: &Path,
    args: &[&str],
    label: &str,
    max_stdout: usize,
    deadline: Instant,
) -> Result<BoundedOutput, LinearError> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    run_bounded_command(&mut command, label, max_stdout, deadline).await
}

#[allow(clippy::too_many_arguments)]
async fn generate_git_diff(
    repo: &Path,
    base: Option<&str>,
    commit: Option<&str>,
    pr: Option<u64>,
    staged: bool,
    unstaged: bool,
    uncommitted: bool,
    max_bytes: usize,
    deadline: Instant,
) -> Result<(String, String), LinearError> {
    if let Some(base) = base {
        check_git_ref(base, "base")?;
        let merge_base = run_git(
            repo,
            &["merge-base", base, "HEAD"],
            "git merge-base",
            MAX_COMMAND_META_BYTES,
            deadline,
        )
        .await?;
        let target = if merge_base.status.success() {
            String::from_utf8_lossy(&merge_base.stdout)
                .trim()
                .to_string()
        } else {
            base.to_string()
        };
        let out = run_git(repo, &["diff", &target], "git diff", max_bytes, deadline).await?;
        if !out.status.success() {
            return Err(git_failed("git diff", &out.stderr, out.status));
        }
        return Ok((
            format!("diff-{base}.patch"),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ));
    }
    if let Some(commit) = commit {
        check_git_ref(commit, "commit")?;
        let out = run_git(
            repo,
            &["show", "--format=", commit, "--"],
            "git show",
            max_bytes,
            deadline,
        )
        .await?;
        if !out.status.success() {
            return Err(git_failed("git show", &out.stderr, out.status));
        }
        return Ok((
            format!("commit-{commit}.patch"),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ));
    }
    if let Some(pr) = pr {
        let mut command = Command::new("gh");
        command
            .current_dir(repo)
            .args(["pr", "diff", &pr.to_string()])
            .env("GH_PROMPT_DISABLED", "1");
        let out = run_bounded_command(&mut command, "gh pr diff", max_bytes, deadline).await?;
        if !out.status.success() {
            return Err(git_failed("gh pr diff", &out.stderr, out.status));
        }
        return Ok((
            format!("pr-{pr}.patch"),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ));
    }
    if staged {
        let out = run_git(
            repo,
            &["diff", "--cached"],
            "git diff --cached",
            max_bytes,
            deadline,
        )
        .await?;
        if !out.status.success() {
            return Err(git_failed("git diff --cached", &out.stderr, out.status));
        }
        return Ok((
            "staged.patch".into(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ));
    }
    if unstaged {
        let out = run_git(repo, &["diff"], "git diff", max_bytes, deadline).await?;
        if !out.status.success() {
            return Err(git_failed("git diff", &out.stderr, out.status));
        }
        return Ok((
            "unstaged.patch".into(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ));
    }
    debug_assert!(uncommitted);
    let head = run_git(repo, &["diff", "HEAD"], "git diff", max_bytes, deadline).await?;
    if head.status.success() {
        return Ok((
            "uncommitted.patch".into(),
            String::from_utf8_lossy(&head.stdout).into_owned(),
        ));
    }
    let staged_out = run_git(
        repo,
        &["diff", "--cached"],
        "git diff --cached",
        max_bytes,
        deadline,
    )
    .await?;
    if !staged_out.status.success() {
        return Err(git_failed(
            "git diff --cached",
            &staged_out.stderr,
            staged_out.status,
        ));
    }
    let remaining_bytes = max_bytes.saturating_sub(staged_out.stdout.len());
    let unstaged_out = run_git(repo, &["diff"], "git diff", remaining_bytes, deadline)
        .await
        .map_err(|err| match err {
            LinearError::Invalid(msg) if msg.contains("output exceeded limit") => {
                LinearError::Invalid(format!(
                    "git diff output exceeded limit of {max_bytes} bytes"
                ))
            }
            other => other,
        })?;
    if !unstaged_out.status.success() {
        return Err(git_failed(
            "git diff",
            &unstaged_out.stderr,
            unstaged_out.status,
        ));
    }
    let mut combined = String::from_utf8_lossy(&staged_out.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&unstaged_out.stdout));
    Ok(("uncommitted.patch".into(), combined))
}

fn git_failed(cmd: &str, stderr: &[u8], status: std::process::ExitStatus) -> LinearError {
    let detail = String::from_utf8_lossy(stderr).trim().to_string();
    if detail.is_empty() {
        LinearError::Invalid(format!("{cmd} failed ({status})"))
    } else {
        LinearError::Invalid(format!("{cmd}: {detail}"))
    }
}

fn fenced_block(lang: &str, text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    let body = text.trim_end_matches(['\r', '\n']);
    if body.is_empty() {
        format!("{fence}{lang}\n{fence}\n")
    } else {
        format!("{fence}{lang}\n{body}\n{fence}\n")
    }
}

fn root_comment_id<'a>(parent_of: &HashMap<&'a str, &'a str>, mut id: &'a str) -> &'a str {
    let mut seen = HashSet::new();
    while let Some(&parent) = parent_of.get(id) {
        if !seen.insert(id) {
            break;
        }
        id = parent;
    }
    id
}

/// Extracts answers from nested replies under each question's root comment.
pub(crate) fn extract_answers(
    questions: &[Question],
    comment_map: &BTreeMap<String, String>,
    comments: &[CommentNode],
) -> Vec<Answer> {
    let parent_of: HashMap<&str, &str> = comments
        .iter()
        .filter_map(|c| Some((c.id.as_str(), c.parent.as_ref()?.id.as_str())))
        .collect();

    let mut answers = Vec::new();
    for question in questions {
        let Some(root_id) = comment_map.get(&question.id) else {
            continue;
        };
        let mut replies: Vec<&CommentNode> = comments
            .iter()
            .filter(|c| c.id != *root_id && root_comment_id(&parent_of, &c.id) == root_id.as_str())
            .collect();
        replies.sort_by(|a, b| (&a.created_at, &a.id).cmp(&(&b.created_at, &b.id)));
        let bodies: Vec<&str> = replies
            .into_iter()
            .map(|c| c.body.trim())
            .filter(|b| !b.is_empty())
            .collect();
        if bodies.is_empty() {
            continue;
        }
        if let Some(answer) = parse_question_reply(question, &bodies) {
            answers.push(answer);
        }
    }
    answers
}

fn parse_question_reply(question: &Question, replies: &[&str]) -> Option<Answer> {
    if question.choices.is_empty() {
        return Some(Answer {
            question: question.id.clone(),
            selected: Vec::new(),
            other: Some(replies.join("\n\n")),
            note: None,
        });
    }

    let latest = *replies.last()?;
    if question.multi {
        let mut selected: Vec<String> = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        for line in latest.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if let Some(rest) = line
                .strip_prefix("- [ ] ")
                .or_else(|| line.strip_prefix("* [ ] "))
            {
                let _ = rest;
                continue;
            }
            let cleaned = line
                .strip_prefix("- [x] ")
                .or_else(|| line.strip_prefix("- [X] "))
                .or_else(|| line.strip_prefix("* [x] "))
                .or_else(|| line.strip_prefix("- "))
                .or_else(|| line.strip_prefix("* "))
                .unwrap_or(line);
            let tokens: Vec<&str> = if cleaned.contains(',')
                && cleaned
                    .split(',')
                    .all(|part| match_single_choice(&question.choices, part.trim()).is_some())
            {
                cleaned.split(',').map(str::trim).collect()
            } else {
                vec![cleaned]
            };
            for token in tokens {
                if let Some((choice, extra)) = match_single_choice(&question.choices, token) {
                    if !selected.contains(&choice) {
                        selected.push(choice);
                    }
                    if let Some(extra) = extra {
                        notes.push(extra);
                    }
                } else {
                    notes.push(line.to_string());
                }
            }
        }
        if selected.is_empty() {
            return Some(Answer {
                question: question.id.clone(),
                selected: Vec::new(),
                other: Some(latest.to_string()),
                note: None,
            });
        }
        let note = (!notes.is_empty()).then(|| notes.join("\n"));
        return Some(Answer {
            question: question.id.clone(),
            selected,
            other: None,
            note,
        });
    }

    let mut lines = latest.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?;
    let rest: Vec<&str> = lines.collect();
    let cleaned = first
        .strip_prefix("- ")
        .or_else(|| first.strip_prefix("* "))
        .unwrap_or(first);
    if let Some((choice, inline_note)) = match_single_choice(&question.choices, cleaned) {
        let mut note_parts = Vec::new();
        if let Some(inline) = inline_note {
            note_parts.push(inline);
        }
        if !rest.is_empty() {
            note_parts.push(rest.join("\n"));
        }
        return Some(Answer {
            question: question.id.clone(),
            selected: vec![choice],
            other: None,
            note: (!note_parts.is_empty()).then(|| note_parts.join("\n")),
        });
    }
    Some(Answer {
        question: question.id.clone(),
        selected: Vec::new(),
        other: Some(latest.to_string()),
        note: None,
    })
}

fn match_single_choice(choices: &[String], text: &str) -> Option<(String, Option<String>)> {
    let trimmed = text.trim().trim_matches('*').trim();
    if let Some(found) = choices.iter().find(|c| c.eq_ignore_ascii_case(trimmed)) {
        return Some((found.clone(), None));
    }
    let digits_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len > 0
        && let Ok(index) = trimmed[..digits_len].parse::<usize>()
        && (1..=choices.len()).contains(&index)
    {
        let choice = &choices[index - 1];
        let after = trimmed[digits_len..].trim_start();
        if after.is_empty() {
            return Some((choice.clone(), None));
        }
        if let Some(after_sep) = after
            .strip_prefix('.')
            .or_else(|| after.strip_prefix(')'))
            .or_else(|| after.strip_prefix(':'))
            .or_else(|| after.strip_prefix('-'))
            .or_else(|| after.strip_prefix('—'))
        {
            let after_sep = after_sep.trim();
            if after_sep.is_empty() || after_sep.eq_ignore_ascii_case(choice) {
                return Some((choice.clone(), None));
            }
            if let Some(rest) = strip_case_insensitive_prefix(after_sep, choice) {
                let rest = rest.trim_start_matches([':', '-', '—', ' ']).trim();
                return Some((choice.clone(), (!rest.is_empty()).then(|| rest.to_string())));
            }
            return Some((choice.clone(), Some(after_sep.to_string())));
        }
    }
    for choice in choices {
        if let Some(rest) = strip_case_insensitive_prefix(trimmed, choice)
            && let Some(note) = rest
                .strip_prefix(':')
                .or_else(|| rest.strip_prefix(" - "))
                .or_else(|| rest.strip_prefix(" — "))
        {
            let note = note.trim();
            return Some((choice.clone(), (!note.is_empty()).then(|| note.to_string())));
        }
    }
    None
}

fn strip_case_insensitive_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then_some(&text[prefix.len()..])
}

/// Groups document comments into `(unresolved_markdown, resolved_markdown)`.
pub(crate) fn extract_document_feedback(
    doc_title: &str,
    include_heading: bool,
    comments: &[CommentNode],
) -> (Option<String>, Option<String>) {
    let parent_of: HashMap<&str, &str> = comments
        .iter()
        .filter_map(|c| Some((c.id.as_str(), c.parent.as_ref()?.id.as_str())))
        .collect();

    let mut roots: Vec<&CommentNode> = comments.iter().filter(|c| c.parent.is_none()).collect();
    roots.sort_by(|a, b| (&a.created_at, &a.id).cmp(&(&b.created_at, &b.id)));

    let mut unresolved = Vec::new();
    let mut resolved = Vec::new();
    for root in roots {
        let mut replies: Vec<&CommentNode> = comments
            .iter()
            .filter(|c| c.id != root.id && root_comment_id(&parent_of, &c.id) == root.id.as_str())
            .collect();
        replies.sort_by(|a, b| (&a.created_at, &a.id).cmp(&(&b.created_at, &b.id)));

        let mut thread = String::new();
        if let Some(quoted) = root
            .quoted_text
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
        {
            for line in quoted.lines() {
                thread.push_str("> ");
                thread.push_str(line);
                thread.push('\n');
            }
            thread.push('\n');
        }
        thread.push_str(root.body.trim());
        for reply in replies {
            let body = reply.body.trim();
            if !body.is_empty() {
                thread.push_str("\n\n");
                thread.push_str(body);
            }
        }
        if thread.trim().is_empty() {
            continue;
        }
        if root.resolved_at.is_some() {
            resolved.push(thread);
        } else {
            unresolved.push(thread);
        }
    }

    let format_section = |items: Vec<String>| -> Option<String> {
        if items.is_empty() {
            return None;
        }
        let mut out = String::new();
        if include_heading {
            out.push_str(&format!("### {doc_title}\n\n"));
        }
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                out.push_str("\n\n");
            }
            out.push_str(&format!("{}. {}", index + 1, item.replace('\n', "\n   ")));
        }
        Some(out)
    };

    (format_section(unresolved), format_section(resolved))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_header_matches_linear_key_kinds() {
        assert_eq!(format_auth_header("lin_api_abc"), "lin_api_abc");
        assert_eq!(format_auth_header("lin_oauth_xyz"), "Bearer lin_oauth_xyz");
        assert_eq!(format_auth_header("Bearer custom"), "Bearer custom");
    }

    #[test]
    fn nested_replies_extract_choices_notes_and_free_text() {
        let questions = vec![
            Question {
                id: "q1".into(),
                prompt: "Roll back?".into(),
                context: None,
                choices: vec!["Roll back".into(), "Wait".into()],
                recommended: Some("Roll back".into()),
                multi: false,
            },
            Question {
                id: "q2".into(),
                prompt: "Targets?".into(),
                context: None,
                choices: vec!["api".into(), "web".into(), "worker".into()],
                recommended: None,
                multi: true,
            },
            Question {
                id: "q3".into(),
                prompt: "Anything else?".into(),
                context: None,
                choices: Vec::new(),
                recommended: None,
                multi: false,
            },
        ];
        let map = BTreeMap::from([
            ("q1".into(), "c1".into()),
            ("q2".into(), "c2".into()),
            ("q3".into(), "c3".into()),
        ]);
        let node = |id: &str, parent: Option<&str>, at: &str, body: &str| CommentNode {
            id: id.into(),
            body: body.into(),
            created_at: at.into(),
            resolved_at: None,
            quoted_text: None,
            parent: parent.map(|p| ParentId { id: p.into() }),
        };
        let comments = vec![
            node("c1", None, "1", "prompt"),
            node("r1", Some("c1"), "2", "1\nafter 5pm"),
            node("c2", None, "3", "prompt"),
            node("r2", Some("c2"), "4", "1, 3\ncareful with queues"),
            node("c3", None, "5", "prompt"),
            node("r3", Some("c3"), "6", "Check error rates too"),
        ];
        let answers = extract_answers(&questions, &map, &comments);
        assert_eq!(
            answers,
            vec![
                Answer {
                    question: "q1".into(),
                    selected: vec!["Roll back".into()],
                    other: None,
                    note: Some("after 5pm".into()),
                },
                Answer {
                    question: "q2".into(),
                    selected: vec!["api".into(), "worker".into()],
                    other: None,
                    note: Some("careful with queues".into()),
                },
                Answer {
                    question: "q3".into(),
                    selected: Vec::new(),
                    other: Some("Check error rates too".into()),
                    note: None,
                },
            ]
        );
    }

    #[test]
    fn custom_reply_to_choice_question_becomes_other() {
        let questions = vec![Question {
            id: "q1".into(),
            prompt: "Roll back?".into(),
            context: None,
            choices: vec!["Roll back".into(), "Wait".into()],
            recommended: None,
            multi: false,
        }];
        let map = BTreeMap::from([("q1".into(), "c1".into())]);
        let comments = vec![
            CommentNode {
                id: "c1".into(),
                body: "prompt".into(),
                created_at: "1".into(),
                resolved_at: None,
                quoted_text: None,
                parent: None,
            },
            CommentNode {
                id: "r1".into(),
                body: "Canary 10% instead".into(),
                created_at: "2".into(),
                resolved_at: None,
                quoted_text: None,
                parent: Some(ParentId { id: "c1".into() }),
            },
        ];
        let answers = extract_answers(&questions, &map, &comments);
        assert_eq!(
            answers,
            vec![Answer {
                question: "q1".into(),
                selected: Vec::new(),
                other: Some("Canary 10% instead".into()),
                note: None,
            }]
        );
    }

    #[test]
    fn document_comments_split_unresolved_from_resolved_with_quotes() {
        let comments = vec![
            CommentNode {
                id: "d1".into(),
                body: "Split this into two steps".into(),
                created_at: "1".into(),
                resolved_at: None,
                quoted_text: Some("## Step 2".into()),
                parent: None,
            },
            CommentNode {
                id: "d2".into(),
                body: "Typo fixed".into(),
                created_at: "2".into(),
                resolved_at: Some("2026-12-22T00:00:00Z".into()),
                quoted_text: None,
                parent: None,
            },
        ];
        let (unresolved, resolved) = extract_document_feedback("plan.md", false, &comments);
        assert_eq!(
            unresolved.as_deref(),
            Some("1. > ## Step 2\n   \n   Split this into two steps")
        );
        assert_eq!(resolved.as_deref(), Some("1. Typo fixed"));
    }

    fn test_linear(dir: &Path, api_url: &str, hc: PathBuf) -> Linear {
        let store = Arc::new(Store::open(&dir.join("inbox.redb")).unwrap());
        let config = LinearConfig {
            channel: "linear".into(),
            feed: None,
            team: "ENG".into(),
            projects: Vec::new(),
            labels: Vec::new(),
            token_file: None,
            token_env: Some("TEST_TOKEN".into()),
            api_url: Some(api_url.into()),
        };
        Linear::new_with_env(&config, &[], reqwest::Client::new(), hc, store, |_| {
            Some("lin_api_test".into())
        })
        .unwrap()
    }

    #[tokio::test]
    async fn message_locks_clean_up_after_release_contention_and_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let linear = Arc::new(test_linear(
            dir.path(),
            "http://127.0.0.1:1/graphql",
            PathBuf::from("/usr/bin/false"),
        ));

        for i in 0..100 {
            let guard = linear.lock_message(&format!("msg_{i}")).await;
            assert_eq!(linear.lock_count(), 1);
            drop(guard);
            assert_eq!(linear.lock_count(), 0);
        }

        // Contended lock serializes access and cleans up once the last waiter finishes.
        let entered = Arc::new(tokio::sync::Notify::new());
        let second_acquired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard1 = linear.lock_message("msg_shared").await;
        assert_eq!(linear.lock_count(), 1);

        let linear2 = linear.clone();
        let entered2 = entered.clone();
        let second_acquired2 = second_acquired.clone();
        let waiter = tokio::spawn(async move {
            entered2.notify_one();
            let guard2 = linear2.lock_message("msg_shared").await;
            second_acquired2.store(true, std::sync::atomic::Ordering::SeqCst);
            drop(guard2);
        });
        entered.notified().await;
        tokio::task::yield_now().await;
        assert!(!second_acquired.load(std::sync::atomic::Ordering::SeqCst));
        drop(guard1);
        waiter.await.unwrap();
        assert!(second_acquired.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(linear.lock_count(), 0);

        // A waiter cancelled while queued must not leave a stale lock entry behind.
        let guard_hold = linear.lock_message("msg_cancel").await;
        let cancelled =
            tokio::time::timeout(Duration::from_millis(20), linear.lock_message("msg_cancel"))
                .await;
        assert!(cancelled.is_err());
        assert_eq!(linear.lock_count(), 1);
        drop(guard_hold);
        assert_eq!(linear.lock_count(), 0);
    }

    #[tokio::test]
    async fn review_file_and_folder_limits_enforce_size_and_file_count() {
        let dir = tempfile::tempdir().unwrap();
        let exact = dir.path().join("exact.md");
        std::fs::write(&exact, "a".repeat(64)).unwrap();

        let limits = ReviewLimits {
            max_bytes: 64,
            max_files: 2,
            timeout: Duration::from_secs(5),
        };
        let docs = read_review_files(&exact, limits).await.unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].1.len(), 64);

        let oversized = dir.path().join("big.md");
        std::fs::write(&oversized, "a".repeat(65)).unwrap();
        let err = read_review_files(&oversized, limits).await.unwrap_err();
        assert!(
            matches!(err, LinearError::Invalid(ref msg) if msg.contains("exceeds limit of 64 bytes")),
            "unexpected error: {err:?}"
        );

        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("a.md"), "a".repeat(40)).unwrap();
        std::fs::write(folder.join("b.md"), "b".repeat(40)).unwrap();
        let err = read_review_files(&folder, limits).await.unwrap_err();
        assert!(
            matches!(err, LinearError::Invalid(ref msg) if msg.contains("exceeds limit of 64 bytes")),
            "unexpected error: {err:?}"
        );

        let many = dir.path().join("many");
        std::fs::create_dir(&many).unwrap();
        for i in 0..3 {
            std::fs::write(many.join(format!("f{i}.md")), "ok").unwrap();
        }
        let err = read_review_files(&many, limits).await.unwrap_err();
        assert!(
            matches!(err, LinearError::Invalid(ref msg) if msg.contains("exceeds limit of 2 files")),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn git_diff_enforces_byte_limit_for_committed_and_unborn_repos() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        for args in [
            &["init"][..],
            &["config", "user.email", "test@example.com"][..],
            &["config", "user.name", "Test"][..],
        ] {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(&repo)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }

        // Unborn HEAD fallback combines staged + unstaged and enforces the shared byte limit.
        std::fs::write(repo.join("a.txt"), "x".repeat(120)).unwrap();
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["add", "a.txt"])
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(repo.join("a.txt"), "y".repeat(240)).unwrap();

        let mut linear = test_linear(
            dir.path(),
            "http://127.0.0.1:1/graphql",
            PathBuf::from("/usr/bin/false"),
        );
        linear.set_review_limits(ReviewLimits {
            max_bytes: 200,
            max_files: 64,
            timeout: Duration::from_secs(5),
        });
        let review = ReviewRequest::Diff {
            repo: Some(repo.display().to_string()),
            base: None,
            commit: None,
            pr: None,
            staged: false,
            unstaged: false,
            uncommitted: true,
            terminal: None,
        };
        let err = linear.prepare_review_documents(&review).await.unwrap_err();
        assert!(
            matches!(err, LinearError::Invalid(ref msg) if msg.contains("exceeded limit of 200 bytes")),
            "unexpected error: {err:?}"
        );

        // With a committed HEAD, `git diff HEAD` enforces the byte limit too.
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["commit", "-am", "init"])
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(repo.join("a.txt"), "z".repeat(400)).unwrap();
        let err = linear.prepare_review_documents(&review).await.unwrap_err();
        assert!(
            matches!(err, LinearError::Invalid(ref msg) if msg.contains("exceeded limit of 200 bytes")),
            "unexpected error: {err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bounded_command_rejects_timeout_oversized_stdout_and_caps_stderr() {
        // Timeout kills a hung command quickly.
        let mut slow = Command::new("sh");
        slow.args(["-c", "sleep 10"]);
        let start = Instant::now();
        let err = run_bounded_command(
            &mut slow,
            "slow-cmd",
            1024,
            Instant::now() + Duration::from_millis(120),
        )
        .await
        .err()
        .expect("slow command must time out");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "timed out too slowly: {:?}",
            start.elapsed()
        );
        assert!(
            matches!(err, LinearError::Invalid(ref msg) if msg.contains("timed out")),
            "unexpected error: {err:?}"
        );

        // Streaming stdout past the limit aborts immediately without buffering unbounded output.
        let mut flood = Command::new("sh");
        flood.args(["-c", "while true; do printf '0123456789abcdef'; done"]);
        let err = run_bounded_command(
            &mut flood,
            "flood-cmd",
            256,
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .err()
        .expect("flood command must fail on stdout limit");
        assert!(
            matches!(err, LinearError::Invalid(ref msg) if msg.contains("exceeded limit of 256 bytes")),
            "unexpected error: {err:?}"
        );

        // Heavy stderr drains without deadlocking and stays capped at MAX_SUBPROCESS_STDERR_BYTES.
        let mut noisy = Command::new("sh");
        noisy.args([
            "-c",
            "dd if=/dev/zero bs=1024 count=128 2>/dev/null | tr '\\0' 'e' >&2; printf 'ok'",
        ]);
        let output = run_bounded_command(
            &mut noisy,
            "noisy-cmd",
            1024,
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"ok");
        assert_eq!(output.stderr.len(), MAX_SUBPROCESS_STDERR_BYTES);
    }

    #[tokio::test]
    async fn linear_operations_and_purge_leave_no_lock_entries() {
        use axum::extract::State;
        use axum::routing::post;
        use axum::{Json, Router};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route(
                "/graphql",
                post(
                    |State(_): State<()>, Json(body): Json<Value>| async move {
                        let query = body["query"].as_str().unwrap_or_default();
                        let data = if query.contains("ResolveTeam") {
                            json!({ "teams": { "nodes": [{ "id": "team-1", "key": "ENG", "name": "Engineering" }] } })
                        } else if query.contains("ResolveContext") {
                            json!({
                                "team": {
                                    "id": "team-1",
                                    "key": "ENG",
                                    "states": {
                                        "nodes": [
                                            { "id": "st-triage", "name": "Triage", "type": "triage", "position": 0.0 },
                                            { "id": "st-canceled", "name": "Canceled", "type": "canceled", "position": 1.0 }
                                        ]
                                    }
                                },
                                "issueLabels": { "nodes": [] }
                            })
                        } else if query.contains("CreateIssue") {
                            json!({
                                "issueCreate": {
                                    "success": true,
                                    "issue": { "id": "iss-1", "identifier": "ENG-1", "url": "https://linear.app/ENG-1" }
                                }
                            })
                        } else if query.contains("UpdateIssueState") {
                            json!({ "issueUpdate": { "success": true } })
                        } else {
                            json!({})
                        };
                        Json(json!({ "data": data }))
                    },
                ),
            )
            .with_state(());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let linear = test_linear(
            dir.path(),
            &format!("http://{addr}/graphql"),
            PathBuf::from("/usr/bin/false"),
        );

        let (msg, _) = linear
            .store
            .publish(hc_inbox_proto::PublishRequest {
                title: "Lock cleanup check".into(),
                status: Some(Status::Pending),
                ..Default::default()
            })
            .unwrap();

        linear.track(&msg.id, None, None).await.unwrap();
        assert_eq!(linear.lock_count(), 0);

        linear.unlink(&msg.id, None).await.unwrap();
        assert_eq!(linear.lock_count(), 0);

        linear.track(&msg.id, None, None).await.unwrap();
        assert_eq!(linear.lock_count(), 0);

        linear
            .handle_webhook(
                &json!({
                    "action": "update",
                    "type": "Issue",
                    "data": { "id": "iss-1", "state": { "type": "canceled" } }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(linear.lock_count(), 0);

        let purged = linear
            .store
            .purge(
                jiff::Timestamp::now()
                    .checked_add(jiff::SignedDuration::from_secs(60))
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(purged, 1);
        assert_eq!(linear.lock_count(), 0);

        server.abort();
    }
}
