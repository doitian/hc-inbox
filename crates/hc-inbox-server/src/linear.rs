//! Optional Linear integration: triages inbox messages as Linear issues and acts on webhook
//! events when a watched issue moves to a completed or canceled state.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use hc_inbox_proto::{Answer, LinearIssue, Message, Question, ReviewRequest, Status};
use reqwest::Url;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::config::{FeedConfig, Transport, env_var, read_secret};
use crate::store::{LinearRecord, Store, StoreError};

pub const LINEAR_API_TOKEN_ENV: &str = "LINEAR_API_TOKEN";
pub const LINEAR_API_URL: &str = "https://api.linear.app/graphql";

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
    resolved_team_id: Mutex<Option<String>>,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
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
            resolved_team_id: Mutex::new(None),
            locks: Mutex::new(HashMap::new()),
        })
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

    async fn message_lock(&self, id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.locks.lock().await;
        locks
            .entry(id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Creates a Linear ticket for `id` (or moves its existing ticket back to Triage) and starts
    /// watching Linear webhook events for it.
    pub async fn track(
        &self,
        id: &str,
        if_version: Option<u64>,
        project: Option<&str>,
    ) -> Result<Message, LinearError> {
        let lock = self.message_lock(id).await;
        let _guard = lock.lock().await;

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
        let states = self.team_states(&record.team_id).await?;
        let triage_id = state_of_type(&states, "triage").ok_or_else(|| {
            LinearError::Upstream("the Linear team has no Triage workflow state".into())
        })?;
        self.update_issue_state(
            &record.issue.id,
            &triage_id,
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
        let lock = self.message_lock(id).await;
        let _guard = lock.lock().await;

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

        let states = self.team_states(&record.team_id).await?;
        let canceled_id = state_of_type(&states, "canceled").ok_or_else(|| {
            LinearError::Upstream("the Linear team has no Canceled workflow state".into())
        })?;
        self.update_issue_state(&record.issue.id, &canceled_id, None)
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

        let lock = self.message_lock(&message_id).await;
        let _guard = lock.lock().await;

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
        if let Some(cached) = self.resolved_team_id.lock().await.clone() {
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
        *self.resolved_team_id.lock().await = Some(found.id.clone());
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
                *self.resolved_team_id.lock().await = None;
                return Err(LinearError::Upstream(format!(
                    "Linear team {:?} not found",
                    self.team
                )));
            }
        };

        let triage_state_id = state_of_type(&team.states.nodes, "triage").ok_or_else(|| {
            LinearError::Upstream(format!(
                "Linear team {:?} has no Triage workflow state; enable Triage for the team in Linear",
                team.key
            ))
        })?;
        let canceled_state_id = state_of_type(&team.states.nodes, "canceled");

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

    async fn team_states(&self, team_id: &str) -> Result<Vec<WorkflowState>, LinearError> {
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
        Ok(data
            .team
            .ok_or_else(|| LinearError::Upstream(format!("Linear team {team_id:?} not found")))?
            .states
            .nodes)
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
            .graphql(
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
            return Err(LinearError::Upstream("issueUpdate failed".into()));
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
        match review {
            ReviewRequest::File { path, .. } => read_review_files(Path::new(path)).await,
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
                let repo_dir = match repo.as_deref().filter(|s| !s.is_empty()) {
                    Some(dir) => PathBuf::from(dir),
                    None => self.terminal_cwd(terminal.as_deref()).await?,
                };
                let (title, patch) = generate_git_diff(
                    &repo_dir,
                    base.as_deref(),
                    commit.as_deref(),
                    *pr,
                    *staged,
                    *unstaged,
                    *uncommitted,
                )
                .await?;
                Ok(vec![(title, fenced_block("diff", &patch))])
            }
        }
    }

    async fn terminal_cwd(&self, terminal: Option<&str>) -> Result<PathBuf, LinearError> {
        let terminal = terminal
            .filter(|s| !s.is_empty())
            .ok_or_else(|| LinearError::Invalid("diff review has no repo or terminal".into()))?;
        #[derive(Deserialize)]
        struct Info {
            cwd: Option<PathBuf>,
        }
        let output = Command::new(&self.hc)
            .args(["get", "--json", "--", terminal])
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|err| LinearError::Invalid(format!("cannot run hc get: {err}")))?;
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
        if self.webhook_secret_token {
            return Err(LinearError::Upstream(
                "token starts with lin_wh_ (a webhook signing secret); expected a Personal API key (lin_api_…)"
                    .into(),
            ));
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
        .map_err(|err| LinearError::Upstream(err.to_string()))?;

        let response = self
            .http
            .post(self.api_url.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::AUTHORIZATION, &self.auth_header)
            .body(body)
            .send()
            .await
            .map_err(|err| LinearError::Upstream(format!("POST {}: {err}", self.api_url)))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|err| LinearError::Upstream(format!("reading response: {err}")))?;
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
            return Err(LinearError::Upstream(if detail.is_empty() {
                format!("HTTP {status}")
            } else {
                format!("HTTP {status}: {detail}")
            }));
        }
        let envelope: Envelope<T> = serde_json::from_slice(&bytes)
            .map_err(|err| LinearError::Upstream(format!("unexpected GraphQL response: {err}")))?;
        if !envelope.errors.is_empty() {
            let messages: Vec<String> = envelope.errors.into_iter().map(|e| e.message).collect();
            return Err(LinearError::Upstream(messages.join("; ")));
        }
        envelope
            .data
            .ok_or_else(|| LinearError::Upstream("GraphQL response had no data".into()))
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

async fn read_review_files(path: &Path) -> Result<Vec<(String, String)>, LinearError> {
    let metadata = tokio::fs::metadata(path).await.map_err(|err| {
        LinearError::Invalid(format!("cannot read review path {}: {err}", path.display()))
    })?;
    if metadata.is_file() {
        let content = read_review_file_content(path).await?;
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
    for (name, file_path) in files {
        docs.push((name, read_review_file_content(&file_path).await?));
    }
    Ok(docs)
}

async fn read_review_file_content(path: &Path) -> Result<String, LinearError> {
    let text = tokio::fs::read_to_string(path).await.map_err(|err| {
        LinearError::Invalid(format!("cannot read review file {}: {err}", path.display()))
    })?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "md" | "markdown" | "mdx" | "txt" | "") {
        Ok(text)
    } else {
        Ok(fenced_block(&ext, &text))
    }
}

fn check_git_ref(value: &str, kind: &str) -> Result<(), LinearError> {
    if value.is_empty() || value.starts_with('-') {
        return Err(LinearError::Invalid(format!(
            "invalid {kind} {value:?} in diff review"
        )));
    }
    Ok(())
}

async fn run_git(repo: &Path, args: &[&str]) -> Result<std::process::Output, LinearError> {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|err| LinearError::Invalid(format!("cannot run git: {err}")))
}

async fn generate_git_diff(
    repo: &Path,
    base: Option<&str>,
    commit: Option<&str>,
    pr: Option<u64>,
    staged: bool,
    unstaged: bool,
    uncommitted: bool,
) -> Result<(String, String), LinearError> {
    if let Some(base) = base {
        check_git_ref(base, "base")?;
        let merge_base = run_git(repo, &["merge-base", base, "HEAD"]).await?;
        let target = if merge_base.status.success() {
            String::from_utf8_lossy(&merge_base.stdout)
                .trim()
                .to_string()
        } else {
            base.to_string()
        };
        let out = run_git(repo, &["diff", &target]).await?;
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
        let out = run_git(repo, &["show", "--format=", commit, "--"]).await?;
        if !out.status.success() {
            return Err(git_failed("git show", &out.stderr, out.status));
        }
        return Ok((
            format!("commit-{commit}.patch"),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ));
    }
    if let Some(pr) = pr {
        let out = Command::new("gh")
            .current_dir(repo)
            .args(["pr", "diff", &pr.to_string()])
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|err| LinearError::Invalid(format!("cannot run gh pr diff: {err}")))?;
        if !out.status.success() {
            return Err(git_failed("gh pr diff", &out.stderr, out.status));
        }
        return Ok((
            format!("pr-{pr}.patch"),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ));
    }
    if staged {
        let out = run_git(repo, &["diff", "--cached"]).await?;
        if !out.status.success() {
            return Err(git_failed("git diff --cached", &out.stderr, out.status));
        }
        return Ok((
            "staged.patch".into(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ));
    }
    if unstaged {
        let out = run_git(repo, &["diff"]).await?;
        if !out.status.success() {
            return Err(git_failed("git diff", &out.stderr, out.status));
        }
        return Ok((
            "unstaged.patch".into(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ));
    }
    debug_assert!(uncommitted);
    let head = run_git(repo, &["diff", "HEAD"]).await?;
    if head.status.success() {
        return Ok((
            "uncommitted.patch".into(),
            String::from_utf8_lossy(&head.stdout).into_owned(),
        ));
    }
    let staged_out = run_git(repo, &["diff", "--cached"]).await?;
    let unstaged_out = run_git(repo, &["diff"]).await?;
    if !staged_out.status.success() {
        return Err(git_failed(
            "git diff --cached",
            &staged_out.stderr,
            staged_out.status,
        ));
    }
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
}
