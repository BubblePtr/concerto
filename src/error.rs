use std::io;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("missing_workflow_file: {0}")]
    MissingWorkflowFile(String),
    #[error("workflow_parse_error: {0}")]
    WorkflowParse(String),
    #[error("workflow_front_matter_not_a_map")]
    WorkflowFrontMatterNotAMap,
    #[error("template_parse_error: {0}")]
    TemplateParse(String),
    #[error("template_render_error: {0}")]
    TemplateRender(String),
    #[error("config_error: {0}")]
    Config(String),
    #[error("unsupported_tracker_kind: {0}")]
    UnsupportedTrackerKind(String),
    #[error("missing_tracker_api_key")]
    MissingTrackerApiKey,
    #[error("missing_tracker_project_slug")]
    MissingTrackerProjectSlug,
    #[error("linear_api_request: {0}")]
    LinearApiRequest(String),
    #[error("linear_api_status: {0}")]
    LinearApiStatus(String),
    #[error("linear_graphql_errors: {0}")]
    LinearGraphqlErrors(String),
    #[error("comment_create_failed")]
    CommentCreateFailed,
    #[error("issue_update_failed")]
    IssueUpdateFailed,
    #[error("state_not_found")]
    StateNotFound,
    #[error("linear_graphql_invalid_input")]
    LinearGraphqlInvalidInput,
    #[error("linear_graphql_missing_query")]
    LinearGraphqlMissingQuery,
    #[error("linear_graphql_invalid_variables")]
    LinearGraphqlInvalidVariables,
    #[error("linear_graphql_multiple_operations")]
    LinearGraphqlMultipleOperations,
    #[error("linear_unknown_payload: {0}")]
    LinearUnknownPayload(String),
    #[error("linear_missing_end_cursor")]
    LinearMissingEndCursor,
    #[error("workspace_error: {0}")]
    Workspace(String),
    #[error("invalid_workspace_cwd")]
    InvalidWorkspaceCwd,
    #[error("hook_timeout: {0}")]
    HookTimeout(String),
    #[error("hook_failed: {0}")]
    HookFailed(String),
    #[error("codex_not_found")]
    CodexNotFound,
    #[error("ssh_not_found")]
    SshNotFound,
    #[error("response_timeout")]
    ResponseTimeout,
    #[error("turn_timeout")]
    TurnTimeout,
    #[error("port_exit")]
    PortExit,
    #[error("response_error: {0}")]
    ResponseError(String),
    #[error("turn_failed: {0}")]
    TurnFailed(String),
    #[error("turn_cancelled: {0}")]
    TurnCancelled(String),
    #[error("turn_input_required")]
    TurnInputRequired,
    #[error("serialization_error: {0}")]
    Serialization(String),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Reqwest(#[from] reqwest::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Yaml(#[from] serde_yaml::Error),
    #[error(transparent)]
    Notify(#[from] notify::Error),
}

pub type AppResult<T> = Result<T, AppError>;
