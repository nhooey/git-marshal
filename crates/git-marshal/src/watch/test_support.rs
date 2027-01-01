//! Shared fake forge and YAML fixture helpers for `watch` unit tests.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};

use git_marshal_core::forge::{
    CheckConclusion, CheckRun, CreatePullRequest, Forge, ForgeError, IssueComment, MergeableState,
    PullRequest, PullRequestState, RepoId, ReviewDecision, ReviewThread, UpdatePullRequest,
};
use git_marshal_core::stack::PrNumber;
use serde::Deserialize;

use super::events::WatchEvent;
use super::state::WatchTarget;

pub(super) type TestResult = Result<(), Box<dyn std::error::Error>>;

enum MockWatchBackend {
    PerTarget(BTreeMap<(RepoId, PrNumber), VecDeque<PullRequest>>),
    Sequence(VecDeque<Result<PullRequest, ForgeError>>),
}

pub(super) struct SequenceForge {
    backend: RefCell<MockWatchBackend>,
    polls: RefCell<Vec<WatchTarget>>,
}

impl SequenceForge {
    pub(super) fn new(entries: impl IntoIterator<Item = (WatchTarget, Vec<PullRequest>)>) -> Self {
        let map = entries
            .into_iter()
            .map(|(target, prs)| ((target.repo, target.number), VecDeque::from(prs)))
            .collect();
        Self {
            backend: RefCell::new(MockWatchBackend::PerTarget(map)),
            polls: RefCell::new(Vec::new()),
        }
    }

    pub(super) fn faulty(outcomes: Vec<Result<PullRequest, ForgeError>>) -> Self {
        Self {
            backend: RefCell::new(MockWatchBackend::Sequence(VecDeque::from(outcomes))),
            polls: RefCell::new(Vec::new()),
        }
    }

    pub(super) fn polled_targets(&self) -> Vec<WatchTarget> {
        self.polls.borrow().clone()
    }

    pub(super) fn call_count(&self) -> usize {
        self.polls.borrow().len()
    }
}

impl Forge for SequenceForge {
    fn get_pull_request(&self, repo: &RepoId, number: PrNumber) -> Result<PullRequest, ForgeError> {
        self.polls.borrow_mut().push(WatchTarget {
            repo: repo.clone(),
            number,
        });
        match &mut *self.backend.borrow_mut() {
            MockWatchBackend::PerTarget(queues) => {
                let Some(queue) = queues.get_mut(&(repo.clone(), number)) else {
                    return Err(ForgeError::NotFound {
                        repo: repo.clone(),
                        number,
                    });
                };
                if queue.len() > 1 {
                    queue.pop_front().ok_or_else(|| ForgeError::NotFound {
                        repo: repo.clone(),
                        number,
                    })
                } else {
                    queue.front().cloned().ok_or_else(|| ForgeError::NotFound {
                        repo: repo.clone(),
                        number,
                    })
                }
            }
            MockWatchBackend::Sequence(outcomes) => outcomes.pop_front().unwrap_or_else(|| {
                Err(ForgeError::NotFound {
                    repo: repo.clone(),
                    number,
                })
            }),
        }
    }

    fn list_open_pull_requests(&self, _repo: &RepoId) -> Result<Vec<PullRequest>, ForgeError> {
        Ok(Vec::new())
    }

    fn get_repository_visibility(
        &self,
        _repo: &RepoId,
    ) -> Result<git_marshal_core::forge::RepoVisibility, ForgeError> {
        Ok(git_marshal_core::forge::RepoVisibility::Public)
    }

    fn has_pull_request_history(&self, _repo: &RepoId) -> Result<bool, ForgeError> {
        Ok(false)
    }

    fn create_pull_request(
        &mut self,
        _repo: &RepoId,
        _request: &CreatePullRequest,
    ) -> Result<PullRequest, ForgeError> {
        Err(ForgeError::Api("unused in watch tests".to_owned()))
    }

    fn update_pull_request(
        &mut self,
        _repo: &RepoId,
        _number: PrNumber,
        _update: &UpdatePullRequest,
    ) -> Result<PullRequest, ForgeError> {
        Err(ForgeError::Api("unused in watch tests".to_owned()))
    }

    fn set_pull_request_draft(
        &mut self,
        _repo: &RepoId,
        _number: PrNumber,
        _is_draft: bool,
    ) -> Result<PullRequest, ForgeError> {
        Err(ForgeError::Api("unused in watch tests".to_owned()))
    }

    fn add_comment(
        &mut self,
        _repo: &RepoId,
        _number: PrNumber,
        _body: &str,
    ) -> Result<IssueComment, ForgeError> {
        Err(ForgeError::Api("unused in watch tests".to_owned()))
    }
}

pub(super) fn make_pr(
    target: &WatchTarget,
    state: PullRequestState,
    check: CheckConclusion,
) -> PullRequest {
    PullRequest {
        repo: target.repo.clone(),
        number: target.number,
        title: format!("PR {}", target.number.get()),
        body: String::new(),
        state,
        is_draft: false,
        head_ref: "feature".to_owned(),
        head_sha: "abc1234".to_owned(),
        base_ref: "main".to_owned(),
        mergeable: MergeableState::Mergeable,
        review_decision: None,
        html_url: format!(
            "https://github.com/{}/pull/{}",
            target.repo,
            target.number.get()
        ),
        checks: vec![CheckRun {
            name: "crate-tests".to_owned(),
            conclusion: check,
            details_url: None,
        }],
        comments: Vec::new(),
        review_threads: Vec::new(),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct WatchEventsFixtures {
    pub(super) scenarios: Vec<WatchScenarioFixture>,
    pub(super) format_cases: Vec<FormatCaseFixture>,
}

#[derive(Debug, Deserialize)]
pub(super) struct WatchScenarioFixture {
    pub(super) name: String,
    #[serde(default)]
    pub(super) quiet_initial: bool,
    pub(super) polls: Vec<PollFixture>,
    #[serde(default)]
    pub(super) expected_events: Vec<WatchEvent>,
    #[serde(default)]
    pub(super) expected_lines: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct PollFixture {
    #[serde(default = "default_open_state")]
    state: PullRequestState,
    #[serde(default)]
    is_draft: bool,
    #[serde(default = "default_head_sha")]
    head_sha: String,
    #[serde(default = "default_base_ref")]
    base_ref: String,
    #[serde(default = "default_mergeable_state")]
    mergeable: MergeableState,
    #[serde(default)]
    review_decision: Option<ReviewDecision>,
    #[serde(default)]
    checks: Vec<CheckFixture>,
    #[serde(default)]
    comments: Vec<CommentFixture>,
    #[serde(default)]
    review_threads: Vec<ReviewThread>,
}

#[derive(Debug, Deserialize)]
struct CheckFixture {
    name: String,
    conclusion: CheckConclusion,
}

#[derive(Debug, Deserialize)]
struct CommentFixture {
    id: u64,
    author: String,
    body: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct FormatCaseFixture {
    pub(super) event: WatchEvent,
    pub(super) line: String,
    pub(super) tag: String,
    #[serde(default)]
    pub(super) omitted_json_fields: Vec<String>,
}

const fn default_open_state() -> PullRequestState {
    PullRequestState::Open
}

fn default_head_sha() -> String {
    "abc1234".to_owned()
}

fn default_base_ref() -> String {
    "main".to_owned()
}

const fn default_mergeable_state() -> MergeableState {
    MergeableState::Mergeable
}

impl PollFixture {
    pub(super) fn into_pr(self, target: &WatchTarget) -> PullRequest {
        PullRequest {
            repo: target.repo.clone(),
            number: target.number,
            title: format!("PR {}", target.number.get()),
            body: String::new(),
            state: self.state,
            is_draft: self.is_draft,
            head_ref: "feature".to_owned(),
            head_sha: self.head_sha,
            base_ref: self.base_ref,
            mergeable: self.mergeable,
            review_decision: self.review_decision,
            html_url: format!(
                "https://github.com/{}/pull/{}",
                target.repo,
                target.number.get()
            ),
            checks: self
                .checks
                .into_iter()
                .map(|check| CheckRun {
                    name: check.name,
                    conclusion: check.conclusion,
                    details_url: None,
                })
                .collect(),
            comments: self
                .comments
                .into_iter()
                .map(|comment| IssueComment {
                    id: comment.id,
                    author: comment.author,
                    body: comment.body,
                    created_at: jiff::Timestamp::UNIX_EPOCH,
                })
                .collect(),
            review_threads: self.review_threads,
        }
    }
}

pub(super) fn load_watch_event_fixtures() -> Result<WatchEventsFixtures, serde_yaml_ng::Error> {
    serde_yaml_ng::from_str(include_str!("../../tests/fixtures/watch-events.yaml"))
}
