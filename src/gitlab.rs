//! GitLab's side of `forge.rs`: merge requests, through the user's `glab`.
//!
//! A review is a set of draft notes that are published together, as on the
//! website, so nobody sees half of one.
//! <https://docs.gitlab.com/api/draft_notes/>

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::comments::{Comment, LinePos};
use crate::diff::{DiffModel, LineKind};
use crate::forge::{items, url_part, Forge, Repo, Verdict, Version};
use crate::overview::{Check, Outcome, Overview, Remark, Thread};
use crate::render::{parse_hunk_new_start, parse_hunk_old_start};
use crate::requests::{Request, LIST_LIMIT};

/// Where a merge request lives, and the commits its diff compares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refs {
    project: u64,
    base: String,
    start: String,
}

fn glab(repo: Option<&Repo>, args: &[&str], input: &str) -> Result<String> {
    Forge::GitLab.run(repo, args, input)
}

/// `glab mr view`, by default for the current branch.
fn view(repo: Option<&Repo>, number: Option<u64>) -> Result<Value> {
    let number = number.map(|number| number.to_string());
    let mut args = vec!["mr", "view"];
    args.extend(number.as_deref());
    args.extend(["--output", "json"]);
    serde_json::from_str(&glab(repo, &args, "")?).context("`glab mr view` printed no JSON")
}

/// The number of the current branch's merge request.
pub fn current_number() -> Result<u64> {
    view(None, None)?["iid"]
        .as_u64()
        .context("`glab mr view` printed no merge request number")
}

/// The open merge requests of this project, those that changed last first.
/// <https://docs.gitlab.com/api/merge_requests/#list-project-merge-requests>
pub fn open_requests() -> Result<Vec<Request>> {
    let path = format!(
        "projects/:fullpath/merge_requests?state=opened&order_by=updated_at&per_page={LIST_LIMIT}"
    );
    let found = items(&glab(None, &["api", &path], "")?)?;
    let request = |item: &Value| {
        Request::new(
            item["web_url"].as_str()?,
            item["title"].as_str(),
            item["author"]["username"].as_str(),
            item["draft"] == true,
            item["updated_at"].as_str(),
        )
    };
    Ok(found.iter().filter_map(request).collect())
}

/// Only GraphQL tells whether a reviewer has reviewed already.
/// <https://docs.gitlab.com/api/graphql/reference/#currentuser>
const WAITING: &str = "query { currentUser { username
  reviewRequestedMergeRequests(state: opened, first: 50, sort: UPDATED_DESC) { nodes { ...listed
    reviewers(first: 20) { nodes { username mergeRequestInteraction { reviewState } } } } }
  assignedMergeRequests(state: opened, first: 50, sort: UPDATED_DESC) { nodes { ...listed } }
} }
fragment listed on MergeRequest { title draft webUrl updatedAt author { username } }";

/// The merge requests in any project that wait for this user: to review, or
/// assigned by someone else.
pub fn waiting_requests() -> Result<Vec<Request>> {
    let query = format!("query={WAITING}");
    let text = glab(None, &["api", "graphql", "--raw-field", &query], "")?;
    let answer: Value =
        serde_json::from_str(&text).context("GitLab did not answer the query with JSON")?;
    if let Some(problem) = answer["errors"][0]["message"].as_str() {
        bail!("GitLab: {problem}");
    }
    let user = &answer["data"]["currentUser"];
    let me = user["username"].as_str();
    let me = me.context("GitLab does not say who you are: sign in with `glab auth login`")?;
    Ok(waiting(user, me))
}

fn waiting(user: &Value, me: &str) -> Vec<Request> {
    let nodes = |value: &Value| value["nodes"].as_array().cloned().unwrap_or_default();
    // It stays with its reviewers after they are done.
    let is_done = |item: &Value| {
        let reviewers = nodes(&item["reviewers"]);
        let mine = reviewers.iter().find(|reviewer| reviewer["username"] == me);
        let state = mine.and_then(|mine| mine["mergeRequestInteraction"]["reviewState"].as_str());
        matches!(state, Some("REVIEWED" | "REQUESTED_CHANGES" | "APPROVED"))
    };
    let to_review = nodes(&user["reviewRequestedMergeRequests"]);
    let (done, to_review): (Vec<_>, Vec<_>) = to_review.into_iter().partition(is_done);
    let assigned = nodes(&user["assignedMergeRequests"]);
    let assigned = assigned.into_iter().filter(|item| {
        let same = |other: &Value| other["webUrl"] == item["webUrl"];
        item["author"]["username"] != me && !done.iter().any(same) && !to_review.iter().any(same)
    });
    let request = |item: &Value| {
        Request::new(
            item["webUrl"].as_str()?,
            item["title"].as_str(),
            item["author"]["username"].as_str(),
            item["draft"] == true,
            item["updatedAt"].as_str(),
        )
    };
    let all: Vec<Value> = to_review.iter().cloned().chain(assigned).collect();
    all.iter().filter_map(request).collect()
}

pub fn version(repo: Option<&Repo>, number: u64) -> Result<Version> {
    let view = view(repo, Some(number))?;
    let commit = |name: &str| view["diff_refs"][name].as_str().map(str::to_string);
    let version = || {
        Some(Version {
            head: commit("head_sha")?,
            gitlab: Some(Refs {
                project: view["project_id"].as_u64()?,
                base: commit("base_sha")?,
                start: commit("start_sha")?,
            }),
        })
    };
    version().context("GitLab is still preparing this merge request")
}

pub fn diff(repo: Option<&Repo>, number: u64) -> Result<String> {
    // Without `--raw`, GitLab leaves out the lines of large files.
    let number = number.to_string();
    glab(repo, &["mr", "diff", &number, "--raw", "--color=never"], "")
}

/// <https://docs.gitlab.com/api/discussions/#list-all-merge-request-discussion-items>
/// <https://docs.gitlab.com/api/jobs/#list-all-jobs-for-a-pipeline>
pub fn overview(repo: Option<&Repo>, number: u64, label: String) -> Result<Overview> {
    let about = view(repo, Some(number))?;
    let mut overview = Overview::new(label);
    let state = match (about["state"].as_str(), about["draft"].as_bool()) {
        (Some("opened"), Some(true)) => "draft",
        (Some("opened"), _) => "open",
        (state, _) => state.unwrap_or("unknown"),
    };
    overview.describe(
        about["title"].as_str(),
        state,
        about["author"]["username"].as_str(),
        [&about["source_branch"], &about["target_branch"]].map(Value::as_str),
        about["description"].as_str(),
    );
    let project = about["project_id"].as_u64().context("no GitLab project")?;
    let pipeline = &about["head_pipeline"];
    let all = |path: String| {
        let path = format!("{path}?per_page=100");
        items(&glab(repo, &["api", "--paginate", &path], "")?)
    };
    let request = format!("projects/{project}/merge_requests/{number}");
    let (discussions, jobs, approvals) = std::thread::scope(|scope| {
        let approvals = scope.spawn(|| call(repo, "GET", &format!("{request}/approvals"), None));
        let jobs = scope.spawn(|| {
            let Some(id) = pipeline["id"].as_u64() else {
                return Ok(Vec::new());
            };
            // For a fork's merge request it may have run in the fork.
            let project = pipeline["project_id"].as_u64().unwrap_or(project);
            all(format!("projects/{project}/pipelines/{id}/jobs"))
        });
        let discussions = all(format!("{request}/discussions"));
        (discussions, jobs.join(), approvals.join())
    });
    match approvals {
        Ok(Ok(approvals)) => overview.remarks = approved(&approvals),
        _ => overview.note("its approvals did not load"),
    }
    match jobs {
        Ok(Ok(jobs)) => overview.checks = jobs.iter().map(check).collect(),
        _ => overview.note("its pipeline did not load"),
    }
    match discussions {
        Ok(discussions) => {
            let head = &about["diff_refs"]["head_sha"];
            for discussion in &discussions {
                discuss(&mut overview, discussion, head);
            }
        }
        Err(_) => overview.note("its comments did not load"),
    }
    Ok(overview)
}

/// Who approves of it now. The discussion also records approvals that were
/// withdrawn, or that new commits reset.
/// <https://docs.gitlab.com/api/merge_request_approvals/>
fn approved(approvals: &Value) -> Vec<Remark> {
    let by = approvals["approved_by"].as_array().into_iter().flatten();
    by.map(|by| Remark::new(by["user"]["username"].as_str(), "approved", ""))
        .collect()
}

fn check(job: &Value) -> Check {
    let outcome = match job["status"].as_str().unwrap_or_default() {
        "success" => Outcome::Passed,
        "failed" if job["allow_failure"] == true => Outcome::Neutral,
        "failed" | "canceled" | "canceling" => Outcome::Failed,
        "skipped" | "manual" => Outcome::Neutral,
        _ => Outcome::Running,
    };
    Check::new(job["name"].as_str().unwrap_or_default(), outcome)
}

/// Add a discussion, which is about a line or about everything.
fn discuss(overview: &mut Overview, discussion: &Value, head: &Value) {
    let notes = discussion["notes"].as_array().into_iter().flatten();
    let notes: Vec<&Value> = notes.collect();
    let Some(first) = notes.first() else { return };
    let remarks = notes.iter().filter_map(|note| {
        // GitLab records everything that happens, down to a changed label.
        let said = note["system"] != true;
        let author = note["author"]["username"].as_str();
        let body = note["body"].as_str().unwrap_or_default();
        said.then(|| Remark::new(author, "", body))
    });
    let position = &first["position"];
    let place = |name: &str| position[name].as_u64().map(|line| line as usize);
    let Some(path) = position["new_path"].as_str() else {
        overview.remarks.extend(remarks);
        return;
    };
    overview.threads.push(Thread {
        path: path.to_string(),
        line: place("new_line").or(place("old_line")),
        removed: place("new_line").is_none(),
        // GitLab moves the position along for as long as the line exists.
        outdated: position["head_sha"] != *head,
        resolved: first["resolved"] == true,
        remarks: remarks.collect(),
        pos: None,
    });
}

/// <https://docs.gitlab.com/api/repository_files/#retrieve-a-raw-file-from-a-repository>
pub fn file(repo: Option<&Repo>, refs: &Refs, commit: &str, path: &str) -> Result<String> {
    let (path, commit) = (url_part(path), url_part(commit));
    let project = refs.project;
    let path = format!("projects/{project}/repository/files/{path}/raw?ref={commit}");
    glab(repo, &["api", &path], "")
}

/// A line as GitLab names it, with its number on each side. For an added or
/// removed line, the other side's is the number of the line that follows.
struct Line {
    kind: LineKind,
    old: usize,
    new: usize,
}

impl Line {
    fn at(model: &DiffModel, pos: LinePos) -> Option<Self> {
        let hunk = model.files.get(pos.file)?.hunks.get(pos.hunk)?;
        let kind = hunk.lines.get(pos.line)?.kind.clone();
        let above = &hunk.lines[..pos.line];
        let without = |kind| above.iter().filter(|line| line.kind != kind).count();
        Some(Self {
            kind,
            old: parse_hunk_old_start(&hunk.header)? + without(LineKind::Add),
            new: parse_hunk_new_start(&hunk.header)? + without(LineKind::Remove),
        })
    }

    /// The numbers of the sides that have this line.
    fn numbers(&self) -> Value {
        match self.kind {
            LineKind::Add => json!({"new_line": self.new}),
            LineKind::Remove => json!({"old_line": self.old}),
            LineKind::Context => json!({"old_line": self.old, "new_line": self.new}),
        }
    }

    /// One end of a range.
    fn range_end(&self, path: &str) -> Value {
        let mut end = self.numbers();
        let (old, new) = (self.old, self.new);
        end["line_code"] = json!(format!("{}_{old}_{new}", sha1_hex(path.as_bytes())));
        match self.kind {
            LineKind::Add => end["type"] = json!("new"),
            LineKind::Remove => end["type"] = json!("old"),
            LineKind::Context => {}
        }
        end
    }
}

/// Where a comment goes in the diff, or `None` when its line is not there.
fn position(comment: &Comment, model: &DiffModel, version: &Version) -> Option<Value> {
    let refs = version.gitlab.as_ref()?;
    let pos = comment.pos.filter(|_| !comment.outdated)?;
    let line = Line::at(model, pos)?;
    let file = &model.files[pos.file];
    let mut position = line.numbers();
    position["position_type"] = json!("text");
    position["base_sha"] = json!(refs.base);
    position["start_sha"] = json!(refs.start);
    position["head_sha"] = json!(version.head);
    position["new_path"] = json!(file.path);
    position["old_path"] = json!(file.meta.old_path.as_ref().unwrap_or(&file.path));
    let start = comment.start.as_ref().and_then(|start| start.locate(model));
    if let Some((start, true)) = start {
        if start.file == pos.file && start != pos {
            position["line_range"] = json!({
                "start": Line::at(model, start)?.range_end(&file.path),
                "end": line.range_end(&file.path),
            });
        }
    }
    Some(position)
}

/// GitLab runs a line such as `/merge` as a command. A comment is only text.
fn without_commands(text: &str) -> String {
    let lines = text.lines().map(|line| {
        let body = line.trim_start();
        let indent = &line[..line.len() - body.len()];
        match body.strip_prefix('/') {
            Some(rest) => format!("{indent}\\/{rest}"),
            None => line.to_string(),
        }
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// The words of a comment, and its suggestion as a block that GitLab puts a button
/// on, which counts the lines it replaces from the commented one.
/// <https://docs.gitlab.com/user/project/merge_requests/reviews/suggestions/>
fn with_suggestion(comment: &Comment, model: &DiffModel) -> String {
    let mut text = without_commands(&comment.own_text());
    let info = |above| (above <= 100).then(|| format!("suggestion:-{above}+0"));
    let Some(suggested) = comment.suggested(model, info) else {
        return text;
    };
    if suggested.starts_with('`') {
        // A block that the reviewer left open would end at this one, and turn its
        // code into text, where GitLab looks for commands.
        let fences = text.lines().filter(|l| l.trim_start().starts_with("```"));
        if fences.count() % 2 == 1 {
            text.push_str("\n```");
        }
        let gap = if text.is_empty() { "" } else { "\n\n" };
        return format!("{text}{gap}{suggested}");
    }
    without_commands(format!("{text}\n\n{suggested}").trim_start())
}

/// A comment as GitLab's "create a draft note" call takes it.
fn draft(comment: &Comment, model: &DiffModel, version: &Version) -> Value {
    let position = position(comment, model, version);
    let text = if comment.anchor.is_some() && position.is_none() {
        // No line to hang it on, so it has to say which one it was.
        without_commands(&comment.export())
    } else {
        with_suggestion(comment, model)
    };
    let mut draft = json!({"note": text});
    if let Some(position) = position {
        draft["position"] = position;
    }
    draft
}

fn call(repo: Option<&Repo>, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
    let mut args = vec!["api", "--method", method, path];
    let body = body.map(Value::to_string);
    if body.is_some() {
        args.extend(["--header", "Content-Type: application/json", "--input", "-"]);
    }
    let text = glab(repo, &args, body.as_deref().unwrap_or_default())?;
    // Some calls answer with nothing.
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text).with_context(|| format!("GitLab did not answer {path} with JSON"))
}

pub fn submit(
    repo: Option<&Repo>,
    number: u64,
    version: &Version,
    verdict: Verdict,
    comments: &[Comment],
    model: &DiffModel,
) -> Result<Option<String>> {
    let refs = version.gitlab.as_ref().context("no GitLab project")?;
    let request = format!("projects/{}/merge_requests/{number}", refs.project);
    if !comments.is_empty() {
        let author = publish(repo, &request, version, verdict, comments, model)?;
        if verdict == Verdict::RequestChanges && !changes_requested(repo, &request, author) {
            return Ok(Some(
                "GitLab shows no request for changes from you: set it on the merge request".into(),
            ));
        }
    }
    if verdict == Verdict::Approve {
        // GitLab checks the commit too, so nothing unseen gets approved.
        let approve = json!({"sha": version.head});
        let approved = call(repo, "POST", &format!("{request}/approve"), Some(&approve));
        if let Err(error) = approved {
            if comments.is_empty() {
                return Err(error);
            }
            return Ok(Some(format!("not approved: {error:#}")));
        }
    }
    Ok(None)
}

/// Publish the comments together. Returns the reviewer's user id.
fn publish(
    repo: Option<&Repo>,
    request: &str,
    version: &Version,
    verdict: Verdict,
    comments: &[Comment],
    model: &DiffModel,
) -> Result<Option<u64>> {
    let drafts = format!("{request}/draft_notes");
    // Publishing takes every draft of the user, so it would send those as well.
    let waiting = call(repo, "GET", &drafts, None)?;
    if waiting.as_array().is_some_and(|drafts| !drafts.is_empty()) {
        bail!("you have unpublished comments on this merge request in GitLab: submit or delete them there first");
    }
    let mut created = Vec::new();
    let mut author = None;
    let result = (|| {
        for comment in comments {
            let draft = draft(comment, model, version);
            let answer = call(repo, "POST", &drafts, Some(&draft))?;
            created.push(answer["id"].as_u64().context("GitLab returned no id")?);
            author = answer["author_id"].as_u64();
            if draft.get("position").is_some() && answer["position"]["new_path"].is_null() {
                bail!("this GitLab cannot take comments on lines: that needs version 16.4");
            }
        }
        let state = match verdict {
            Verdict::RequestChanges => json!({"reviewer_state": "requested_changes"}),
            Verdict::Comment => json!({"reviewer_state": "reviewed"}),
            Verdict::Approve => json!({}),
        };
        call(
            repo,
            "POST",
            &format!("{drafts}/bulk_publish"),
            Some(&state),
        )
    })();
    if let Err(error) = result {
        // Leave nothing behind, so that the next try starts afresh.
        for id in created {
            let _ = call(repo, "DELETE", &format!("{drafts}/{id}"), None);
        }
        return Err(error);
    }
    Ok(author)
}

/// Whether the request for changes arrived. Older versions of GitLab ignore it,
/// and newer ones too when the user may not approve.
fn changes_requested(repo: Option<&Repo>, request: &str, author: Option<u64>) -> bool {
    let reviewers = call(repo, "GET", &format!("{request}/reviewers"), None).unwrap_or_default();
    let mut reviewers = reviewers.as_array().into_iter().flatten();
    author.is_some()
        && reviewers.any(|reviewer| {
            reviewer["user"]["id"].as_u64() == author && reviewer["state"] == "requested_changes"
        })
}

/// SHA-1, only because GitLab names files by it. RFC 3174.
pub fn sha1_hex(data: &[u8]) -> String {
    let mut state: [u32; 5] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend((data.len() as u64 * 8).to_be_bytes());
    for block in message.as_chunks::<64>().0 {
        let mut words = [0u32; 80];
        for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for i in 16..80 {
            let mixed = words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16];
            words[i] = mixed.rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (i, word) in words.iter().enumerate() {
            let (mix, constant) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5a827999),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6u32),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(mix)
                .wrapping_add(e)
                .wrapping_add(constant)
                .wrapping_add(*word);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, next);
        }
        for (total, part) in state.iter_mut().zip([a, b, c, d, e]) {
            *total = total.wrapping_add(part);
        }
    }
    state.iter().map(|word| format!("{word:08x}")).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_discussion_is_about_a_line_or_about_everything() {
        let mut overview = Overview::default();
        let note = |body: &str, system: bool, position: Value| {
            json!({"notes": [{
                "author": {"username": "dana"}, "body": body, "system": system,
                "resolved": false, "position": position,
            }]})
        };
        let head = json!("h");
        for discussion in [
            note("Hello", false, Value::Null),
            note("approved this merge request", true, Value::Null),
            note("added ~3 label", true, Value::Null),
            note(
                "Why?",
                false,
                json!({"head_sha": "h", "new_path": "a", "new_line": null, "old_line": 4}),
            ),
            note(
                "Old",
                false,
                json!({"head_sha": "g", "new_path": "a", "new_line": 5, "old_line": null}),
            ),
        ] {
            discuss(&mut overview, &discussion, &head);
        }
        let dana = |action, text| Remark::new(Some("dana"), action, text);
        assert_eq!(overview.remarks, [dana("", "Hello")]);
        let approvals = json!({"approved_by": [{"user": {"username": "dana"}}]});
        assert_eq!(approved(&approvals), [dana("approved", "")]);
        let threads: Vec<_> = overview
            .threads
            .iter()
            .map(|t| (t.line, t.removed, t.outdated))
            .collect();
        assert_eq!(threads, [(Some(4), true, false), (Some(5), false, true)]);
    }

    use super::*;
    use crate::comments::Suggestion;
    use crate::diff::parse_unified_diff;

    const DIFF: &str = "\
diff --git a/old.rs b/new.rs
similarity index 90%
rename from old.rs
rename to new.rs
--- a/old.rs
+++ b/new.rs
@@ -10,3 +20,4 @@
 fn one() {
-    old();
+    new();
+    extra();
 }
";

    fn drafted(start: Option<usize>, line: usize) -> Value {
        let model = parse_unified_diff(DIFF);
        let pos = |line| LinePos {
            file: 0,
            hunk: 0,
            line,
        };
        let mut comment = Comment::new(1, false, "Why?".to_string());
        comment.attach(&model, start.map(pos), pos(line));
        let version = Version {
            head: "h".into(),
            gitlab: Some(Refs {
                project: 3,
                base: "b".into(),
                start: "s".into(),
            }),
        };
        draft(&comment, &model, &version)
    }

    #[test]
    fn a_line_is_named_by_the_sides_that_have_it() {
        for (line, old, new) in [
            (0, json!(10), json!(20)),
            (1, json!(11), Value::Null),
            (2, Value::Null, json!(21)),
            (4, json!(12), json!(23)),
        ] {
            let position = &drafted(None, line)["position"];
            assert_eq!(position["old_line"], old, "line {line}");
            assert_eq!(position["new_line"], new, "line {line}");
            assert_eq!(position["old_path"], "old.rs");
            assert_eq!(position["new_path"], "new.rs");
            assert_eq!(position["start_sha"], "s");
            assert!(position.get("line_range").is_none());
        }
    }

    #[test]
    fn a_range_names_both_ends() {
        let range = &drafted(Some(1), 3)["position"]["line_range"];
        let file = sha1_hex(b"new.rs");
        assert_eq!(
            range["start"],
            json!({"line_code": format!("{file}_11_21"), "type": "old", "old_line": 11})
        );
        assert_eq!(
            range["end"],
            json!({"line_code": format!("{file}_12_22"), "type": "new", "new_line": 22})
        );
    }

    #[test]
    fn a_comment_never_runs_as_a_command() {
        assert_eq!(
            without_commands("Fine.\n/merge\n  /close\na/b"),
            "Fine.\n\\/merge\n  \\/close\na/b"
        );
    }

    #[test]
    fn sha1_matches_the_published_examples() {
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn a_finished_review_no_longer_waits() {
        let item = |number: u64, author: &str, state: Option<&str>| {
            json!({
                "title": "Bump", "draft": false, "author": {"username": author},
                "webUrl": format!("https://git.corp.test/a/b/-/merge_requests/{number}"),
                "updatedAt": "2026-12-29T10:00:00Z",
                "reviewers": {"nodes": [
                    {"username": "sam", "mergeRequestInteraction": {"reviewState": "APPROVED"}},
                    {"username": "me", "mergeRequestInteraction": {"reviewState": state}},
                ]},
            })
        };
        let user = json!({
            "reviewRequestedMergeRequests": {"nodes": [
                item(1, "dana", Some("UNREVIEWED")),
                item(2, "dana", Some("APPROVED")),
                item(3, "dana", None),
                item(4, "dana", Some("REQUESTED_CHANGES")),
            ]},
            "assignedMergeRequests": {"nodes": [
                item(1, "dana", None),
                item(4, "dana", None),
                item(5, "me", None),
                item(6, "dana", None),
            ]},
        });
        let numbers: Vec<u64> = waiting(&user, "me").iter().map(|r| r.link.number).collect();
        assert_eq!(numbers, [1, 3, 6]);
    }

    #[test]
    fn a_suggestion_counts_from_the_commented_line_and_is_not_a_command() {
        let model = parse_unified_diff(DIFF);
        let pos = |line| LinePos {
            file: 0,
            hunk: 0,
            line,
        };
        let text = |words: &str, to: &str| {
            let mut comment = Comment::new(1, false, words.to_string());
            comment.attach(&model, Some(pos(2)), pos(3));
            let from = vec!["    new();".to_string(), "    extra();".to_string()];
            let to = vec![to.to_string()];
            comment.suggestion = Some(Suggestion { from, to });
            with_suggestion(&comment, &model)
        };
        assert_eq!(text("", "/api"), "```suggestion:-1+0\n/api\n```");
        assert_eq!(
            text("/merge\n```\nopen", "/merge"),
            "\\/merge\n```\nopen\n```\n\n```suggestion:-1+0\n/merge\n```"
        );
    }
}
