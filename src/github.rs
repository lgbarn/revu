//! GitHub's side of `forge.rs`: pull requests, through the user's `gh`.

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::comments::Comment;
use crate::diff::DiffModel;
use crate::forge::{items, remote_host, url_part, Forge, Repo, Verdict, Version};
use crate::overview::{Check, Outcome, Overview, Remark, Thread};
use crate::requests::{Request, LIST_LIMIT};

fn gh(repo: Option<&Repo>, args: &[&str], input: &str) -> Result<String> {
    Forge::GitHub.run(repo, args, input)
}

/// The number of the current branch's pull request.
pub fn current_number() -> Result<u64> {
    let text = gh(None, &["pr", "view", "--json", "number"], "")?;
    let value: Value = serde_json::from_str(&text).context("`gh pr view` printed no JSON")?;
    value["number"]
        .as_u64()
        .context("`gh pr view` printed no pull request number")
}

/// The open pull requests of this repository, those that changed last first.
pub fn open_requests() -> Result<Vec<Request>> {
    let fields = "number,title,author,isDraft,updatedAt,url";
    let search = "sort:updated-desc";
    let limit = LIST_LIMIT.to_string();
    let args = ["pr", "list", "--limit", &limit, "--search", search];
    let text = gh(None, &[&args[..], &["--json", fields]].concat(), "")?;
    let found = items(&text).context("`gh pr list` printed no JSON")?;
    let request = |item: &Value| {
        Request::new(
            item["url"].as_str()?,
            item["title"].as_str(),
            item["author"]["login"].as_str(),
            item["isDraft"] == true,
            item["updatedAt"].as_str(),
        )
    };
    Ok(found.iter().filter_map(request).collect())
}

/// The pull requests in any repository that wait for this user's review, or for
/// that of a team of theirs. A finished review takes one off this list.
/// <https://docs.github.com/en/rest/search/search#search-issues-and-pull-requests>
pub fn waiting_requests() -> Result<Vec<Request>> {
    // Without this, `gh api` asks github.com. The remote's name for the host may
    // be an alias from the user's SSH config, so `gh` has to say what it is.
    let elsewhere = remote_host().filter(|host| host != "github.com");
    let host = elsewhere.and_then(|_| {
        let text = gh(None, &["repo", "view", "--json", "url"], "").ok()?;
        let url = serde_json::from_str::<Value>(&text).ok()?;
        let (_, rest) = url["url"].as_str()?.split_once("://")?;
        Some(rest.split('/').next()?.to_string())
    });
    let limit = format!("per_page={LIST_LIMIT}");
    let query = "q=is:open is:pr archived:false review-requested:@me";
    let mut args = vec!["api", "--method", "GET", "search/issues", "-f", query];
    args.extend(["-f", "sort=updated", "-f", &limit]);
    if let Some(host) = &host {
        args.extend(["--hostname", host]);
    }
    let found: Value = serde_json::from_str(&gh(None, &args, "")?)
        .context("GitHub did not answer the search with JSON")?;
    let request = |item: &Value| {
        Request::new(
            item["html_url"].as_str()?,
            item["title"].as_str(),
            item["user"]["login"].as_str(),
            item["draft"] == true,
            item["updated_at"].as_str(),
        )
    };
    Ok(list(&found["items"]).filter_map(request).collect())
}

pub fn version(repo: Option<&Repo>, number: u64) -> Result<Version> {
    let number = number.to_string();
    let text = gh(repo, &["pr", "view", &number, "--json", "headRefOid"], "")?;
    let value: Value = serde_json::from_str(&text).context("`gh pr view` printed no JSON")?;
    let head = value["headRefOid"].as_str();
    Ok(Version {
        head: head.context("`gh pr view` printed no commit")?.to_string(),
        gitlab: None,
    })
}

pub fn diff(repo: Option<&Repo>, number: u64) -> Result<String> {
    gh(repo, &["pr", "diff", &number.to_string()], "")
}

/// `gh pr view` leaves out the threads on lines.
/// <https://docs.github.com/en/graphql/reference/objects#pullrequestreviewthread>
const THREADS: &str = "query($owner: String!, $name: String!, $number: Int!, $endCursor: String) {
  repository(owner: $owner, name: $name) { pullRequest(number: $number) {
    reviewThreads(first: 50, after: $endCursor) {
      pageInfo { hasNextPage endCursor }
      nodes { isResolved isOutdated path line originalLine diffSide
        comments(first: 50) { nodes { author { login } body } } }
    }
  } }
}";

pub fn overview(repo: Option<&Repo>, number: u64, label: String) -> Result<Overview> {
    let id = number.to_string();
    let view = |fields: &str| gh(repo, &["pr", "view", &id, "--json", fields], "");
    let number = format!("number={id}");
    let query = format!("query={THREADS}");
    let (about, checks, threads) = std::thread::scope(|scope| {
        // On its own, because a token may lack the right to read checks.
        let checks = scope.spawn(|| view("statusCheckRollup"));
        let threads = scope.spawn(|| {
            let args = ["api", "graphql", "--paginate", "-F", "owner={owner}"];
            let more = ["-F", "name={repo}", "-F", &number, "-f", &query];
            gh(repo, &[&args[..], &more[..]].concat(), "")
        });
        let about =
            view("title,body,author,state,isDraft,baseRefName,headRefName,comments,reviews");
        (about, checks.join(), threads.join())
    });
    let about: Value = serde_json::from_str(&about?).context("`gh pr view` printed no JSON")?;
    let mut overview = Overview::new(label);
    let state = match about["isDraft"].as_bool() {
        Some(true) if about["state"] == "OPEN" => "draft",
        _ => about["state"].as_str().unwrap_or("unknown"),
    };
    overview.describe(
        about["title"].as_str(),
        state,
        about["author"]["login"].as_str(),
        [&about["headRefName"], &about["baseRefName"]].map(Value::as_str),
        about["body"].as_str(),
    );
    overview.remarks = remarks(&about);
    match checks.ok().and_then(Result::ok).as_deref().map(items) {
        Some(Ok(found)) => overview.checks = found.iter().flat_map(rollup).collect(),
        _ => overview.note("its checks did not load"),
    }
    match threads.ok().and_then(Result::ok).as_deref().map(items) {
        Some(Ok(pages)) => overview.threads = pages.iter().flat_map(line_threads).collect(),
        _ => overview.note("its comments on lines did not load"),
    }
    Ok(overview)
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// The comments and reviews, oldest first. A review that only holds comments on
/// lines says nothing here.
fn remarks(about: &Value) -> Vec<Remark> {
    let comments = list(&about["comments"])
        .filter(|comment| comment["isMinimized"] != true)
        .map(|comment| (&comment["createdAt"], "", comment));
    let reviews = list(&about["reviews"]).map(|review| {
        // Anyone can review a public repository.
        let association = review["authorAssociation"].as_str();
        let insider = matches!(association, Some("OWNER" | "MEMBER" | "COLLABORATOR"));
        let action = match (review["state"].as_str(), insider) {
            (Some("APPROVED"), true) => "approved",
            (Some("APPROVED"), false) => "(not a collaborator) approved",
            (Some("CHANGES_REQUESTED"), true) => "requested changes",
            (Some("CHANGES_REQUESTED"), false) => "(not a collaborator) requested changes",
            _ => "",
        };
        (&review["submittedAt"], action, review)
    });
    let mut all: Vec<_> = comments
        .chain(reviews)
        .filter(|(_, action, said)| !action.is_empty() || said["body"] != "")
        .collect();
    all.sort_by_key(|(at, ..)| at.as_str().unwrap_or_default());
    all.iter()
        .map(|(_, action, said)| {
            let author = said["author"]["login"].as_str();
            Remark::new(author, action, said["body"].as_str().unwrap_or_default())
        })
        .collect()
}

fn rollup(view: &Value) -> Vec<Check> {
    let check = |check: &Value| {
        let text = |name: &str| check[name].as_str().unwrap_or_default();
        // An app's check run, or the older commit status, which has one state.
        let state = match text("status") {
            "" => text("state"),
            "COMPLETED" => text("conclusion"),
            _ => "PENDING",
        };
        let outcome = match state {
            "SUCCESS" => Outcome::Passed,
            "PENDING" | "EXPECTED" => Outcome::Running,
            "NEUTRAL" | "SKIPPED" | "STALE" => Outcome::Neutral,
            _ => Outcome::Failed,
        };
        let name = format!("{}{}", text("name"), text("context"));
        match text("workflowName") {
            "" => Check::new(&name, outcome),
            workflow => Check::new(&format!("{workflow} / {name}"), outcome),
        }
    };
    list(&view["statusCheckRollup"]).map(check).collect()
}

fn line_threads(page: &Value) -> Vec<Thread> {
    let threads = &page["data"]["repository"]["pullRequest"]["reviewThreads"]["nodes"];
    let thread = |thread: &Value| {
        let remark = |comment: &Value| {
            let author = comment["author"]["login"].as_str();
            Remark::new(author, "", comment["body"].as_str().unwrap_or_default())
        };
        let line = thread["line"].as_u64();
        Some(Thread {
            path: thread["path"].as_str()?.to_string(),
            line: line
                .or(thread["originalLine"].as_u64())
                .map(|line| line as usize),
            removed: thread["diffSide"] == "LEFT",
            outdated: thread["isOutdated"] == true,
            resolved: thread["isResolved"] == true,
            remarks: list(&thread["comments"]["nodes"]).map(remark).collect(),
            pos: None,
        })
    };
    list(threads).filter_map(thread).collect()
}

/// <https://docs.github.com/en/rest/repos/contents#get-repository-content>
pub fn file(repo: Option<&Repo>, commit: &str, path: &str) -> Result<String> {
    let path: Vec<String> = path.split('/').map(url_part).collect();
    let (path, commit) = (path.join("/"), url_part(commit));
    let path = format!("repos/{{owner}}/{{repo}}/contents/{path}?ref={commit}");
    let raw = "Accept: application/vnd.github.raw+json";
    gh(repo, &["api", "--header", raw, &path], "")
}

fn event(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Comment => "COMMENT",
        Verdict::Approve => "APPROVE",
        Verdict::RequestChanges => "REQUEST_CHANGES",
    }
}

/// The words of a comment, and its suggestion as a block that GitHub puts a button
/// on. It replaces the lines that the comment covers.
fn body_of(comment: &Comment, model: &DiffModel) -> String {
    let suggested = comment.suggested(model, |_| Some("suggestion".to_string()));
    let parts = [Some(comment.own_text()), suggested];
    let parts = parts.into_iter().flatten().filter(|part| !part.is_empty());
    parts.collect::<Vec<_>>().join("\n\n")
}

/// The review as GitHub's "create a review" call takes it.
/// <https://docs.github.com/en/rest/pulls/reviews#create-a-review-for-a-pull-request>
fn payload(verdict: Verdict, head: Option<&str>, comments: &[Comment], model: &DiffModel) -> Value {
    let mut inline = Vec::new();
    let mut body = Vec::new();
    for comment in comments {
        // GitHub refuses comments on lines that its own diff does not have.
        let placed = !comment.outdated && comment.is_in_diff(model);
        let place = comment.anchor.as_ref().filter(|_| placed);
        let Some((anchor, line)) = place.and_then(|a| Some((a, a.number()?))) else {
            // No line to hang it on: the whole change, or a line that is gone.
            body.push(match comment.anchor {
                None => comment.own_text(),
                Some(_) => comment.export(),
            });
            continue;
        };
        let side = |removed| if removed { "LEFT" } else { "RIGHT" };
        let mut entry = json!({
            "path": anchor.path(),
            "line": line,
            "side": side(anchor.is_removed()),
            "body": body_of(comment, model),
        });
        let start = comment.start.as_ref();
        if let Some((start, first)) = start.and_then(|s| Some((s, s.number()?))) {
            entry["start_line"] = json!(first);
            entry["start_side"] = json!(side(start.is_removed()));
        }
        inline.push(entry);
    }
    if body.is_empty() && verdict == Verdict::RequestChanges {
        // GitHub refuses a request for changes without a summary.
        body.push("See the comments on the changes.".to_string());
    }
    let mut review = json!({
        "event": event(verdict),
        "body": body.join("\n\n"),
        "comments": inline,
    });
    if let Some(head) = head {
        review["commit_id"] = json!(head);
    }
    review
}

pub fn submit(
    repo: Option<&Repo>,
    number: u64,
    version: Option<&Version>,
    verdict: Verdict,
    comments: &[Comment],
    model: &DiffModel,
) -> Result<()> {
    let path = format!("repos/{{owner}}/{{repo}}/pulls/{number}/reviews");
    let head = version.map(|version| version.head.as_str());
    let review = payload(verdict, head, comments, model).to_string();
    gh(
        repo,
        &["api", "--method", "POST", &path, "--input", "-"],
        &review,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comments::{LinePos, Suggestion};
    use crate::diff::parse_unified_diff;

    const DIFF: &str = "\
diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -10,3 +10,4 @@
 fn one() {
-    old();
+    new();
+    extra();
 }
";

    fn comment(start: Option<usize>, line: usize, text: &str) -> Comment {
        let pos = |line| LinePos {
            file: 0,
            hunk: 0,
            line,
        };
        let mut comment = Comment::new(1, false, text.to_string());
        comment.attach(&parse_unified_diff(DIFF), start.map(pos), pos(line));
        comment
    }

    #[test]
    fn comments_land_on_their_lines_and_sides() {
        let whole = Comment::new(2, false, "Split this.".into());
        let mut gone = comment(None, 3, "Gone?");
        gone.outdated = true;
        let comments = [
            comment(None, 1, "Why?"),
            comment(Some(1), 3, "All"),
            whole,
            gone,
        ];
        let review = payload(
            Verdict::Comment,
            Some("abc"),
            &comments,
            &parse_unified_diff(DIFF),
        );
        assert_eq!(review["event"], "COMMENT");
        assert_eq!(review["commit_id"], "abc");
        assert_eq!(
            review["comments"],
            json!([
                {"path": "a.rs", "line": 11, "side": "LEFT", "body": "Why?"},
                {"path": "a.rs", "line": 12, "side": "RIGHT", "body": "All",
                 "start_line": 11, "start_side": "LEFT"},
            ])
        );
        let body = review["body"].as_str().unwrap();
        assert!(
            body.starts_with("Split this.\n\na.rs:12 (no longer"),
            "{body}"
        );
    }

    #[test]
    fn checks_count_as_github_counts_them() {
        let view = json!({"statusCheckRollup": [
            {"name": "mac", "workflowName": "CI", "status": "COMPLETED", "conclusion": "FAILURE"},
            {"name": "lint", "workflowName": "", "status": "IN_PROGRESS", "conclusion": ""},
            {"name": "old", "status": "COMPLETED", "conclusion": "SKIPPED"},
            {"context": "ci/other", "state": "SUCCESS"},
        ]});
        assert_eq!(
            rollup(&view),
            [
                Check::new("CI / mac", Outcome::Failed),
                Check::new("lint", Outcome::Running),
                Check::new("old", Outcome::Neutral),
                Check::new("ci/other", Outcome::Passed),
            ]
        );
    }

    #[test]
    fn comments_and_reviews_read_in_order() {
        let about = json!({
            "comments": [
                {"author": {"login": "eve"}, "body": "Later", "createdAt": "2026-01-03T00:00:00Z"},
                {"author": {"login": "spam"}, "body": "Buy", "isMinimized": true},
            ],
            "reviews": [
                {"author": {"login": "dana"}, "body": "", "state": "APPROVED",
                 "authorAssociation": "MEMBER",
                 "submittedAt": "2026-01-02T00:00:00Z"},
                {"author": {"login": "dana"}, "body": "", "state": "COMMENTED",
                 "submittedAt": "2026-01-01T00:00:00Z"},
                {"author": {"login": "stranger"}, "body": "", "state": "APPROVED",
                 "authorAssociation": "NONE", "submittedAt": "2026-01-04T00:00:00Z"},
            ],
        });
        assert_eq!(
            remarks(&about),
            [
                Remark::new(Some("dana"), "approved", ""),
                Remark::new(Some("eve"), "", "Later"),
                Remark::new(Some("stranger"), "(not a collaborator) approved", ""),
            ]
        );
    }

    #[test]
    fn a_request_for_changes_always_has_a_summary() {
        let review = payload(
            Verdict::RequestChanges,
            None,
            &[comment(None, 2, "No")],
            &parse_unified_diff(DIFF),
        );
        assert_ne!(review["body"], "");
        assert!(review.get("commit_id").is_none());
        let review = payload(Verdict::Approve, None, &[], &parse_unified_diff(DIFF));
        assert_eq!(review["body"], "");
    }

    #[test]
    fn a_suggestion_replaces_the_commented_lines() {
        let model = parse_unified_diff(DIFF);
        let mut comment = comment(Some(2), 3, "Shorter.");
        let from = vec!["    new();".to_string(), "    extra();".to_string()];
        let to = vec!["    both();".to_string()];
        comment.suggestion = Some(Suggestion { from, to });
        let review = payload(Verdict::Comment, None, &[comment], &model);
        assert_eq!(
            review["comments"][0],
            json!({
                "path": "a.rs", "start_line": 11, "start_side": "RIGHT", "line": 12, "side": "RIGHT",
                "body": "Shorter.\n\n```suggestion\n    both();\n```",
            })
        );
    }
}
