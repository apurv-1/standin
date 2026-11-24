//! Fakes for the executor and handler tests. Compiled only for tests.
//!
//! Every fake records the calls it gets as short strings, so a test can assert on what went out,
//! and answers from data the test sets up. None of them touch the network, the Keychain, git or a
//! real `claude` binary.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::model::*;
use crate::traits::*;

pub fn at(text: &str) -> Timestamp {
    DateTime::parse_from_rfc3339(text)
        .unwrap()
        .with_timezone(&Utc)
}

pub fn t0() -> Timestamp {
    at("2026-03-01T10:00:00Z")
}

pub fn actor(id: &str) -> Actor {
    Actor {
        id: id.into(),
        name: format!("name-{id}"),
        is_bot: false,
    }
}

pub fn mr_ref(project: &str, iid: u64, head: &str) -> MrRef {
    MrRef {
        project_id: 7,
        project_path: project.into(),
        iid,
        title: "Add the thing".into(),
        web_url: format!("https://gitlab.example.com/{project}/-/merge_requests/{iid}"),
        source_branch: "feature".into(),
        target_branch: "main".into(),
        head_sha: head.into(),
        author: "alice".into(),
        ssh_url: format!("git@gitlab.example.com:{project}.git"),
        from_fork: false,
        open: true,
        draft: false,
        updated_at: t0(),
    }
}

pub fn project_info(path: &str) -> ProjectInfo {
    ProjectInfo {
        id: 7,
        path: path.into(),
        ssh_url: format!("git@gitlab.example.com:{path}.git"),
        default_branch: "main".into(),
    }
}

pub fn slack_message(
    channel: &str,
    ts: &str,
    thread: Option<&str>,
    user: &str,
    text: &str,
) -> SlackMessage {
    SlackMessage {
        channel: channel.into(),
        ts: ts.into(),
        thread_ts: thread.map(str::to_owned),
        user: Some(user.into()),
        bot_id: None,
        team: Some("T1".into()),
        subtype: None,
        channel_type: Some("channel".into()),
        text: text.into(),
        permalink: None,
    }
}

// ---------------------------------------------------------------------------------------------
// Slack
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
pub struct FakeSlack {
    pub calls: RefCell<Vec<String>>,
    pub posts: RefCell<Vec<(SlackIdentity, OutgoingMessage)>>,
    /// Message edits, as the message and the blocks it was given.
    pub updates: RefCell<Vec<(MessageRef, Option<serde_json::Value>)>>,
    pub threads: RefCell<HashMap<(String, String), Vec<SlackMessage>>>,
    pub history: RefCell<HashMap<String, Vec<SlackMessage>>>,
    pub fail_posts: Cell<bool>,
    pub fail_threads: Cell<bool>,
}

impl FakeSlack {
    pub fn set_thread(&self, channel: &str, ts: &str, messages: Vec<SlackMessage>) {
        self.threads
            .borrow_mut()
            .insert((channel.into(), ts.into()), messages);
    }
}

fn ready<'a, T: 'a>(value: T) -> LocalFuture<'a, T> {
    Box::pin(async move { value })
}

impl SlackApi for FakeSlack {
    fn auth_test(&self, identity: SlackIdentity) -> LocalFuture<'_, Result<SlackAuth, ApiError>> {
        self.calls
            .borrow_mut()
            .push(format!("auth_test {identity:?}"));
        ready(Ok(SlackAuth {
            user_id: match identity {
                SlackIdentity::Owner => "UOWNER".into(),
                SlackIdentity::Bot => "UBOT".into(),
            },
            team_id: "T1".into(),
            bot_id: None,
        }))
    }

    fn open_dm<'a>(&'a self, user_id: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
        self.calls.borrow_mut().push(format!("open_dm {user_id}"));
        ready(Ok("DBOT".into()))
    }

    fn post_message<'a>(
        &'a self,
        identity: SlackIdentity,
        message: &'a OutgoingMessage,
    ) -> LocalFuture<'a, Result<MessageRef, ApiError>> {
        if self.fail_posts.get() {
            return ready(Err(ApiError::Slack("channel_not_found".into())));
        }
        self.posts.borrow_mut().push((identity, message.clone()));
        ready(Ok(MessageRef {
            channel: message.channel.clone(),
            ts: "1772359200.000900".into(),
        }))
    }

    fn update_message<'a>(
        &'a self,
        at: &'a MessageRef,
        _text: &'a str,
        blocks: Option<&'a serde_json::Value>,
    ) -> LocalFuture<'a, Result<(), ApiError>> {
        self.updates
            .borrow_mut()
            .push((at.clone(), blocks.cloned()));
        ready(Ok(()))
    }

    fn open_view<'a>(
        &'a self,
        _trigger_id: &'a str,
        _view: &'a serde_json::Value,
    ) -> LocalFuture<'a, Result<(), ApiError>> {
        ready(Err(ApiError::NotFound("not faked".into())))
    }

    fn search_messages<'a>(
        &'a self,
        _query: &'a str,
        _page: u32,
    ) -> LocalFuture<'a, Result<SearchPage, ApiError>> {
        ready(Err(ApiError::NotFound("not faked".into())))
    }

    fn thread<'a>(
        &'a self,
        channel: &'a str,
        thread_ts: &'a str,
        _limit: u32,
    ) -> LocalFuture<'a, Result<Vec<SlackMessage>, ApiError>> {
        self.calls
            .borrow_mut()
            .push(format!("thread {channel} {thread_ts}"));
        if self.fail_threads.get() {
            return ready(Err(ApiError::Network("reset".into())));
        }
        let found = self
            .threads
            .borrow()
            .get(&(channel.to_owned(), thread_ts.to_owned()))
            .cloned();
        ready(found.ok_or_else(|| ApiError::NotFound("thread".into())))
    }

    fn history<'a>(
        &'a self,
        channel: &'a str,
        _before_ts: Option<&'a str>,
        limit: u32,
    ) -> LocalFuture<'a, Result<Vec<SlackMessage>, ApiError>> {
        self.calls
            .borrow_mut()
            .push(format!("history {channel} {limit}"));
        ready(Ok(self
            .history
            .borrow()
            .get(channel)
            .cloned()
            .unwrap_or_default()))
    }

    fn user_name<'a>(&'a self, user_id: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
        ready(Ok(format!("name-{user_id}")))
    }

    fn channel_name<'a>(&'a self, channel: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
        ready(Ok(if channel.starts_with('D') {
            String::new()
        } else {
            format!("#chan-{channel}")
        }))
    }

    fn permalink<'a>(
        &'a self,
        channel: &'a str,
        ts: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        ready(Ok(format!(
            "https://acme.slack.com/archives/{channel}/p{}",
            ts.replace('.', "")
        )))
    }

    fn socket_url(&self) -> LocalFuture<'_, Result<url::Url, ApiError>> {
        ready(Err(ApiError::NotFound("not faked".into())))
    }
}

// ---------------------------------------------------------------------------------------------
// GitLab
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
pub struct FakeGitlab {
    pub calls: RefCell<Vec<String>>,
    pub mrs: RefCell<HashMap<(String, u64), MrRef>>,
    pub discussions: RefCell<HashMap<(String, u64), Vec<Discussion>>>,
    pub changes: RefCell<Vec<ChangedFile>>,
    pub pipeline: RefCell<Option<Pipeline>>,
    pub jobs: RefCell<Vec<FailedJob>>,
    pub branches: RefCell<Vec<String>>,
    pub fail_mark_todo: Cell<bool>,
    pub fail_create_mr: Cell<bool>,
}

impl FakeGitlab {
    pub fn with_mr(mr: MrRef) -> FakeGitlab {
        let gitlab = FakeGitlab::default();
        gitlab
            .mrs
            .borrow_mut()
            .insert((mr.project_path.clone(), mr.iid), mr);
        gitlab
    }

    pub fn log(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }

    fn note(&self, text: String) {
        self.calls.borrow_mut().push(text);
    }
}

impl GitlabApi for FakeGitlab {
    fn me(&self) -> LocalFuture<'_, Result<GitlabUser, ApiError>> {
        ready(Ok(GitlabUser {
            id: 1,
            username: "owner".into(),
        }))
    }

    fn pending_todos(&self) -> LocalFuture<'_, Result<Vec<GitlabTodo>, ApiError>> {
        ready(Ok(vec![]))
    }

    fn mark_todo_done(&self, id: u64) -> LocalFuture<'_, Result<(), ApiError>> {
        self.note(format!("mark_todo_done {id}"));
        ready(if self.fail_mark_todo.get() {
            Err(ApiError::Http {
                status: 500,
                body: String::new(),
            })
        } else {
            Ok(())
        })
    }

    fn my_open_mrs(
        &self,
        _updated_after: Option<Timestamp>,
    ) -> LocalFuture<'_, Result<Vec<MrRef>, ApiError>> {
        ready(Ok(vec![]))
    }

    fn mr<'a>(&'a self, project: &'a str, iid: u64) -> LocalFuture<'a, Result<MrRef, ApiError>> {
        self.note(format!("mr {project}!{iid}"));
        let found = self.mrs.borrow().get(&(project.to_owned(), iid)).cloned();
        ready(found.ok_or_else(|| ApiError::NotFound("mr".into())))
    }

    fn mr_changes<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
    ) -> LocalFuture<'a, Result<Vec<ChangedFile>, ApiError>> {
        self.note(format!("mr_changes {project}!{iid}"));
        ready(Ok(self.changes.borrow().clone()))
    }

    fn mr_discussions<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
    ) -> LocalFuture<'a, Result<Vec<Discussion>, ApiError>> {
        self.note(format!("mr_discussions {project}!{iid}"));
        ready(Ok(self
            .discussions
            .borrow()
            .get(&(project.to_owned(), iid))
            .cloned()
            .unwrap_or_default()))
    }

    fn head_pipeline<'a>(
        &'a self,
        _project: &'a str,
        _iid: u64,
    ) -> LocalFuture<'a, Result<Option<Pipeline>, ApiError>> {
        ready(Ok(self.pipeline.borrow().clone()))
    }

    fn failed_jobs<'a>(
        &'a self,
        _project: &'a str,
        pipeline_id: u64,
    ) -> LocalFuture<'a, Result<Vec<FailedJob>, ApiError>> {
        self.note(format!("failed_jobs {pipeline_id}"));
        ready(Ok(self.jobs.borrow().clone()))
    }

    fn job_log_tail<'a>(
        &'a self,
        _project: &'a str,
        _job_id: u64,
        _max_bytes: usize,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        ready(Ok(String::new()))
    }

    fn search_mrs<'a>(
        &'a self,
        _query: &'a str,
        _project: Option<&'a str>,
    ) -> LocalFuture<'a, Result<Vec<MrRef>, ApiError>> {
        ready(Ok(vec![]))
    }

    fn file<'a>(
        &'a self,
        _project: &'a str,
        _path: &'a str,
        _git_ref: Option<&'a str>,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        ready(Err(ApiError::NotFound("file".into())))
    }

    fn project<'a>(&'a self, project: &'a str) -> LocalFuture<'a, Result<ProjectInfo, ApiError>> {
        self.note(format!("project {project}"));
        ready(Ok(project_info(project)))
    }

    fn branch_exists<'a>(
        &'a self,
        project: &'a str,
        branch: &'a str,
    ) -> LocalFuture<'a, Result<bool, ApiError>> {
        self.note(format!("branch_exists {project} {branch}"));
        ready(Ok(self.branches.borrow().iter().any(|b| b == branch)))
    }

    fn create_note<'a>(
        &'a self,
        target: &'a NoteTarget,
        body: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        self.note(format!(
            "create_note {:?} {}{} {body}",
            target.noteable, target.project, target.iid
        ));
        ready(Ok("https://gitlab.example.com/note/1".into()))
    }

    fn reply_to_discussion<'a>(
        &'a self,
        target: &'a NoteTarget,
        discussion_id: &'a str,
        body: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        self.note(format!(
            "reply {}{} {discussion_id} {body}",
            target.project, target.iid
        ));
        ready(Ok("https://gitlab.example.com/note/2".into()))
    }

    fn approve_mr<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
        sha: &'a str,
    ) -> LocalFuture<'a, Result<(), ApiError>> {
        self.note(format!("approve {project}!{iid} {sha}"));
        ready(Ok(()))
    }

    fn create_mr<'a>(
        &'a self,
        project: &'a str,
        mr: &'a NewMergeRequest,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        self.note(format!(
            "create_mr {project} {}->{} {} | {}",
            mr.source_branch, mr.target_branch, mr.title, mr.description
        ));
        if self.fail_create_mr.get() {
            return ready(Err(ApiError::Http {
                status: 409,
                body: "conflict".into(),
            }));
        }
        ready(Ok(format!(
            "https://gitlab.example.com/{project}/-/merge_requests/9"
        )))
    }
}

// ---------------------------------------------------------------------------------------------
// Repos
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
pub struct FakeRepos {
    pub calls: RefCell<Vec<String>>,
    pub commit: RefCell<Option<Commit>>,
    pub push_error: RefCell<Option<RepoError>>,
}

impl FakeRepos {
    pub fn log(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }
}

impl Repos for FakeRepos {
    fn worktree<'a>(
        &'a self,
        project: &'a ProjectInfo,
        git_ref: &'a str,
    ) -> LocalFuture<'a, Result<Worktree, RepoError>> {
        self.calls
            .borrow_mut()
            .push(format!("worktree {} {git_ref}", project.path));
        ready(Ok(Worktree {
            dir: PathBuf::from("/state/worktrees/w1"),
            base_sha: "base000".into(),
        }))
    }

    fn commit_all<'a>(
        &'a self,
        worktree: &'a Path,
        message: &'a str,
    ) -> LocalFuture<'a, Result<Option<Commit>, RepoError>> {
        self.calls
            .borrow_mut()
            .push(format!("commit {} {message}", worktree.display()));
        // One commit per worktree: a second call finds nothing left to commit.
        ready(Ok(self.commit.borrow_mut().take()))
    }

    fn push<'a>(&'a self, change: &'a PreparedChange) -> LocalFuture<'a, Result<(), RepoError>> {
        self.calls.borrow_mut().push(format!(
            "push {} {} {:?}",
            change.branch, change.commit_sha, change.base_sha
        ));
        ready(match self.push_error.borrow_mut().take() {
            Some(err) => Err(err),
            None => Ok(()),
        })
    }

    fn remove<'a>(&'a self, worktree: &'a Path) -> LocalFuture<'a, Result<(), RepoError>> {
        self.calls
            .borrow_mut()
            .push(format!("remove {}", worktree.display()));
        ready(Ok(()))
    }

    fn sweep<'a>(&'a self, _keep: &'a [PathBuf]) -> LocalFuture<'a, Result<(), RepoError>> {
        ready(Ok(()))
    }
}

// ---------------------------------------------------------------------------------------------
// Store: only what the executor and handlers use. Everything else answers with a corrupt-row
// error, so a test that reaches it fails loudly instead of passing by accident.
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
pub struct FakeStore {
    pub audit: RefCell<Vec<AuditEntry>>,
    pub cache: RefCell<BTreeMap<String, (String, String)>>,
    pub events: RefCell<Vec<Event>>,
    pub pending: RefCell<Vec<Proposal>>,
    pub runs: RefCell<Vec<RunRecord>>,
    pub sessions: RefCell<Vec<(ConversationKey, Option<SessionRef>)>>,
}

fn not_faked<T>(what: &str) -> Result<T, StoreError> {
    Err(StoreError::Corrupt(format!("{what} is not faked")))
}

impl Store for FakeStore {
    fn insert_event(
        &self,
        _event: NewEvent,
        _status: EventStatus,
        _due_at: Timestamp,
    ) -> Result<Option<Event>, StoreError> {
        not_faked("insert_event")
    }
    fn has_event(&self, _key: &EventKey) -> Result<bool, StoreError> {
        not_faked("has_event")
    }
    fn count_events(&self, _status: EventStatus) -> Result<u64, StoreError> {
        not_faked("count_events")
    }
    fn claim_next(&self, _now: Timestamp) -> Result<Option<WorkItem>, StoreError> {
        not_faked("claim_next")
    }
    fn finish_work(
        &self,
        _conversation: &ConversationKey,
        _event_ids: &[RowId],
        _status: EventStatus,
        _error: Option<&str>,
    ) -> Result<(), StoreError> {
        not_faked("finish_work")
    }
    fn retry_work(
        &self,
        _conversation: &ConversationKey,
        _event_ids: &[RowId],
        _retry_at: Timestamp,
    ) -> Result<(), StoreError> {
        not_faked("retry_work")
    }
    fn requeue_work(
        &self,
        _conversation: &ConversationKey,
        _event_ids: &[RowId],
        _retry_at: Timestamp,
    ) -> Result<(), StoreError> {
        not_faked("requeue_work")
    }
    fn recover_interrupted(&self, _now: Timestamp) -> Result<u64, StoreError> {
        not_faked("recover_interrupted")
    }
    fn recent_events(
        &self,
        conversation: &ConversationKey,
        limit: usize,
    ) -> Result<Vec<Event>, StoreError> {
        let events: Vec<Event> = self
            .events
            .borrow()
            .iter()
            .filter(|e| &e.conversation == conversation)
            .cloned()
            .collect();
        let skip = events.len().saturating_sub(limit);
        Ok(events.into_iter().skip(skip).collect())
    }
    fn conversation(&self, _key: &ConversationKey) -> Result<Option<Conversation>, StoreError> {
        not_faked("conversation")
    }
    fn latest_owner_dm(&self, _channel: &str) -> Result<Option<Conversation>, StoreError> {
        not_faked("latest_owner_dm")
    }
    fn set_session(
        &self,
        key: &ConversationKey,
        session: Option<&SessionRef>,
    ) -> Result<(), StoreError> {
        self.sessions
            .borrow_mut()
            .push((key.clone(), session.cloned()));
        Ok(())
    }
    fn promote(&self, _event: NewEvent, _due_at: Timestamp) -> Result<Option<Event>, StoreError> {
        not_faked("promote")
    }
    fn set_card(&self, _key: &ConversationKey, _card: &MessageRef) -> Result<(), StoreError> {
        not_faked("set_card")
    }
    fn insert_proposal(&self, _proposal: NewProposal) -> Result<Proposal, StoreError> {
        not_faked("insert_proposal")
    }
    fn supersede_pending(&self, _key: &ConversationKey, _run_id: Uuid) -> Result<u64, StoreError> {
        not_faked("supersede_pending")
    }
    fn proposal(&self, _id: RowId) -> Result<Option<Proposal>, StoreError> {
        not_faked("proposal")
    }
    fn transition_proposal(
        &self,
        _id: RowId,
        _from: ProposalStatus,
        _to: ProposalStatus,
        _result: Option<&str>,
    ) -> Result<bool, StoreError> {
        not_faked("transition_proposal")
    }
    fn set_proposal_text(&self, _id: RowId, _text: &str) -> Result<bool, StoreError> {
        not_faked("set_proposal_text")
    }
    fn proposals_with_status(&self, _status: ProposalStatus) -> Result<Vec<Proposal>, StoreError> {
        not_faked("proposals_with_status")
    }
    fn pending_for(&self, key: &ConversationKey) -> Result<Vec<Proposal>, StoreError> {
        Ok(self
            .pending
            .borrow()
            .iter()
            .filter(|p| &p.conversation == key)
            .cloned()
            .collect())
    }
    fn expire_proposals(&self, _now: Timestamp) -> Result<Vec<Proposal>, StoreError> {
        not_faked("expire_proposals")
    }
    fn cursor(&self, _key: &str) -> Result<Option<String>, StoreError> {
        not_faked("cursor")
    }
    fn set_cursor(&self, _key: &str, _value: &str) -> Result<(), StoreError> {
        not_faked("set_cursor")
    }
    fn cached(&self, key: &str, version: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .cache
            .borrow()
            .get(key)
            .filter(|(v, _)| v == version)
            .map(|(_, value)| value.clone()))
    }
    fn put_cached(&self, key: &str, version: &str, value: &str) -> Result<(), StoreError> {
        self.cache
            .borrow_mut()
            .insert(key.into(), (version.into(), value.into()));
        Ok(())
    }
    fn record_run(&self, run: &RunRecord) -> Result<(), StoreError> {
        self.runs.borrow_mut().push(run.clone());
        Ok(())
    }
    fn usage_since(&self, _since: Timestamp) -> Result<Usage, StoreError> {
        not_faked("usage_since")
    }
    fn append_audit(&self, entry: &AuditEntry) -> Result<(), StoreError> {
        self.audit.borrow_mut().push(entry.clone());
        Ok(())
    }
    fn recent_audit(&self, limit: usize) -> Result<Vec<AuditEntry>, StoreError> {
        Ok(self
            .audit
            .borrow()
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect())
    }
    fn prune_before(&self, _cutoff: Timestamp) -> Result<u64, StoreError> {
        not_faked("prune_before")
    }
}

// ---------------------------------------------------------------------------------------------
// Harness and read table
// ---------------------------------------------------------------------------------------------

/// Answers runs from a queue, in order, and keeps every request.
#[derive(Default)]
pub struct FakeHarness {
    pub requests: RefCell<Vec<RunRequest>>,
    pub results: RefCell<Vec<Result<serde_json::Value, HarnessError>>>,
}

impl FakeHarness {
    pub fn answering(outputs: Vec<Result<serde_json::Value, HarnessError>>) -> FakeHarness {
        FakeHarness {
            requests: RefCell::new(vec![]),
            results: RefCell::new(outputs),
        }
    }
}

impl Harness for FakeHarness {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Claude
    }

    fn probe(&self, _cwd: &Path) -> LocalFuture<'_, Result<HarnessInit, HarnessError>> {
        ready(Ok(HarnessInit::default()))
    }

    fn run(&self, request: RunRequest) -> LocalFuture<'_, Result<RunResult, HarnessError>> {
        let run_id = request.run_id;
        let resumed = request.resume.clone();
        self.requests.borrow_mut().push(request);
        let next = if self.results.borrow().is_empty() {
            Err(HarnessError::Output {
                detail: "no answer queued".into(),
                cost_usd: 0.0,
            })
        } else {
            self.results.borrow_mut().remove(0)
        };
        ready(next.map(|output| RunResult {
            run_id,
            session_id: resumed.unwrap_or_else(|| "sess-new".into()),
            output,
            cost_usd: 0.25,
            duration: Duration::from_secs(30),
            num_turns: 3,
            tool_calls: vec![],
        }))
    }
}

/// Hands out a fixed token and returns a ledger when closed: `calls` successful calls with ids
/// from 1, as the real table numbers them, then `failed` calls that returned an error.
#[derive(Default)]
pub struct FakeReads {
    pub calls: Cell<u32>,
    pub failed: Cell<u32>,
    pub opened: RefCell<Vec<Uuid>>,
    pub closed: RefCell<Vec<Uuid>>,
}

impl ReadTable for FakeReads {
    fn open_run(&self, run_id: Uuid) -> String {
        self.opened.borrow_mut().push(run_id);
        "run-token".into()
    }

    fn close_run(&self, run_id: Uuid) -> Vec<ReadCall> {
        self.closed.borrow_mut().push(run_id);
        let ok = self.calls.get();
        (1..=ok + self.failed.get())
            .map(|call_id| ReadCall {
                call_id,
                run_id,
                request: ReadRequest::SlackSearch {
                    query: "x".into(),
                    count: None,
                },
                ok: call_id <= ok,
                error: (call_id > ok).then(|| "missing_scope".into()),
                bytes: 10,
                urls: vec![],
                at: t0(),
            })
            .collect()
    }

    fn call<'a>(
        &'a self,
        _token: &'a str,
        _request: ReadRequest,
    ) -> LocalFuture<'a, Result<ReadResponse, ReadError>> {
        ready(Err(ReadError::UnknownRun))
    }
}
