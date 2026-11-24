//! Tests for the GitLab intake with a fake API and a fake store.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use super::*;
use crate::model::*;
use crate::traits::{GitlabUser, LocalFuture, NewMergeRequest};

// ---------------------------------------------------------------------------------------------
// Fakes
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct FakeGitlab {
    todos: RefCell<Vec<GitlabTodo>>,
    todos_fail: Cell<bool>,
    mrs: RefCell<Vec<MrRef>>,
    mrs_fail: Cell<bool>,
    discussions: RefCell<HashMap<u64, Vec<Discussion>>>,
    discussions_fail: RefCell<HashSet<u64>>,
    pipelines: RefCell<HashMap<u64, Pipeline>>,
    jobs: RefCell<HashMap<u64, Vec<FailedJob>>>,
    calls: RefCell<Vec<String>>,
}

impl FakeGitlab {
    fn log(&self, call: String) {
        self.calls.borrow_mut().push(call);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }
}

fn down() -> ApiError {
    ApiError::Network("connection reset".into())
}

impl GitlabApi for FakeGitlab {
    fn me(&self) -> LocalFuture<'_, Result<GitlabUser, ApiError>> {
        unreachable!("the intake gets the owner from its context")
    }

    fn pending_todos(&self) -> LocalFuture<'_, Result<Vec<GitlabTodo>, ApiError>> {
        Box::pin(async move {
            self.log("todos".into());
            if self.todos_fail.get() {
                return Err(down());
            }
            Ok(self.todos.borrow().clone())
        })
    }

    fn mark_todo_done(&self, _id: u64) -> LocalFuture<'_, Result<(), ApiError>> {
        unreachable!("intake never writes")
    }

    fn my_open_mrs(
        &self,
        updated_after: Option<Timestamp>,
    ) -> LocalFuture<'_, Result<Vec<MrRef>, ApiError>> {
        Box::pin(async move {
            self.log(format!(
                "mrs after {}",
                updated_after.map_or("-".into(), |t| t
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            ));
            if self.mrs_fail.get() {
                return Err(down());
            }
            Ok(self
                .mrs
                .borrow()
                .iter()
                .filter(|mr| updated_after.is_none_or(|after| mr.updated_at >= after))
                .cloned()
                .collect())
        })
    }

    fn mr<'a>(&'a self, _project: &'a str, _iid: u64) -> LocalFuture<'a, Result<MrRef, ApiError>> {
        unreachable!()
    }

    fn mr_changes<'a>(
        &'a self,
        _project: &'a str,
        _iid: u64,
    ) -> LocalFuture<'a, Result<Vec<ChangedFile>, ApiError>> {
        unreachable!()
    }

    fn mr_discussions<'a>(
        &'a self,
        _project: &'a str,
        iid: u64,
    ) -> LocalFuture<'a, Result<Vec<Discussion>, ApiError>> {
        Box::pin(async move {
            self.log(format!("discussions {iid}"));
            if self.discussions_fail.borrow().contains(&iid) {
                return Err(down());
            }
            Ok(self
                .discussions
                .borrow()
                .get(&iid)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn head_pipeline<'a>(
        &'a self,
        _project: &'a str,
        iid: u64,
    ) -> LocalFuture<'a, Result<Option<Pipeline>, ApiError>> {
        Box::pin(async move {
            self.log(format!("pipeline {iid}"));
            Ok(self.pipelines.borrow().get(&iid).cloned())
        })
    }

    fn failed_jobs<'a>(
        &'a self,
        _project: &'a str,
        pipeline_id: u64,
    ) -> LocalFuture<'a, Result<Vec<FailedJob>, ApiError>> {
        Box::pin(async move {
            self.log(format!("jobs {pipeline_id}"));
            Ok(self
                .jobs
                .borrow()
                .get(&pipeline_id)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn job_log_tail<'a>(
        &'a self,
        _project: &'a str,
        _job_id: u64,
        _max_bytes: usize,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        unreachable!()
    }

    fn search_mrs<'a>(
        &'a self,
        _query: &'a str,
        _project: Option<&'a str>,
    ) -> LocalFuture<'a, Result<Vec<MrRef>, ApiError>> {
        unreachable!()
    }

    fn file<'a>(
        &'a self,
        _project: &'a str,
        _path: &'a str,
        _git_ref: Option<&'a str>,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        unreachable!()
    }

    fn project<'a>(&'a self, _project: &'a str) -> LocalFuture<'a, Result<ProjectInfo, ApiError>> {
        unreachable!()
    }

    fn branch_exists<'a>(
        &'a self,
        _project: &'a str,
        _branch: &'a str,
    ) -> LocalFuture<'a, Result<bool, ApiError>> {
        unreachable!()
    }

    fn create_note<'a>(
        &'a self,
        _target: &'a NoteTarget,
        _body: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        unreachable!("intake never writes")
    }

    fn reply_to_discussion<'a>(
        &'a self,
        _target: &'a NoteTarget,
        _discussion_id: &'a str,
        _body: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        unreachable!("intake never writes")
    }

    fn approve_mr<'a>(
        &'a self,
        _project: &'a str,
        _iid: u64,
        _sha: &'a str,
    ) -> LocalFuture<'a, Result<(), ApiError>> {
        unreachable!("intake never writes")
    }

    fn create_mr<'a>(
        &'a self,
        _project: &'a str,
        _mr: &'a NewMergeRequest,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        unreachable!("intake never writes")
    }
}

/// Only what the intake uses: events, `has_event` and cursors.
#[derive(Default)]
struct FakeStore {
    events: RefCell<Vec<(NewEvent, EventStatus, Timestamp)>>,
    cursors: RefCell<HashMap<String, String>>,
}

impl FakeStore {
    fn statuses(&self) -> Vec<(String, EventStatus)> {
        self.events
            .borrow()
            .iter()
            .map(|(event, status, _)| (event.key.0.clone(), *status))
            .collect()
    }

    fn event(&self, key: &str) -> NewEvent {
        self.events
            .borrow()
            .iter()
            .find(|(event, _, _)| event.key.0 == key)
            .map(|(event, _, _)| event.clone())
            .unwrap_or_else(|| panic!("no event {key}"))
    }

    fn cursor_value(&self, key: &str) -> Option<String> {
        self.cursors.borrow().get(key).cloned()
    }
}

impl Store for FakeStore {
    fn insert_event(
        &self,
        event: NewEvent,
        status: EventStatus,
        due_at: Timestamp,
    ) -> Result<Option<Event>, StoreError> {
        let mut events = self.events.borrow_mut();
        if events.iter().any(|(known, _, _)| known.key == event.key) {
            return Ok(None);
        }
        let id = i64::try_from(events.len()).unwrap_or(i64::MAX) + 1;
        events.push((event.clone(), status, due_at));
        Ok(Some(Event::from_new(id, event, status)))
    }

    fn has_event(&self, key: &EventKey) -> Result<bool, StoreError> {
        Ok(self
            .events
            .borrow()
            .iter()
            .any(|(event, _, _)| &event.key == key))
    }

    fn count_events(&self, _status: EventStatus) -> Result<u64, StoreError> {
        unreachable!()
    }

    fn claim_next(&self, _now: Timestamp) -> Result<Option<WorkItem>, StoreError> {
        unreachable!()
    }

    fn finish_work(
        &self,
        _conversation: &ConversationKey,
        _event_ids: &[RowId],
        _status: EventStatus,
        _error: Option<&str>,
    ) -> Result<(), StoreError> {
        unreachable!()
    }

    fn retry_work(
        &self,
        _conversation: &ConversationKey,
        _event_ids: &[RowId],
        _retry_at: Timestamp,
    ) -> Result<(), StoreError> {
        unreachable!()
    }

    fn requeue_work(
        &self,
        _conversation: &ConversationKey,
        _event_ids: &[RowId],
        _retry_at: Timestamp,
    ) -> Result<(), StoreError> {
        unreachable!()
    }

    fn supersede_pending(
        &self,
        _key: &ConversationKey,
        _run_id: uuid::Uuid,
    ) -> Result<u64, StoreError> {
        unreachable!()
    }

    fn recover_interrupted(&self, _now: Timestamp) -> Result<u64, StoreError> {
        unreachable!()
    }

    fn recent_events(
        &self,
        _conversation: &ConversationKey,
        _limit: usize,
    ) -> Result<Vec<Event>, StoreError> {
        unreachable!()
    }

    fn conversation(&self, _key: &ConversationKey) -> Result<Option<Conversation>, StoreError> {
        unreachable!()
    }

    fn latest_owner_dm(&self, _channel: &str) -> Result<Option<Conversation>, StoreError> {
        unreachable!()
    }

    fn set_session(
        &self,
        _key: &ConversationKey,
        _session: Option<&SessionRef>,
    ) -> Result<(), StoreError> {
        unreachable!()
    }

    fn promote(&self, _event: NewEvent, _due_at: Timestamp) -> Result<Option<Event>, StoreError> {
        unreachable!()
    }

    fn set_card(&self, _key: &ConversationKey, _card: &MessageRef) -> Result<(), StoreError> {
        unreachable!()
    }

    fn insert_proposal(&self, _proposal: NewProposal) -> Result<Proposal, StoreError> {
        unreachable!()
    }

    fn proposal(&self, _id: RowId) -> Result<Option<Proposal>, StoreError> {
        unreachable!()
    }

    fn transition_proposal(
        &self,
        _id: RowId,
        _from: ProposalStatus,
        _to: ProposalStatus,
        _result: Option<&str>,
    ) -> Result<bool, StoreError> {
        unreachable!()
    }

    fn set_proposal_text(&self, _id: RowId, _text: &str) -> Result<bool, StoreError> {
        unreachable!()
    }

    fn proposals_with_status(&self, _status: ProposalStatus) -> Result<Vec<Proposal>, StoreError> {
        unreachable!()
    }

    fn pending_for(&self, _key: &ConversationKey) -> Result<Vec<Proposal>, StoreError> {
        unreachable!()
    }

    fn expire_proposals(&self, _now: Timestamp) -> Result<Vec<Proposal>, StoreError> {
        unreachable!()
    }

    fn cursor(&self, key: &str) -> Result<Option<String>, StoreError> {
        Ok(self.cursors.borrow().get(key).cloned())
    }

    fn set_cursor(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.cursors
            .borrow_mut()
            .insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    fn cached(&self, _key: &str, _version: &str) -> Result<Option<String>, StoreError> {
        unreachable!()
    }

    fn put_cached(&self, _key: &str, _version: &str, _value: &str) -> Result<(), StoreError> {
        unreachable!()
    }

    fn record_run(&self, _run: &RunRecord) -> Result<(), StoreError> {
        unreachable!()
    }

    fn usage_since(&self, _since: Timestamp) -> Result<Usage, StoreError> {
        unreachable!()
    }

    fn append_audit(&self, _entry: &AuditEntry) -> Result<(), StoreError> {
        unreachable!()
    }

    fn recent_audit(&self, _limit: usize) -> Result<Vec<AuditEntry>, StoreError> {
        unreachable!()
    }

    fn prune_before(&self, _cutoff: Timestamp) -> Result<u64, StoreError> {
        unreachable!()
    }
}

// ---------------------------------------------------------------------------------------------
// Builders
// ---------------------------------------------------------------------------------------------

fn at(text: &str) -> Timestamp {
    chrono::DateTime::parse_from_rfc3339(text)
        .unwrap()
        .with_timezone(&chrono::Utc)
}

fn now() -> Timestamp {
    at("2026-11-24T12:00:00Z")
}

fn ctx() -> GitlabIntakeContext {
    GitlabIntakeContext {
        owner_username: "owner".into(),
        trusted: ["alice".to_owned(), "ci-bot".to_owned()]
            .into_iter()
            .collect(),
        project_prefixes: vec!["group/".into()],
    }
}

fn person(username: &str) -> Actor {
    Actor {
        id: username.into(),
        name: username.to_uppercase(),
        is_bot: username.ends_with("-bot"),
    }
}

fn mr(iid: u64, updated_at: &str) -> MrRef {
    MrRef {
        project_id: 7,
        project_path: "group/repo".into(),
        iid,
        title: format!("MR {iid}"),
        web_url: format!("https://gitlab.example.com/group/repo/-/merge_requests/{iid}"),
        source_branch: format!("feature-{iid}"),
        target_branch: "main".into(),
        head_sha: format!("sha{iid}"),
        author: "owner".into(),
        ssh_url: "git@gitlab.example.com:group/repo.git".into(),
        from_fork: false,
        open: true,
        draft: false,
        updated_at: at(updated_at),
    }
}

fn note(id: u64, author: &str) -> Note {
    Note {
        id,
        author: person(author),
        body: format!("note {id}"),
        file: None,
        line: None,
        system: false,
        created_at: at("2026-11-24T11:00:00Z") + chrono::Duration::seconds(id as i64),
    }
}

fn thread(id: &str, notes: Vec<Note>) -> Discussion {
    Discussion {
        id: id.into(),
        resolvable: true,
        resolved: false,
        notes,
    }
}

fn todo(id: u64, action: TodoAction, author: &str, project: &str) -> GitlabTodo {
    GitlabTodo {
        id,
        action,
        target_type: TodoTargetType::MergeRequest,
        project_id: 7,
        project_path: project.into(),
        iid: 40 + id,
        target_title: "Something".into(),
        target_url: "https://gitlab.example.com/x".into(),
        author: person(author),
        body: "@owner look".into(),
        created_at: at("2026-11-24T10:00:00Z"),
    }
}

fn pipeline(id: u64, status: &str, sha: &str) -> Pipeline {
    Pipeline {
        id,
        status: status.into(),
        sha: sha.into(),
        web_url: format!("https://gitlab.example.com/p/{id}"),
    }
}

fn job(id: u64) -> FailedJob {
    FailedJob {
        id,
        name: "test".into(),
        stage: "test".into(),
        web_url: format!("https://gitlab.example.com/j/{id}"),
        log_tail: "assertion failed".into(),
    }
}

/// A store whose baseline is already done, so events come in as `New`.
fn baselined() -> FakeStore {
    let store = FakeStore::default();
    store
        .set_cursor(BASELINE_CURSOR, "2026-11-01T00:00:00Z")
        .unwrap();
    store
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn the_first_poll_records_the_backlog_as_skipped() {
    let api = FakeGitlab::default();
    api.todos
        .borrow_mut()
        .push(todo(1, TodoAction::Mentioned, "bob", "group/repo"));
    api.mrs.borrow_mut().push(mr(1, "2026-11-20T10:00:00Z"));
    api.discussions
        .borrow_mut()
        .insert(1, vec![thread("d1", vec![note(100, "bob")])]);
    api.pipelines
        .borrow_mut()
        .insert(1, pipeline(9, "failed", "sha1"));
    let store = FakeStore::default();

    let report = poll(&api, &store, &ctx(), now()).await.unwrap();

    assert_eq!(report.inserted, 0);
    assert_eq!(report.skipped, 3);
    assert!(report.failures.is_empty());
    assert!(
        store
            .statuses()
            .iter()
            .all(|(_, status)| *status == EventStatus::Skipped)
    );
    // No job logs are downloaded for the backlog.
    assert!(!api.calls().iter().any(|c| c.starts_with("jobs")));
    assert!(store.cursor_value(BASELINE_CURSOR).is_some());
    assert_eq!(
        store
            .cursor_value("gitlab_mr_seen_note:group/repo!1")
            .as_deref(),
        Some("100")
    );
    assert_eq!(
        store.cursor_value(MRS_CURSOR).as_deref(),
        Some("2026-11-20T10:00:00.000Z")
    );
}

#[tokio::test]
async fn a_first_poll_with_a_failure_takes_the_baseline_again() {
    let api = FakeGitlab::default();
    api.todos_fail.set(true);
    let store = FakeStore::default();
    let report = poll(&api, &store, &ctx(), now()).await.unwrap();
    assert_eq!(report.failures.len(), 1);
    assert!(report.failures[0].starts_with("listing todos"));
    assert!(store.cursor_value(BASELINE_CURSOR).is_none());
    // The MR step still ran.
    assert!(api.calls().iter().any(|c| c.starts_with("mrs")));
}

#[tokio::test]
async fn todos_become_events_with_keys_conversations_and_trust() {
    let api = FakeGitlab::default();
    {
        let mut todos = api.todos.borrow_mut();
        todos.push(todo(1, TodoAction::ReviewRequested, "alice", "group/repo"));
        todos.push(todo(2, TodoAction::Mentioned, "bob", "group/sub/repo"));
        // Outside the allowed projects: remembered as skipped.
        todos.push(todo(3, TodoAction::Mentioned, "bob", "elsewhere/repo"));
        // The owner's own todo: dropped.
        todos.push(todo(4, TodoAction::Marked, "owner", "group/repo"));
        // A failed build GitLab filed under the owner: kept.
        todos.push(todo(5, TodoAction::BuildFailed, "owner", "group/repo"));
        // A commit todo: no conversation, dropped.
        let mut commit = todo(6, TodoAction::Mentioned, "bob", "group/repo");
        commit.target_type = TodoTargetType::Other;
        todos.push(commit);
        // A bot in the trusted list is still Other.
        todos.push(todo(7, TodoAction::Mentioned, "ci-bot", "group/repo"));
    }
    let store = baselined();

    let report = poll(&api, &store, &ctx(), now()).await.unwrap();

    assert_eq!(report.inserted, 4);
    assert_eq!(report.skipped, 1);
    assert_eq!(
        store.statuses(),
        vec![
            ("todo:1".to_owned(), EventStatus::New),
            ("todo:2".to_owned(), EventStatus::New),
            ("todo:3".to_owned(), EventStatus::Skipped),
            ("todo:5".to_owned(), EventStatus::New),
            ("todo:7".to_owned(), EventStatus::New),
        ]
    );
    let first = store.event("todo:1");
    assert_eq!(first.conversation.to_string(), "gitlab:group/repo!41");
    assert_eq!(first.trust, Trust::Trusted);
    assert_eq!(first.sender.id, "alice");
    assert_eq!(first.received_at, now());
    assert_eq!(store.event("todo:2").trust, Trust::Other);
    assert_eq!(store.event("todo:5").trust, Trust::Other);
    assert_eq!(store.event("todo:7").trust, Trust::Other);
    // Work waits for the burst to go quiet.
    let due = store.events.borrow()[0].2;
    assert_eq!(due, now() + chrono::Duration::seconds(90));

    // The same todos on the next poll insert nothing.
    let again = poll(&api, &store, &ctx(), now()).await.unwrap();
    assert_eq!((again.inserted, again.skipped), (0, 0));
}

#[test]
fn issue_todos_use_the_issue_conversation() {
    let mut issue = todo(1, TodoAction::Assigned, "bob", "group/repo");
    issue.target_type = TodoTargetType::Issue;
    let event = todo_event(issue, &ctx(), now()).unwrap();
    assert_eq!(event.conversation.to_string(), "gitlab:group/repo#41");
    assert_eq!(event.key.0, "todo:1");
}

#[test]
fn comment_events_pick_new_threads_waiting_on_the_owner() {
    let mut system = note(105, "bob");
    system.system = true;
    let mut resolved = thread("resolved", vec![note(120, "bob")]);
    resolved.resolved = true;
    let mut plain = thread("plain", vec![note(130, "bob")]);
    plain.resolvable = false;
    let discussions = vec![
        // Waiting on the owner, with a system note that is dropped.
        thread("a", vec![note(101, "alice"), system]),
        // The owner answered last: waiting on the reviewer.
        thread("b", vec![note(102, "bob"), note(103, "owner")]),
        // Already handed to a run.
        thread("c", vec![note(90, "carol")]),
        thread("d", vec![note(104, "owner"), note(110, "dave")]),
        resolved,
        plain,
    ];
    let event = mr_comment_event(
        &mr(1, "2026-11-24T11:00:00Z"),
        &discussions,
        Some(100),
        &ctx(),
        now(),
    )
    .unwrap();
    assert_eq!(event.key.0, "mr-note:group/repo!1:110");
    assert_eq!(event.conversation.to_string(), "gitlab:group/repo!1");
    assert_eq!(event.sender.id, "dave");
    assert_eq!(event.trust, Trust::Other);
    assert_eq!(event.occurred_at, note(110, "dave").created_at);
    match event.payload {
        EventPayload::MrComment { discussions, .. } => {
            let ids: Vec<_> = discussions.iter().map(|d| d.id.as_str()).collect();
            assert_eq!(ids, vec!["a", "d"]);
            assert_eq!(discussions[0].notes.len(), 1);
        }
        other => panic!("unexpected {other:?}"),
    }

    assert!(
        mr_comment_event(
            &mr(1, "2026-11-24T11:00:00Z"),
            &discussions,
            Some(110),
            &ctx(),
            now()
        )
        .is_none()
    );
}

#[tokio::test]
async fn new_comments_are_handled_once() {
    let api = FakeGitlab::default();
    api.mrs.borrow_mut().push(mr(1, "2026-11-24T11:00:00Z"));
    api.discussions
        .borrow_mut()
        .insert(1, vec![thread("d1", vec![note(200, "alice")])]);
    let store = baselined();

    let report = poll(&api, &store, &ctx(), now()).await.unwrap();
    assert_eq!(report.inserted, 1);
    let event = store.event("mr-note:group/repo!1:200");
    assert_eq!(event.trust, Trust::Trusted);
    assert_eq!(
        store
            .cursor_value("gitlab_mr_seen_note:group/repo!1")
            .as_deref(),
        Some("200")
    );

    // A second poll with the same notes adds nothing; a newer reply adds one event.
    poll(&api, &store, &ctx(), now()).await.unwrap();
    assert_eq!(store.events.borrow().len(), 1);
    api.discussions.borrow_mut().insert(
        1,
        vec![thread("d1", vec![note(200, "alice"), note(201, "bob")])],
    );
    let report = poll(&api, &store, &ctx(), now()).await.unwrap();
    assert_eq!(report.inserted, 1);
    store.event("mr-note:group/repo!1:201");
}

#[tokio::test]
async fn a_failed_pipeline_downloads_jobs_once() {
    let api = FakeGitlab::default();
    api.mrs.borrow_mut().push(mr(1, "2026-11-24T11:00:00Z"));
    api.pipelines
        .borrow_mut()
        .insert(1, pipeline(9, "failed", "sha1"));
    api.jobs.borrow_mut().insert(9, vec![job(50)]);
    let store = baselined();

    let report = poll(&api, &store, &ctx(), now()).await.unwrap();
    assert_eq!(report.inserted, 1);
    let event = store.event("pipeline:group/repo!1:9");
    assert_eq!(event.trust, Trust::Other);
    assert!(event.sender.is_bot);
    match event.payload {
        EventPayload::MrPipelineFailed { jobs, pipeline, .. } => {
            assert_eq!(jobs, vec![job(50)]);
            assert_eq!(pipeline.id, 9);
        }
        other => panic!("unexpected {other:?}"),
    }

    poll(&api, &store, &ctx(), now()).await.unwrap();
    let job_calls = api.calls().iter().filter(|c| c.starts_with("jobs")).count();
    assert_eq!(job_calls, 1);
}

#[tokio::test]
async fn pipelines_without_blocking_jobs_forks_and_green_runs_make_no_event() {
    let api = FakeGitlab::default();
    {
        let mut mrs = api.mrs.borrow_mut();
        mrs.push(mr(1, "2026-11-24T11:00:00Z"));
        let mut fork = mr(2, "2026-11-24T11:00:00Z");
        fork.from_fork = true;
        mrs.push(fork);
        mrs.push(mr(3, "2026-11-24T11:00:00Z"));
    }
    {
        let mut pipelines = api.pipelines.borrow_mut();
        pipelines.insert(1, pipeline(9, "failed", "sha1"));
        pipelines.insert(2, pipeline(10, "failed", "sha2"));
        pipelines.insert(3, pipeline(11, "success", "sha3"));
    }
    let store = baselined();
    let report = poll(&api, &store, &ctx(), now()).await.unwrap();
    assert_eq!(report.inserted, 0);
    assert!(!api.calls().contains(&"pipeline 2".to_owned()));
}

#[tokio::test]
async fn the_cursor_waits_for_running_pipelines_and_stale_heads() {
    let api = FakeGitlab::default();
    {
        let mut mrs = api.mrs.borrow_mut();
        mrs.push(mr(1, "2026-11-24T09:00:00Z"));
        mrs.push(mr(2, "2026-11-24T10:00:00Z"));
        mrs.push(mr(3, "2026-11-24T11:00:00Z"));
    }
    {
        let mut pipelines = api.pipelines.borrow_mut();
        pipelines.insert(1, pipeline(7, "success", "sha1"));
        pipelines.insert(2, pipeline(8, "running", "sha2"));
        pipelines.insert(3, pipeline(9, "success", "sha3"));
    }
    let store = baselined();
    poll(&api, &store, &ctx(), now()).await.unwrap();
    assert_eq!(
        store.cursor_value(MRS_CURSOR).as_deref(),
        Some("2026-11-24T09:59:59.999Z")
    );

    // The pipeline fails later without touching the MR. The next poll still sees it.
    api.pipelines
        .borrow_mut()
        .insert(2, pipeline(8, "failed", "sha2"));
    api.jobs.borrow_mut().insert(8, vec![job(1)]);
    let report = poll(&api, &store, &ctx(), now()).await.unwrap();
    assert_eq!(report.inserted, 1);
    assert!(
        api.calls()
            .contains(&"mrs after 2026-11-24T09:59:59.999Z".to_owned())
    );
    assert_eq!(
        store.cursor_value(MRS_CURSOR).as_deref(),
        Some("2026-11-24T11:00:00.000Z")
    );

    // A head that moved after listing also holds the cursor.
    api.pipelines
        .borrow_mut()
        .insert(3, pipeline(10, "failed", "newer-sha"));
    poll(&api, &store, &ctx(), now()).await.unwrap();
    assert_eq!(
        store.cursor_value(MRS_CURSOR).as_deref(),
        Some("2026-11-24T10:59:59.999Z")
    );
}

#[tokio::test]
async fn a_fresh_push_without_a_pipeline_yet_holds_the_cursor() {
    let api = FakeGitlab::default();
    {
        let mut mrs = api.mrs.borrow_mut();
        // No CI at all: settled long ago.
        mrs.push(mr(1, "2026-11-24T09:00:00Z"));
        // Pushed seconds before the poll; GitLab has not created the pipeline yet.
        mrs.push(mr(2, "2026-11-24T11:59:50Z"));
    }
    let store = baselined();
    poll(&api, &store, &ctx(), now()).await.unwrap();
    assert_eq!(
        store.cursor_value(MRS_CURSOR).as_deref(),
        Some("2026-11-24T11:59:49.999Z")
    );

    // The pipeline appears and fails without touching the MR. The next poll still sees it.
    api.pipelines
        .borrow_mut()
        .insert(2, pipeline(8, "failed", "sha2"));
    api.jobs.borrow_mut().insert(8, vec![job(1)]);
    let later = now() + chrono::Duration::minutes(10);
    let report = poll(&api, &store, &ctx(), later).await.unwrap();
    assert_eq!(report.inserted, 1);
    assert_eq!(
        store.cursor_value(MRS_CURSOR).as_deref(),
        Some("2026-11-24T11:59:50.000Z")
    );
}

#[tokio::test]
async fn one_failing_mr_does_not_stop_the_others() {
    let api = FakeGitlab::default();
    {
        let mut mrs = api.mrs.borrow_mut();
        mrs.push(mr(1, "2026-11-24T09:00:00Z"));
        mrs.push(mr(2, "2026-11-24T10:00:00Z"));
    }
    api.discussions_fail.borrow_mut().insert(1);
    api.discussions
        .borrow_mut()
        .insert(2, vec![thread("d", vec![note(300, "bob")])]);
    let store = baselined();

    let report = poll(&api, &store, &ctx(), now()).await.unwrap();
    assert_eq!(report.inserted, 1);
    assert_eq!(report.failures.len(), 1);
    assert!(
        report.failures[0].starts_with("comment check for group/repo!1"),
        "{:?}",
        report.failures
    );
    assert_eq!(
        store.cursor_value(MRS_CURSOR).as_deref(),
        Some("2026-11-24T08:59:59.999Z")
    );
}

#[tokio::test]
async fn a_failed_listing_keeps_the_cursor() {
    let api = FakeGitlab::default();
    api.mrs_fail.set(true);
    let store = baselined();
    store
        .set_cursor(MRS_CURSOR, "2026-11-23T00:00:00.000Z")
        .unwrap();
    let report = poll(&api, &store, &ctx(), now()).await.unwrap();
    assert_eq!(report.failures.len(), 1);
    assert_eq!(
        store.cursor_value(MRS_CURSOR).as_deref(),
        Some("2026-11-23T00:00:00.000Z")
    );
    assert_eq!(
        api.calls(),
        vec!["todos", "mrs after 2026-11-23T00:00:00.000Z"]
    );
}

#[tokio::test]
async fn mrs_outside_the_allowed_projects_are_not_read() {
    let api = FakeGitlab::default();
    let mut outside = mr(1, "2026-11-24T11:00:00Z");
    outside.project_path = "elsewhere/repo".into();
    api.mrs.borrow_mut().push(outside);
    let store = baselined();
    poll(&api, &store, &ctx(), now()).await.unwrap();
    assert_eq!(api.calls(), vec!["todos", "mrs after -"]);
    assert_eq!(
        store.cursor_value(MRS_CURSOR).as_deref(),
        Some("2026-11-24T11:00:00.000Z")
    );
}

#[tokio::test]
async fn a_garbled_cursor_reads_every_mr() {
    let api = FakeGitlab::default();
    let store = baselined();
    store.set_cursor(MRS_CURSOR, "not a time").unwrap();
    poll(&api, &store, &ctx(), now()).await.unwrap();
    assert!(api.calls().contains(&"mrs after -".to_owned()));
}

#[test]
fn pipeline_events_are_never_trusted() {
    let mut context = ctx();
    context.trusted.insert("gitlab-ci".into());
    let event = pipeline_event(
        &mr(1, "2026-11-24T11:00:00Z"),
        &pipeline(9, "failed", "sha1"),
        vec![job(1)],
        &context,
        now(),
    );
    assert_eq!(event.trust, Trust::Other);
    assert_eq!(event.key.0, "pipeline:group/repo!1:9");
    assert_eq!(event.occurred_at, now());
}

#[test]
fn an_empty_owner_name_matches_nobody() {
    let context = GitlabIntakeContext {
        owner_username: String::new(),
        trusted: HashSet::new(),
        project_prefixes: Vec::new(),
    };
    assert!(!context.is_owner(""));
}
