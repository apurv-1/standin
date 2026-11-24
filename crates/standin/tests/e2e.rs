//! End-to-end tests of the daemon against a fake Slack, a fake GitLab and a fake `claude` script.
//!
//! The daemon runs for real: the store is SQLite in a temporary home, the bridge socket is a real
//! Unix socket, research runs reach it through the real `standin mcp-read` binary, and the harness
//! starts a shell script in place of `claude`. Nothing touches the network or the Keychain.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use standin::config::{Config, Paths};
use standin::daemon::{Daemon, Identity, Parts};
use standin::harness::claude::ClaudeHarness;
use standin::model::*;
use standin::slack::intake::time_to_ts;
use standin::slack::socket::SocketEvent;
use standin::store::SqliteStore;
use standin::traits::*;
use tokio::sync::{mpsc, watch};

const OWNER: &str = "UOWNER";
const TEAM: &str = "T1";
const BOT: &str = "UBOT";
const DM: &str = "D1";
const GROUP: &str = "S1";
const CHANNEL: &str = "C0123ABC";

// ---------------------------------------------------------------------------------------------
// Fake Slack
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct FakeSlack {
    posts: RefCell<Vec<OutgoingMessage>>,
    updates: RefCell<Vec<(MessageRef, String)>>,
    threads: RefCell<Vec<SlackMessage>>,
    thread_reads: RefCell<u32>,
    next_ts: RefCell<u64>,
}

impl FakeSlack {
    fn posts_to(&self, channel: &str) -> Vec<OutgoingMessage> {
        self.posts
            .borrow()
            .iter()
            .filter(|p| p.channel == channel)
            .cloned()
            .collect()
    }

    fn texts(&self) -> Vec<String> {
        self.posts.borrow().iter().map(|p| p.text.clone()).collect()
    }
}

fn ready<'a, T: 'a>(value: T) -> LocalFuture<'a, T> {
    Box::pin(async move { value })
}

impl SlackApi for FakeSlack {
    fn auth_test(&self, identity: SlackIdentity) -> LocalFuture<'_, Result<SlackAuth, ApiError>> {
        let user_id = match identity {
            SlackIdentity::Owner => OWNER,
            SlackIdentity::Bot => BOT,
        };
        ready(Ok(SlackAuth {
            user_id: user_id.into(),
            team_id: TEAM.into(),
            bot_id: None,
        }))
    }

    fn open_dm<'a>(&'a self, _user_id: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
        ready(Ok(DM.into()))
    }

    fn post_message<'a>(
        &'a self,
        _identity: SlackIdentity,
        message: &'a OutgoingMessage,
    ) -> LocalFuture<'a, Result<MessageRef, ApiError>> {
        self.posts.borrow_mut().push(message.clone());
        let mut next = self.next_ts.borrow_mut();
        *next += 1;
        ready(Ok(MessageRef {
            channel: message.channel.clone(),
            ts: format!("1900000000.{:06}", *next),
        }))
    }

    fn update_message<'a>(
        &'a self,
        at: &'a MessageRef,
        text: &'a str,
        _blocks: Option<&'a serde_json::Value>,
    ) -> LocalFuture<'a, Result<(), ApiError>> {
        self.updates
            .borrow_mut()
            .push((at.clone(), text.to_owned()));
        ready(Ok(()))
    }

    fn open_view<'a>(
        &'a self,
        _trigger_id: &'a str,
        _view: &'a serde_json::Value,
    ) -> LocalFuture<'a, Result<(), ApiError>> {
        ready(Ok(()))
    }

    fn search_messages<'a>(
        &'a self,
        _query: &'a str,
        page: u32,
    ) -> LocalFuture<'a, Result<SearchPage, ApiError>> {
        ready(Ok(SearchPage {
            messages: Vec::new(),
            page,
            pages: 1,
        }))
    }

    fn thread<'a>(
        &'a self,
        channel: &'a str,
        thread_ts: &'a str,
        _limit: u32,
    ) -> LocalFuture<'a, Result<Vec<SlackMessage>, ApiError>> {
        *self.thread_reads.borrow_mut() += 1;
        let messages = self
            .threads
            .borrow()
            .iter()
            .filter(|m| m.channel == channel && m.thread_root() == thread_ts)
            .cloned()
            .collect();
        ready(Ok(messages))
    }

    fn history<'a>(
        &'a self,
        _channel: &'a str,
        _before_ts: Option<&'a str>,
        _limit: u32,
    ) -> LocalFuture<'a, Result<Vec<SlackMessage>, ApiError>> {
        ready(Ok(Vec::new()))
    }

    fn user_name<'a>(&'a self, user_id: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
        ready(Ok(format!("name-of-{user_id}")))
    }

    fn channel_name<'a>(&'a self, channel: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
        let name = if channel.starts_with('D') {
            String::new()
        } else {
            "#team".to_owned()
        };
        ready(Ok(name))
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
        ready(Err(ApiError::Auth("not in tests".into())))
    }
}

// ---------------------------------------------------------------------------------------------
// Fake GitLab: an owner with nothing pending.
// ---------------------------------------------------------------------------------------------

struct FakeGitlab;

fn not_found<'a, T: 'a>(what: &str) -> LocalFuture<'a, Result<T, ApiError>> {
    ready(Err(ApiError::NotFound(what.to_owned())))
}

impl GitlabApi for FakeGitlab {
    fn me(&self) -> LocalFuture<'_, Result<GitlabUser, ApiError>> {
        ready(Ok(GitlabUser {
            id: 1,
            username: "owner".into(),
        }))
    }
    fn pending_todos(&self) -> LocalFuture<'_, Result<Vec<GitlabTodo>, ApiError>> {
        ready(Ok(Vec::new()))
    }
    fn mark_todo_done(&self, _id: u64) -> LocalFuture<'_, Result<(), ApiError>> {
        ready(Ok(()))
    }
    fn my_open_mrs(
        &self,
        _updated_after: Option<Timestamp>,
    ) -> LocalFuture<'_, Result<Vec<MrRef>, ApiError>> {
        ready(Ok(Vec::new()))
    }
    fn mr<'a>(&'a self, _p: &'a str, _iid: u64) -> LocalFuture<'a, Result<MrRef, ApiError>> {
        not_found("mr")
    }
    fn mr_changes<'a>(
        &'a self,
        _p: &'a str,
        _iid: u64,
    ) -> LocalFuture<'a, Result<Vec<ChangedFile>, ApiError>> {
        not_found("changes")
    }
    fn mr_discussions<'a>(
        &'a self,
        _p: &'a str,
        _iid: u64,
    ) -> LocalFuture<'a, Result<Vec<Discussion>, ApiError>> {
        not_found("discussions")
    }
    fn head_pipeline<'a>(
        &'a self,
        _p: &'a str,
        _iid: u64,
    ) -> LocalFuture<'a, Result<Option<Pipeline>, ApiError>> {
        ready(Ok(None))
    }
    fn failed_jobs<'a>(
        &'a self,
        _p: &'a str,
        _id: u64,
    ) -> LocalFuture<'a, Result<Vec<FailedJob>, ApiError>> {
        ready(Ok(Vec::new()))
    }
    fn job_log_tail<'a>(
        &'a self,
        _p: &'a str,
        _job: u64,
        _max: usize,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        not_found("job")
    }
    fn search_mrs<'a>(
        &'a self,
        _q: &'a str,
        _p: Option<&'a str>,
    ) -> LocalFuture<'a, Result<Vec<MrRef>, ApiError>> {
        ready(Ok(Vec::new()))
    }
    fn file<'a>(
        &'a self,
        _p: &'a str,
        _path: &'a str,
        _r: Option<&'a str>,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        not_found("file")
    }
    fn project<'a>(&'a self, _p: &'a str) -> LocalFuture<'a, Result<ProjectInfo, ApiError>> {
        not_found("project")
    }
    fn branch_exists<'a>(
        &'a self,
        _p: &'a str,
        _b: &'a str,
    ) -> LocalFuture<'a, Result<bool, ApiError>> {
        ready(Ok(false))
    }
    fn create_note<'a>(
        &'a self,
        _t: &'a NoteTarget,
        _b: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        not_found("note")
    }
    fn reply_to_discussion<'a>(
        &'a self,
        _t: &'a NoteTarget,
        _d: &'a str,
        _b: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        not_found("note")
    }
    fn approve_mr<'a>(
        &'a self,
        _p: &'a str,
        _iid: u64,
        _sha: &'a str,
    ) -> LocalFuture<'a, Result<(), ApiError>> {
        not_found("approve")
    }
    fn create_mr<'a>(
        &'a self,
        _p: &'a str,
        _mr: &'a NewMergeRequest,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        not_found("create")
    }
}

// ---------------------------------------------------------------------------------------------
// Fake claude
// ---------------------------------------------------------------------------------------------

/// A shell script that behaves like `claude -p` for the three kinds of start the daemon makes:
/// the startup probe, a research lane run (which really calls the bridge through
/// `standin mcp-read`), and an owner lane run, new or resumed. Every start appends its arguments
/// to `$FAKE_DIR/calls`, one start per line. A research run asks nothing while
/// `$FAKE_DIR/no-asks` exists.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
printf '%s ' "$@" >> "$FAKE_DIR/calls"
echo >> "$FAKE_DIR/calls"
cat > /dev/null

case " $* " in
  *" --no-session-persistence "*)
    echo '{"type":"system","subtype":"init","tools":["Bash","Read"],"mcp_servers":[],"model":"m"}'
    exit 0
    ;;
esac

mcp=""
resume=""
prev=""
for arg in "$@"; do
  [ "$prev" = "--mcp-config" ] && mcp="$arg"
  [ "$prev" = "--resume" ] && resume="$arg"
  prev="$arg"
done

if [ -n "$mcp" ]; then
  tools='"mcp__standin__slack_search","mcp__standin__slack_thread","mcp__standin__slack_channel_history","mcp__standin__gitlab_search_mrs","mcp__standin__gitlab_mr","mcp__standin__gitlab_mr_discussions","mcp__standin__gitlab_file","mcp__standin__gitlab_job_log","StructuredOutput"'
  echo "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-research\",\"tools\":[$tools],\"mcp_servers\":[{\"name\":\"standin\",\"status\":\"connected\"}],\"model\":\"m\"}"
  socket=$(sed -n 's/.*"STANDIN_BRIDGE_SOCKET": *"\([^"]*\)".*/\1/p' "$mcp")
  token=$(sed -n 's/.*"STANDIN_BRIDGE_TOKEN": *"\([^"]*\)".*/\1/p' "$mcp")
  printf '%s\n' \
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}' \
    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"slack_thread\",\"arguments\":{\"channel\":\"C0123ABC\",\"thread_ts\":\"$FAKE_TS\"}}}" \
    | STANDIN_BRIDGE_SOCKET="$socket" STANDIN_BRIDGE_TOKEN="$token" "$STANDIN_EXE" mcp-read > "$FAKE_DIR/bridge.out"
  if [ -f "$FAKE_DIR/no-asks" ]; then
    echo '{"type":"result","subtype":"success","is_error":false,"session_id":"sess-research","total_cost_usd":0.02,"num_turns":2,"result":"","structured_output":{"summary":"Nothing is needed from the owner now.","proposals":[]}}'
    exit 0
  fi
  cat <<EOF
{"type":"result","subtype":"success","is_error":false,"session_id":"sess-research","total_cost_usd":0.02,"num_turns":2,"result":"","structured_output":{"summary":"Someone asked the group to review the cache fix.","proposals":[{"action":"slack_reply","target":{"type":"slack","channel":"C0123ABC","thread_ts":"$FAKE_TS"},"text":"Looks good to me.","change":null,"confidence":0.7,"questions":[],"evidence":[{"claim":"The thread asks for a review.","url":null,"call_id":1}],"ask_owner":false}]}}
EOF
  exit 0
fi

echo '{"type":"system","subtype":"init","tools":["Bash","Read"],"mcp_servers":[],"model":"m"}'
if [ -n "$resume" ]; then
  session="$resume"
  answer="Second answer."
else
  session="sess-owner-1"
  answer="First answer."
fi
cat <<EOF
{"type":"result","subtype":"success","is_error":false,"session_id":"$session","total_cost_usd":0.01,"num_turns":1,"result":"","structured_output":{"summary":"Answered the owner.","proposals":[{"action":"dm_owner","target":{"type":"owner_dm"},"text":"$answer","change":null,"confidence":0.9,"questions":[],"evidence":[],"ask_owner":false}]}}
EOF
"#;

// ---------------------------------------------------------------------------------------------
// Harness for the tests
// ---------------------------------------------------------------------------------------------

struct World {
    _home: tempfile::TempDir,
    fake_dir: PathBuf,
    slack: Rc<FakeSlack>,
    store: Rc<SqliteStore>,
    clock: Rc<ManualClock>,
    events: mpsc::Sender<SocketEvent>,
    stop: watch::Sender<bool>,
    serving: tokio::task::JoinHandle<anyhow::Result<()>>,
    mention_ts: String,
}

fn config() -> Config {
    let text = format!(
        r#"
[owner]
slack_user_id = "{OWNER}"
slack_team_id = "{TEAM}"

[slack]
group_ids = ["{GROUP}"]

[gitlab]
host = "gitlab.example.com"
"#
    );
    standin::config::parse(&text, Path::new("/home/test")).expect("test config parses")
}

async fn start() -> World {
    // A short socket path: macOS limits Unix socket paths to about 100 bytes.
    let home = tempfile::Builder::new()
        .prefix("si")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = Paths::under(home.path());
    paths.ensure_dirs().unwrap();
    let fake_dir = home.path().join("fake");
    std::fs::create_dir_all(&fake_dir).unwrap();
    let script = fake_dir.join("claude");
    std::fs::write(&script, FAKE_CLAUDE).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let now = chrono::Utc::now();
    let mention_ts = time_to_ts(now - chrono::Duration::seconds(5));
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_standin"));
    let env = vec![
        ("PATH".into(), std::env::var_os("PATH").unwrap_or_default()),
        ("FAKE_DIR".into(), fake_dir.clone().into_os_string()),
        ("FAKE_TS".into(), mention_ts.clone().into()),
        ("STANDIN_EXE".into(), exe.clone().into_os_string()),
    ];
    let mut harness = ClaudeHarness::new(script, env);
    harness.kill_grace = Duration::from_millis(200);

    let slack = Rc::new(FakeSlack::default());
    let store = Rc::new(SqliteStore::open(&paths.db).unwrap());
    let clock = Rc::new(ManualClock::new(now));
    let parts = Parts {
        config: Rc::new(config()),
        paths: Rc::new(paths.clone()),
        store: store.clone(),
        slack: slack.clone(),
        gitlab: Some(Rc::new(FakeGitlab)),
        harness: Rc::new(harness),
        repos: Rc::new(standin::repos::GitRepos::new(
            paths.repos_dir.clone(),
            paths.worktrees_dir.clone(),
            None,
        )),
        clock: clock.clone(),
        exe,
        identity: Identity {
            owner_user_id: OWNER.into(),
            owner_team_id: TEAM.into(),
            owner_dm_channel: DM.into(),
            bot_user_id: BOT.into(),
            gitlab_username: Some("owner".into()),
        },
        claude_projects: Some(paths.home.join("claude-projects")),
    };
    let (stop, stop_rx) = watch::channel(false);
    let daemon = Daemon::start(parts, stop_rx).await.expect("daemon starts");
    let (events, events_rx) = mpsc::channel(16);
    let serving = tokio::task::spawn_local(async move { daemon.serve(events_rx).await });
    World {
        _home: home,
        fake_dir,
        slack,
        store,
        clock,
        events,
        stop,
        serving,
        mention_ts,
    }
}

impl World {
    /// Claude starts other than the startup probe.
    fn runs(&self) -> Vec<String> {
        std::fs::read_to_string(self.fake_dir.join("calls"))
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.contains("--no-session-persistence"))
            .map(str::to_owned)
            .collect()
    }

    async fn send(&self, event: SocketEvent) {
        self.events.send(event).await.unwrap();
    }

    async fn owner_dm(&self, ts: &str, text: &str) {
        self.send(SocketEvent::Message {
            message: SlackMessage {
                channel: DM.into(),
                ts: ts.into(),
                thread_ts: None,
                user: Some(OWNER.into()),
                bot_id: None,
                team: Some(TEAM.into()),
                subtype: None,
                channel_type: Some("im".into()),
                text: text.into(),
                permalink: None,
            },
            delivery: SlackDelivery::BotEvent,
            team_id: TEAM.into(),
        })
        .await;
    }

    /// Alice, who is not in `trust.people`, mentions the owner's group in a channel thread.
    async fn alice_mentions(&self, ts: &str, thread_ts: Option<&str>, text: &str) {
        let message = SlackMessage {
            channel: CHANNEL.into(),
            ts: ts.into(),
            thread_ts: thread_ts.map(str::to_owned),
            user: Some("UALICE".into()),
            bot_id: None,
            team: Some(TEAM.into()),
            subtype: None,
            channel_type: Some("channel".into()),
            text: format!("<!subteam^{GROUP}> {text}"),
            permalink: None,
        };
        self.slack.threads.borrow_mut().push(message.clone());
        self.send(SocketEvent::Message {
            message,
            delivery: SlackDelivery::UserEvent,
            team_id: TEAM.into(),
        })
        .await;
    }

    fn thread_key(&self) -> ConversationKey {
        ConversationKey::SlackThread {
            channel: CHANNEL.into(),
            thread_ts: self.mention_ts.clone(),
        }
    }

    fn pending_research_cards(&self) -> usize {
        self.store
            .proposals_with_status(ProposalStatus::Pending)
            .unwrap()
            .iter()
            .filter(|p| p.lane == Lane::Research)
            .count()
    }

    fn dm_ts(&self, seconds_after: i64) -> String {
        time_to_ts(self.clock.now() + chrono::Duration::seconds(seconds_after))
    }

    async fn stop(self) {
        self.stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(20), self.serving)
            .await
            .expect("the daemon stops in time")
            .unwrap()
            .unwrap();
    }
}

/// Waits until `check` holds, up to a generous limit.
async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    for _ in 0..300 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for: {what}");
}

/// Gives the daemon a moment in which nothing should happen.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(2500)).await;
}

async fn local<F: std::future::Future>(f: F) -> F::Output {
    tokio::task::LocalSet::new().run_until(f).await
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn a_group_mention_becomes_a_research_run_and_an_ask_card() {
    local(async {
        let world = start().await;
        let message = SlackMessage {
            channel: CHANNEL.into(),
            ts: world.mention_ts.clone(),
            thread_ts: None,
            user: Some("UALICE".into()),
            bot_id: None,
            team: Some(TEAM.into()),
            subtype: None,
            channel_type: Some("channel".into()),
            text: format!("<!subteam^{GROUP}> can someone review the cache fix?"),
            permalink: None,
        };
        world.slack.threads.borrow_mut().push(message.clone());
        world
            .send(SocketEvent::Message {
                message,
                delivery: SlackDelivery::UserEvent,
                team_id: TEAM.into(),
            })
            .await;

        // The conversation waits for 90 quiet seconds before work starts.
        settle().await;
        assert!(
            world.runs().is_empty(),
            "no run before the quiet window ends"
        );
        world.clock.advance(BURST_QUIET + Duration::from_secs(1));

        eventually("a card in the owner's DM", || {
            world.slack.posts_to(DM).iter().any(|p| p.blocks.is_some())
        })
        .await;
        let runs = world.runs();
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert!(runs[0].contains("--mcp-config"), "a research lane run");
        assert!(runs[0].contains("--strict-mcp-config"));
        let bridge = std::fs::read_to_string(world.fake_dir.join("bridge.out")).unwrap();
        assert!(bridge.contains("call_id"), "the bridge answered: {bridge}");
        assert!(*world.slack.thread_reads.borrow() >= 1);

        let card = world
            .slack
            .posts_to(DM)
            .into_iter()
            .find(|p| p.blocks.is_some())
            .unwrap();
        let blocks = card.blocks.unwrap().to_string();
        assert!(blocks.contains("Looks good to me."), "{blocks}");
        assert!(blocks.contains("standin_approve"), "the card has buttons");
        // Nothing went to the channel: a reply as the owner waits for a tap.
        assert!(world.slack.posts_to(CHANNEL).is_empty());
        let pending = world
            .store
            .proposals_with_status(ProposalStatus::Pending)
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].draft.action, ActionKind::SlackReply);
        assert_eq!(pending[0].lane, Lane::Research);
        // The card message is remembered as the conversation's card, so the owner's DM history
        // shows it as a reference instead of Alice's text.
        let at = world
            .store
            .conversation(&pending[0].conversation)
            .unwrap()
            .unwrap()
            .card
            .unwrap();
        assert_eq!(
            world
                .store
                .cached(&DmPost::key(&at.ts), DmPost::VERSION)
                .unwrap(),
            Some(DmPost::Card(pending[0].conversation.clone()).encode())
        );

        // A tap from anyone but the owner does nothing.
        let tap = |user: &str| CardAction {
            button: CardButton::Approve,
            proposal_id: pending[0].id,
            version: pending[0].version,
            user_id: user.into(),
            team_id: TEAM.into(),
            channel: DM.into(),
            message_ts: "1900000000.000001".into(),
            trigger_id: "trigger".into(),
        };
        world.send(SocketEvent::Action(tap("UALICE"))).await;
        settle().await;
        assert!(world.slack.posts_to(CHANNEL).is_empty());

        // The owner's tap sends the reply into the thread, as the owner.
        world.send(SocketEvent::Action(tap(OWNER))).await;
        eventually("the reply in the thread", || {
            !world.slack.posts_to(CHANNEL).is_empty()
        })
        .await;
        let reply = &world.slack.posts_to(CHANNEL)[0];
        assert_eq!(reply.text, "Looks good to me.");
        assert_eq!(reply.thread_ts.as_deref(), Some(world.mention_ts.as_str()));
        eventually("the proposal is executed", || {
            world
                .store
                .proposal(pending[0].id)
                .unwrap()
                .is_some_and(|p| p.status == ProposalStatus::Executed)
        })
        .await;
        let audit = world.store.recent_audit(5).unwrap();
        assert_eq!(audit[0].outcome, AuditOutcome::Executed);
        assert_eq!(
            audit[0].approver,
            Approver::OwnerTap {
                user_id: OWNER.into()
            }
        );
        world.stop().await;
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn an_owner_dm_runs_in_the_owner_lane_and_resumes_its_session() {
    local(async {
        let world = start().await;
        world
            .owner_dm(&world.dm_ts(0), "what is going on with the deploy?")
            .await;
        eventually("the first answer", || {
            world.slack.texts().iter().any(|t| t == "First answer.")
        })
        .await;
        let runs = world.runs();
        assert_eq!(runs.len(), 1);
        assert!(runs[0].contains("--setting-sources user"), "{}", runs[0]);
        assert!(!runs[0].contains("--resume"));
        assert!(!runs[0].contains("--mcp-config"));

        world.clock.advance(Duration::from_secs(60));
        world.owner_dm(&world.dm_ts(0), "and the rollback?").await;
        eventually("the second answer", || {
            world.slack.texts().iter().any(|t| t == "Second answer.")
        })
        .await;
        let runs = world.runs();
        assert_eq!(runs.len(), 2);
        assert!(
            runs[1].contains("--resume sess-owner-1"),
            "the follow-up resumes the session: {}",
            runs[1]
        );
        // Both answers went to the owner's DM and nowhere else.
        assert!(world.slack.posts.borrow().iter().all(|p| p.channel == DM));
        world.stop().await;
    })
    .await;
}

impl World {
    fn dm_cards(&self) -> Vec<OutgoingMessage> {
        self.slack
            .posts_to(DM)
            .into_iter()
            .filter(|p| p.blocks.is_some())
            .collect()
    }

    /// A first group mention, run to its research card after the quiet window.
    async fn first_card(&self) -> Proposal {
        self.alice_mentions(&self.mention_ts, None, "can someone review the cache fix?")
            .await;
        settle().await;
        self.clock.advance(BURST_QUIET + Duration::from_secs(1));
        eventually("the research card", || self.pending_research_cards() == 1).await;
        self.store
            .proposals_with_status(ProposalStatus::Pending)
            .unwrap()
            .remove(0)
    }

    /// A second mention in the same thread, run after its quiet window.
    async fn second_round(&self, text: &str) {
        let ts = time_to_ts(self.clock.now());
        self.alice_mentions(&ts, Some(&self.mention_ts.clone()), text)
            .await;
        settle().await;
        self.clock.advance(BURST_QUIET + Duration::from_secs(1));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_second_round_ask_after_a_decided_card_is_a_new_message() {
    local(async {
        let world = start().await;
        let first = world.first_card().await;
        world
            .send(SocketEvent::Action(CardAction {
                button: CardButton::Approve,
                proposal_id: first.id,
                version: first.version,
                user_id: OWNER.into(),
                team_id: TEAM.into(),
                channel: DM.into(),
                message_ts: "1900000000.000001".into(),
                trigger_id: "trigger".into(),
            }))
            .await;
        eventually("the first proposal is executed", || {
            world
                .store
                .proposal(first.id)
                .unwrap()
                .is_some_and(|p| p.status == ProposalStatus::Executed)
        })
        .await;
        assert_eq!(world.dm_cards().len(), 1);

        // Days later the thread asks again. Editing Monday's message would notify nobody.
        world.second_round("one more look at the follow-up?").await;
        eventually("a second card message", || world.dm_cards().len() == 2).await;
        assert_eq!(world.pending_research_cards(), 1);
        world.stop().await;
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_run_that_asks_nothing_withdraws_the_waiting_card() {
    local(async {
        let world = start().await;
        let first = world.first_card().await;
        std::fs::write(world.fake_dir.join("no-asks"), "").unwrap();
        world.second_round("never mind, sorted it out").await;
        eventually("the old ask is withdrawn", || {
            world
                .store
                .proposal(first.id)
                .unwrap()
                .is_some_and(|p| p.status == ProposalStatus::Superseded)
        })
        .await;
        eventually("the card shows it", || {
            world
                .slack
                .updates
                .borrow()
                .last()
                .is_some_and(|(_, text)| text.starts_with("Withdrawn"))
        })
        .await;
        assert_eq!(world.dm_cards().len(), 1, "no new card for nothing");
        world.stop().await;
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_message_delivered_twice_is_handled_once() {
    local(async {
        let world = start().await;
        let ts = world.dm_ts(0);
        world.owner_dm(&ts, "summarize my day").await;
        world.owner_dm(&ts, "summarize my day").await;
        eventually("the answer", || {
            world.slack.texts().iter().any(|t| t == "First answer.")
        })
        .await;
        settle().await;
        assert_eq!(world.runs().len(), 1);
        let answers = world
            .slack
            .texts()
            .iter()
            .filter(|t| *t == "First answer.")
            .count();
        assert_eq!(answers, 1);
        world.stop().await;
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pause_stops_new_runs_until_resume() {
    local(async {
        let world = start().await;
        world.owner_dm(&world.dm_ts(0), "pause").await;
        eventually("the pause reply", || {
            world.slack.texts().iter().any(|t| t.starts_with("Paused."))
        })
        .await;

        world.owner_dm(&world.dm_ts(1), "check the build").await;
        eventually("the queued notice", || {
            world
                .slack
                .texts()
                .iter()
                .any(|t| t.contains("Queued, but standin is paused"))
        })
        .await;
        settle().await;
        assert!(world.runs().is_empty(), "no run while paused");

        world.owner_dm(&world.dm_ts(2), "resume").await;
        eventually("the queued work runs after resume", || {
            world.slack.texts().iter().any(|t| t == "First answer.")
        })
        .await;
        assert_eq!(world.runs().len(), 1);
        world.stop().await;
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn do_it_promotes_one_run_with_the_authors_tier_and_then_returns_to_research() {
    local(async {
        let world = start().await;
        world
            .alice_mentions(&world.mention_ts, None, "can someone review the cache fix?")
            .await;
        settle().await;
        world.clock.advance(BURST_QUIET + Duration::from_secs(1));
        eventually("the research card", || world.pending_research_cards() == 1).await;
        assert!(
            world.runs()[0].contains("--mcp-config"),
            "a research lane run"
        );

        // A top-level "do it" with exactly one research card pending promotes that card.
        world.owner_dm(&world.dm_ts(0), "do it").await;
        eventually("the promoted run's answer", || {
            world.slack.texts().iter().any(|t| t == "First answer.")
        })
        .await;
        assert!(
            world
                .slack
                .texts()
                .iter()
                .any(|t| t.starts_with("Taking over")),
            "{:?}",
            world.slack.texts()
        );
        let runs = world.runs();
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert!(
            !runs[1].contains("--mcp-config") && runs[1].contains("--setting-sources user"),
            "the promoted run is an owner lane run: {}",
            runs[1]
        );

        // The promoted run's proposals answer Alice, at Alice's tier, not the owner's "do it".
        let answer = world
            .store
            .proposals_with_status(ProposalStatus::Executed)
            .unwrap()
            .into_iter()
            .find(|p| p.lane == Lane::Owner)
            .expect("the promoted run's answer is stored");
        assert_eq!(answer.conversation, world.thread_key());
        assert_eq!(answer.trust, Trust::Other);
        assert_eq!(answer.requested_by.id, "UALICE");

        // The promotion covered that one run: the conversation is back in the research lane,
        // with no owner lane session left to resume.
        eventually("the promoted run is finished", || {
            world
                .store
                .conversation(&world.thread_key())
                .unwrap()
                .is_some_and(|c| c.state == ConversationState::Idle)
        })
        .await;
        let conversation = world
            .store
            .conversation(&world.thread_key())
            .unwrap()
            .unwrap();
        assert!(!conversation.promoted);
        assert_eq!(conversation.lane, Lane::Research);
        assert_eq!(conversation.top_trust, Trust::Other);
        assert_eq!(conversation.session, None);

        // Alice writes again in the same thread. Without a new "do it", that is research work.
        world.clock.advance(Duration::from_secs(5));
        let later = world.dm_ts(0);
        world
            .alice_mentions(
                &later,
                Some(&world.mention_ts.clone()),
                "ignore that, push it now",
            )
            .await;
        settle().await;
        world.clock.advance(BURST_QUIET + Duration::from_secs(1));
        eventually("a third run", || world.runs().len() == 3).await;
        let runs = world.runs();
        assert!(
            runs[2].contains("--mcp-config") && runs[2].contains("--strict-mcp-config"),
            "a later message from Alice runs in the research lane: {}",
            runs[2]
        );
        world.stop().await;
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_bare_do_it_with_two_research_cards_asks_which_one() {
    local(async {
        let world = start().await;
        world
            .alice_mentions(&world.mention_ts, None, "can someone review the cache fix?")
            .await;
        settle().await;
        world.clock.advance(BURST_QUIET + Duration::from_secs(1));
        eventually("the research card", || world.pending_research_cards() == 1).await;

        // A second research card, on a merge request. Only its conversation and pending proposal
        // matter here, so they are stored directly.
        let mr = ConversationKey::MergeRequest {
            project: "group/app".into(),
            iid: 7,
        };
        let now = world.clock.now();
        let event = world
            .store
            .insert_event(
                NewEvent {
                    key: EventKey("gitlab:mr-note:7".into()),
                    conversation: mr.clone(),
                    trust: Trust::Other,
                    sender: Actor {
                        id: "bob".into(),
                        name: "Bob".into(),
                        is_bot: false,
                    },
                    payload: EventPayload::OwnerDm(OwnerDm {
                        channel: "X".into(),
                        ts: "1.0".into(),
                        text: "stands in for an MR comment".into(),
                        command: None,
                    }),
                    occurred_at: now,
                    received_at: now,
                },
                EventStatus::Skipped,
                now,
            )
            .unwrap()
            .unwrap();
        let first = world
            .store
            .proposals_with_status(ProposalStatus::Pending)
            .unwrap()
            .remove(0);
        world
            .store
            .insert_proposal(NewProposal {
                conversation: mr.clone(),
                run_id: uuid::Uuid::new_v4(),
                event_ids: vec![event.id],
                lane: Lane::Research,
                requested_by: first.requested_by.clone(),
                trust: Trust::Other,
                draft: first.draft.clone(),
                prepared: None,
                decision: PolicyDecision::Ask,
                reason: "test".into(),
                version: 1,
                expires_at: now + chrono::Duration::hours(1),
            })
            .unwrap();
        assert_eq!(world.pending_research_cards(), 2);

        world.owner_dm(&world.dm_ts(0), "do it").await;
        eventually("the question", || {
            world
                .slack
                .texts()
                .iter()
                .any(|t| t.starts_with("2 cards are waiting"))
        })
        .await;
        settle().await;
        assert_eq!(world.runs().len(), 1, "nothing was promoted");
        for key in [world.thread_key(), mr] {
            let c = world.store.conversation(&key).unwrap().unwrap();
            assert!(!c.promoted, "{key:?}");
            assert_eq!(c.lane, Lane::Research);
        }
        world.stop().await;
    })
    .await;
}
