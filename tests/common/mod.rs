use async_trait::async_trait;
use concerto::{domain::Issue, error::AppResult, tracker::TrackerClient};
use std::sync::atomic::{AtomicUsize, Ordering};

/// 创建测试用的 Issue
pub fn sample_issue(state: &str) -> Issue {
    Issue {
        id: "issue-1".to_string(),
        identifier: "ABC-1".to_string(),
        title: "Test issue".to_string(),
        description: Some("body".to_string()),
        priority: Some(1),
        state: state.to_string(),
        assignee_id: None,
        assigned_to_worker: true,
        branch_name: None,
        url: None,
        labels: Vec::new(),
        blocked_by: Vec::new(),
        created_at: None,
        updated_at: None,
    }
}

/// Mock TrackerClient - 返回空列表
#[allow(dead_code)]
pub struct EmptyTracker;

#[async_trait]
impl TrackerClient for EmptyTracker {
    async fn fetch_candidate_issues(&self) -> AppResult<Vec<Issue>> {
        Ok(Vec::new())
    }

    async fn fetch_issues_by_states(&self, _state_names: &[String]) -> AppResult<Vec<Issue>> {
        Ok(Vec::new())
    }

    async fn fetch_issue_states_by_ids(&self, _issue_ids: &[String]) -> AppResult<Vec<Issue>> {
        Ok(Vec::new())
    }
}

/// Mock TrackerClient - 返回预设的 issue 序列
pub struct SequencedTracker {
    pub issue: Issue,
    pub states: Vec<String>,
    pub calls: AtomicUsize,
}

#[async_trait]
impl TrackerClient for SequencedTracker {
    async fn fetch_candidate_issues(&self) -> AppResult<Vec<Issue>> {
        Ok(vec![self.issue.clone()])
    }

    async fn fetch_issues_by_states(&self, _state_names: &[String]) -> AppResult<Vec<Issue>> {
        Ok(vec![self.issue.clone()])
    }

    async fn fetch_issue_states_by_ids(&self, _issue_ids: &[String]) -> AppResult<Vec<Issue>> {
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        let state = self.states.get(index).cloned().unwrap_or_else(|| {
            self.states
                .last()
                .cloned()
                .unwrap_or_else(|| "Done".to_string())
        });
        let mut issue = self.issue.clone();
        issue.state = state;
        Ok(vec![issue])
    }
}
