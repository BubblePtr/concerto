use std::{
    fs,
    path::{Path, PathBuf},
    sync::mpsc::channel,
};

use notify::{EventKind, RecursiveMode, Watcher};
use serde_json::{Map as JsonMap, Value as JsonValue};

use crate::{
    domain::{Issue, WorkflowDefinition},
    error::{AppError, AppResult},
};

pub fn load_workflow(path: &Path) -> AppResult<WorkflowDefinition> {
    if !path.exists() {
        return Err(AppError::MissingWorkflowFile(path.display().to_string()));
    }

    let contents = fs::read_to_string(path)?;
    let (raw_config, prompt_template) = parse_workflow_document(&contents)?;
    Ok(WorkflowDefinition {
        raw_config,
        prompt_template,
    })
}

pub fn watch_workflow(path: PathBuf) -> AppResult<tokio::sync::mpsc::UnboundedReceiver<()>> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let (notify_tx, notify_rx) = channel();
    let mut watcher = notify::recommended_watcher(move |event| {
        let _ = notify_tx.send(event);
    })?;
    watcher.watch(&path, RecursiveMode::NonRecursive)?;

    std::thread::spawn(move || {
        let _watcher = watcher;
        while let Ok(result) = notify_rx.recv() {
            if let Ok(event) = result {
                match event.kind {
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => {
                        let _ = tx.send(());
                    }
                    _ => {}
                }
            }
        }
    });

    Ok(rx)
}

pub fn parse_workflow_document(contents: &str) -> AppResult<(serde_yaml::Mapping, String)> {
    if let Some(rest) = contents.strip_prefix("---\n") {
        let mut lines = rest.lines();
        let mut yaml = Vec::new();
        let mut found = false;
        let mut consumed = 0usize;

        for line in &mut lines {
            consumed += line.len() + 1;
            if line == "---" {
                found = true;
                break;
            }
            yaml.push(line);
        }

        if !found {
            return Err(AppError::WorkflowParse(
                "front matter start found without closing delimiter".to_string(),
            ));
        }

        let yaml_text = yaml.join("\n");
        let value: serde_yaml::Value = if yaml_text.trim().is_empty() {
            serde_yaml::Value::Mapping(serde_yaml::Mapping::new())
        } else {
            serde_yaml::from_str(&yaml_text)?
        };
        let serde_yaml::Value::Mapping(mapping) = value else {
            return Err(AppError::WorkflowFrontMatterNotAMap);
        };
        let prompt = rest[consumed..].trim().to_string();
        return Ok((mapping, prompt));
    }

    Ok((serde_yaml::Mapping::new(), contents.trim().to_string()))
}

pub fn render_prompt(template: &str, issue: &Issue, attempt: Option<u32>) -> AppResult<String> {
    let parser = liquid::ParserBuilder::with_stdlib()
        .build()
        .map_err(|error| AppError::TemplateParse(error.to_string()))?;
    let template = parser
        .parse(template)
        .map_err(|error| AppError::TemplateParse(error.to_string()))?;

    let mut globals = liquid::Object::new();
    globals.insert("issue".into(), liquid::model::to_value(issue).unwrap());
    if let Some(attempt) = attempt {
        globals.insert(
            "attempt".into(),
            liquid::model::Value::scalar(attempt as i64),
        );
    }

    template
        .render(&globals)
        .map_err(|error| AppError::TemplateRender(error.to_string()))
}

pub fn issue_to_json(issue: &Issue) -> JsonValue {
    serde_json::to_value(issue).unwrap_or_else(|_| JsonValue::Object(JsonMap::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_without_front_matter() {
        let (config, prompt) = parse_workflow_document("hello").unwrap();
        assert!(config.is_empty());
        assert_eq!(prompt, "hello");
    }

    #[test]
    fn parses_front_matter() {
        let (config, prompt) =
            parse_workflow_document("---\ntracker:\n  kind: linear\n---\nhello").unwrap();
        assert_eq!(config.len(), 1);
        assert_eq!(prompt, "hello");
    }

    #[test]
    fn rejects_non_map_front_matter() {
        let err = parse_workflow_document("---\n- a\n---\nhello").unwrap_err();
        assert!(matches!(err, AppError::WorkflowFrontMatterNotAMap));
    }
}
