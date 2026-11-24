//! Tests for the GitLab client against a fake HTTP layer. No test opens a socket.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use serde_json::{Value, json};

use super::*;
use crate::gitlab::http::{HttpRequest, HttpResponse, Method, Transport};

const TOKEN: &str = "glpat-test-token";

/// Canned responses by "METHOD path", where path is the URL path after `/api/v4/`. Each key has a
/// queue; the last response repeats. Unknown routes answer 404.
#[derive(Default)]
struct FakeState {
    routes: HashMap<String, VecDeque<HttpResponse>>,
    requests: Vec<HttpRequest>,
}

#[derive(Clone, Default)]
struct FakeHttp(Rc<RefCell<FakeState>>);

impl FakeHttp {
    fn on(&self, method: Method, path: &str, response: HttpResponse) -> &Self {
        self.0
            .borrow_mut()
            .routes
            .entry(format!("{} {path}", method.as_str()))
            .or_default()
            .push_back(response);
        self
    }

    fn get(&self, path: &str, body: Value) -> &Self {
        self.on(Method::Get, path, ok(body))
    }

    fn post(&self, path: &str, body: Value) -> &Self {
        self.on(Method::Post, path, ok(body))
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.0.borrow().requests.clone()
    }

    /// "METHOD path?query" of every request, in order.
    fn lines(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|request| {
                let path = request.url.path().trim_start_matches("/api/v4/");
                match request.url.query() {
                    Some(query) => format!("{} {path}?{query}", request.method.as_str()),
                    None => format!("{} {path}", request.method.as_str()),
                }
            })
            .collect()
    }
}

impl Transport for FakeHttp {
    fn send(&self, request: HttpRequest) -> LocalFuture<'_, Result<HttpResponse, ApiError>> {
        Box::pin(async move {
            let mut state = self.0.borrow_mut();
            // Tests name the encoded path they expect, so "group%2Frepo" stays as it is.
            let key = format!(
                "{} {}",
                request.method.as_str(),
                request.url.path().trim_start_matches("/api/v4/")
            );
            state.requests.push(request);
            let Some(queue) = state.routes.get_mut(&key) else {
                return Ok(status(404, "{\"message\":\"404 Not found\"}"));
            };
            let response = if queue.len() > 1 {
                queue.pop_front().unwrap_or_else(|| status(500, ""))
            } else {
                queue.front().cloned().unwrap_or_else(|| status(500, ""))
            };
            Ok(response)
        })
    }
}

fn ok(body: Value) -> HttpResponse {
    HttpResponse {
        status: 200,
        next_page: String::new(),
        retry_after: None,
        body: body.to_string().into_bytes(),
        truncated: false,
    }
}

fn status(code: u16, body: &str) -> HttpResponse {
    HttpResponse {
        status: code,
        next_page: String::new(),
        retry_after: None,
        body: body.as_bytes().to_vec(),
        truncated: false,
    }
}

fn text(body: &str) -> HttpResponse {
    status(200, body)
}

fn page(body: Value, next: &str) -> HttpResponse {
    HttpResponse {
        next_page: next.to_owned(),
        ..ok(body)
    }
}

fn client(http: &FakeHttp) -> GitlabClient {
    GitlabClient::with_transport(
        url::Url::parse("https://gitlab.example.com/api/v4/").unwrap(),
        Secret::new(TOKEN),
        Box::new(http.clone()),
    )
}

fn project_json(id: u64, path: &str) -> Value {
    json!({
        "id": id,
        "path_with_namespace": path,
        "ssh_url_to_repo": format!("git@gitlab.example.com:{path}.git"),
        "default_branch": "main",
    })
}

fn mr_json(project_id: u64, path: &str, iid: u64) -> Value {
    json!({
        "project_id": project_id,
        "source_project_id": project_id,
        "iid": iid,
        "title": format!("MR {iid}"),
        "web_url": format!("https://gitlab.example.com/{path}/-/merge_requests/{iid}"),
        "source_branch": "feature",
        "target_branch": "main",
        "sha": "abc123",
        "state": "opened",
        "draft": false,
        "author": { "username": "owner", "name": "Owner" },
        "references": { "full": format!("{path}!{iid}") },
        "updated_at": "2026-11-20T10:00:00.000Z",
    })
}

fn note_json(id: u64, author: &str, resolvable: bool, resolved: bool) -> Value {
    json!({
        "id": id,
        "author": { "username": author, "name": author.to_uppercase() },
        "body": format!("note {id}"),
        "system": false,
        "resolvable": resolvable,
        "resolved": resolved,
        "created_at": "2026-11-20T10:00:00Z",
    })
}

fn todo_json(id: u64, action: &str, target_type: &str) -> Value {
    json!({
        "id": id,
        "action_name": action,
        "target_type": target_type,
        "project": { "id": 7, "path_with_namespace": "group/repo" },
        "target": { "iid": 12, "title": "Fix the thing" },
        "target_url": "https://gitlab.example.com/group/repo/-/merge_requests/12",
        "author": { "username": "alice", "name": "Alice" },
        "body": "@owner please look",
        "created_at": "2026-11-20T09:00:00Z",
    })
}

// ---------------------------------------------------------------------------------------------
// Construction and encoding
// ---------------------------------------------------------------------------------------------

#[test]
fn new_accepts_only_a_bare_host() {
    assert!(GitlabClient::new("gitlab.com", Secret::new("t")).is_ok());
    assert!(GitlabClient::new("gitlab.local:8443", Secret::new("t")).is_ok());
    for bad in [
        "",
        "https://gitlab.com",
        "gitlab.com/api",
        "user@gitlab.com",
        "a?b",
    ] {
        assert!(GitlabClient::new(bad, Secret::new("t")).is_err(), "{bad:?}");
    }
}

#[test]
fn project_paths_are_encoded() {
    assert_eq!(encode_project("group/repo"), "group%2Frepo");
    assert_eq!(encode_project("group/sub repo"), "group%2Fsub%20repo");
    assert_eq!(encode_project("42"), "42");
    assert_eq!(encode_project("a.b_c-d~e"), "a.b_c-d~e");
    assert_eq!(encode_project("x?y#z%"), "x%3Fy%23z%25");
}

#[test]
fn dot_segments_are_refused() {
    for bad in ["", ".", ".."] {
        assert!(matches!(path_segment(bad), Err(ApiError::NotFound(_))));
    }
    assert_eq!(path_segment("a/../b").unwrap(), "a%2F..%2Fb");
}

#[test]
fn a_base_without_trailing_slash_still_joins() {
    let http = FakeHttp::default();
    let client = GitlabClient::with_transport(
        url::Url::parse("https://gitlab.example.com/api/v4").unwrap(),
        Secret::new(TOKEN),
        Box::new(http),
    );
    assert_eq!(
        client.url("user", &[]).unwrap().as_str(),
        "https://gitlab.example.com/api/v4/user"
    );
    assert_eq!(client.web.as_str(), "https://gitlab.example.com/");
}

// ---------------------------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------------------------

#[test]
fn parse_mr_reads_every_field() {
    let mut raw = mr_json(7, "group/sub/repo", 12);
    raw["draft"] = json!(true);
    let mr = parse_mr(&raw, "git@x:group/sub/repo.git").unwrap();
    assert_eq!(mr.project_id, 7);
    assert_eq!(mr.project_path, "group/sub/repo");
    assert_eq!(mr.iid, 12);
    assert_eq!(mr.head_sha, "abc123");
    assert_eq!(mr.author, "owner");
    assert_eq!(mr.ssh_url, "git@x:group/sub/repo.git");
    assert!(mr.open);
    assert!(mr.draft);
    assert!(!mr.from_fork);
    assert_eq!(mr.conversation().to_string(), "gitlab:group/sub/repo!12");
}

#[test]
fn parse_mr_treats_other_or_deleted_source_projects_as_forks() {
    let mut raw = mr_json(7, "group/repo", 1);
    raw["source_project_id"] = json!(8);
    assert!(parse_mr(&raw, "").unwrap().from_fork);
    raw["source_project_id"] = Value::Null;
    assert!(parse_mr(&raw, "").unwrap().from_fork);
}

#[test]
fn parse_mr_rejects_bad_shapes_without_panicking() {
    let mut no_sha = mr_json(7, "group/repo", 1);
    no_sha["sha"] = Value::Null;
    assert!(matches!(parse_mr(&no_sha, ""), Err(ApiError::Decode(_))));

    let mut bad_ref = mr_json(7, "group/repo", 1);
    bad_ref["references"]["full"] = json!("group/repo");
    assert!(matches!(parse_mr(&bad_ref, ""), Err(ApiError::Decode(_))));

    let mut bad_time = mr_json(7, "group/repo", 1);
    bad_time["updated_at"] = json!("yesterday");
    assert!(matches!(parse_mr(&bad_time, ""), Err(ApiError::Decode(_))));

    assert!(parse_mr(&json!([]), "").is_err());
    assert!(parse_mr(&json!({ "project_id": -1 }), "").is_err());
}

#[test]
fn parse_todo_maps_actions_and_targets() {
    let todo = parse_todo(&todo_json(5, "review_requested", "MergeRequest")).unwrap();
    assert_eq!(todo.id, 5);
    assert_eq!(todo.action, TodoAction::ReviewRequested);
    assert_eq!(todo.target_type, TodoTargetType::MergeRequest);
    assert_eq!(todo.project_path, "group/repo");
    assert_eq!(todo.iid, 12);
    assert_eq!(todo.author.id, "alice");
    assert_eq!(todo.author.name, "Alice");
    assert!(!todo.author.is_bot);

    for (name, action) in [
        ("mentioned", TodoAction::Mentioned),
        ("directly_addressed", TodoAction::DirectlyAddressed),
        ("assigned", TodoAction::Assigned),
        ("build_failed", TodoAction::BuildFailed),
        ("approval_required", TodoAction::ApprovalRequired),
        ("unmergeable", TodoAction::Unmergeable),
        ("marked", TodoAction::Marked),
        ("member_access_requested", TodoAction::Other),
    ] {
        assert_eq!(
            parse_todo(&todo_json(1, name, "Issue")).unwrap().action,
            action
        );
    }
}

#[test]
fn parse_todo_is_lenient_only_for_unhandled_targets() {
    let mut epic = todo_json(9, "mentioned", "Epic");
    epic["project"] = Value::Null;
    epic["target"] = json!({ "id": 3 });
    let todo = parse_todo(&epic).unwrap();
    assert_eq!(todo.target_type, TodoTargetType::Other);
    assert_eq!(todo.project_path, "");
    assert!(todo.conversation().is_none());

    let mut broken_mr = todo_json(9, "mentioned", "MergeRequest");
    broken_mr["project"] = Value::Null;
    assert!(matches!(parse_todo(&broken_mr), Err(ApiError::Decode(_))));

    let mut null_body = todo_json(9, "mentioned", "Issue");
    null_body["body"] = Value::Null;
    assert_eq!(parse_todo(&null_body).unwrap().body, "");
}

#[test]
fn bot_accounts_are_recognized() {
    for bot in [
        "project_12_bot_ab12cd",
        "group_3_bot",
        "support-bot",
        "renovate_bot",
        "ghost",
    ] {
        assert!(looks_like_bot(bot), "{bot}");
    }
    for human in ["alice", "project_12", "talbot", "botanist", "robotics"] {
        assert!(!looks_like_bot(human), "{human}");
    }
    let explicit = actor(&json!({ "username": "x", "bot": true }), "user").unwrap();
    assert!(explicit.is_bot);
}

#[test]
fn parse_discussion_reads_resolution_and_positions() {
    let mut diff_note = note_json(2, "bob", true, false);
    diff_note["position"] = json!({ "new_path": "src/lib.rs", "new_line": 42 });
    let raw = json!({
        "id": "d1",
        "notes": [note_json(1, "alice", true, true), diff_note],
    });
    let discussion = parse_discussion(&raw).unwrap();
    assert_eq!(discussion.id, "d1");
    assert!(discussion.resolvable);
    assert!(!discussion.resolved);
    assert_eq!(discussion.notes[1].file.as_deref(), Some("src/lib.rs"));
    assert_eq!(discussion.notes[1].line, Some(42));
    assert_eq!(discussion.notes[0].author.name, "ALICE");

    let all_resolved = json!({ "id": "d2", "notes": [note_json(3, "a", true, true)] });
    assert!(parse_discussion(&all_resolved).unwrap().resolved);

    let plain = json!({ "id": "d3", "notes": [note_json(4, "a", false, false)] });
    let plain = parse_discussion(&plain).unwrap();
    assert!(!plain.resolvable && !plain.resolved);

    assert!(parse_discussion(&json!({ "id": "d4", "notes": {} })).is_err());
}

#[test]
fn changed_files_mark_left_out_diffs() {
    let file = parse_changed_file(&json!({
        "old_path": "a", "new_path": "b", "new_file": false, "deleted_file": false,
        "renamed_file": true, "diff": "", "too_large": true,
    }))
    .unwrap();
    assert!(file.renamed);
    assert_eq!(file.diff, None);

    let empty =
        parse_changed_file(&json!({ "old_path": "a", "new_path": "a", "diff": "" })).unwrap();
    assert_eq!(empty.diff.as_deref(), Some(""));
}

// ---------------------------------------------------------------------------------------------
// Logs
// ---------------------------------------------------------------------------------------------

#[test]
fn log_tail_keeps_the_last_lines() {
    let log: String = (1..=200).map(|n| format!("line {n}\n")).collect();
    let tail = log_tail(&log);
    assert_eq!(tail.lines().count(), LOG_TAIL_LINES);
    assert!(tail.starts_with("line 121"));
    assert!(tail.ends_with("line 200"));
}

#[test]
fn log_tail_caps_characters() {
    let log = "é".repeat(LOG_TAIL_CHARS * 2);
    let tail = log_tail(&log);
    assert_eq!(tail.chars().count(), LOG_TAIL_CHARS);
}

#[test]
fn logs_lose_ansi_codes_and_overwritten_text() {
    let raw = "section_start:1700000000:step_script\r\u{1b}[0K\u{1b}[32;1mRunning tests\u{1b}[0;m\r\n\
               progress 10%\rprogress 100%\n\u{1b}]8;;http://x\u{7}link\u{1b}]8;;\u{1b}\\ done";
    assert_eq!(clean_log(raw), "Running tests\nprogress 100%\nlink done");
}

#[test]
fn trace_text_drops_partial_starts_after_a_cut() {
    let body = "é first partial\nsecond\nthird".as_bytes();
    // Cut one byte into the two-byte "é".
    assert_eq!(trace_text(&body[1..], true), "second\nthird");
    assert_eq!(trace_text(body, false), "é first partial\nsecond\nthird");
    assert_eq!(trace_text(b"no newline", true), "no newline");
}

#[test]
fn tail_bytes_respects_char_boundaries() {
    assert_eq!(tail_bytes("abcé", 2), "é");
    assert_eq!(tail_bytes("abcé", 1), "");
    assert_eq!(tail_bytes("abc", 10), "abc");
}

// ---------------------------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn me_is_cached() {
    let http = FakeHttp::default();
    http.get("user", json!({ "id": 1, "username": "owner" }));
    let client = client(&http);
    assert_eq!(client.me().await.unwrap().username, "owner");
    assert_eq!(client.me().await.unwrap().id, 1);
    assert_eq!(http.lines(), vec!["GET user"]);
}

#[tokio::test]
async fn errors_carry_no_token() {
    let http = FakeHttp::default();
    http.on(
        Method::Get,
        "user",
        status(500, &format!("proxy echoed PRIVATE-TOKEN: {TOKEN}")),
    );
    let err = client(&http).me().await.unwrap_err();
    let text = err.to_string();
    assert!(!text.contains(TOKEN), "{text}");
    assert!(text.contains("[redacted]"));
    assert!(err.is_transient());
}

#[tokio::test]
async fn pending_todos_follow_pages_and_skip_bad_items() {
    let http = FakeHttp::default();
    http.on(
        Method::Get,
        "todos",
        page(
            json!([todo_json(1, "mentioned", "MergeRequest"), { "id": "bad" }]),
            "2",
        ),
    )
    .on(
        Method::Get,
        "todos",
        page(json!([todo_json(2, "assigned", "Issue")]), ""),
    );
    let todos = client(&http).pending_todos().await.unwrap();
    assert_eq!(todos.iter().map(|t| t.id).collect::<Vec<_>>(), vec![1, 2]);
    assert_eq!(
        http.lines(),
        vec![
            "GET todos?state=pending&per_page=100&page=1",
            "GET todos?state=pending&per_page=100&page=2",
        ]
    );
}

#[tokio::test]
async fn paging_stops_at_the_page_cap() {
    // Every page claims there is another one.
    let mut pages = Vec::new();
    for n in 1..=MAX_PAGES + 5 {
        pages.push(page(json!([]), &(n + 1).to_string()));
    }
    let http = FakeHttp::default();
    for response in pages {
        http.on(Method::Get, "todos", response);
    }
    client(&http).pending_todos().await.unwrap();
    assert_eq!(http.requests().len(), MAX_PAGES as usize);
}

#[tokio::test]
async fn a_list_that_is_not_a_list_is_a_decode_error() {
    let http = FakeHttp::default();
    http.get("todos", json!({ "message": "odd" }));
    assert!(matches!(
        client(&http).pending_todos().await,
        Err(ApiError::Decode(_))
    ));
}

#[tokio::test]
async fn my_open_mrs_sends_the_cursor_and_skips_mrs_without_commits() {
    let http = FakeHttp::default();
    let mut empty = mr_json(7, "group/repo", 2);
    empty["sha"] = Value::Null;
    http.get(
        "merge_requests",
        json!([
            mr_json(7, "group/repo", 1),
            empty,
            mr_json(7, "group/repo", 3)
        ]),
    )
    .get("projects/7", project_json(7, "group/repo"));
    let after = chrono::DateTime::parse_from_rfc3339("2026-11-20T10:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let mrs = client(&http).my_open_mrs(Some(after)).await.unwrap();
    assert_eq!(mrs.iter().map(|mr| mr.iid).collect::<Vec<_>>(), vec![1, 3]);
    assert_eq!(mrs[0].ssh_url, "git@gitlab.example.com:group/repo.git");
    let lines = http.lines();
    assert_eq!(
        lines[0],
        "GET merge_requests?scope=created_by_me&state=opened&order_by=updated_at&sort=asc\
         &updated_after=2026-11-20T10%3A00%3A00.000Z&per_page=100&page=1"
    );
    // The project is read once and cached.
    assert_eq!(lines.iter().filter(|l| *l == "GET projects/7").count(), 1);
}

#[tokio::test]
async fn one_unreadable_mr_is_skipped_but_a_transient_error_fails_the_list() {
    let http = FakeHttp::default();
    let mut broken = mr_json(7, "group/repo", 2);
    broken["references"] = json!({});
    http.get(
        "merge_requests",
        json!([mr_json(7, "group/repo", 1), broken]),
    )
    .get("projects/7", project_json(7, "group/repo"));
    let mrs = client(&http).my_open_mrs(None).await.unwrap();
    assert_eq!(mrs.len(), 1);

    let http = FakeHttp::default();
    http.get("merge_requests", json!([mr_json(7, "group/repo", 1)]))
        .on(Method::Get, "projects/7", status(503, "busy"));
    assert!(
        client(&http)
            .my_open_mrs(None)
            .await
            .unwrap_err()
            .is_transient()
    );
}

#[tokio::test]
async fn mr_reads_one_merge_request_by_path() {
    let http = FakeHttp::default();
    http.get(
        "projects/group%2Frepo/merge_requests/12",
        mr_json(7, "group/repo", 12),
    )
    .get("projects/7", project_json(7, "group/repo"));
    let mr = client(&http).mr("group/repo", 12).await.unwrap();
    assert_eq!(mr.iid, 12);
}

#[tokio::test]
async fn missing_objects_are_not_found_and_rate_limits_say_when() {
    let http = FakeHttp::default();
    let mut limited = status(429, "");
    limited.retry_after = Some(30);
    http.on(Method::Get, "projects/7/merge_requests/1", limited);
    let client = client(&http);
    assert!(matches!(
        client.mr("group/repo", 1).await,
        Err(ApiError::NotFound(_))
    ));
    match client.mr("7", 1).await {
        Err(ApiError::RateLimited { retry_after }) => assert_eq!(retry_after.as_secs(), 30),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn mr_changes_falls_back_to_the_old_endpoint() {
    let file = json!({ "old_path": "a", "new_path": "a", "diff": "@@ -1 +1 @@" });
    let http = FakeHttp::default();
    http.get("projects/7/merge_requests/1/diffs", json!([file.clone()]));
    assert_eq!(client(&http).mr_changes("7", 1).await.unwrap().len(), 1);

    let http = FakeHttp::default();
    http.get(
        "projects/7/merge_requests/1/changes",
        json!({ "changes": [file.clone(), file] }),
    );
    assert_eq!(client(&http).mr_changes("7", 1).await.unwrap().len(), 2);
}

#[tokio::test]
async fn mr_discussions_are_decoded() {
    let http = FakeHttp::default();
    http.get(
        "projects/group%2Frepo/merge_requests/1/discussions",
        json!([{ "id": "d1", "notes": [note_json(1, "alice", true, false)] }]),
    );
    let discussions = client(&http).mr_discussions("group/repo", 1).await.unwrap();
    assert_eq!(discussions.len(), 1);
    assert!(!discussions[0].resolved);
}

#[tokio::test]
async fn head_pipeline_uses_the_mr_head() {
    let http = FakeHttp::default();
    let mut detail = mr_json(7, "group/repo", 1);
    detail["head_pipeline"] =
        json!({ "id": 99, "status": "failed", "sha": "merge-commit", "web_url": "https://p/99" });
    http.get("projects/7/merge_requests/1", detail);
    let pipeline = client(&http).head_pipeline("7", 1).await.unwrap().unwrap();
    assert_eq!(pipeline.id, 99);
    assert_eq!(pipeline.status, "failed");
    assert_eq!(pipeline.sha, "abc123");

    let http = FakeHttp::default();
    let mut none = mr_json(7, "group/repo", 1);
    none["head_pipeline"] = Value::Null;
    http.get("projects/7/merge_requests/1", none);
    assert!(client(&http).head_pipeline("7", 1).await.unwrap().is_none());

    // A branch pipeline of an earlier push is not the head's pipeline.
    let http = FakeHttp::default();
    let mut stale = mr_json(7, "group/repo", 1);
    stale["head_pipeline"] = json!({
        "id": 98, "status": "success", "sha": "older", "ref": "feature", "web_url": "https://p/98"
    });
    http.get("projects/7/merge_requests/1", stale);
    assert!(client(&http).head_pipeline("7", 1).await.unwrap().is_none());

    // A merged results pipeline runs on a merge commit and still counts.
    let http = FakeHttp::default();
    let mut merged = mr_json(7, "group/repo", 1);
    merged["head_pipeline"] = json!({
        "id": 97, "status": "running", "sha": "merge-commit",
        "ref": "refs/merge-requests/1/merge", "web_url": "https://p/97"
    });
    http.get("projects/7/merge_requests/1", merged);
    let pipeline = client(&http).head_pipeline("7", 1).await.unwrap().unwrap();
    assert_eq!((pipeline.id, pipeline.sha.as_str()), (97, "abc123"));
}

#[tokio::test]
async fn failed_jobs_skip_allowed_failures_and_read_log_tails() {
    let http = FakeHttp::default();
    let job = |id: u64, allow: bool| {
        json!({ "id": id, "name": format!("job{id}"), "stage": "test",
                "web_url": format!("https://j/{id}"), "allow_failure": allow })
    };
    let mut jobs = vec![job(1, true)];
    jobs.extend((2..=10).map(|id| job(id, false)));
    http.get("projects/7/pipelines/99/jobs", Value::Array(jobs))
        .on(Method::Get, "projects/7/jobs/2/trace", text("boom\n"))
        .on(Method::Get, "projects/7/jobs/3/trace", status(404, ""))
        .on(Method::Get, "projects/7/jobs/4/trace", status(403, ""))
        .on(Method::Get, "projects/7/jobs/5/trace", text(""))
        .on(Method::Get, "projects/7/jobs/6/trace", text("ok"));
    let jobs = client(&http).failed_jobs("7", 99).await.unwrap();
    assert_eq!(
        jobs.iter().map(|j| j.id).collect::<Vec<_>>(),
        vec![2, 3, 4, 5, 6]
    );
    assert_eq!(jobs[0].log_tail, "boom");
    assert_eq!(jobs[1].log_tail, NO_LOG);
    assert_eq!(jobs[2].log_tail, NO_LOG);
    assert_eq!(jobs[3].log_tail, NO_LOG);
    assert!(http.lines()[0].contains("scope%5B%5D=failed"));
}

#[tokio::test]
async fn job_log_tail_asks_for_a_bounded_tail_and_caps_bytes() {
    let http = FakeHttp::default();
    let mut cut = text("partial line\nline a\nline b\n");
    cut.truncated = true;
    http.on(Method::Get, "projects/7/jobs/1/trace", cut);
    let client = client(&http);
    assert_eq!(
        client.job_log_tail("7", 1, 1000).await.unwrap(),
        "line a\nline b"
    );
    assert_eq!(client.job_log_tail("7", 1, 6).await.unwrap(), "line b");
    match http.requests()[0].limit {
        BodyLimit::Tail(n) => assert_eq!(n, TRACE_DOWNLOAD_MIN_BYTES),
        other => panic!("unexpected {other:?}"),
    }

    let http = FakeHttp::default();
    http.on(Method::Get, "projects/7/jobs/1/trace", status(500, "x"));
    let failing = self::client(&http);
    assert!(failing.job_log_tail("7", 1, 10).await.is_err());
}

#[tokio::test]
async fn search_in_a_project_uses_that_project() {
    let http = FakeHttp::default();
    http.get(
        "projects/group%2Frepo/merge_requests",
        json!([mr_json(7, "group/repo", 1)]),
    )
    .get("projects/7", project_json(7, "group/repo"));
    let found = client(&http)
        .search_mrs("flaky test", Some("group/repo"))
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(
        http.lines()[0],
        "GET projects/group%2Frepo/merge_requests?search=flaky+test&scope=all&state=all\
         &order_by=updated_at&sort=desc&per_page=20"
    );
}

#[tokio::test]
async fn search_without_a_project_stays_in_the_owners_top_level_groups() {
    let http = FakeHttp::default();
    let mut newer = mr_json(8, "other/repo", 5);
    newer["updated_at"] = json!("2026-11-21T10:00:00Z");
    http.get("groups", json!([{ "id": 1 }, { "id": 2 }]))
        .get(
            "groups/1/merge_requests",
            json!([mr_json(7, "group/repo", 1)]),
        )
        // The same MR twice is reported once.
        .get(
            "groups/2/merge_requests",
            json!([newer, mr_json(7, "group/repo", 1)]),
        )
        .get("projects/7", project_json(7, "group/repo"))
        .get("projects/8", project_json(8, "other/repo"));
    let client = client(&http);
    let found = client.search_mrs("thing", None).await.unwrap();
    assert_eq!(
        found.iter().map(|mr| mr.iid).collect::<Vec<_>>(),
        vec![5, 1]
    );
    assert!(http.lines()[0].starts_with("GET groups?top_level_only=true&min_access_level=10"));
    assert!(
        !http
            .lines()
            .iter()
            .any(|l| l.starts_with("GET merge_requests"))
    );

    // Groups are cached.
    client.search_mrs("again", None).await.unwrap();
    assert_eq!(
        http.lines()
            .iter()
            .filter(|l| l.starts_with("GET groups?"))
            .count(),
        1
    );
}

#[tokio::test]
async fn files_are_read_raw_and_bounded() {
    let http = FakeHttp::default();
    http.on(
        Method::Get,
        "projects/group%2Frepo/repository/files/src%2Fmain.rs/raw",
        text("fn main() {}\n"),
    );
    let client = client(&http);
    assert_eq!(
        client
            .file("group/repo", "/src/main.rs", Some("dev"))
            .await
            .unwrap(),
        "fn main() {}\n"
    );
    assert_eq!(
        http.lines()[0],
        "GET projects/group%2Frepo/repository/files/src%2Fmain.rs/raw?ref=dev"
    );
    assert_eq!(http.requests()[0].limit, BodyLimit::Head(FILE_MAX_BYTES));

    let http = FakeHttp::default();
    let mut long = text("abc");
    long.truncated = true;
    http.on(Method::Get, "projects/7/repository/files/big.txt/raw", long)
        .on(
            Method::Get,
            "projects/7/repository/files/logo.png/raw",
            HttpResponse {
                body: vec![0x89, b'P', b'N', b'G', 0, 1],
                ..text("")
            },
        );
    let client = self::client(&http);
    let big = client.file("7", "big.txt", None).await.unwrap();
    assert!(big.starts_with("abc\n(cut:"));
    assert_eq!(
        http.lines()[0],
        "GET projects/7/repository/files/big.txt/raw"
    );
    assert_eq!(
        client.file("7", "logo.png", None).await.unwrap(),
        BINARY_FILE
    );
    assert!(client.file("7", "..", None).await.is_err());
}

#[tokio::test]
async fn project_and_branch_lookups() {
    let http = FakeHttp::default();
    http.get("projects/group%2Frepo", project_json(7, "group/repo"))
        .get(
            "projects/7/repository/branches/standin%2Ffix",
            json!({ "name": "standin/fix" }),
        );
    let client = client(&http);
    let project = client.project("group/repo").await.unwrap();
    assert_eq!(project.default_branch, "main");
    // Cached by id too.
    assert_eq!(client.project("7").await.unwrap(), project);
    assert_eq!(http.requests().len(), 1);
    assert!(client.branch_exists("7", "standin/fix").await.unwrap());
    assert!(!client.branch_exists("7", "nope").await.unwrap());

    let http = FakeHttp::default();
    let mut empty = project_json(9, "group/empty");
    empty["default_branch"] = Value::Null;
    http.get("projects/9", empty).on(
        Method::Get,
        "projects/9/repository/branches/x",
        status(401, "bad token"),
    );
    let client = self::client(&http);
    assert!(matches!(
        client.project("9").await,
        Err(ApiError::Decode(_))
    ));
    assert!(matches!(
        client.branch_exists("9", "x").await,
        Err(ApiError::Auth(_))
    ));
}

#[tokio::test]
async fn notes_are_neutralized_and_return_links() {
    let http = FakeHttp::default();
    http.post(
        "projects/group%2Frepo/merge_requests/12/notes",
        json!({ "id": 501 }),
    )
    .post(
        "projects/7/issues/3/discussions/abc123/notes",
        json!({ "id": 502 }),
    )
    .get("projects/7", project_json(7, "group/repo"));
    let client = client(&http);
    let mr_target = NoteTarget {
        project: "group/repo".into(),
        noteable: Noteable::MergeRequest,
        iid: 12,
    };
    let url = client
        .create_note(&mr_target, "Looks fine\n/merge")
        .await
        .unwrap();
    assert_eq!(
        url,
        "https://gitlab.example.com/group/repo/-/merge_requests/12#note_501"
    );
    let sent = &http.requests()[0];
    assert_eq!(sent.method, Method::Post);
    assert_eq!(sent.json, Some(json!({ "body": "Looks fine\n\\/merge" })));

    let issue_target = NoteTarget {
        project: "7".into(),
        noteable: Noteable::Issue,
        iid: 3,
    };
    let url = client
        .reply_to_discussion(&issue_target, "abc123", "\\/approve already escaped")
        .await
        .unwrap();
    assert_eq!(
        url,
        "https://gitlab.example.com/group/repo/-/issues/3#note_502"
    );
    assert_eq!(
        http.requests()[1].json,
        Some(json!({ "body": "\\/approve already escaped" }))
    );
}

#[tokio::test]
async fn approve_sends_the_sha_and_refuses_without_one() {
    let http = FakeHttp::default();
    http.post("projects/7/merge_requests/12/approve", json!({ "id": 1 }));
    let client = client(&http);
    client.approve_mr("7", 12, "abc123").await.unwrap();
    assert_eq!(http.requests()[0].json, Some(json!({ "sha": "abc123" })));
    assert!(client.approve_mr("7", 12, "").await.is_err());
    assert_eq!(http.requests().len(), 1);

    let http = FakeHttp::default();
    http.on(
        Method::Post,
        "projects/7/merge_requests/12/approve",
        status(409, "SHA does not match HEAD of source branch"),
    );
    match self::client(&http).approve_mr("7", 12, "old").await {
        Err(ApiError::Http { status: 409, body }) => assert!(body.contains("SHA does not match")),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn create_mr_removes_the_source_branch_and_neutralizes_the_description() {
    let http = FakeHttp::default();
    http.post(
        "projects/group%2Frepo/merge_requests",
        json!({ "web_url": "https://gitlab.example.com/group/repo/-/merge_requests/13" }),
    );
    let url = client(&http)
        .create_mr(
            "group/repo",
            &NewMergeRequest {
                source_branch: "standin/fix".into(),
                target_branch: "main".into(),
                title: "fix: the thing".into(),
                description: "Body\n/assign @me".into(),
            },
        )
        .await
        .unwrap();
    assert!(url.ends_with("/merge_requests/13"));
    assert_eq!(
        http.requests()[0].json,
        Some(json!({
            "source_branch": "standin/fix",
            "target_branch": "main",
            "title": "fix: the thing",
            "description": "Body\n\\/assign @me",
            "remove_source_branch": true,
        }))
    );
}

#[tokio::test]
async fn mark_todo_done_posts_and_accepts_an_empty_body() {
    let http = FakeHttp::default();
    http.on(Method::Post, "todos/5/mark_as_done", status(201, ""));
    client(&http).mark_todo_done(5).await.unwrap();
    assert_eq!(http.lines(), vec!["POST todos/5/mark_as_done"]);
}

#[tokio::test]
async fn bad_json_is_a_decode_error() {
    let http = FakeHttp::default();
    http.on(Method::Get, "user", text("<html>login</html>"));
    assert!(matches!(client(&http).me().await, Err(ApiError::Decode(_))));
}

#[tokio::test]
async fn mr_descriptions_are_read_and_may_be_missing() {
    let http = FakeHttp::default();
    http.get(
        "projects/group%2Frepo/merge_requests/12",
        json!({ "iid": 12, "description": "Fixes the cache." }),
    )
    .get(
        "projects/group%2Frepo/merge_requests/13",
        json!({ "iid": 13, "description": null }),
    );
    let client = client(&http);
    assert_eq!(
        client.mr_description("group/repo", 12).await.unwrap(),
        "Fixes the cache."
    );
    assert_eq!(client.mr_description("group/repo", 13).await.unwrap(), "");
}
