//! Reads and reviews GitHub pull requests with the GitHub command line tool, which keeps the
//! account of the user.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context as _, Result};
use futures::AsyncWriteExt as _;
use i18n::t;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use util::command::new_command;

const PULL_REQUESTS_QUERY: &str = "query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    pullRequests(first: 100, states: OPEN, orderBy: {field: UPDATED_AT, direction: DESC}) {
      nodes {
        number title isDraft reviewDecision body url
        author { login }
        headRefName headRefOid baseRefName baseRefOid
      }
    }
  }
}";
const THREADS_QUERY: &str =
    "query($owner: String!, $name: String!, $number: Int!, $cursor: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100, after: $cursor) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id isResolved isOutdated path line diffSide
          comments(first: 100) { nodes { author { login } body } }
        }
      }
    }
  }
}";
const REPLY_QUERY: &str = "mutation($thread: ID!, $body: String!) {
  addPullRequestReviewThreadReply(input: {pullRequestReviewThreadId: $thread, body: $body}) {
    comment { id }
  }
}";
const RESOLVE_QUERY: &str = "mutation($thread: ID!) {
  resolveReviewThread(input: {threadId: $thread}) { thread { id } }
}";
const UNRESOLVE_QUERY: &str = "mutation($thread: ID!) {
  unresolveReviewThread(input: {threadId: $thread}) { thread { id } }
}";

/// A repository on GitHub, and the folder of its clone
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GitHubRepository {
    pub(crate) owner: String,
    pub(crate) name: String,
    pub(crate) host: String,
    pub(crate) remote_url: String,
    pub(crate) directory: PathBuf,
    /// The GitHub command line tool
    pub(crate) tool: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct Author {
    pub(crate) login: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PullRequest {
    pub(crate) number: u64,
    pub(crate) title: String,
    /// Missing if the account was deleted
    pub(crate) author: Option<Author>,
    pub(crate) is_draft: bool,
    /// Missing if the repository does not require reviews
    pub(crate) review_decision: Option<ReviewDecision>,
    pub(crate) head_ref_name: String,
    pub(crate) head_ref_oid: String,
    pub(crate) base_ref_name: String,
    pub(crate) base_ref_oid: String,
    pub(crate) body: String,
    pub(crate) url: String,
}

/// The version of a file that a comment is about
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum DiffSide {
    /// Before the pull request
    Left,
    /// After it
    Right,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReviewThread {
    pub(crate) id: String,
    pub(crate) is_resolved: bool,
    pub(crate) is_outdated: bool,
    pub(crate) path: String,
    /// Counted from 1. Missing when the line is no longer part of the changes.
    pub(crate) line: Option<u32>,
    pub(crate) diff_side: DiffSide,
    comments: Nodes<ThreadComment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct ThreadComment {
    /// Missing if the account was deleted
    pub(crate) author: Option<Author>,
    pub(crate) body: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

/// A comment that is only sent with the review
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DraftComment {
    pub(crate) path: String,
    /// Counted from 1
    pub(crate) line: u32,
    pub(crate) side: DiffSide,
    pub(crate) body: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum Verdict {
    Comment,
    Approve,
    RequestChanges,
}

impl ReviewThread {
    pub(crate) fn comments(&self) -> &[ThreadComment] {
        &self.comments.nodes
    }
}

impl GitHubRepository {
    async fn run(
        &self,
        program: &Path,
        arguments: &[&str],
        input: Option<String>,
    ) -> Result<Vec<u8>> {
        let mut child = new_command(program)
            .args(arguments)
            .current_dir(&self.directory)
            // There is no terminal to answer questions in.
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                if program == self.tool && error.kind() == std::io::ErrorKind::NotFound {
                    anyhow::anyhow!("{}", t!(
                        "Reviewing pull requests needs the GitHub command line tool. Install it from cli.github.com, then run `gh auth login`."
                    ))
                } else {
                    error.into()
                }
            })?;
        let mut stdin = child.stdin.take().context("no input for the command")?;
        if let Some(input) = input {
            stdin.write_all(input.as_bytes()).await?;
        }
        drop(stdin);
        let output = child.output().await?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(output.stdout)
    }

    async fn api(&self, arguments: &[&str], input: serde_json::Value) -> Result<Vec<u8>> {
        let mut all_arguments = vec!["api", "--hostname", &self.host, "--input", "-"];
        all_arguments.extend_from_slice(arguments);
        self.run(&self.tool, &all_arguments, Some(input.to_string()))
            .await
    }

    async fn query<T: DeserializeOwned>(
        &self,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<T> {
        let response = self
            .api(
                &["graphql"],
                json!({ "query": query, "variables": variables }),
            )
            .await?;
        Ok(serde_json::from_slice::<Response<T>>(&response)?.data)
    }

    pub(crate) async fn open_pull_requests(&self) -> Result<Vec<PullRequest>> {
        let data: RepositoryData<PullRequestsData> = self
            .query(
                PULL_REQUESTS_QUERY,
                json!({ "owner": self.owner, "name": self.name }),
            )
            .await?;
        Ok(data.repository.pull_requests.nodes)
    }

    /// Makes the commits of the pull request available without checking them out.
    pub(crate) async fn fetch_commits(&self, pull_request: &PullRequest) -> Result<()> {
        self.run(
            Path::new("git"),
            &[
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                "--",
                &self.remote_url,
                &format!("refs/pull/{}/head", pull_request.number),
                &format!("refs/heads/{}", pull_request.base_ref_name),
            ],
            None,
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn threads(&self, number: u64) -> Result<Vec<ReviewThread>> {
        let mut threads = Vec::new();
        let mut cursor = None;
        loop {
            let data: RepositoryData<PullRequestData> = self
                .query(
                    THREADS_QUERY,
                    json!({
                        "owner": self.owner,
                        "name": self.name,
                        "number": number,
                        "cursor": cursor,
                    }),
                )
                .await?;
            let page = data.repository.pull_request.review_threads;
            threads.extend(page.nodes);
            if !page.page_info.has_next_page || page.page_info.end_cursor.is_none() {
                return Ok(threads);
            }
            cursor = page.page_info.end_cursor;
        }
    }

    pub(crate) async fn submit_review(
        &self,
        pull_request: &PullRequest,
        verdict: Verdict,
        body: &str,
        comments: &[DraftComment],
    ) -> Result<()> {
        let review = json!({
            "commit_id": pull_request.head_ref_oid,
            "event": verdict,
            "body": body,
            "comments": comments,
        });
        self.api(
            &[
                "--method",
                "POST",
                &format!(
                    "repos/{}/{}/pulls/{}/reviews",
                    self.owner, self.name, pull_request.number
                ),
            ],
            review,
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn reply(&self, thread_id: &str, body: &str) -> Result<()> {
        self.mutate(REPLY_QUERY, json!({ "thread": thread_id, "body": body }))
            .await
    }

    pub(crate) async fn set_resolved(&self, thread_id: &str, resolved: bool) -> Result<()> {
        let query = if resolved {
            RESOLVE_QUERY
        } else {
            UNRESOLVE_QUERY
        };
        self.mutate(query, json!({ "thread": thread_id })).await
    }

    async fn mutate(&self, query: &str, variables: serde_json::Value) -> Result<()> {
        self.query::<serde_json::Value>(query, variables).await?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct Response<T> {
    data: T,
}

#[derive(Deserialize)]
struct RepositoryData<T> {
    repository: T,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestsData {
    pull_requests: Nodes<PullRequest>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestData {
    pull_request: ReviewThreadsData,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewThreadsData {
    review_threads: ThreadsPage,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadsPage {
    page_info: PageInfo,
    nodes: Vec<ReviewThread>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    /// Answers like the command line tool, and keeps what it was sent.
    fn repository_with_fake_tool(answer: &str) -> Result<(tempfile::TempDir, GitHubRepository)> {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        std::fs::write(directory.path().join("answer"), answer)?;
        let tool = directory.path().join("gh");
        std::fs::write(
            &tool,
            "#!/bin/sh\ncd \"$(dirname \"$0\")\"\necho \"$@\" > arguments\ncat > input\ncat answer\n",
        )?;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))?;
        let repository = GitHubRepository {
            owner: "owner".into(),
            name: "name".into(),
            host: "github.com".into(),
            remote_url: String::new(),
            directory: directory.path().to_path_buf(),
            tool,
        };
        Ok((directory, repository))
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn test_talking_to_the_tool(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        talk_to_the_tool().await.expect("the tool answers");
    }

    #[cfg(unix)]
    async fn talk_to_the_tool() -> Result<()> {
        let thread = |line: serde_json::Value, author: serde_json::Value| {
            json!({
                "id": "thread", "isResolved": false, "isOutdated": line.is_null(),
                "path": "src/a.rs", "line": line, "diffSide": "RIGHT",
                "comments": { "nodes": [{ "author": author, "body": "Why?" }] }
            })
        };
        let answer = json!({ "data": { "repository": { "pullRequest": { "reviewThreads": {
            "pageInfo": { "hasNextPage": false, "endCursor": null },
            "nodes": [
                thread(json!(7), json!({ "login": "someone" })),
                thread(json!(null), json!(null)),
            ],
        } } } } });
        let (directory, repository) = repository_with_fake_tool(&answer.to_string())?;
        let threads = repository.threads(3).await?;
        assert_eq!(threads.len(), 2);
        assert_eq!(threads[0].line, Some(7));
        assert_eq!(threads[0].comments()[0].body, "Why?");
        assert_eq!(threads[1].line, None);
        assert_eq!(threads[1].comments()[0].author, None);
        let input: serde_json::Value =
            serde_json::from_slice(&std::fs::read(directory.path().join("input"))?)?;
        assert_eq!(input["variables"]["number"], 3);

        let pull_request = PullRequest {
            number: 3,
            title: String::new(),
            author: None,
            is_draft: false,
            review_decision: None,
            head_ref_name: "feature".into(),
            head_ref_oid: "abc".into(),
            base_ref_name: "main".into(),
            base_ref_oid: "def".into(),
            body: String::new(),
            url: String::new(),
        };
        let comment = DraftComment {
            path: "a.rs".into(),
            line: 3,
            side: DiffSide::Left,
            body: "Hm".into(),
        };
        repository
            .submit_review(
                &pull_request,
                Verdict::RequestChanges,
                "Please fix",
                &[comment],
            )
            .await?;
        assert_eq!(
            std::fs::read_to_string(directory.path().join("arguments"))?.trim(),
            "api --hostname github.com --input - --method POST repos/owner/name/pulls/3/reviews"
        );
        let input: serde_json::Value =
            serde_json::from_slice(&std::fs::read(directory.path().join("input"))?)?;
        assert_eq!(
            input,
            json!({
                "commit_id": "abc",
                "event": "REQUEST_CHANGES",
                "body": "Please fix",
                "comments": [{ "path": "a.rs", "line": 3, "side": "LEFT", "body": "Hm" }],
            })
        );
        Ok(())
    }
}
