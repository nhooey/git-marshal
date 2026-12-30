//! Thin GitHub REST and typed GraphQL edge backed by `octocrab` and
//! `graphql_client`.

use cli_auth_octocrab::octocrab_from_with_user_agent;
use cli_auth_traits::{ApiBase, TransportSpec};
use graphql_client::{QueryBody, Response as GraphQlResponse};
use jiff::Timestamp;
use octocrab::Octocrab;
use octocrab::params::pulls::State as OctocrabUpdateState;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};

use crate::forge::{
    CheckConclusion, CheckRun, CreatePullRequest, Forge, ForgeError, IssueComment, MergeableState,
    PullRequest, PullRequestState, RepoId, RepoVisibility, ReviewDecision, ReviewThread,
    ReviewThreadComment, UpdatePullRequest,
};
use crate::stack::PrNumber;

const GET_PULL_REQUEST_QUERY: &str = r#"
query GetPullRequest($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      number
      title
      body
      state
      isDraft
      headRefName
      headRefOid
      baseRefName
      mergeable
      reviewDecision
      url
      comments(first: 100) {
        nodes {
          databaseId
          body
          createdAt
          author { login }
        }
      }
      reviewThreads(first: 100) {
        nodes {
          id
          isResolved
          path
          line
          comments(first: 50) {
            nodes {
              databaseId
              body
              author { login }
            }
          }
        }
      }
      commits(last: 1) {
        nodes {
          commit {
            statusCheckRollup {
              contexts(first: 100) {
                nodes {
                  __typename
                  ... on CheckRun {
                    name
                    conclusion
                    detailsUrl
                  }
                }
              }
            }
          }
        }
      }
    }
  }
}
"#;

const LIST_OPEN_PULL_REQUESTS_QUERY: &str = r#"
query ListOpenPullRequests($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    pullRequests(states: [OPEN], first: 100, orderBy: { field: CREATED_AT, direction: ASC }) {
      nodes {
        number
        title
        body
        state
        isDraft
        headRefName
        headRefOid
        baseRefName
        mergeable
        reviewDecision
        url
        comments(first: 50) {
          nodes {
            databaseId
            body
            createdAt
            author { login }
          }
        }
        reviewThreads(first: 50) {
          nodes {
            id
            isResolved
            path
            line
          }
        }
        commits(last: 1) {
          nodes {
            commit {
              statusCheckRollup {
                contexts(first: 50) {
                  nodes {
                    __typename
                    ... on CheckRun {
                      name
                      conclusion
                      detailsUrl
                    }
                  }
                }
              }
            }
          }
        }
      }
    }
  }
}
"#;

const HAS_PULL_REQUEST_HISTORY_QUERY: &str = r#"
query HasPullRequestHistory($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    pullRequests(first: 1) {
      totalCount
    }
  }
}
"#;

const GET_REPOSITORY_VISIBILITY_QUERY: &str = r#"
query GetRepositoryVisibility($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    isPrivate
  }
}
"#;

const GET_PULL_REQUEST_NODE_ID_QUERY: &str = r#"
query GetPullRequestNodeId($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      id
      isDraft
    }
  }
}
"#;

const CONVERT_PR_TO_DRAFT_MUTATION: &str = r#"
mutation ConvertPullRequestToDraft($id: ID!) {
  convertPullRequestToDraft(input: { pullRequestId: $id }) {
    pullRequest {
      id
    }
  }
}
"#;

const MARK_PR_READY_FOR_REVIEW_MUTATION: &str = r#"
mutation MarkPullRequestReadyForReview($id: ID!) {
  markPullRequestReadyForReview(input: { pullRequestId: $id }) {
    pullRequest {
      id
    }
  }
}
"#;

/// GitHub API client implementing [`Forge`] over REST (`octocrab`) and typed
/// GraphQL (`graphql_client`).
#[derive(Debug)]
pub struct GitHubForge {
    client: Octocrab,
    runtime: Runtime,
}

impl GitHubForge {
    /// Builds a [`GitHubForge`] from a capability-resolved [`TransportSpec`]
    /// (direct TLS bearer token, anonymous HTTPS, or Unix-socket proxy).
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Api`] if the HTTP client or Tokio runtime fails to
    /// initialize.
    pub fn from_transport(spec: &TransportSpec) -> Result<Self, ForgeError> {
        let runtime = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| ForgeError::Api(err.to_string()))?;
        let client = octocrab_from_with_user_agent(spec, "git-marshal", &runtime)
            .map_err(|err| ForgeError::Api(err.to_string()))?;
        Ok(Self { client, runtime })
    }

    /// Builds a [`GitHubForge`] authenticated with a personal access or
    /// fine-grained token.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Api`] if the HTTP client or Tokio runtime fails to
    /// initialize.
    pub fn from_token(token: impl Into<String>) -> Result<Self, ForgeError> {
        let spec = TransportSpec::DirectBearer {
            api_base: ApiBase::github_https(),
            token: SecretString::from(token.into()),
        };
        Self::from_transport(&spec)
    }

    fn execute_graphql<V, D>(&self, body: &QueryBody<V>) -> Result<D, ForgeError>
    where
        V: Serialize,
        D: for<'de> Deserialize<'de>,
    {
        // All GraphQL calls on `GitHubForge` are read-only queries. Between
        // long-interval polls (such as `git-marshal watch`'s 30s interval),
        // GitHub's edge can close an idle keep-alive connection before
        // hyper-util's default 90s pool timeout evicts it, causing hyper to
        // fail immediately with `SendRequest` while discarding the dead socket.
        // Retrying once transparently opens a fresh connection without noise.
        let response: GraphQlResponse<D> = match self.runtime.block_on(self.client.graphql(body)) {
            Ok(resp) => resp,
            Err(err) if is_stale_connection_error(&err) => self
                .runtime
                .block_on(self.client.graphql(body))
                .map_err(map_octocrab_error)?,
            Err(err) => return Err(map_octocrab_error(err)),
        };

        if let Some(errors) = response.errors
            && !errors.is_empty()
        {
            let joined = errors
                .into_iter()
                .map(|error| error.message)
                .collect::<Vec<_>>()
                .join("; ");
            return Err(ForgeError::GraphQl(joined));
        }

        response.data.ok_or_else(|| {
            ForgeError::InvalidResponse("GraphQL response contained neither data nor errors".into())
        })
    }

    fn execute_graphql_mutation<V, D>(&self, body: &QueryBody<V>) -> Result<D, ForgeError>
    where
        V: Serialize,
        D: for<'de> Deserialize<'de>,
    {
        let response: GraphQlResponse<D> = self
            .runtime
            .block_on(self.client.graphql(body))
            .map_err(map_octocrab_error)?;

        if let Some(errors) = response.errors
            && !errors.is_empty()
        {
            let joined = errors
                .into_iter()
                .map(|error| error.message)
                .collect::<Vec<_>>()
                .join("; ");
            return Err(ForgeError::GraphQl(joined));
        }

        response.data.ok_or_else(|| {
            ForgeError::InvalidResponse("GraphQL response contained neither data nor errors".into())
        })
    }
}

impl Forge for GitHubForge {
    fn get_pull_request(&self, repo: &RepoId, number: PrNumber) -> Result<PullRequest, ForgeError> {
        let number_i64 = i64::try_from(number.get())
            .map_err(|err| ForgeError::InvalidResponse(err.to_string()))?;
        let body = QueryBody {
            variables: GetPullRequestVariables {
                owner: repo.owner.clone(),
                name: repo.name.clone(),
                number: number_i64,
            },
            query: GET_PULL_REQUEST_QUERY,
            operation_name: "GetPullRequest",
        };

        let data: GetPullRequestData = self.execute_graphql(&body)?;
        let node = data
            .repository
            .and_then(|repository| repository.pull_request)
            .ok_or_else(|| ForgeError::NotFound {
                repo: repo.clone(),
                number,
            })?;

        convert_gql_pull_request(repo, node)
    }

    fn list_open_pull_requests(&self, repo: &RepoId) -> Result<Vec<PullRequest>, ForgeError> {
        let body = QueryBody {
            variables: ListOpenPullRequestsVariables {
                owner: repo.owner.clone(),
                name: repo.name.clone(),
            },
            query: LIST_OPEN_PULL_REQUESTS_QUERY,
            operation_name: "ListOpenPullRequests",
        };

        let data: ListOpenPullRequestsData = self.execute_graphql(&body)?;
        let nodes = data
            .repository
            .map(|repository| repository.pull_requests.nodes)
            .unwrap_or_default();

        nodes
            .into_iter()
            .flatten()
            .map(|node| convert_gql_pull_request(repo, node))
            .collect()
    }

    fn has_pull_request_history(&self, repo: &RepoId) -> Result<bool, ForgeError> {
        let body = QueryBody {
            variables: ListOpenPullRequestsVariables {
                owner: repo.owner.clone(),
                name: repo.name.clone(),
            },
            query: HAS_PULL_REQUEST_HISTORY_QUERY,
            operation_name: "HasPullRequestHistory",
        };
        let data: HasPullRequestHistoryData = self.execute_graphql(&body)?;
        let total = data
            .repository
            .map_or(0, |repository| repository.pull_requests.total_count);
        Ok(total > 0)
    }

    fn get_repository_visibility(&self, repo: &RepoId) -> Result<RepoVisibility, ForgeError> {
        let body = QueryBody {
            variables: ListOpenPullRequestsVariables {
                owner: repo.owner.clone(),
                name: repo.name.clone(),
            },
            query: GET_REPOSITORY_VISIBILITY_QUERY,
            operation_name: "GetRepositoryVisibility",
        };
        let data: GetRepositoryVisibilityData = self.execute_graphql(&body)?;
        let repository = data.repository.ok_or_else(|| {
            ForgeError::GraphQl(format!("could not resolve to a repository `{repo}`"))
        })?;
        Ok(if repository.is_private {
            RepoVisibility::Private
        } else {
            RepoVisibility::Public
        })
    }

    fn create_pull_request(
        &mut self,
        repo: &RepoId,
        request: &CreatePullRequest,
    ) -> Result<PullRequest, ForgeError> {
        let created = self
            .runtime
            .block_on(
                self.client
                    .pulls(&repo.owner, &repo.name)
                    .create(&request.title, &request.head_ref, &request.base_ref)
                    .body(&request.body)
                    .draft(request.is_draft)
                    .send(),
            )
            .map_err(map_octocrab_error)?;

        let number = PrNumber::new(created.number)
            .map_err(|err| ForgeError::InvalidResponse(err.to_string()))?;
        self.get_pull_request(repo, number)
    }

    fn update_pull_request(
        &mut self,
        repo: &RepoId,
        number: PrNumber,
        update: &UpdatePullRequest,
    ) -> Result<PullRequest, ForgeError> {
        let pulls = self.client.pulls(&repo.owner, &repo.name);
        let builder = pulls.update(number.get());
        let builder = match &update.title {
            Some(title) => builder.title(title),
            None => builder,
        };
        let builder = match &update.body {
            Some(body) => builder.body(body),
            None => builder,
        };
        let builder = match &update.base_ref {
            Some(base_ref) => builder.base(base_ref),
            None => builder,
        };
        let builder = match update.state {
            Some(PullRequestState::Open) => builder.state(OctocrabUpdateState::Open),
            Some(PullRequestState::Closed) => builder.state(OctocrabUpdateState::Closed),
            Some(PullRequestState::Merged) | None => builder,
        };

        self.runtime
            .block_on(builder.send())
            .map_err(map_octocrab_error)?;

        self.get_pull_request(repo, number)
    }

    fn set_pull_request_draft(
        &mut self,
        repo: &RepoId,
        number: PrNumber,
        is_draft: bool,
    ) -> Result<PullRequest, ForgeError> {
        let number_i64 = i64::try_from(number.get())
            .map_err(|err| ForgeError::InvalidResponse(err.to_string()))?;
        let lookup = QueryBody {
            variables: GetPullRequestVariables {
                owner: repo.owner.clone(),
                name: repo.name.clone(),
                number: number_i64,
            },
            query: GET_PULL_REQUEST_NODE_ID_QUERY,
            operation_name: "GetPullRequestNodeId",
        };
        let data: GetPullRequestNodeIdData = self.execute_graphql(&lookup)?;
        let node = data
            .repository
            .and_then(|repository| repository.pull_request)
            .ok_or_else(|| ForgeError::NotFound {
                repo: repo.clone(),
                number,
            })?;

        if node.is_draft != is_draft {
            let (query, operation_name) = if is_draft {
                (CONVERT_PR_TO_DRAFT_MUTATION, "ConvertPullRequestToDraft")
            } else {
                (
                    MARK_PR_READY_FOR_REVIEW_MUTATION,
                    "MarkPullRequestReadyForReview",
                )
            };
            let mutation = QueryBody {
                variables: PullRequestIdVariables { id: node.id },
                query,
                operation_name,
            };
            let _: serde_json::Value = self.execute_graphql_mutation(&mutation)?;
        }

        self.get_pull_request(repo, number)
    }

    fn add_comment(
        &mut self,
        repo: &RepoId,
        number: PrNumber,
        body: &str,
    ) -> Result<IssueComment, ForgeError> {
        let created = self
            .runtime
            .block_on(
                self.client
                    .issues(&repo.owner, &repo.name)
                    .create_comment(number.get(), body),
            )
            .map_err(map_octocrab_error)?;

        let created_at = created
            .created_at
            .to_rfc3339()
            .parse::<Timestamp>()
            .map_err(|err| ForgeError::InvalidResponse(err.to_string()))?;

        Ok(IssueComment {
            id: created.id.into_inner(),
            author: created.user.login,
            body: created.body.unwrap_or_default(),
            created_at,
        })
    }
}

fn is_stale_connection_error(err: &octocrab::Error) -> bool {
    if let octocrab::Error::Service { source, .. } = err {
        return is_stale_connection_message(&source.to_string());
    }
    if let octocrab::Error::Hyper { source, .. } = err {
        return is_stale_connection_message(&source.to_string());
    }
    false
}

fn is_stale_connection_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("sendrequest")
        || lower.contains("connection closed")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
}

fn map_octocrab_error(err: octocrab::Error) -> ForgeError {
    if let octocrab::Error::GitHub { source, .. } = err {
        let status = source.status_code.as_u16();
        let lower = source.message.to_ascii_lowercase();
        let is_rate_limit = lower.contains("rate limit") || lower.contains("abuse");
        if status == 401 || (status == 403 && !is_rate_limit) {
            return ForgeError::Auth(format!("HTTP {status}: {source}"));
        }
        return ForgeError::Api(format!("HTTP {status}: {source}"));
    }
    ForgeError::Api(err.to_string())
}

#[derive(Debug, Serialize)]
struct GetPullRequestVariables {
    owner: String,
    name: String,
    number: i64,
}

#[derive(Debug, Serialize)]
struct ListOpenPullRequestsVariables {
    owner: String,
    name: String,
}

#[derive(Debug, Serialize)]
struct PullRequestIdVariables {
    id: String,
}

#[derive(Debug, Deserialize)]
struct HasPullRequestHistoryData {
    repository: Option<HasPullRequestHistoryRepository>,
}

#[derive(Debug, Deserialize)]
struct GetRepositoryVisibilityData {
    repository: Option<GetRepositoryVisibilityRepository>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetRepositoryVisibilityRepository {
    is_private: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HasPullRequestHistoryRepository {
    pull_requests: GqlTotalCount,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlTotalCount {
    total_count: u64,
}

#[derive(Debug, Deserialize)]
struct GetPullRequestNodeIdData {
    repository: Option<GetPullRequestNodeIdRepository>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetPullRequestNodeIdRepository {
    pull_request: Option<GqlPullRequestNodeId>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlPullRequestNodeId {
    id: String,
    is_draft: bool,
}

#[derive(Debug, Deserialize)]
struct GetPullRequestData {
    repository: Option<GetPullRequestRepository>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetPullRequestRepository {
    pull_request: Option<GqlPullRequest>,
}

#[derive(Debug, Deserialize)]
struct ListOpenPullRequestsData {
    repository: Option<ListOpenPullRequestsRepository>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListOpenPullRequestsRepository {
    pull_requests: GqlConnection<GqlPullRequest>,
}

#[derive(Debug, Deserialize)]
struct GqlConnection<T> {
    nodes: Vec<Option<T>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlPullRequest {
    number: u64,
    title: String,
    body: String,
    state: PullRequestState,
    is_draft: bool,
    head_ref_name: String,
    head_ref_oid: String,
    base_ref_name: String,
    mergeable: MergeableState,
    review_decision: Option<ReviewDecision>,
    url: String,
    comments: GqlConnection<GqlComment>,
    review_threads: GqlConnection<GqlReviewThread>,
    commits: GqlConnection<GqlCommitNode>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlComment {
    database_id: Option<u64>,
    body: String,
    created_at: Timestamp,
    author: Option<GqlActor>,
}

#[derive(Debug, Deserialize)]
struct GqlActor {
    login: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlReviewThread {
    id: String,
    is_resolved: bool,
    path: Option<String>,
    line: Option<u32>,
    #[serde(default)]
    comments: Option<GqlConnection<GqlReviewThreadComment>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlReviewThreadComment {
    database_id: Option<u64>,
    body: String,
    author: Option<GqlActor>,
}

#[derive(Debug, Deserialize)]
struct GqlCommitNode {
    commit: GqlCommit,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlCommit {
    status_check_rollup: Option<GqlStatusCheckRollup>,
}

#[derive(Debug, Deserialize)]
struct GqlStatusCheckRollup {
    contexts: GqlConnection<GqlCheckContext>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlCheckContext {
    #[serde(rename = "__typename")]
    typename: String,
    name: Option<String>,
    conclusion: Option<CheckConclusion>,
    details_url: Option<String>,
}

fn convert_gql_pull_request(
    repo: &RepoId,
    node: GqlPullRequest,
) -> Result<PullRequest, ForgeError> {
    let number =
        PrNumber::new(node.number).map_err(|err| ForgeError::InvalidResponse(err.to_string()))?;

    let comments = node
        .comments
        .nodes
        .into_iter()
        .flatten()
        .map(|comment| IssueComment {
            id: comment.database_id.unwrap_or(0),
            author: comment
                .author
                .map_or_else(|| "ghost".to_owned(), |actor| actor.login),
            body: comment.body,
            created_at: comment.created_at,
        })
        .collect();

    let review_threads = node
        .review_threads
        .nodes
        .into_iter()
        .flatten()
        .map(|thread| {
            let thread_comments = thread
                .comments
                .into_iter()
                .flat_map(|conn| conn.nodes.into_iter().flatten())
                .map(|comment| ReviewThreadComment {
                    id: comment.database_id.unwrap_or(0),
                    author: comment
                        .author
                        .map_or_else(|| "ghost".to_owned(), |actor| actor.login),
                    body: comment.body,
                })
                .collect();
            ReviewThread {
                id: thread.id,
                is_resolved: thread.is_resolved,
                path: thread.path,
                line: thread.line,
                comments: thread_comments,
            }
        })
        .collect();

    let checks = node
        .commits
        .nodes
        .into_iter()
        .flatten()
        .filter_map(|commit_node| commit_node.commit.status_check_rollup)
        .flat_map(|rollup| rollup.contexts.nodes.into_iter().flatten())
        .filter(|context| context.typename == "CheckRun")
        .filter_map(|context| {
            context.name.map(|name| CheckRun {
                name,
                conclusion: context.conclusion.unwrap_or(CheckConclusion::Pending),
                details_url: context.details_url,
            })
        })
        .collect();

    Ok(PullRequest {
        repo: repo.clone(),
        number,
        title: node.title,
        body: node.body,
        state: node.state,
        is_draft: node.is_draft,
        head_ref: node.head_ref_name,
        head_sha: node.head_ref_oid,
        base_ref: node.base_ref_name,
        mergeable: node.mergeable,
        review_decision: node.review_decision,
        html_url: node.url,
        checks,
        comments,
        review_threads,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_token_succeeds_outside_tokio_runtime() -> Result<(), String> {
        let handle = std::thread::spawn(|| GitHubForge::from_token("test-token"));
        let forge = handle
            .join()
            .map_err(|_| "GitHubForge::from_token panicked on a non-Tokio thread".to_owned())?
            .map_err(|err| err.to_string())?;
        drop(forge);
        Ok(())
    }

    #[test]
    fn classifies_stale_pooled_connection_messages() {
        assert!(is_stale_connection_message("client error (SendRequest)"));
        assert!(is_stale_connection_message(
            "connection closed before message completed"
        ));
        assert!(is_stale_connection_message("connection reset by peer"));
        assert!(is_stale_connection_message("broken pipe"));
        assert!(is_stale_connection_message("unexpected EOF"));

        assert!(!is_stale_connection_message("HTTP 401: Bad credentials"));
        assert!(!is_stale_connection_message("HTTP 502: Bad Gateway"));
        assert!(!is_stale_connection_message("API rate limit exceeded"));
    }

    #[test]
    fn converts_gql_pull_request_with_and_without_review_thread_comments()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = RepoId::parse("octocat/alpha")?;
        let gql: GqlPullRequest = serde_json::from_str(include_str!(
            "../../tests/fixtures/gql-pull-request-review-threads.json"
        ))?;
        let pr = convert_gql_pull_request(&repo, gql)?;
        assert_eq!(pr.review_threads.len(), 2);
        assert_eq!(pr.review_threads[0].id, "PRRT_1");
        assert_eq!(pr.review_threads[0].path.as_deref(), Some("src/lib.rs"));
        assert_eq!(pr.review_threads[0].line, Some(42));
        assert_eq!(
            pr.review_threads[0].comments,
            vec![
                ReviewThreadComment {
                    id: 101,
                    author: "alice".to_owned(),
                    body: "Please rename this.".to_owned(),
                },
                ReviewThreadComment {
                    id: 102,
                    author: "ghost".to_owned(),
                    body: "Done.".to_owned(),
                },
            ]
        );
        assert_eq!(pr.review_threads[1].id, "PRRT_2");
        assert!(pr.review_threads[1].comments.is_empty());
        Ok(())
    }
}
