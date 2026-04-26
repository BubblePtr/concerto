use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use async_trait::async_trait;
use reqwest::{
    Client,
    header::{AUTHORIZATION, HeaderValue},
};
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::{
    config::TrackerConfig,
    domain::{BlockerRef, Issue},
    error::{AppError, AppResult},
};

#[derive(Debug, Clone)]
struct AssigneeFilter {
    match_values: BTreeSet<String>,
}

#[async_trait]
pub trait TrackerClient: Send + Sync {
    async fn fetch_candidate_issues(&self) -> AppResult<Vec<Issue>>;
    async fn fetch_issues_by_states(&self, state_names: &[String]) -> AppResult<Vec<Issue>>;
    async fn fetch_issue_states_by_ids(&self, issue_ids: &[String]) -> AppResult<Vec<Issue>>;
    async fn create_comment(&self, _issue_id: &str, _body: &str) -> AppResult<()> {
        Err(AppError::Config(
            "tracker create_comment is not implemented".to_string(),
        ))
    }
    async fn update_issue_state(&self, _issue_id: &str, _state_name: &str) -> AppResult<()> {
        Err(AppError::Config(
            "tracker update_issue_state is not implemented".to_string(),
        ))
    }
    async fn graphql(&self, _query: &str, _variables: Value) -> AppResult<Value> {
        Err(AppError::Config(
            "tracker graphql is not implemented".to_string(),
        ))
    }
}

pub type DynTrackerClient = Arc<dyn TrackerClient>;

pub fn build_tracker_client(config: &TrackerConfig) -> AppResult<DynTrackerClient> {
    match config.kind.as_str() {
        "linear" => Ok(Arc::new(LinearTrackerClient::new(config.clone())?)),
        other => Err(AppError::UnsupportedTrackerKind(other.to_string())),
    }
}

#[derive(Clone)]
pub struct LinearTrackerClient {
    config: TrackerConfig,
    http: Client,
}

impl LinearTrackerClient {
    pub fn new(config: TrackerConfig) -> AppResult<Self> {
        let http = Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()?;
        Ok(Self { config, http })
    }

    async fn post_graphql(&self, query: &str, variables: Value) -> AppResult<Value> {
        let token = self
            .config
            .api_key
            .clone()
            .ok_or(AppError::MissingTrackerApiKey)?;

        let response = self
            .http
            .post(&self.config.endpoint)
            .header(
                AUTHORIZATION,
                HeaderValue::from_str(&token)
                    .map_err(|error| AppError::LinearApiRequest(error.to_string()))?,
            )
            .json(&json!({
                "query": query,
                "variables": variables,
            }))
            .send()
            .await
            .map_err(|error| AppError::LinearApiRequest(error.to_string()))?;

        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            return Err(AppError::LinearApiStatus(format!("{status}: {body}")));
        }

        let payload: Value = serde_json::from_str(&body)?;
        Ok(payload)
    }

    fn project_slug(&self) -> AppResult<&str> {
        self.config
            .project_slug
            .as_deref()
            .ok_or(AppError::MissingTrackerProjectSlug)
    }

    async fn post_query(&self, query: &str, variables: Value) -> AppResult<Value> {
        let payload = self.post_graphql(query, variables).await?;
        if let Some(errors) = payload.get("errors") {
            return Err(AppError::LinearGraphqlErrors(errors.to_string()));
        }
        Ok(payload)
    }

    async fn assignee_filter(&self) -> AppResult<Option<AssigneeFilter>> {
        let Some(assignee) = self.config.assignee.as_deref() else {
            return Ok(None);
        };

        let normalized = normalize_assignee_match_value(assignee);
        if normalized == Some("me".to_string()) {
            let payload = self
                .post_query(
                    r#"
query Viewer {
  viewer {
    id
  }
}
"#,
                    json!({}),
                )
                .await?;
            let viewer_id = payload
                .get("data")
                .and_then(|value| value.get("viewer"))
                .and_then(|value| value.get("id"))
                .and_then(Value::as_str)
                .and_then(normalize_assignee_match_value)
                .ok_or_else(|| {
                    AppError::LinearUnknownPayload("viewer response missing id".to_string())
                })?;
            return Ok(Some(AssigneeFilter {
                match_values: BTreeSet::from([viewer_id]),
            }));
        }

        Ok(normalized.map(|value| AssigneeFilter {
            match_values: BTreeSet::from([value]),
        }))
    }

    fn normalize_issue(
        &self,
        value: &Value,
        assignee_filter: Option<&AssigneeFilter>,
    ) -> AppResult<Issue> {
        normalize_issue(value, assignee_filter)
    }
}

#[async_trait]
impl TrackerClient for LinearTrackerClient {
    async fn fetch_candidate_issues(&self) -> AppResult<Vec<Issue>> {
        let query = r#"
query CandidateIssues($projectSlug: String!, $stateNames: [String!], $after: String) {
  issues(
    filter: {
      project: { slugId: { eq: $projectSlug } }
      state: { name: { in: $stateNames } }
    }
    first: 50
    after: $after
  ) {
    nodes {
      id
      identifier
      title
      description
      priority
      url
      branchName
      assignee { id }
      createdAt
      updatedAt
      state { name }
      labels { nodes { name } }
      inverseRelations {
        nodes {
          type
          issue {
            id
            identifier
            state { name }
          }
        }
      }
    }
    pageInfo {
      hasNextPage
      endCursor
    }
  }
}
"#;

        let assignee_filter = self.assignee_filter().await?;
        let mut after: Option<String> = None;
        let mut issues = Vec::new();
        loop {
            let payload = self
                .post_query(
                    query,
                    json!({
                        "projectSlug": self.project_slug()?,
                        "stateNames": self.config.active_states,
                        "after": after,
                    }),
                )
                .await?;

            let data = payload
                .get("data")
                .and_then(|value| value.get("issues"))
                .ok_or_else(|| AppError::LinearUnknownPayload(payload.to_string()))?;

            let nodes = data
                .get("nodes")
                .and_then(Value::as_array)
                .ok_or_else(|| AppError::LinearUnknownPayload(data.to_string()))?;

            for node in nodes {
                let issue = self.normalize_issue(node, assignee_filter.as_ref())?;
                if issue.assigned_to_worker {
                    issues.push(issue);
                }
            }

            let page_info = data
                .get("pageInfo")
                .ok_or_else(|| AppError::LinearUnknownPayload(data.to_string()))?;
            let has_next_page = page_info
                .get("hasNextPage")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !has_next_page {
                break;
            }

            let cursor = page_info
                .get("endCursor")
                .and_then(Value::as_str)
                .ok_or(AppError::LinearMissingEndCursor)?;
            after = Some(cursor.to_string());
        }

        Ok(issues)
    }

    async fn fetch_issues_by_states(&self, state_names: &[String]) -> AppResult<Vec<Issue>> {
        let query = r#"
query IssuesByStates($projectSlug: String!, $stateNames: [String!]) {
  issues(
    filter: {
      project: { slugId: { eq: $projectSlug } }
      state: { name: { in: $stateNames } }
    }
    first: 250
  ) {
    nodes {
      id
      identifier
      title
      description
      priority
      url
      branchName
      assignee { id }
      createdAt
      updatedAt
      state { name }
      labels { nodes { name } }
      inverseRelations {
        nodes {
          type
          issue {
            id
            identifier
            state { name }
          }
        }
      }
    }
  }
}
"#;

        let payload = self
            .post_query(
                query,
                json!({
                    "projectSlug": self.project_slug()?,
                    "stateNames": state_names,
                }),
            )
            .await?;

        let nodes = payload
            .get("data")
            .and_then(|value| value.get("issues"))
            .and_then(|value| value.get("nodes"))
            .and_then(Value::as_array)
            .ok_or_else(|| AppError::LinearUnknownPayload(payload.to_string()))?;

        nodes
            .iter()
            .map(|node| self.normalize_issue(node, None))
            .collect()
    }

    async fn fetch_issue_states_by_ids(&self, issue_ids: &[String]) -> AppResult<Vec<Issue>> {
        if issue_ids.is_empty() {
            return Ok(Vec::new());
        }

        let assignee_filter = self.assignee_filter().await?;
        let query = r#"
query IssueStatesByIds($ids: [ID!]!) {
  issues(filter: { id: { in: $ids } }, first: 250) {
    nodes {
      id
      identifier
      title
      description
      priority
      url
      branchName
      assignee { id }
      createdAt
      updatedAt
      state { name }
      labels { nodes { name } }
      inverseRelations {
        nodes {
          type
          issue {
            id
            identifier
            state { name }
          }
        }
      }
    }
  }
}
"#;

        let mut issues = Vec::with_capacity(issue_ids.len());
        for ids in issue_ids.chunks(250) {
            let payload = self.post_query(query, json!({ "ids": ids })).await?;
            let nodes = payload
                .get("data")
                .and_then(|value| value.get("issues"))
                .and_then(|value| value.get("nodes"))
                .and_then(Value::as_array)
                .ok_or_else(|| AppError::LinearUnknownPayload(payload.to_string()))?;

            issues.extend(
                nodes
                    .iter()
                    .map(|node| self.normalize_issue(node, assignee_filter.as_ref()))
                    .collect::<AppResult<Vec<_>>>()?,
            );
        }

        Ok(issues)
    }

    async fn create_comment(&self, issue_id: &str, body: &str) -> AppResult<()> {
        let payload = self
            .post_query(
                r#"
mutation CreateComment($issueId: String!, $body: String!) {
  commentCreate(input: { issueId: $issueId, body: $body }) {
    success
  }
}
"#,
                json!({ "issueId": issue_id, "body": body }),
            )
            .await?;

        if payload
            .get("data")
            .and_then(|value| value.get("commentCreate"))
            .and_then(|value| value.get("success"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            Ok(())
        } else {
            Err(AppError::CommentCreateFailed)
        }
    }

    async fn update_issue_state(&self, issue_id: &str, state_name: &str) -> AppResult<()> {
        let payload = self
            .post_query(
                r#"
query ResolveStateId($issueId: String!, $stateName: String!) {
  issue(id: $issueId) {
    team {
      states(filter: { name: { eq: $stateName } }, first: 1) {
        nodes {
          id
        }
      }
    }
  }
}
"#,
                json!({ "issueId": issue_id, "stateName": state_name }),
            )
            .await?;

        let state_id = payload
            .get("data")
            .and_then(|value| value.get("issue"))
            .and_then(|value| value.get("team"))
            .and_then(|value| value.get("states"))
            .and_then(|value| value.get("nodes"))
            .and_then(Value::as_array)
            .and_then(|nodes| nodes.first())
            .and_then(|value| value.get("id"))
            .and_then(Value::as_str)
            .ok_or(AppError::StateNotFound)?;

        let payload = self
            .post_query(
                r#"
mutation UpdateIssueState($issueId: String!, $stateId: String!) {
  issueUpdate(id: $issueId, input: { stateId: $stateId }) {
    success
  }
}
"#,
                json!({ "issueId": issue_id, "stateId": state_id }),
            )
            .await?;

        if payload
            .get("data")
            .and_then(|value| value.get("issueUpdate"))
            .and_then(|value| value.get("success"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            Ok(())
        } else {
            Err(AppError::IssueUpdateFailed)
        }
    }

    async fn graphql(&self, query: &str, variables: Value) -> AppResult<Value> {
        self.post_graphql(query, variables).await
    }
}

fn normalize_issue(value: &Value, assignee_filter: Option<&AssigneeFilter>) -> AppResult<Issue> {
    let id = required_str(value, "id")?.to_string();
    let identifier = required_str(value, "identifier")?.to_string();
    let title = required_str(value, "title")?.to_string();
    let state = value
        .get("state")
        .and_then(|state| state.get("name"))
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::LinearUnknownPayload(value.to_string()))?
        .to_string();

    let assignee_id = value
        .get("assignee")
        .and_then(|value| value.get("id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let assigned_to_worker = match assignee_filter {
        Some(filter) => assignee_id
            .as_deref()
            .and_then(normalize_assignee_match_value)
            .map(|assignee_id| filter.match_values.contains(&assignee_id))
            .unwrap_or(false),
        None => true,
    };

    let labels = value
        .get("labels")
        .and_then(|value| value.get("nodes"))
        .and_then(Value::as_array)
        .map(|labels| {
            labels
                .iter()
                .filter_map(|label| label.get("name").and_then(Value::as_str))
                .map(|label| label.to_ascii_lowercase())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let blocked_by = value
        .get("inverseRelations")
        .and_then(|value| value.get("nodes"))
        .and_then(Value::as_array)
        .map(|relations| {
            relations
                .iter()
                .filter(|relation| relation.get("type").and_then(Value::as_str) == Some("blocks"))
                .map(|relation| BlockerRef {
                    id: relation
                        .get("issue")
                        .and_then(|issue| issue.get("id"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    identifier: relation
                        .get("issue")
                        .and_then(|issue| issue.get("identifier"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    state: relation
                        .get("issue")
                        .and_then(|issue| issue.get("state"))
                        .and_then(|state| state.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Ok(Issue {
        id,
        identifier,
        title,
        description: value
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string),
        priority: value.get("priority").and_then(Value::as_i64),
        state,
        assignee_id,
        assigned_to_worker,
        branch_name: value
            .get("branchName")
            .and_then(Value::as_str)
            .map(str::to_string),
        url: value.get("url").and_then(Value::as_str).map(str::to_string),
        labels,
        blocked_by,
        created_at: parse_timestamp(value.get("createdAt")),
        updated_at: parse_timestamp(value.get("updatedAt")),
    })
}

fn required_str<'a>(value: &'a Value, field: &str) -> AppResult<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::LinearUnknownPayload(value.to_string()))
}

fn parse_timestamp(value: Option<&Value>) -> Option<OffsetDateTime> {
    value.and_then(Value::as_str).and_then(|value| {
        OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).ok()
    })
}

fn normalize_assignee_match_value(value: &str) -> Option<String> {
    let normalized = value.trim().to_ascii_lowercase();
    (!normalized.is_empty()).then_some(normalized)
}

pub fn sort_issues_for_dispatch(issues: &mut [Issue]) {
    issues.sort_by(|left, right| {
        let left_priority = left.priority.unwrap_or(i64::MAX);
        let right_priority = right.priority.unwrap_or(i64::MAX);
        left_priority
            .cmp(&right_priority)
            .then_with(|| left.created_at.cmp(&right.created_at))
            .then_with(|| left.identifier.cmp(&right.identifier))
    });
}

pub fn map_issues_by_id(issues: Vec<Issue>) -> HashMap<String, Issue> {
    issues
        .into_iter()
        .map(|issue| (issue.id.clone(), issue))
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn normalizes_issue() {
        let issue = normalize_issue(
            &json!({
                "id": "1",
                "identifier": "ABC-1",
                "title": "Fix test",
                "description": "body",
                "priority": 2,
                "url": "https://linear.app",
                "branchName": "abc-1",
                "assignee": { "id": "user-1" },
                "createdAt": "2026-03-10T00:00:00Z",
                "updatedAt": "2026-03-11T00:00:00Z",
                "state": { "name": "Todo" },
                "labels": { "nodes": [{ "name": "Bug" }] },
                "inverseRelations": {
                    "nodes": [{
                        "type": "blocks",
                        "issue": { "id": "2", "identifier": "ABC-2", "state": { "name": "Todo" } }
                    }]
                }
            }),
            Some(&AssigneeFilter {
                match_values: BTreeSet::from(["user-1".to_string()]),
            }),
        )
        .unwrap();

        assert_eq!(issue.labels, vec!["bug"]);
        assert_eq!(issue.blocked_by.len(), 1);
        assert_eq!(issue.assignee_id.as_deref(), Some("user-1"));
        assert!(issue.assigned_to_worker);
    }

    #[test]
    fn sorts_by_priority_then_created() {
        let mut issues = vec![
            normalize_issue(
                &json!({
                    "id": "2",
                    "identifier": "ABC-2",
                    "title": "b",
                    "priority": 3,
                    "assignee": { "id": "user-1" },
                    "state": { "name": "Todo" },
                    "labels": { "nodes": [] },
                    "inverseRelations": { "nodes": [] },
                    "createdAt": "2026-03-12T00:00:00Z"
                }),
                None,
            )
            .unwrap(),
            normalize_issue(
                &json!({
                    "id": "1",
                    "identifier": "ABC-1",
                    "title": "a",
                    "priority": 1,
                    "assignee": { "id": "user-2" },
                    "state": { "name": "Todo" },
                    "labels": { "nodes": [] },
                    "inverseRelations": { "nodes": [] },
                    "createdAt": "2026-03-11T00:00:00Z"
                }),
                None,
            )
            .unwrap(),
        ];
        sort_issues_for_dispatch(&mut issues);
        assert_eq!(issues[0].identifier, "ABC-1");
    }
}
