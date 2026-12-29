//! GitHub's side of `forge.rs`: pull requests, through the user's `gh`.

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::comments::Comment;
use crate::forge::{Forge, Verdict, Version};

fn gh(args: &[&str], input: &str) -> Result<String> {
    Forge::GitHub.run(args, input)
}

/// The number of the current branch's pull request.
pub fn current_number() -> Result<u64> {
    let text = gh(&["pr", "view", "--json", "number"], "")?;
    let value: Value = serde_json::from_str(&text).context("`gh pr view` printed no JSON")?;
    value["number"]
        .as_u64()
        .context("`gh pr view` printed no pull request number")
}

pub fn version(number: u64) -> Result<Version> {
    let number = number.to_string();
    let text = gh(&["pr", "view", &number, "--json", "headRefOid"], "")?;
    let value: Value = serde_json::from_str(&text).context("`gh pr view` printed no JSON")?;
    let head = value["headRefOid"].as_str();
    Ok(Version {
        head: head.context("`gh pr view` printed no commit")?.to_string(),
        gitlab: None,
    })
}

pub fn diff(number: u64) -> Result<String> {
    gh(&["pr", "diff", &number.to_string()], "")
}

fn event(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Comment => "COMMENT",
        Verdict::Approve => "APPROVE",
        Verdict::RequestChanges => "REQUEST_CHANGES",
    }
}

/// The review as GitHub's "create a review" call takes it.
/// <https://docs.github.com/en/rest/pulls/reviews#create-a-review-for-a-pull-request>
fn payload(verdict: Verdict, head: Option<&str>, comments: &[Comment]) -> Value {
    let mut inline = Vec::new();
    let mut body = Vec::new();
    for comment in comments {
        let place = comment.anchor.as_ref().filter(|_| !comment.outdated);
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
            "body": comment.own_text(),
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
    number: u64,
    version: Option<&Version>,
    verdict: Verdict,
    comments: &[Comment],
) -> Result<()> {
    let path = format!("repos/{{owner}}/{{repo}}/pulls/{number}/reviews");
    let head = version.map(|version| version.head.as_str());
    let review = payload(verdict, head, comments).to_string();
    gh(&["api", "--method", "POST", &path, "--input", "-"], &review)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comments::LinePos;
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
        let review = payload(Verdict::Comment, Some("abc"), &comments);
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
    fn a_request_for_changes_always_has_a_summary() {
        let review = payload(Verdict::RequestChanges, None, &[comment(None, 2, "No")]);
        assert_ne!(review["body"], "");
        assert!(review.get("commit_id").is_none());
        let review = payload(Verdict::Approve, None, &[]);
        assert_eq!(review["body"], "");
    }
}
