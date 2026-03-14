use graphql_parser::query::{Definition, parse_query};
use serde_json::{Map, Value, json};

use crate::{
    error::{AppError, AppResult},
    tracker::DynTrackerClient,
};

const LINEAR_GRAPHQL_TOOL: &str = "linear_graphql";

#[derive(Clone)]
pub struct DynamicToolExecutor {
    tracker: DynTrackerClient,
}

impl DynamicToolExecutor {
    pub fn new(tracker: DynTrackerClient) -> Self {
        Self { tracker }
    }

    pub fn tool_specs() -> Vec<Value> {
        vec![json!({
            "name": LINEAR_GRAPHQL_TOOL,
            "description": "Execute a raw GraphQL query or mutation against Linear using Concerto's configured auth.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "GraphQL query or mutation document to execute against Linear."
                    },
                    "variables": {
                        "type": ["object", "null"],
                        "description": "Optional GraphQL variables object.",
                        "additionalProperties": true
                    }
                }
            }
        })]
    }

    pub async fn execute(&self, tool_name: Option<&str>, arguments: Value) -> Value {
        match tool_name {
            Some(LINEAR_GRAPHQL_TOOL) => self.execute_linear_graphql(arguments).await,
            other => unsupported_tool_response(other),
        }
    }

    async fn execute_linear_graphql(&self, arguments: Value) -> Value {
        match normalize_linear_graphql_arguments(arguments) {
            Ok((query, variables)) => match self.tracker.graphql(&query, variables).await {
                Ok(payload) => graphql_response(payload),
                Err(error) => failure_response(tool_error_payload(&error)),
            },
            Err(error) => failure_response(tool_error_payload(&error)),
        }
    }
}

pub fn supports_tool(tool_name: &str) -> bool {
    tool_name == LINEAR_GRAPHQL_TOOL
}

fn normalize_linear_graphql_arguments(arguments: Value) -> AppResult<(String, Value)> {
    match arguments {
        Value::String(query) => normalize_query_and_variables(query, Value::Object(Map::new())),
        Value::Object(map) => {
            let query = map
                .get("query")
                .and_then(Value::as_str)
                .ok_or(AppError::LinearGraphqlMissingQuery)?;
            let variables = map.get("variables").cloned().unwrap_or_else(|| json!({}));
            normalize_query_and_variables(query.to_string(), variables)
        }
        _ => Err(AppError::LinearGraphqlInvalidInput),
    }
}

fn normalize_query_and_variables(query: String, variables: Value) -> AppResult<(String, Value)> {
    let query = query.trim().to_string();
    if query.is_empty() {
        return Err(AppError::LinearGraphqlMissingQuery);
    }

    if !variables.is_object() {
        return Err(AppError::LinearGraphqlInvalidVariables);
    }

    let document =
        parse_query::<String>(&query).map_err(|_| AppError::LinearGraphqlInvalidInput)?;
    let operation_count = document
        .definitions
        .iter()
        .filter(|definition| matches!(definition, Definition::Operation(_)))
        .count();

    match operation_count {
        1 => Ok((query, variables)),
        0 => Err(AppError::LinearGraphqlInvalidInput),
        _ => Err(AppError::LinearGraphqlMultipleOperations),
    }
}

fn graphql_response(payload: Value) -> Value {
    let success = payload
        .get("errors")
        .and_then(Value::as_array)
        .map(|errors| errors.is_empty())
        .unwrap_or(true);
    dynamic_tool_response(success, payload)
}

fn unsupported_tool_response(tool_name: Option<&str>) -> Value {
    failure_response(json!({
        "error": {
            "message": format!("Unsupported dynamic tool: {}.", tool_name.map(|name| format!("{name:?}")).unwrap_or_else(|| "null".to_string())),
            "supportedTools": supported_tool_names(),
        }
    }))
}

fn tool_error_payload(error: &AppError) -> Value {
    match error {
        AppError::LinearGraphqlMissingQuery => json!({
            "error": { "message": "`linear_graphql` requires a non-empty `query` string." }
        }),
        AppError::LinearGraphqlInvalidInput => json!({
            "error": {
                "message": "`linear_graphql` expects either a GraphQL query string or an object with `query` and optional `variables`."
            }
        }),
        AppError::LinearGraphqlInvalidVariables => json!({
            "error": {
                "message": "`linear_graphql.variables` must be a JSON object when provided."
            }
        }),
        AppError::LinearGraphqlMultipleOperations => json!({
            "error": {
                "message": "`linear_graphql` requires exactly one GraphQL operation per call."
            }
        }),
        AppError::MissingTrackerApiKey => json!({
            "error": {
                "message": "Concerto is missing Linear auth. Set `tracker.api_key` in `WORKFLOW.md` or export `LINEAR_API_KEY`."
            }
        }),
        AppError::LinearApiStatus(status) => json!({
            "error": {
                "message": "Linear GraphQL request failed with a non-success HTTP status.",
                "status": status
            }
        }),
        AppError::LinearApiRequest(reason) => json!({
            "error": {
                "message": "Linear GraphQL request failed before receiving a successful response.",
                "reason": reason
            }
        }),
        other => json!({
            "error": {
                "message": "Linear GraphQL tool execution failed.",
                "reason": other.to_string()
            }
        }),
    }
}

fn failure_response(payload: Value) -> Value {
    dynamic_tool_response(false, payload)
}

fn dynamic_tool_response(success: bool, payload: Value) -> Value {
    let output = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
    json!({
        "success": success,
        "output": output,
        "contentItems": [
            {
                "type": "inputText",
                "text": output
            }
        ]
    })
}

fn supported_tool_names() -> Vec<&'static str> {
    vec![LINEAR_GRAPHQL_TOOL]
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::{domain::Issue, tracker::TrackerClient};

    struct GraphqlTracker {
        response: GraphqlResponse,
    }

    #[derive(Clone)]
    enum GraphqlResponse {
        Ok(Value),
        Transport,
    }

    #[async_trait]
    impl TrackerClient for GraphqlTracker {
        async fn fetch_candidate_issues(&self) -> AppResult<Vec<Issue>> {
            Ok(Vec::new())
        }

        async fn fetch_issues_by_states(&self, _state_names: &[String]) -> AppResult<Vec<Issue>> {
            Ok(Vec::new())
        }

        async fn fetch_issue_states_by_ids(&self, _issue_ids: &[String]) -> AppResult<Vec<Issue>> {
            Ok(Vec::new())
        }

        async fn graphql(&self, _query: &str, _variables: Value) -> AppResult<Value> {
            match &self.response {
                GraphqlResponse::Ok(payload) => Ok(payload.clone()),
                GraphqlResponse::Transport => Err(AppError::LinearApiRequest("boom".to_string())),
            }
        }
    }

    #[test]
    fn tool_specs_advertise_linear_graphql() {
        let specs = DynamicToolExecutor::tool_specs();
        assert_eq!(specs[0]["name"], "linear_graphql");
    }

    #[tokio::test]
    async fn unsupported_tool_returns_failure_payload() {
        let executor = DynamicToolExecutor::new(Arc::new(GraphqlTracker {
            response: GraphqlResponse::Ok(json!({})),
        }));
        let result = executor.execute(Some("not_real"), json!({})).await;
        assert_eq!(result["success"], Value::Bool(false));
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("Unsupported dynamic tool")
        );
    }

    #[tokio::test]
    async fn linear_graphql_accepts_string_shorthand() {
        let executor = DynamicToolExecutor::new(Arc::new(GraphqlTracker {
            response: GraphqlResponse::Ok(json!({"data": {"viewer": {"id": "1"}}})),
        }));
        let result = executor
            .execute(
                Some("linear_graphql"),
                Value::String("query Viewer { viewer { id } }".to_string()),
            )
            .await;
        assert_eq!(result["success"], Value::Bool(true));
    }

    #[tokio::test]
    async fn linear_graphql_rejects_missing_query() {
        let executor = DynamicToolExecutor::new(Arc::new(GraphqlTracker {
            response: GraphqlResponse::Ok(json!({})),
        }));
        let result = executor.execute(Some("linear_graphql"), json!({})).await;
        assert_eq!(result["success"], Value::Bool(false));
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("requires a non-empty `query` string")
        );
    }

    #[tokio::test]
    async fn linear_graphql_rejects_invalid_variables() {
        let executor = DynamicToolExecutor::new(Arc::new(GraphqlTracker {
            response: GraphqlResponse::Ok(json!({})),
        }));
        let result = executor
            .execute(
                Some("linear_graphql"),
                json!({"query": "query Viewer { viewer { id } }", "variables": []}),
            )
            .await;
        assert_eq!(result["success"], Value::Bool(false));
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("must be a JSON object")
        );
    }

    #[tokio::test]
    async fn linear_graphql_rejects_multiple_operations() {
        let executor = DynamicToolExecutor::new(Arc::new(GraphqlTracker {
            response: GraphqlResponse::Ok(json!({})),
        }));
        let result = executor
            .execute(
                Some("linear_graphql"),
                json!({"query": "query A { viewer { id } } query B { viewer { id } }"}),
            )
            .await;
        assert_eq!(result["success"], Value::Bool(false));
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("exactly one GraphQL operation")
        );
    }

    #[tokio::test]
    async fn linear_graphql_marks_top_level_errors_as_failures() {
        let executor = DynamicToolExecutor::new(Arc::new(GraphqlTracker {
            response: GraphqlResponse::Ok(json!({"errors": [{"message": "boom"}]})),
        }));
        let result = executor
            .execute(
                Some("linear_graphql"),
                json!({"query": "query Viewer { viewer { id } }"}),
            )
            .await;
        assert_eq!(result["success"], Value::Bool(false));
        assert!(result["output"].as_str().unwrap().contains("boom"));
    }

    #[tokio::test]
    async fn linear_graphql_formats_transport_errors() {
        let executor = DynamicToolExecutor::new(Arc::new(GraphqlTracker {
            response: GraphqlResponse::Transport,
        }));
        let result = executor
            .execute(
                Some("linear_graphql"),
                json!({"query": "query Viewer { viewer { id } }"}),
            )
            .await;
        assert_eq!(result["success"], Value::Bool(false));
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("before receiving a successful response")
        );
    }
}
