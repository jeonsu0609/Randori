//! One pull request in detail, as its page on GitHub shows it: the
//! description, the conversation, reviewers, labels and checks, its review
//! threads, and its diff. Also the avatars of commit authors the pull request
//! query did not bring.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use http_client::{AsyncBody, HttpClient, Method};
use serde_json::{Value, json};

use super::{Checks, FetchError, GitHubRepo, Review, graphql, send};

#[derive(Clone, Debug, PartialEq)]
pub struct Person {
    pub login: String,
    pub avatar: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PullState {
    Open,
    Draft,
    Merged,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ReviewState {
    Approved,
    ChangesRequested,
    Commented,
    Dismissed,
    Pending,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reviewer {
    /// A user, or a team by name (no picture).
    pub who: Person,
    /// The latest review; `None` while it is only requested.
    pub state: Option<ReviewState>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Label {
    pub name: String,
    /// `rrggbb`, as GitHub stores it.
    pub color: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub name: String,
    pub state: Checks,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TimelineItem {
    Comment {
        author: Person,
        body: String,
        at: String,
    },
    Review {
        author: Person,
        state: ReviewState,
        body: String,
        at: String,
        /// The line comments it left, as GitHub's page shows them under it.
        comments: Vec<ReviewComment>,
        /// How many it left; more than `comments` when GitHub cut the list.
        comments_total: u64,
    },
    Commit {
        oid: String,
        headline: String,
        author: Person,
        at: String,
    },
    /// Merged, closed, reopened, force-pushed: one line each.
    Event {
        actor: Person,
        text: String,
        at: String,
    },
}

/// A line comment of a review, in the conversation.
#[derive(Clone, Debug, PartialEq)]
pub struct ReviewComment {
    /// GitHub's node id, which its thread's first comment carries too.
    pub id: String,
    /// A reply in a thread another comment started.
    pub reply: bool,
    pub path: String,
    /// Its line in the pull request's diff now, or the line it was left on
    /// when the diff has moved past it (`outdated`).
    pub line: Option<u64>,
    pub outdated: bool,
    pub body: String,
    /// The diff around it, to its line, as GitHub gives it (`@@` header
    /// first).
    pub diff_hunk: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Side {
    Left,
    Right,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ThreadComment {
    pub author: Person,
    pub body: String,
    pub at: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReviewThread {
    /// GitHub's node id, which replies and resolving name.
    pub id: String,
    /// Its first comment's id: the review that comment came in shows the
    /// thread in the conversation.
    pub root: String,
    pub path: String,
    /// The line it is on now; `None` when outdated (the code moved on).
    pub line: Option<u64>,
    pub side: Side,
    /// Where a thread on several lines starts.
    pub start: Option<(Side, u64)>,
    pub resolved: bool,
    /// In the viewer's review not submitted yet: only they see it.
    pub pending: bool,
    pub can_reply: bool,
    pub can_resolve: bool,
    pub can_unresolve: bool,
    pub comments: Vec<ThreadComment>,
    /// All the thread's comments; more than `comments` when it is long.
    pub comments_total: u64,
}

/// How a pull request is merged: GitHub's three ways, as the repository
/// allows them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    /// The merge button's words, as GitHub's.
    pub fn verb(self) -> &'static str {
        match self {
            MergeMethod::Merge => "Merge pull request",
            MergeMethod::Squash => "Squash and merge",
            MergeMethod::Rebase => "Rebase and merge",
        }
    }

    /// The method's menu item, as GitHub's.
    pub fn label(self) -> &'static str {
        match self {
            MergeMethod::Merge => "Create a merge commit",
            MergeMethod::Squash => "Squash and merge",
            MergeMethod::Rebase => "Rebase and merge",
        }
    }

    fn api(self) -> &'static str {
        match self {
            MergeMethod::Merge => "MERGE",
            MergeMethod::Squash => "SQUASH",
            MergeMethod::Rebase => "REBASE",
        }
    }
}

/// Whether an open pull request can be merged now, from GitHub's
/// `mergeable` and `mergeStateStatus`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mergeability {
    /// No conflicts, and the branch protection is met.
    Clean,
    /// Mergeable, but a check did not pass.
    Unstable,
    /// The head conflicts with the base.
    Conflicting,
    /// Branch protection holds it: a review or a check it requires.
    Blocked,
    /// The base moved on. GitHub refuses the merge when the branch's rules
    /// want the head up to date; it is let try, and a refusal says so.
    Behind,
    /// A draft is not merged.
    Draft,
    /// GitHub has not worked it out yet (it does so after a push).
    Unknown,
}

impl Mergeability {
    /// The merge button may be pressed.
    pub fn allows_merge(self) -> bool {
        matches!(
            self,
            Mergeability::Clean | Mergeability::Unstable | Mergeability::Behind
        )
    }
}

/// What the merge box needs.
#[derive(Clone, Debug, PartialEq)]
pub struct MergeInfo {
    pub state: Mergeability,
    /// The ways the repository allows, in GitHub's order.
    pub methods: Vec<MergeMethod>,
    /// The viewer may merge: not known to have read or triage access only.
    /// A permission GitHub leaves out (a custom role) is let try; a refusal
    /// says why.
    pub can_merge: bool,
    /// GitHub deletes the head branch on merge by itself.
    pub deletes_branch: bool,
    /// The head branch's node, when it is in this repository and still
    /// there: what deleting the branch deletes.
    pub head_ref_id: Option<String>,
}

/// A review's verdict, as it is submitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewEvent {
    Comment,
    Approve,
    RequestChanges,
}

impl ReviewEvent {
    fn api(self) -> &'static str {
        match self {
            ReviewEvent::Comment => "COMMENT",
            ReviewEvent::Approve => "APPROVE",
            ReviewEvent::RequestChanges => "REQUEST_CHANGES",
        }
    }

    /// GitHub takes an approval without words, the others with.
    pub fn needs_body(self) -> bool {
        self != ReviewEvent::Approve
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PullDetail {
    /// GitHub's node id, which merges, comments and reviews name.
    pub id: String,
    pub number: u64,
    pub title: String,
    pub url: String,
    pub body: String,
    pub state: PullState,
    pub author: Person,
    /// Who merged it, once merged.
    pub merged_by: Option<Person>,
    pub created_at: String,
    pub head_ref: String,
    pub base_ref: String,
    pub head_oid: String,
    /// GitHub's last update of it, as the list has it.
    pub updated_at: String,
    pub additions: u64,
    pub deletions: u64,
    pub changed_files: u64,
    pub review: Review,
    pub checks: Vec<Check>,
    /// All the head commit's checks; more than `checks` past the first 50.
    pub checks_total: u64,
    pub labels: Vec<Label>,
    pub assignees: Vec<Person>,
    pub reviewers: Vec<Reviewer>,
    /// The latest 100 items of the conversation, oldest first.
    pub timeline: Vec<TimelineItem>,
    /// All the conversation's items; more than `timeline` on a long one.
    pub timeline_total: u64,
    pub threads: Vec<ReviewThread>,
    /// All the review threads; more than `threads` past the first 100.
    pub threads_total: u64,
    pub merge: MergeInfo,
    /// Who the token is: the comment box's name and picture.
    pub viewer: Person,
    /// The viewer opened it: GitHub refuses their approval or request for
    /// changes.
    pub viewer_is_author: bool,
    /// The viewer's review in progress: line comments gathered, not submitted.
    pub pending_review: Option<PendingReview>,
}

/// A review the viewer started on GitHub ("Start a review") and has not
/// submitted: it keeps line comments until then, across sessions.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingReview {
    pub id: String,
    pub comments: u64,
    /// The commit it was started on: its comments' lines are of that diff.
    pub commit: String,
}

const PERSON: &str = "login avatarUrl(size: 64)";

fn detail_query() -> String {
    format!(
        "query($owner: String!, $name: String!, $number: Int!) {{
  viewer {{ {PERSON} }}
  repository(owner: $owner, name: $name) {{
    viewerPermission mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed deleteBranchOnMerge
    pullRequest(number: $number) {{
      id number title url body state isDraft createdAt updatedAt
      mergeable mergeStateStatus viewerDidAuthor isCrossRepository headRef {{ id }}
      mergedBy {{ {PERSON} }}
      author {{ {PERSON} }}
      headRefName baseRefName headRefOid
      additions deletions changedFiles reviewDecision
      labels(first: 20) {{ nodes {{ name color }} }}
      assignees(first: 10) {{ nodes {{ {PERSON} }} }}
      reviewRequests(first: 20) {{ nodes {{ requestedReviewer {{
        ... on User {{ {PERSON} }}
        ... on Team {{ name }}
      }} }} }}
      latestReviews(first: 20) {{ nodes {{ state author {{ {PERSON} }} }} }}
      commits(last: 1) {{ nodes {{ commit {{ statusCheckRollup {{ contexts(first: 50) {{ totalCount nodes {{
        __typename
        ... on CheckRun {{ name status conclusion }}
        ... on StatusContext {{ context state }}
      }} }} }} }} }} }}
      timelineItems(last: 100, itemTypes: [ISSUE_COMMENT, PULL_REQUEST_REVIEW, PULL_REQUEST_COMMIT,
          MERGED_EVENT, CLOSED_EVENT, REOPENED_EVENT, HEAD_REF_FORCE_PUSHED_EVENT]) {{ totalCount nodes {{
        __typename
        ... on IssueComment {{ author {{ {PERSON} }} body createdAt }}
        ... on PullRequestReview {{ author {{ {PERSON} }} body state createdAt
          comments(first: 30) {{ totalCount nodes {{
            id path line originalLine outdated body diffHunk replyTo {{ id }} }} }} }}
        ... on PullRequestCommit {{ commit {{ oid messageHeadline committedDate
          author {{ name user {{ {PERSON} }} }} }} }}
        ... on MergedEvent {{ actor {{ {PERSON} }} createdAt }}
        ... on ClosedEvent {{ actor {{ {PERSON} }} createdAt }}
        ... on ReopenedEvent {{ actor {{ {PERSON} }} createdAt }}
        ... on HeadRefForcePushedEvent {{ actor {{ {PERSON} }} createdAt }}
      }} }}
      reviewThreads(first: 100) {{ totalCount nodes {{
        id path line diffSide startLine startDiffSide isResolved
        viewerCanReply viewerCanResolve viewerCanUnresolve
        comments(first: 50) {{ totalCount nodes {{ id author {{ {PERSON} }} body createdAt state }} }}
      }} }}
      pendingReviews: reviews(states: PENDING, last: 1) {{ nodes {{
        id author {{ login }} comments {{ totalCount }} commit {{ oid }}
      }} }}
    }}
  }}
}}"
    )
}

/// Everything the pull request page shows, but the diff.
pub async fn fetch_detail(
    client: Arc<dyn HttpClient>,
    repo: GitHubRepo,
    token: String,
    number: u64,
) -> Result<PullDetail, FetchError> {
    let variables = json!({ "owner": repo.owner, "name": repo.name, "number": number });
    let value = graphql(&client, &repo, &token, &detail_query(), variables).await?;
    Ok(parse_detail(&value)?)
}

/// The pull request's diff as GitHub computes it (merge base to head), for
/// when its commits are not in the repository. GitHub refuses very large ones.
pub async fn fetch_diff(
    client: Arc<dyn HttpClient>,
    repo: GitHubRepo,
    token: String,
    number: u64,
) -> Result<String, FetchError> {
    let url = repo.rest_url(&format!(
        "/repos/{}/{}/pulls/{number}",
        repo.owner, repo.name
    ));
    let bytes = send(
        &client,
        Method::GET,
        &url,
        &token,
        "application/vnd.github.diff",
        AsyncBody::empty(),
    )
    .await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// How many commits one avatar query asks about.
const AVATAR_BATCH: usize = 50;

/// What the avatar batches answered.
#[derive(Default)]
pub struct CommitAvatars {
    /// Email (lowercase) → picture.
    pub found: HashMap<String, String>,
    /// The emails of batches that failed, to ask again later.
    pub unanswered: Vec<String>,
    /// Why the first failed batch failed.
    pub error: Option<FetchError>,
}

/// Avatars of commit authors, by email (lowercase), asked about one commit of
/// each: GitHub answers with the account's picture, or its default one when
/// the email belongs to no account. Commits GitHub does not have are skipped.
/// A batch that fails leaves the others' answers in place.
pub async fn fetch_commit_avatars(
    client: Arc<dyn HttpClient>,
    repo: GitHubRepo,
    token: String,
    commits: Vec<(String, String)>,
) -> Result<CommitAvatars, FetchError> {
    // the batches go out together
    let answers = futures::future::join_all(commits.chunks(AVATAR_BATCH).map(|batch| {
        let (client, repo, token) = (&client, &repo, &token);
        async move {
            let value = graphql(
                client,
                repo,
                token,
                &avatar_query(batch),
                json!({ "owner": repo.owner, "name": repo.name }),
            )
            .await?;
            Ok::<_, FetchError>(parse_avatars(&value, batch)?)
        }
    }))
    .await;
    let mut avatars = CommitAvatars::default();
    for (answer, batch) in answers.into_iter().zip(commits.chunks(AVATAR_BATCH)) {
        match answer {
            Ok(found) => avatars.found.extend(found),
            Err(err) => {
                avatars
                    .unanswered
                    .extend(batch.iter().map(|(email, _)| email.clone()));
                avatars.error.get_or_insert(err);
            }
        }
    }
    Ok(avatars)
}

fn avatar_query(batch: &[(String, String)]) -> String {
    let fields: String = batch
        .iter()
        .enumerate()
        .filter(|(_, (_, oid))| oid.chars().all(|c| c.is_ascii_hexdigit()))
        .map(|(ix, (_, oid))| {
            format!(
                "c{ix}: object(oid: \"{oid}\") {{ ... on Commit {{ author {{ email avatarUrl(size: 64) }} }} }}\n"
            )
        })
        .collect();
    format!(
        "query($owner: String!, $name: String!) {{ repository(owner: $owner, name: $name) {{\n{fields}}} }}"
    )
}

/// Reads an answer to [`avatar_query`]. A batch without the repository
/// fails, so its emails are asked again; a commit GitHub does not have is
/// left out.
fn parse_avatars(value: &Value, batch: &[(String, String)]) -> Result<HashMap<String, String>> {
    let repo = super::answered(
        value,
        &["repository"],
        "the repository is not visible to this GitHub account",
    )?;
    Ok(batch
        .iter()
        .enumerate()
        .filter_map(|(ix, (email, _))| {
            let url = repo[format!("c{ix}")]["author"]["avatarUrl"].as_str()?;
            Some((email.to_ascii_lowercase(), url.to_owned()))
        })
        .collect())
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn person(value: &Value) -> Person {
    Person {
        // a deleted account comes back as null
        login: value["login"].as_str().unwrap_or("ghost").to_owned(),
        avatar: value["avatarUrl"].as_str().map(str::to_owned),
    }
}

fn nodes(value: &Value) -> impl Iterator<Item = &Value> {
    value["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|node| !node.is_null())
}

/// A connection's `totalCount`; 0 when GitHub left it out.
fn total(connection: &Value) -> u64 {
    connection["totalCount"].as_u64().unwrap_or_default()
}

fn review_state(value: &Value) -> Option<ReviewState> {
    Some(match value.as_str()? {
        "APPROVED" => ReviewState::Approved,
        "CHANGES_REQUESTED" => ReviewState::ChangesRequested,
        "COMMENTED" => ReviewState::Commented,
        "DISMISSED" => ReviewState::Dismissed,
        "PENDING" => ReviewState::Pending,
        _ => return None,
    })
}

/// Reads an answer to [`detail_query`].
pub fn parse_detail(value: &Value) -> Result<PullDetail> {
    let pr = super::answered(
        value,
        &["repository", "pullRequest"],
        "the pull request is not visible to this GitHub account",
    )?;
    let state = match (pr["state"].as_str(), pr["isDraft"].as_bool()) {
        (Some("MERGED"), _) => PullState::Merged,
        (Some("CLOSED"), _) => PullState::Closed,
        (_, Some(true)) => PullState::Draft,
        _ => PullState::Open,
    };

    let mut reviewers: Vec<Reviewer> = nodes(&pr["latestReviews"])
        .filter_map(|review| {
            Some(Reviewer {
                who: person(&review["author"]),
                state: Some(review_state(&review["state"])?),
            })
        })
        .collect();
    for request in nodes(&pr["reviewRequests"]) {
        let reviewer = &request["requestedReviewer"];
        let who = match reviewer["name"].as_str() {
            Some(team) => Person {
                login: team.to_owned(),
                avatar: None,
            },
            None => person(reviewer),
        };
        // a reviewer asked again after reviewing shows as requested
        reviewers.retain(|known| known.who.login != who.login);
        reviewers.push(Reviewer { who, state: None });
    }

    let checks: Vec<Check> =
        nodes(&pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"])
            .filter_map(|context| {
                let (name, state) = match context["__typename"].as_str()? {
                    "CheckRun" => (
                        text(&context["name"]),
                        match (context["status"].as_str(), context["conclusion"].as_str()) {
                            (Some("COMPLETED"), Some("SUCCESS" | "NEUTRAL" | "SKIPPED")) => {
                                Checks::Passing
                            }
                            (Some("COMPLETED"), _) => Checks::Failing,
                            _ => Checks::Running,
                        },
                    ),
                    "StatusContext" => (
                        text(&context["context"]),
                        match context["state"].as_str() {
                            Some("SUCCESS") => Checks::Passing,
                            Some("FAILURE" | "ERROR") => Checks::Failing,
                            _ => Checks::Running,
                        },
                    ),
                    _ => return None,
                };
                Some(Check { name, state })
            })
            .collect();

    // a merge closes the pull request too, at the same moment: GitHub's
    // page shows the merge only
    let merged_at: Vec<&str> = nodes(&pr["timelineItems"])
        .filter(|item| item["__typename"].as_str() == Some("MergedEvent"))
        .filter_map(|item| item["createdAt"].as_str())
        .collect();
    let timeline: Vec<TimelineItem> = nodes(&pr["timelineItems"])
        .filter(|item| {
            item["__typename"].as_str() != Some("ClosedEvent")
                || !item["createdAt"]
                    .as_str()
                    .is_some_and(|at| merged_at.contains(&at))
        })
        .filter_map(|item| {
            let event = |text: &str| TimelineItem::Event {
                actor: person(&item["actor"]),
                text: text.to_owned(),
                at: self::text(&item["createdAt"]),
            };
            Some(match item["__typename"].as_str()? {
                "IssueComment" => TimelineItem::Comment {
                    author: person(&item["author"]),
                    body: text(&item["body"]),
                    at: text(&item["createdAt"]),
                },
                "PullRequestReview" => {
                    let comments: Vec<_> = nodes(&item["comments"])
                        .map(|comment| ReviewComment {
                            id: text(&comment["id"]),
                            reply: !comment["replyTo"].is_null(),
                            path: text(&comment["path"]),
                            line: comment["line"]
                                .as_u64()
                                .or_else(|| comment["originalLine"].as_u64()),
                            outdated: comment["outdated"].as_bool().unwrap_or_default(),
                            body: text(&comment["body"]),
                            diff_hunk: text(&comment["diffHunk"]),
                        })
                        .collect();
                    TimelineItem::Review {
                        author: person(&item["author"]),
                        state: review_state(&item["state"])?,
                        body: text(&item["body"]),
                        at: text(&item["createdAt"]),
                        comments_total: total(&item["comments"]).max(comments.len() as u64),
                        comments,
                    }
                }
                "PullRequestCommit" => {
                    let commit = &item["commit"];
                    let user = &commit["author"]["user"];
                    TimelineItem::Commit {
                        oid: text(&commit["oid"]),
                        headline: text(&commit["messageHeadline"]),
                        author: if user.is_null() {
                            Person {
                                login: text(&commit["author"]["name"]),
                                avatar: None,
                            }
                        } else {
                            person(user)
                        },
                        at: text(&commit["committedDate"]),
                    }
                }
                "MergedEvent" => event("merged this pull request"),
                "ClosedEvent" => event("closed this pull request"),
                "ReopenedEvent" => event("reopened this pull request"),
                "HeadRefForcePushedEvent" => event("force-pushed the branch"),
                _ => return None,
            })
        })
        .collect();

    let threads = nodes(&pr["reviewThreads"])
        .map(|thread| ReviewThread {
            id: text(&thread["id"]),
            root: nodes(&thread["comments"])
                .next()
                .map(|comment| text(&comment["id"]))
                .unwrap_or_default(),
            pending: nodes(&thread["comments"])
                .any(|comment| comment["state"].as_str() == Some("PENDING")),
            can_reply: thread["viewerCanReply"].as_bool().unwrap_or_default(),
            can_resolve: thread["viewerCanResolve"].as_bool().unwrap_or_default(),
            can_unresolve: thread["viewerCanUnresolve"].as_bool().unwrap_or_default(),
            path: text(&thread["path"]),
            line: thread["line"].as_u64(),
            side: if thread["diffSide"].as_str() == Some("LEFT") {
                Side::Left
            } else {
                Side::Right
            },
            // GitHub gives a one-line thread its line as the start too
            start: thread["startLine"]
                .as_u64()
                .filter(|start| Some(*start) != thread["line"].as_u64())
                .map(|start| {
                    let side = if thread["startDiffSide"].as_str() == Some("LEFT") {
                        Side::Left
                    } else {
                        Side::Right
                    };
                    (side, start)
                }),
            resolved: thread["isResolved"].as_bool().unwrap_or_default(),
            comments: nodes(&thread["comments"])
                .map(|comment| ThreadComment {
                    author: person(&comment["author"]),
                    body: text(&comment["body"]),
                    at: text(&comment["createdAt"]),
                })
                .collect(),
            comments_total: total(&thread["comments"]),
        })
        .collect::<Vec<_>>();
    let checks_context = &pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"];
    let repository = &value["data"]["repository"];

    Ok(PullDetail {
        id: text(&pr["id"]),
        merge: merge_info(repository, pr, state),
        viewer: person(&value["data"]["viewer"]),
        viewer_is_author: pr["viewerDidAuthor"].as_bool().unwrap_or_default(),
        // GitHub shows a pending review to its author only; the viewer's is
        // the one asked for
        pending_review: nodes(&pr["pendingReviews"])
            .find(|review| {
                review["author"]["login"].as_str() == value["data"]["viewer"]["login"].as_str()
            })
            .map(|review| PendingReview {
                id: text(&review["id"]),
                comments: total(&review["comments"]),
                commit: text(&review["commit"]["oid"]),
            }),
        number: pr["number"].as_u64().unwrap_or_default(),
        title: text(&pr["title"]),
        url: text(&pr["url"]),
        body: text(&pr["body"]),
        state,
        author: person(&pr["author"]),
        merged_by: (!pr["mergedBy"].is_null()).then(|| person(&pr["mergedBy"])),
        created_at: text(&pr["createdAt"]),
        head_ref: text(&pr["headRefName"]),
        base_ref: text(&pr["baseRefName"]),
        head_oid: text(&pr["headRefOid"]),
        updated_at: text(&pr["updatedAt"]),
        additions: pr["additions"].as_u64().unwrap_or_default(),
        deletions: pr["deletions"].as_u64().unwrap_or_default(),
        changed_files: pr["changedFiles"].as_u64().unwrap_or_default(),
        review: match pr["reviewDecision"].as_str() {
            Some("APPROVED") => Review::Approved,
            Some("CHANGES_REQUESTED") => Review::ChangesRequested,
            Some("REVIEW_REQUIRED") => Review::Required,
            _ => Review::None,
        },
        checks_total: total(checks_context).max(checks.len() as u64),
        checks,
        labels: nodes(&pr["labels"])
            .map(|label| Label {
                name: text(&label["name"]),
                color: text(&label["color"]),
            })
            .collect(),
        assignees: nodes(&pr["assignees"]).map(person).collect(),
        reviewers,
        timeline_total: total(&pr["timelineItems"]).max(timeline.len() as u64),
        timeline,
        threads_total: total(&pr["reviewThreads"]).max(threads.len() as u64),
        threads,
    })
}

/// The merge box's facts, from the repository and the pull request.
fn merge_info(repository: &Value, pr: &Value, state: PullState) -> MergeInfo {
    let allowed = |field: &str| repository[field].as_bool().unwrap_or_default();
    let methods = [
        (MergeMethod::Merge, "mergeCommitAllowed"),
        (MergeMethod::Squash, "squashMergeAllowed"),
        (MergeMethod::Rebase, "rebaseMergeAllowed"),
    ]
    .into_iter()
    .filter(|(_, field)| allowed(field))
    .map(|(method, _)| method)
    .collect();
    let mergeability = if state == PullState::Draft {
        Mergeability::Draft
    } else if pr["mergeable"].as_str() == Some("CONFLICTING") {
        Mergeability::Conflicting
    } else {
        match pr["mergeStateStatus"].as_str() {
            Some("CLEAN" | "HAS_HOOKS") => Mergeability::Clean,
            Some("UNSTABLE") => Mergeability::Unstable,
            Some("DIRTY") => Mergeability::Conflicting,
            Some("BLOCKED") => Mergeability::Blocked,
            Some("BEHIND") => Mergeability::Behind,
            Some("DRAFT") => Mergeability::Draft,
            _ => Mergeability::Unknown,
        }
    };
    MergeInfo {
        state: mergeability,
        methods,
        can_merge: !matches!(
            repository["viewerPermission"].as_str(),
            Some("READ" | "TRIAGE")
        ),
        deletes_branch: allowed("deleteBranchOnMerge"),
        head_ref_id: (pr["isCrossRepository"].as_bool() == Some(false))
            .then(|| pr["headRef"]["id"].as_str().map(str::to_owned))
            .flatten(),
    }
}

/// Merges pull request `id` (its node id) the `method` way, if its head is
/// still `head_oid`: a push since the page loaded makes GitHub refuse, rather
/// than merge what was not seen.
pub async fn merge(
    client: Arc<dyn HttpClient>,
    repo: GitHubRepo,
    token: String,
    id: String,
    method: MergeMethod,
    head_oid: String,
) -> Result<(), FetchError> {
    let (query, variables) = merge_request(&id, method, &head_oid);
    let value = graphql(&client, &repo, &token, query, variables).await?;
    mutated(&value, "mergePullRequest")
}

fn merge_request(id: &str, method: MergeMethod, head_oid: &str) -> (&'static str, Value) {
    (
        "mutation($id: ID!, $method: PullRequestMergeMethod!, $head: GitObjectID) {
  mergePullRequest(input: {pullRequestId: $id, mergeMethod: $method, expectedHeadOid: $head}) {
    pullRequest { state }
  }
}",
        json!({ "id": id, "method": method.api(), "head": head_oid }),
    )
}

/// Deletes a branch on GitHub by its node id (the head branch after a merge).
pub async fn delete_branch(
    client: Arc<dyn HttpClient>,
    repo: GitHubRepo,
    token: String,
    ref_id: String,
) -> Result<(), FetchError> {
    let value = graphql(
        &client,
        &repo,
        &token,
        "mutation($id: ID!) { deleteRef(input: {refId: $id}) { clientMutationId } }",
        json!({ "id": ref_id }),
    )
    .await?;
    mutated(&value, "deleteRef")
}

/// Adds a comment to the conversation of pull request `id`.
pub async fn comment(
    client: Arc<dyn HttpClient>,
    repo: GitHubRepo,
    token: String,
    id: String,
    body: String,
) -> Result<(), FetchError> {
    let value = graphql(
        &client,
        &repo,
        &token,
        "mutation($id: ID!, $body: String!) {
  addComment(input: {subjectId: $id, body: $body}) { clientMutationId }
}",
        json!({ "id": id, "body": body }),
    )
    .await?;
    mutated(&value, "addComment")
}

/// Submits a review of pull request `id`: approval, a request for changes,
/// or a comment, with `body`.
pub async fn review(
    client: Arc<dyn HttpClient>,
    repo: GitHubRepo,
    token: String,
    id: String,
    event: ReviewEvent,
    body: String,
) -> Result<(), FetchError> {
    let (query, variables) = review_request(&id, event, &body);
    let value = graphql(&client, &repo, &token, query, variables).await?;
    mutated(&value, "addPullRequestReview")
}

fn review_request(id: &str, event: ReviewEvent, body: &str) -> (&'static str, Value) {
    (
        "mutation($id: ID!, $event: PullRequestReviewEvent!, $body: String) {
  addPullRequestReview(input: {pullRequestId: $id, event: $event, body: $body}) { clientMutationId }
}",
        json!({
            "id": id,
            "event": event.api(),
            // an approval without words sends none
            "body": (!body.trim().is_empty()).then_some(body),
        }),
    )
}

/// Lines a new review thread is on, as the diff gives them: the line it
/// hangs under (`line`, `side`) and, for several, where they start.
#[derive(Clone, Debug, PartialEq)]
pub struct ThreadLines {
    pub path: String,
    pub side: Side,
    pub line: u64,
    pub start: Option<(Side, u64)>,
}

/// Where a new line comment goes, as GitHub's buttons put it.
#[derive(Clone, Debug, PartialEq)]
pub enum ThreadTarget {
    /// "Add single comment": a review of that one comment, submitted.
    Single,
    /// "Start a review": a review kept pending with it.
    StartReview,
    /// "Add review comment": into the viewer's pending review.
    Pending(String),
}

fn side_api(side: Side) -> &'static str {
    match side {
        Side::Left => "LEFT",
        Side::Right => "RIGHT",
    }
}

/// The thread's fields as GitHub's inputs name them.
fn thread_fields(lines: &ThreadLines, body: &str) -> Value {
    let mut fields = json!({
        "path": lines.path,
        "line": lines.line,
        "side": side_api(lines.side),
        "body": body,
    });
    if let Some((side, line)) = lines.start {
        fields["startLine"] = json!(line);
        fields["startSide"] = json!(side_api(side));
    }
    fields
}

/// A comment on lines of the diff, and where it goes.
#[derive(Clone, Debug)]
pub struct LineComment {
    pub lines: ThreadLines,
    pub body: String,
    pub target: ThreadTarget,
}

/// Puts `comment` on pull request `id`. A new review is made on `head_oid`,
/// the commit whose diff the lines are from.
pub async fn comment_on_lines(
    client: Arc<dyn HttpClient>,
    repo: GitHubRepo,
    token: String,
    id: String,
    head_oid: String,
    comment: LineComment,
) -> Result<(), FetchError> {
    let LineComment {
        lines,
        body,
        target,
    } = comment;
    let (query, variables, field) = line_comment_request(&id, &head_oid, &lines, &body, &target);
    let value = graphql(&client, &repo, &token, query, variables).await?;
    mutated(&value, field)
}

fn line_comment_request(
    id: &str,
    head_oid: &str,
    lines: &ThreadLines,
    body: &str,
    target: &ThreadTarget,
) -> (&'static str, Value, &'static str) {
    let thread = thread_fields(lines, body);
    match target {
        ThreadTarget::Pending(review) => {
            let mut input = thread;
            input["pullRequestReviewId"] = json!(review);
            (
                "mutation($input: AddPullRequestReviewThreadInput!) {
  addPullRequestReviewThread(input: $input) { clientMutationId }
}",
                json!({ "input": input }),
                "addPullRequestReviewThread",
            )
        }
        ThreadTarget::Single | ThreadTarget::StartReview => {
            let mut input = json!({
                "pullRequestId": id,
                "commitOID": head_oid,
                "threads": [thread],
            });
            // without an event the review stays pending
            if *target == ThreadTarget::Single {
                input["event"] = json!("COMMENT");
            }
            (
                "mutation($input: AddPullRequestReviewInput!) {
  addPullRequestReview(input: $input) { clientMutationId }
}",
                json!({ "input": input }),
                "addPullRequestReview",
            )
        }
    }
}

/// Answers thread `thread`, into `pending` (the viewer's review in progress)
/// when there is one, as GitHub's own reply does.
pub async fn reply(
    client: Arc<dyn HttpClient>,
    repo: GitHubRepo,
    token: String,
    thread: String,
    body: String,
    pending: Option<String>,
) -> Result<(), FetchError> {
    let mut input = json!({ "pullRequestReviewThreadId": thread, "body": body });
    if let Some(review) = pending {
        input["pullRequestReviewId"] = json!(review);
    }
    let value = graphql(
        &client,
        &repo,
        &token,
        "mutation($input: AddPullRequestReviewThreadReplyInput!) {
  addPullRequestReviewThreadReply(input: $input) { clientMutationId }
}",
        json!({ "input": input }),
    )
    .await?;
    mutated(&value, "addPullRequestReviewThreadReply")
}

/// Resolves thread `thread`, or opens it again.
pub async fn resolve(
    client: Arc<dyn HttpClient>,
    repo: GitHubRepo,
    token: String,
    thread: String,
    resolved: bool,
) -> Result<(), FetchError> {
    let (query, field) = if resolved {
        (
            "mutation($id: ID!) { resolveReviewThread(input: {threadId: $id}) { clientMutationId } }",
            "resolveReviewThread",
        )
    } else {
        (
            "mutation($id: ID!) { unresolveReviewThread(input: {threadId: $id}) { clientMutationId } }",
            "unresolveReviewThread",
        )
    };
    let value = graphql(&client, &repo, &token, query, json!({ "id": thread })).await?;
    mutated(&value, field)
}

/// Submits the viewer's pending review `review`, its line comments with it.
pub async fn submit_review(
    client: Arc<dyn HttpClient>,
    repo: GitHubRepo,
    token: String,
    review: String,
    event: ReviewEvent,
    body: String,
) -> Result<(), FetchError> {
    let mut input = json!({ "pullRequestReviewId": review, "event": event.api() });
    if !body.trim().is_empty() {
        input["body"] = json!(body);
    }
    let value = graphql(
        &client,
        &repo,
        &token,
        "mutation($input: SubmitPullRequestReviewInput!) {
  submitPullRequestReview(input: $input) { clientMutationId }
}",
        json!({ "input": input }),
    )
    .await?;
    mutated(&value, "submitPullRequestReview")
}

/// Drops the viewer's pending review `review` and its line comments.
pub async fn discard_review(
    client: Arc<dyn HttpClient>,
    repo: GitHubRepo,
    token: String,
    review: String,
) -> Result<(), FetchError> {
    let value = graphql(
        &client,
        &repo,
        &token,
        "mutation($id: ID!) { deletePullRequestReview(input: {pullRequestReviewId: $id}) { clientMutationId } }",
        json!({ "id": review }),
    )
    .await?;
    mutated(&value, "deletePullRequestReview")
}

/// Reads a mutation's answer: GitHub answers a refusal (a conflict, no
/// permission, a moved head) with the field null and the reason in `errors`.
fn mutated(value: &Value, field: &str) -> Result<(), FetchError> {
    let node = &value["data"][field];
    if node.is_null() {
        let message = value["errors"][0]["message"]
            .as_str()
            .unwrap_or("GitHub did not do it")
            .to_owned();
        return Err(anyhow::anyhow!(message).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pull_request_reads_like_its_page() {
        let value: Value = serde_json::from_str(
            r###"{ "data": { "repository": { "pullRequest": {
            "number": 123, "title": "fix: lists", "url": "https://github.com/o/r/pull/123",
            "body": "## Summary\n- one", "state": "OPEN", "isDraft": false,
            "createdAt": "2026-11-01T00:00:00Z",
            "author": { "login": "van", "avatarUrl": "https://a/van" },
            "headRefName": "van/qa", "baseRefName": "qa/2.0.0",
            "headRefOid": "aa",
            "additions": 10, "deletions": 2, "changedFiles": 3,
            "reviewDecision": "REVIEW_REQUIRED",
            "labels": { "nodes": [{ "name": "bug", "color": "d73a4a" }] },
            "assignees": { "nodes": [] },
            "reviewRequests": { "nodes": [
                { "requestedReviewer": { "login": "ray", "avatarUrl": "https://a/ray" } },
                { "requestedReviewer": { "name": "player-team" } }
            ] },
            "latestReviews": { "nodes": [
                { "state": "APPROVED", "author": { "login": "ian", "avatarUrl": null } },
                { "state": "COMMENTED", "author": { "login": "ray", "avatarUrl": "https://a/ray" } }
            ] },
            "commits": { "nodes": [{ "commit": { "statusCheckRollup": { "contexts": { "totalCount": 70, "nodes": [
                { "__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS" },
                { "__typename": "CheckRun", "name": "test", "status": "IN_PROGRESS", "conclusion": null },
                { "__typename": "StatusContext", "context": "lint", "state": "FAILURE" }
            ] } } } }] },
            "timelineItems": { "totalCount": 250, "nodes": [
                { "__typename": "PullRequestCommit", "commit": { "oid": "aa",
                  "messageHeadline": "fix it", "committedDate": "2026-11-01T01:00:00Z",
                  "author": { "name": "Van", "user": null } } },
                { "__typename": "IssueComment", "author": null, "body": "hi",
                  "createdAt": "2026-11-01T02:00:00Z" },
                { "__typename": "PullRequestReview", "author": { "login": "ian", "avatarUrl": null },
                  "body": "", "state": "COMMENTED", "createdAt": "2026-11-01T04:00:00Z",
                  "comments": { "totalCount": 40, "nodes": [
                    { "id": "C1", "path": "src/a.rs", "line": 11, "originalLine": 9, "outdated": false,
                      "body": "here?", "diffHunk": "@@ -1 +1 @@", "replyTo": null },
                    { "id": "C2", "path": "src/b.rs", "line": null, "originalLine": 3, "outdated": true,
                      "body": "gone", "diffHunk": "", "replyTo": { "id": "C0" } }
                  ] } },
                { "__typename": "MergedEvent", "actor": { "login": "ian", "avatarUrl": null },
                  "createdAt": "2026-11-02T00:00:00Z" },
                { "__typename": "ClosedEvent", "actor": { "login": "ian", "avatarUrl": null },
                  "createdAt": "2026-11-02T00:00:00Z" }
            ] },
            "reviewThreads": { "totalCount": 120, "nodes": [
                { "path": "src/a.rs", "line": 7, "diffSide": "RIGHT", "isResolved": false,
                  "comments": { "totalCount": 60, "nodes": [{ "id": "C1", "author": { "login": "ray", "avatarUrl": null },
                    "body": "why?", "createdAt": "2026-11-01T03:00:00Z" }] } },
                { "path": "src/b.rs", "line": null, "diffSide": "LEFT", "isResolved": true,
                  "comments": { "nodes": [] } }
            ] }
        } } } }"###,
        )
        .unwrap();
        let pr = parse_detail(&value).unwrap();
        assert_eq!(pr.number, 123);
        assert_eq!(pr.state, PullState::Open);
        assert_eq!(pr.labels[0].name, "bug");
        // ray reviewed and was asked again: requested, once
        let ray: Vec<_> = pr
            .reviewers
            .iter()
            .filter(|r| r.who.login == "ray")
            .collect();
        assert_eq!(ray.len(), 1);
        assert_eq!(ray[0].state, None);
        assert!(
            pr.reviewers
                .iter()
                .any(|r| r.who.login == "ian" && r.state == Some(ReviewState::Approved))
        );
        assert!(pr.reviewers.iter().any(|r| r.who.login == "player-team"));
        assert_eq!(
            pr.checks.iter().map(|c| c.state).collect::<Vec<_>>(),
            [Checks::Passing, Checks::Running, Checks::Failing]
        );
        // the merge's own closing is left out, as GitHub's page does
        assert_eq!(pr.timeline.len(), 4);
        assert_eq!(pr.merged_by, None);
        assert!(
            matches!(&pr.timeline[1], TimelineItem::Comment { author, .. } if author.login == "ghost")
        );
        assert!(
            matches!(&pr.timeline[0], TimelineItem::Commit { author, .. } if author.login == "Van")
        );
        // a review with no body but line comments: the comments come with it,
        // an outdated one at the line it was left on
        let TimelineItem::Review {
            body,
            comments,
            comments_total,
            ..
        } = &pr.timeline[2]
        else {
            panic!("a review: {:?}", pr.timeline[2]);
        };
        assert!(body.is_empty());
        assert_eq!(
            comments
                .iter()
                .map(|c| (c.path.as_str(), c.line, c.outdated, c.reply))
                .collect::<Vec<_>>(),
            [
                ("src/a.rs", Some(11), false, false),
                ("src/b.rs", Some(3), true, true)
            ]
        );
        // the thread the first comment started
        assert_eq!(pr.threads[0].root, comments[0].id);
        assert_eq!(pr.threads[1].root, "");
        assert_eq!(*comments_total, 40);
        assert_eq!(pr.threads[0].line, Some(7));
        // what GitHub only counts: the view says it is there
        assert_eq!(
            (pr.timeline_total, pr.threads_total, pr.checks_total),
            (250, 120, 70)
        );
        assert_eq!(pr.threads[0].comments_total, 60);
        // a connection without a count is as long as what came
        assert_eq!(pr.threads[1].comments_total, 0);
        assert_eq!(pr.threads[1].side, Side::Left);
    }

    fn merge_detail(repository: Value, pr: Value) -> PullDetail {
        let mut pr = pr;
        pr["number"] = json!(1);
        let mut repository = repository;
        repository["pullRequest"] = pr;
        parse_detail(&json!({ "data": {
            "viewer": { "login": "van", "avatarUrl": "https://a/van" },
            "repository": repository
        } }))
        .unwrap()
    }

    #[test]
    fn the_merge_box_reads_the_repository_and_the_pull_request() {
        let detail = merge_detail(
            json!({ "viewerPermission": "WRITE", "mergeCommitAllowed": false,
                    "squashMergeAllowed": true, "rebaseMergeAllowed": true,
                    "deleteBranchOnMerge": false }),
            json!({ "id": "PR_1", "state": "OPEN", "isDraft": false,
                    "mergeable": "MERGEABLE", "mergeStateStatus": "UNSTABLE",
                    "viewerDidAuthor": true, "isCrossRepository": false,
                    "headRef": { "id": "REF_1" } }),
        );
        assert_eq!(detail.id, "PR_1");
        assert_eq!(detail.viewer.login, "van");
        assert!(detail.viewer_is_author);
        let merge = detail.merge;
        assert_eq!(merge.methods, [MergeMethod::Squash, MergeMethod::Rebase]);
        assert_eq!(merge.state, Mergeability::Unstable);
        assert!(merge.state.allows_merge());
        assert!(merge.can_merge);
        assert!(!merge.deletes_branch);
        assert_eq!(merge.head_ref_id.as_deref(), Some("REF_1"));
    }

    #[test]
    fn what_holds_a_merge_back() {
        let state = |pr: Value| {
            merge_detail(json!({ "viewerPermission": "READ" }), pr)
                .merge
                .state
        };
        // a conflict wins over what the status says
        assert_eq!(
            state(
                json!({ "state": "OPEN", "mergeable": "CONFLICTING", "mergeStateStatus": "BLOCKED" })
            ),
            Mergeability::Conflicting
        );
        assert_eq!(
            state(json!({ "state": "OPEN", "isDraft": true, "mergeStateStatus": "CLEAN" })),
            Mergeability::Draft
        );
        assert_eq!(
            state(json!({ "state": "OPEN", "mergeStateStatus": "BEHIND" })),
            Mergeability::Behind
        );
        assert_eq!(state(json!({ "state": "OPEN" })), Mergeability::Unknown);
        assert!(!Mergeability::Blocked.allows_merge());
        // GitHub says whether being behind holds it back
        assert!(Mergeability::Behind.allows_merge());
        // a permission left out (a custom role) is let try
        assert!(
            merge_detail(json!({}), json!({ "state": "OPEN" }))
                .merge
                .can_merge
        );
        // a fork's branch is not this repository's to delete; read access
        // does not merge
        let fork = merge_detail(
            json!({ "viewerPermission": "READ" }),
            json!({ "state": "OPEN", "isCrossRepository": true, "headRef": { "id": "REF_2" } }),
        );
        assert_eq!(fork.merge.head_ref_id, None);
        assert!(!fork.merge.can_merge);
    }

    #[test]
    fn merges_and_reviews_ask_github_as_it_wants() {
        let (query, variables) = merge_request("PR_1", MergeMethod::Squash, "abc");
        assert!(query.contains("mergePullRequest"));
        assert_eq!(
            variables,
            json!({ "id": "PR_1", "method": "SQUASH", "head": "abc" })
        );
        let (_, approve) = review_request("PR_1", ReviewEvent::Approve, "  ");
        assert_eq!(approve["body"], Value::Null);
        assert_eq!(approve["event"], "APPROVE");
        let (_, changes) = review_request("PR_1", ReviewEvent::RequestChanges, "fix it");
        assert_eq!(changes["body"], "fix it");
        assert!(ReviewEvent::Comment.needs_body() && !ReviewEvent::Approve.needs_body());
    }

    #[test]
    fn line_comments_ask_github_as_it_wants() {
        let lines = ThreadLines {
            path: "src/a.rs".into(),
            side: Side::Right,
            line: 7,
            start: Some((Side::Left, 5)),
        };
        // a single comment is a submitted review on the head shown
        let (query, single, field) =
            line_comment_request("PR_1", "abc", &lines, "why?", &ThreadTarget::Single);
        assert!(query.contains("addPullRequestReview(") && field == "addPullRequestReview");
        assert_eq!(single["input"]["event"], "COMMENT");
        assert_eq!(single["input"]["commitOID"], "abc");
        assert_eq!(
            single["input"]["threads"][0],
            json!({ "path": "src/a.rs", "line": 7, "side": "RIGHT", "body": "why?",
                    "startLine": 5, "startSide": "LEFT" })
        );
        // a started review has no event: GitHub keeps it pending
        let (_, started, _) =
            line_comment_request("PR_1", "abc", &lines, "why?", &ThreadTarget::StartReview);
        assert!(started["input"].get("event").is_none());
        // into a pending review, one line
        let one = ThreadLines {
            start: None,
            ..lines
        };
        let (query, pending, field) = line_comment_request(
            "PR_1",
            "abc",
            &one,
            "and this",
            &ThreadTarget::Pending("PRR_1".into()),
        );
        assert!(
            query.contains("addPullRequestReviewThread") && field == "addPullRequestReviewThread"
        );
        assert_eq!(pending["input"]["pullRequestReviewId"], "PRR_1");
        assert!(pending["input"].get("startLine").is_none());
    }

    #[test]
    fn threads_and_the_pending_review_are_read() {
        let value = json!({ "data": {
            "viewer": { "login": "van" },
            "repository": { "pullRequest": {
                "number": 1, "state": "OPEN",
                "reviewThreads": { "nodes": [{
                    "id": "T_1", "path": "a.rs", "line": 3, "diffSide": "RIGHT",
                    "startLine": 1, "startDiffSide": "LEFT",
                    "isResolved": false, "viewerCanReply": true, "viewerCanResolve": true,
                    "viewerCanUnresolve": false,
                    "comments": { "nodes": [{ "author": { "login": "van" }, "body": "x",
                        "createdAt": "2026-11-01T00:00:00Z", "state": "PENDING" }] }
                }] },
                "pendingReviews": { "nodes": [
                    { "id": "PRR_2", "author": { "login": "ray" }, "comments": { "totalCount": 9 } },
                    { "id": "PRR_1", "author": { "login": "van" }, "comments": { "totalCount": 1 },
                      "commit": { "oid": "abc" } }
                ] }
            } }
        } });
        let detail = parse_detail(&value).unwrap();
        let thread = &detail.threads[0];
        assert_eq!(thread.id, "T_1");
        assert_eq!(thread.start, Some((Side::Left, 1)));
        assert!(thread.pending && thread.can_reply && thread.can_resolve && !thread.can_unresolve);
        // only the viewer's pending review is theirs to finish
        assert_eq!(
            detail.pending_review,
            Some(PendingReview {
                id: "PRR_1".into(),
                comments: 1,
                commit: "abc".into()
            })
        );
    }

    #[test]
    fn a_refusal_is_github_s_reason() {
        let refused = json!({ "data": { "mergePullRequest": null },
            "errors": [{ "message": "Pull Request is not mergeable" }] });
        match mutated(&refused, "mergePullRequest") {
            Err(FetchError::Other(err)) => {
                assert_eq!(err.to_string(), "Pull Request is not mergeable")
            }
            _ => panic!("a refusal is an error"),
        }
        let done = json!({ "data": { "addComment": { "clientMutationId": null } } });
        assert!(mutated(&done, "addComment").is_ok());
    }

    #[test]
    fn a_field_the_token_cannot_read_leaves_the_rest() {
        // GitHub nulls the checks and says why; the page still loads
        let partial = json!({
            "data": { "repository": { "pullRequest": {
                "number": 7, "title": "T", "state": "OPEN",
                "commits": { "nodes": [ { "commit": { "statusCheckRollup": null } } ] }
            } } },
            "errors": [ { "message": "Resource not accessible by integration" } ]
        });
        let detail = parse_detail(&partial).expect("the rest of the page");
        assert_eq!((detail.number, detail.title.as_str()), (7, "T"));
        assert!(detail.checks.is_empty());
    }

    #[test]
    fn missing_pull_requests_and_errors_are_errors() {
        let error = json!({ "errors": [{ "message": "Could not resolve" }] });
        assert!(parse_detail(&error).is_err());
        let gone = json!({ "data": { "repository": { "pullRequest": null } } });
        assert!(parse_detail(&gone).is_err());
    }

    #[test]
    fn commit_avatars_are_asked_by_alias() {
        let batch = vec![
            ("Van@Example.com".to_owned(), "abc123".to_owned()),
            ("ray@example.com".to_owned(), "not hex!".to_owned()),
            ("ian@example.com".to_owned(), "def456".to_owned()),
        ];
        let query = avatar_query(&batch);
        assert!(query.contains("c0: object(oid: \"abc123\")"));
        assert!(!query.contains("not hex"), "only hex ids reach the query");
        let value = json!({ "data": { "repository": {
            "c0": { "author": { "email": "Van@Example.com", "avatarUrl": "https://a/van" } },
            "c2": null
        } } });
        let avatars = parse_avatars(&value, &batch).unwrap();
        // no repository: the batch fails, to be asked again
        let hidden = json!({ "data": { "repository": null } });
        assert!(parse_avatars(&hidden, &batch).is_err());
        assert_eq!(
            avatars.get("van@example.com").map(String::as_str),
            Some("https://a/van")
        );
        assert_eq!(avatars.len(), 1, "commits GitHub does not have are skipped");
    }
}
