use std::collections::BTreeMap;

use process_flow_adapter_sqlite::{
    SqliteAssignmentStore, SqliteConfig, SqliteMembershipStore, SqlitePreferencesStore, SqliteProcessStore,
    SqliteProjectStore, SqliteSearchStore, SqliteSessionStore, SqliteUserStore, SqliteWorkflowStore, connect,
};
use process_flow_application::RepositoryError;
use process_flow_application::ports::{
    AssignmentRepository, CredentialRepository, EvidenceFile, MembershipRepository, PreferencesRepository,
    ProcessGraph, ProcessRepository, ProjectRepository, RecordedEvent, Session, SessionRepository, UserRepository,
    WorkflowOrigin, WorkflowRepository,
};
use process_flow_application::preferences::{Locale, Theme, WorkspacePreferences};
use process_flow_application::search::{SearchDocument, SearchJobs, SearchKey, SearchSource};
use process_flow_domain::assignment::{Assignments, Authority, StageAssignment};
use process_flow_domain::membership::{Membership, Role};
use process_flow_domain::process::{ProcessSpec, StageSpec, define_process};
use process_flow_domain::project::Project;
use process_flow_domain::user::User;
use process_flow_domain::workflow::{Event, Evidence, FileEvidence, Phase, TaskDocument, TaskRecord, Workflow};
use sqlx::SqlitePool;

struct Database {
    config: SqliteConfig,
    _directory: tempfile::TempDir,
}

impl Database {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("temporary directory is created");
        let config = SqliteConfig { url: format!("sqlite://{}/process-flow.sqlite3", directory.path().display()) };
        Self { config, _directory: directory }
    }

    async fn open(&self) -> SqlitePool {
        connect(&self.config).await.expect("SQLite database opens")
    }
}

fn project(id: &str) -> Project {
    Project::create(id.into(), "Project", Some("Description")).expect("project input is valid")
}

fn user(id: &str) -> User {
    User::create(id.into(), &format!("{id}@example.com"), "User").expect("user input is valid")
}

fn workflow(id: &str) -> Workflow {
    Workflow::start(id.into(), "project".into(), "process".into(), "Workflow").expect("workflow input is valid")
}

async fn seed(pool: &SqlitePool) {
    SqliteProjectStore::new(pool.clone()).insert(&project("project"), None, 0).await.expect("project is inserted");
    SqliteUserStore::new(pool.clone()).insert(&user("actor"), 0).await.expect("user is inserted");
    let process = define_process(ProcessSpec {
        id: "process".into(),
        stages: vec![
            StageSpec { id: "first".into(), tasks: vec!["z".into(), "a".into()] },
            StageSpec { id: "second".into(), tasks: vec!["b".into(), "c".into()] },
            StageSpec { id: "third".into(), tasks: vec!["d".into()] },
        ],
    })
    .expect("process definition is valid");
    SqliteProcessStore::new(pool.clone()).save(&process).await.expect("process is saved");
    assert_eq!(
        SqliteProcessStore::new(pool.clone()).find(process.id()).await.expect("process lookup completes"),
        Some(process)
    );
}

fn search_key(id: &str, task: &str) -> SearchKey {
    SearchKey { workflow_id: id.into(), task_id: task.into() }
}

fn change(previous: &Workflow, task: &str, record: TaskRecord) -> (Workflow, RecordedEvent) {
    let mut state = previous.state.clone();
    state.records.insert(task.into(), record.clone());
    let next = previous.with_state(state);
    let event = RecordedEvent {
        workflow_id: next.id.clone(),
        version: next.version,
        occurred_at_ms: 50,
        actor: "actor".into(),
        authority: Authority::Assigned,
        event: Event::RecordUpdated { task_id: task.into(), record },
    };
    (next, event)
}

fn note(text: &str) -> TaskRecord {
    TaskRecord { note: text.into(), ..TaskRecord::default() }
}

#[tokio::test]
async fn migrations_enable_wal_and_foreign_keys() {
    let db = Database::new();
    let pool = db.open().await;
    assert_eq!(
        sqlx::query_scalar::<_, String>("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .expect("stored rows are readable"),
        "wal"
    );
    let mut first = pool.acquire().await.expect("database connection is available");
    let mut second = pool.acquire().await.expect("database connection is available");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("PRAGMA foreign_keys")
            .fetch_one(&mut *first)
            .await
            .expect("stored rows are readable"),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("PRAGMA foreign_keys")
            .fetch_one(&mut *second)
            .await
            .expect("stored rows are readable"),
        1
    );
}

#[tokio::test]
async fn prerequisites_are_all_earlier_stages_in_task_number_order() {
    let db = Database::new();
    let pool = db.open().await;
    seed(&pool).await;
    let processes = SqliteProcessStore::new(pool);
    assert_eq!(
        processes.prerequisites(&"process".into(), &"d".into()).await.expect("task prerequisites load"),
        vec!["z".into(), "a".into(), "b".into(), "c".into()]
    );
    assert_eq!(
        processes.prerequisites(&"process".into(), &"c".into()).await.expect("task prerequisites load"),
        vec!["z".into(), "a".into()]
    );
    assert!(processes.prerequisites(&"other".into(), &"d".into()).await.expect("task prerequisites load").is_empty());
    assert!(processes.find(&"missing".into()).await.expect("process lookup completes").is_none());
}

#[tokio::test]
async fn projects_and_owner_membership_commit_together() {
    let db = Database::new();
    let pool = db.open().await;
    let projects = SqliteProjectStore::new(pool.clone());
    let users = SqliteUserStore::new(pool.clone());
    let members = SqliteMembershipStore::new(pool);
    let mut active = project("p");
    assert!(projects.insert(&active, Some(&"missing".into()), 0).await.is_err());
    assert!(projects.find(&active.id).await.expect("project lookup completes").is_none());
    let owner = user("owner");
    users.insert(&owner, 0).await.expect("user is inserted");
    projects.insert(&active, Some(&owner.id), 0).await.expect("project is inserted");
    assert!(matches!(projects.insert(&active, None, 0).await, Err(RepositoryError::AlreadyExists(_))));
    assert_eq!(
        members.members(&active.id).await.expect("project members load"),
        [Membership { project_id: active.id.clone(), user_id: owner.id.clone(), role: Role::Owner }]
    );
    assert_eq!(members.memberships_of(&owner.id).await.expect("user memberships load").len(), 1);
    members
        .put(&Membership { project_id: active.id.clone(), user_id: owner.id.clone(), role: Role::Viewer }, 1)
        .await
        .expect("membership is saved");
    assert_eq!(members.memberships_of(&owner.id).await.expect("user memberships load")[0].role, Role::Viewer);
    active.archived = true;
    active.version = 1;
    projects.update(&active, 0, 1).await.expect("project update is saved");
    assert!(matches!(projects.update(&active, 0, 2).await, Err(RepositoryError::VersionConflict { expected: 0 })));
    assert!(projects.list(false).await.expect("projects load").is_empty());
    assert_eq!(projects.list(true).await.expect("projects load"), [active.clone()]);
    assert!(members.remove(&active.id, &owner.id).await.expect("membership removal completes"));
    assert!(!members.remove(&active.id, &owner.id).await.expect("membership removal completes"));
}

#[tokio::test]
async fn bootstrap_can_be_won_once_and_failed_credentials_roll_back() {
    let db = Database::new();
    let pool = db.open().await;
    let users = SqliteUserStore::new(pool.clone());
    let mut first = user("first");
    first.is_admin = true;
    let mut second = user("second");
    second.is_admin = true;

    sqlx::query(
        "CREATE TRIGGER reject_credentials BEFORE INSERT ON credentials BEGIN SELECT RAISE(ABORT, 'test failure'); END",
    )
    .execute(&pool)
    .await
    .expect("SQL statement executes");
    assert!(users.save_first_admin(&first, "first-hash", 0).await.is_err());
    assert!(!users.setup_completed().await.expect("administrator lookup completes"));
    assert!(UserRepository::find(&users, &first.id).await.expect("user lookup completes").is_none());
    sqlx::query("DROP TRIGGER reject_credentials").execute(&pool).await.expect("SQL statement executes");

    let (first_won, second_won) = tokio::join!(
        users.save_first_admin(&first, "first-hash", 1),
        users.save_first_admin(&second, "second-hash", 1),
    );
    let (winner, loser, hash) = match (
        first_won.expect("first administrator bootstrap completes"),
        second_won.expect("first administrator bootstrap completes"),
    ) {
        (true, false) => (first, second, "first-hash"),
        (false, true) => (second, first, "second-hash"),
        result => panic!("expected a single bootstrap winner: {result:?}"),
    };
    assert_eq!(
        CredentialRepository::find(&users, &winner.id).await.expect("credential lookup completes").as_deref(),
        Some(hash)
    );
    assert!(UserRepository::find(&users, &loser.id).await.expect("user lookup completes").is_none());
}

#[tokio::test]
async fn users_enforce_unique_email_and_sessions_preserve_digest_and_expiry() {
    let db = Database::new();
    let pool = db.open().await;
    let users = SqliteUserStore::new(pool.clone());
    let sessions = SqliteSessionStore::new(pool);
    let mut member = user("member");
    users.insert(&member, 1).await.expect("user is inserted");
    assert_eq!(users.find_by_email("member@example.com").await.expect("user lookup completes"), Some(member.clone()));
    let duplicate = User { id: "other".into(), ..member.clone() };
    assert!(
        matches!(users.insert(&duplicate, 1).await, Err(RepositoryError::AlreadyExists(email)) if email == "member@example.com")
    );
    member.active = false;
    member.version = 1;
    users.update(&member, 0, 2).await.expect("user update is saved");
    assert!(matches!(users.update(&member, 0, 3).await, Err(RepositoryError::VersionConflict { expected: 0 })));
    assert!(users.list(false).await.expect("users load").is_empty());
    for (digest, expires_at_ms) in [("keep", 10), ("purge", 11)] {
        sessions
            .insert(&Session { token_digest: digest.into(), user_id: member.id.clone(), expires_at_ms }, 4)
            .await
            .expect("session is inserted");
    }
    let (session, joined_user) =
        sessions.find_with_user("keep").await.expect("session lookup completes").expect("session is stored");
    assert_eq!(session.expires_at_ms, 10);
    assert_eq!(joined_user, Some(member.clone()));
    sessions.remove_for_user(&member.id, Some("keep")).await.expect("session cleanup completes");
    assert!(sessions.find("purge").await.expect("session lookup completes").is_none());
    sessions.extend("keep", 20).await.expect("session expiry is extended");
    sessions.remove_expired(19).await.expect("session cleanup completes");
    assert_eq!(
        sessions.find("keep").await.expect("session lookup completes").expect("session is stored").expires_at_ms,
        20
    );
    sessions.remove_expired(20).await.expect("session cleanup completes");
    assert!(sessions.find("keep").await.expect("session lookup completes").is_none());
}

#[tokio::test]
async fn workflow_version_records_audit_and_outbox_roll_back_together() {
    let db = Database::new();
    let pool = db.open().await;
    seed(&pool).await;
    let workflows = SqliteWorkflowStore::new(pool.clone());
    let search = SqliteSearchStore::new(pool.clone());
    let initial = workflow("w");
    workflows.insert(&initial, 0).await.expect("workflow is inserted");
    let (first, first_event) = change(&initial, "z", note("winner one"));
    let (second, second_event) = change(&initial, "z", note("winner two"));
    let mut invalid_event = first_event.clone();
    invalid_event.actor = "missing".into();
    assert!(workflows.update(&first, 0, &[first_event.clone(), invalid_event], &[]).await.is_err());
    assert_eq!(workflows.find(&initial.id).await.expect("workflow lookup completes"), Some(initial.clone()));
    assert!(search.pending(0, 10).await.expect("pending search jobs load").is_empty());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM workflow_events")
            .fetch_one(&pool)
            .await
            .expect("stored rows are readable"),
        0
    );
    let (left, right) = tokio::join!(
        workflows.update(&first, 0, std::slice::from_ref(&first_event), &[]),
        workflows.update(&second, 0, std::slice::from_ref(&second_event), &[]),
    );
    let winner = match (left, right) {
        (Ok(()), Err(RepositoryError::VersionConflict { expected: 0 })) => first,
        (Err(RepositoryError::VersionConflict { expected: 0 }), Ok(())) => second,
        result => panic!("expected a single workflow version winner: {result:?}"),
    };
    assert_eq!(workflows.find(&initial.id).await.expect("workflow lookup completes"), Some(winner.clone()));
    let jobs = search.pending(0, 10).await.expect("pending search jobs load");
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].document.text, winner.state.records[&"z".into()].note);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT authority FROM workflow_events")
            .fetch_one(&pool)
            .await
            .expect("stored rows are readable"),
        "assigned"
    );
}

#[tokio::test]
async fn documents_evidence_and_due_jobs_survive_restart() {
    let db = Database::new();
    let pool = db.open().await;
    seed(&pool).await;
    let initial = workflow("w");
    let workflows = SqliteWorkflowStore::new(pool.clone());
    workflows.insert(&initial, 0).await.expect("workflow is inserted");
    let record = TaskRecord {
        link: "https://example.com".into(),
        note: "검토".into(),
        document: Some(TaskDocument {
            version: 2,
            answers: BTreeMap::from([("answer".into(), "decision".into())]),
            review_status: process_flow_domain::workflow::ReviewStatus::Passed,
        }),
        evidence: Some(vec![Evidence::File(FileEvidence {
            id: "e".into(),
            title: "drawing".into(),
            description: "evidence".into(),
            file_name: "drawing.txt".into(),
            media_type: Some("text/plain".into()),
            size: 3,
            digest: "abc-digest".into(),
        })]),
    };
    let (changed, event) = change(&initial, "z", record);
    let file = EvidenceFile { digest: "abc-digest".into(), size: 3, base64: "YWJj".into() };
    workflows.update(&changed, 0, &[event], std::slice::from_ref(&file)).await.expect("workflow update is saved");
    let search = SqliteSearchStore::new(pool.clone());
    let job = search.pending(0, 1).await.expect("pending search jobs load").pop().expect("a search job is pending");
    assert_eq!(job.document.text, "검토\nhttps://example.com\ndecision\ndrawing\nevidence");
    search.retry(&job, 500).await.expect("search job retry is scheduled");
    pool.close().await;
    let pool = db.open().await;
    let workflows = SqliteWorkflowStore::new(pool.clone());
    let search = SqliteSearchStore::new(pool.clone());
    assert_eq!(workflows.find(&initial.id).await.expect("workflow lookup completes"), Some(changed.clone()));
    assert!(workflows.list(None).await.expect("workflows load")[0].state.records.is_empty());
    assert!(workflows.list_in(&["project".into()]).await.expect("workflows load")[0].state.records.is_empty());
    assert!(workflows.list_in(&[]).await.expect("workflows load").is_empty());
    let event = sqlx::query_as::<_, (i64, i64, String, String, String)>(
        "SELECT version, occurred_at_ms, actor_id, kind, payload FROM workflow_events",
    )
    .fetch_one(&pool)
    .await
    .expect("stored rows are readable");
    assert_eq!((&event.0, &event.1, event.2.as_str(), event.3.as_str()), (&1, &50, "actor", "recordUpdated"));
    let payload: serde_json::Value = serde_json::from_str(&event.4).expect("JSON text is valid");
    assert_eq!(payload["evidence"][0].get("base64"), None);
    assert_eq!(payload["evidence"][0]["digest"], "abc-digest");
    assert_eq!(workflows.file(&initial.id, "abc-digest").await.expect("workflow file lookup completes"), Some(file));
    assert_eq!(workflows.file(&"other".into(), "abc-digest").await.expect("workflow file lookup completes"), None);
    let sizes = workflows.file_sizes(&initial.id, &["abc-digest", "missing"]).await.expect("workflow file sizes load");
    assert_eq!(sizes, BTreeMap::from([("abc-digest".to_owned(), 3)]));
    assert!(search.pending(499, 1).await.expect("pending search jobs load").is_empty());
    let retried =
        search.pending(500, 1).await.expect("pending search jobs load").pop().expect("a search job is pending");
    assert_eq!(retried.id, job.id);
    assert_eq!(retried.document, job.document);
    assert_eq!(retried.attempts, 1);
}

#[tokio::test]
async fn newer_search_jobs_survive_stale_workers_and_repair_snapshots() {
    let db = Database::new();
    let pool = db.open().await;
    seed(&pool).await;
    let workflows = SqliteWorkflowStore::new(pool.clone());
    let search = SqliteSearchStore::new(pool);
    let initial = workflow("w");
    let other = workflow("w'; SELECT");
    workflows.insert(&initial, 0).await.expect("workflow is inserted");
    workflows.insert(&other, 0).await.expect("workflow is inserted");

    let (first, event) = change(&initial, "z", note("first"));
    workflows.update(&first, 0, &[event], &[]).await.expect("workflow update is saved");
    let first_job =
        search.pending(0, 1).await.expect("pending search jobs load").pop().expect("a search job is pending");
    let mut state = first.state.clone();
    state.phase = Phase::Working { stage_index: 0, completed: 1 };
    let phase_only = first.with_state(state);
    workflows.update(&phase_only, 1, &[], &[]).await.expect("workflow update is saved");
    assert_eq!(
        search.current(&first_job.document.key).await.expect("current search document loads"),
        Some(first_job.document.clone())
    );
    assert_eq!(
        search.pending(0, 1).await.expect("pending search jobs load").as_slice(),
        std::slice::from_ref(&first_job)
    );

    let (second, event) = change(&phase_only, "z", note("second"));
    workflows.update(&second, 2, &[event], &[]).await.expect("workflow update is saved");
    let second_job =
        search.pending(0, 1).await.expect("pending search jobs load").pop().expect("a search job is pending");
    assert!(second_job.document.revision > first_job.document.revision);
    assert_ne!(second_job.id, first_job.id);
    search.acknowledge(&first_job).await.expect("search job acknowledgement completes");
    search.retry(&first_job, 100).await.expect("search job retry is scheduled");
    assert!(!search.enqueue(&first_job.document).await.expect("search job enqueue completes"));
    assert!(!search.enqueue(&second_job.document).await.expect("search job enqueue completes"));
    assert_eq!(
        search.pending(0, 1).await.expect("pending search jobs load").as_slice(),
        std::slice::from_ref(&second_job)
    );

    let (other_changed, event) = change(&other, "a", note("another"));
    workflows.update(&other_changed, 0, &[event], &[]).await.expect("workflow update is saved");
    let first_page = search.page(None, 1).await.expect("search source page loads");
    let second_page = search.page(Some(&first_page[0].key), 1).await.expect("search source page loads");
    assert_eq!(first_page[0].key, search_key("w", "z"));
    assert_eq!(second_page[0].key, search_key("w'; SELECT", "a"));
    assert!(second_page[0].revision > second_job.document.revision);
    assert!(search.page(Some(&second_page[0].key), 1).await.expect("search source page loads").is_empty());

    search.acknowledge(&second_job).await.expect("search job acknowledgement completes");
    assert!(search.enqueue(&second_job.document).await.expect("search job enqueue completes"));
    let repair = search
        .pending(0, 10)
        .await
        .expect("pending search jobs load")
        .into_iter()
        .find(|job| job.document.key == second_job.document.key)
        .expect("the expected search job is pending");
    assert_ne!(repair.id, second_job.id);
    search.acknowledge(&second_job).await.expect("search job acknowledgement completes");
    assert!(search.pending(0, 10).await.expect("pending search jobs load").contains(&repair));
}

#[tokio::test]
async fn empty_search_text_and_project_cascades_leave_durable_deletion_jobs() {
    let db = Database::new();
    let pool = db.open().await;
    seed(&pool).await;
    let projects = SqliteProjectStore::new(pool.clone());
    let workflows = SqliteWorkflowStore::new(pool.clone());
    let search = SqliteSearchStore::new(pool.clone());
    let initial = workflow("w");
    workflows.insert(&initial, 0).await.expect("workflow is inserted");
    let (first, event) = change(&initial, "z", note("erase this"));
    workflows.update(&first, 0, &[event], &[]).await.expect("workflow update is saved");
    let first_job =
        search.pending(0, 1).await.expect("pending search jobs load").pop().expect("a search job is pending");
    let (cleared, event) = change(&first, "z", TaskRecord::default());
    workflows.update(&cleared, 1, &[event], &[]).await.expect("workflow update is saved");
    let tombstone =
        search.pending(0, 1).await.expect("pending search jobs load").pop().expect("a search job is pending");
    assert!(tombstone.document.text.is_empty());
    assert!(tombstone.document.revision > first_job.document.revision);
    assert!(search.current(&tombstone.document.key).await.expect("current search document loads").is_none());
    let (with_other_record, event) = change(&cleared, "a", note("delete with project"));
    workflows.update(&with_other_record, 2, &[event], &[]).await.expect("workflow update is saved");
    let other_job = search
        .pending(0, 10)
        .await
        .expect("pending search jobs load")
        .into_iter()
        .find(|job| job.document.key.task_id.as_str() == "a")
        .expect("the expected search job is pending");

    assert!(matches!(
        projects.delete_archived(&initial.project_id, 0).await,
        Err(RepositoryError::VersionConflict { expected: 0 })
    ));
    let mut archived = project("project");
    archived.archived = true;
    archived.version = 1;
    projects.update(&archived, 0, 1).await.expect("project update is saved");
    projects.delete_archived(&archived.id, 1).await.expect("archived project is deleted");
    assert!(projects.find(&archived.id).await.expect("project lookup completes").is_none());
    assert!(workflows.find(&initial.id).await.expect("workflow lookup completes").is_none());
    assert!(search.page(None, 10).await.expect("search source page loads").is_empty());
    assert!(!search.enqueue(&other_job.document).await.expect("search job enqueue completes"));
    assert!(!search.enqueue(&tombstone.document).await.expect("search job enqueue completes"));
    search.acknowledge(&other_job).await.expect("search job acknowledgement completes");
    let deletions = search.pending(0, 10).await.expect("pending search jobs load");
    assert_eq!(deletions.len(), 2);
    assert!(deletions.iter().all(|job| job.document.text.is_empty()));
    let deletion = deletions
        .into_iter()
        .find(|job| job.document.key == other_job.document.key)
        .expect("deletion job for the other record is pending");
    assert!(deletion.document.revision > other_job.document.revision);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM workflow_events")
            .fetch_one(&pool)
            .await
            .expect("stored rows are readable"),
        0
    );
    search.acknowledge(&deletion).await.expect("search job acknowledgement completes");
    let orphan = SearchDocument { text: String::new(), ..other_job.document };
    assert!(search.enqueue(&orphan).await.expect("search job enqueue completes"));
}

#[tokio::test]
async fn assignment_history_is_atomic_and_preferences_merge_independent_fields() {
    let db = Database::new();
    let pool = db.open().await;
    seed(&pool).await;
    let initial = workflow("w");
    SqliteWorkflowStore::new(pool.clone()).insert(&initial, 0).await.expect("workflow is inserted");
    let assignments = SqliteAssignmentStore::new(pool.clone());
    let preferences = SqlitePreferencesStore::new(pool.clone());
    let desired = Assignments {
        stages: BTreeMap::from([(
            "first".into(),
            StageAssignment { accountable: Some("actor".into()), ..StageAssignment::default() },
        )]),
        tasks: BTreeMap::from([("z".into(), ["actor".into()].into_iter().collect())]),
        version: 1,
    };
    assert!(assignments.save(&initial.id, &desired, 0, &"missing".into(), 5).await.is_err());
    assert_eq!(assignments.find(&initial.id).await.expect("assignments load"), Assignments::default());
    let actor_id = "actor".into();
    let (first, second) = tokio::join!(
        assignments.save(&initial.id, &desired, 0, &actor_id, 6),
        assignments.save(&initial.id, &desired, 0, &actor_id, 6),
    );
    assert!(matches!(
        (first, second),
        (Ok(()), Err(RepositoryError::VersionConflict { expected: 0 }))
            | (Err(RepositoryError::VersionConflict { expected: 0 }), Ok(()))
    ));
    assert_eq!(assignments.find(&initial.id).await.expect("assignments load"), desired);
    assert_eq!(
        assignments.find_many(&[initial.id.clone(), "missing".into()]).await.expect("assignments load"),
        BTreeMap::from([(initial.id.clone(), desired)])
    );
    let history =
        sqlx::query_as::<_, (i64, String, i64)>("SELECT version, changed_by, changed_at_ms FROM assignment_changes")
            .fetch_all(&pool)
            .await
            .expect("stored rows are readable");
    assert_eq!(history, [(1, "actor".into(), 6)]);

    let locale = WorkspacePreferences { locale: Some(Locale::En), ..WorkspacePreferences::default() };
    let theme = WorkspacePreferences {
        theme: Some(Theme::Dark),
        selected_task_id: Some("z".into()),
        ..WorkspacePreferences::default()
    };
    let (first, second) =
        tokio::join!(preferences.merge(&initial.id, &locale, 7), preferences.merge(&initial.id, &theme, 8));
    first.expect("preference merge completes");
    second.expect("preference merge completes");
    assert_eq!(
        preferences.find(&initial.id).await.expect("preferences load"),
        WorkspacePreferences {
            locale: Some(Locale::En),
            theme: Some(Theme::Dark),
            view: None,
            selected_task_id: Some("z".into()),
        }
    );
}

#[tokio::test]
async fn sqlite_connect_creates_local_parent_directories() {
    let directory = tempfile::tempdir().expect("temporary directory is created");
    let path = directory.path().join("nested").join("path").join("store.sqlite3");
    let config = SqliteConfig { url: format!("sqlite://{}", path.display()) };
    connect(&config).await.expect("SQLite database opens").close().await;
    assert!(path.is_file());
}

#[tokio::test]
async fn sqlite_connect_supports_an_in_memory_database() {
    let pool = connect(&SqliteConfig { url: "sqlite::memory:".into() }).await.expect("SQLite database opens");
    let projects = SqliteProjectStore::new(pool);
    let project = project("memory");
    projects.insert(&project, None, 0).await.expect("project is inserted");
    assert_eq!(projects.find(&project.id).await.expect("project lookup completes"), Some(project));
}

#[tokio::test]
async fn project_deletion_serializes_with_workflow_writes() {
    let db = Database::new();
    let pool = db.open().await;
    seed(&pool).await;
    let projects = SqliteProjectStore::new(pool.clone());
    let workflows = SqliteWorkflowStore::new(pool.clone());
    let search = SqliteSearchStore::new(pool.clone());
    let initial = workflow("w");
    workflows.insert(&initial, 0).await.expect("workflow is inserted");
    let (first, event) = change(&initial, "z", note("first"));
    workflows.update(&first, 0, &[event], &[]).await.expect("workflow update is saved");
    let work_in_progress =
        search.pending(0, 1).await.expect("pending search jobs load").pop().expect("a search job is pending");
    let mut archived = project("project");
    archived.archived = true;
    archived.version = 1;
    projects.update(&archived, 0, 1).await.expect("project update is saved");
    let (second, event) = change(&first, "z", note("second"));
    let (deletion, update) = tokio::join!(
        projects.delete_archived(&archived.id, 1),
        workflows.update(&second, 1, std::slice::from_ref(&event), &[]),
    );
    deletion.expect("archived project is deleted");
    assert!(matches!(update, Ok(()) | Err(RepositoryError::VersionConflict { expected: 1 })));
    assert!(workflows.find(&initial.id).await.expect("workflow lookup completes").is_none());
    assert!(search.current(&work_in_progress.document.key).await.expect("current search document loads").is_none());
    search.acknowledge(&work_in_progress).await.expect("search job acknowledgement completes");
    let delete_job =
        search.pending(0, 10).await.expect("pending search jobs load").pop().expect("a search job is pending");
    assert_eq!(delete_job.document.key, work_in_progress.document.key);
    assert!(delete_job.document.text.is_empty());
    assert!(delete_job.document.revision > work_in_progress.document.revision);
    let violations = sqlx::query("PRAGMA foreign_key_check").fetch_all(&pool).await.expect("stored rows are readable");
    assert!(violations.is_empty());
}

#[tokio::test]
async fn search_revision_changes_only_when_the_document_text_changes() {
    let db = Database::new();
    let pool = db.open().await;
    seed(&pool).await;
    let workflows = SqliteWorkflowStore::new(pool.clone());
    let search = SqliteSearchStore::new(pool);
    let initial = workflow("w");
    workflows.insert(&initial, 0).await.expect("workflow is inserted");
    let mut document = TaskDocument {
        version: 1,
        answers: BTreeMap::from([("a".into(), "Answer".into())]),
        review_status: process_flow_domain::workflow::ReviewStatus::Pending,
    };
    let record = TaskRecord { document: Some(document.clone()), ..TaskRecord::default() };
    let (first, event) = change(&initial, "z", record);
    workflows.update(&first, 0, &[event], &[]).await.expect("workflow update is saved");
    let first_job =
        search.pending(0, 1).await.expect("pending search jobs load").pop().expect("a search job is pending");
    search.acknowledge(&first_job).await.expect("search job acknowledgement completes");

    document.review_status = process_flow_domain::workflow::ReviewStatus::Passed;
    let record = TaskRecord { document: Some(document), ..TaskRecord::default() };
    let (second, event) = change(&first, "z", record);
    workflows.update(&second, 1, &[event], &[]).await.expect("workflow update is saved");
    assert_eq!(
        search.current(&first_job.document.key).await.expect("current search document loads"),
        Some(first_job.document)
    );
    assert!(search.pending(0, 10).await.expect("pending search jobs load").is_empty());
    assert_eq!(workflows.find(&initial.id).await.expect("workflow lookup completes"), Some(second));
}

#[tokio::test]
async fn stale_retry_does_not_change_the_job_backoff() {
    let db = Database::new();
    let pool = db.open().await;
    seed(&pool).await;
    let workflows = SqliteWorkflowStore::new(pool.clone());
    let search = SqliteSearchStore::new(pool);
    let mut workflow = workflow("w");
    workflow.state.records.insert("a".into(), note("alpha"));
    workflow.state.records.insert("b".into(), note("beta"));
    workflows.insert(&workflow, 0).await.expect("workflow is inserted");

    let first = search.pending(0, 1).await.expect("pending search jobs load").pop().expect("a search job is pending");
    search.retry(&first, 100).await.expect("search job retry is scheduled");
    search.retry(&first, 1000).await.expect("search job retry is scheduled");
    let available =
        search.pending(0, 1).await.expect("pending search jobs load").pop().expect("a search job is pending");
    assert_eq!(available.document.key.task_id.as_str(), "b");
    let due = search.pending(100, 10).await.expect("pending search jobs load");
    assert_eq!(due.len(), 2);
    assert_eq!(due[1].id, first.id);
    assert_eq!(due[1].attempts, 1);
}

#[tokio::test]
async fn failed_project_deletion_preserves_the_source_and_pending_upsert() {
    let db = Database::new();
    let pool = db.open().await;
    seed(&pool).await;
    let projects = SqliteProjectStore::new(pool.clone());
    let workflows = SqliteWorkflowStore::new(pool.clone());
    let search = SqliteSearchStore::new(pool.clone());
    let mut workflow = workflow("w");
    workflow.state.records.insert("z".into(), note("original"));
    workflows.insert(&workflow, 0).await.expect("workflow is inserted");
    let pending = search.pending(0, 1).await.expect("pending search jobs load").pop().expect("a search job is pending");
    let mut archived = project("project");
    archived.archived = true;
    archived.version = 1;
    projects.update(&archived, 0, 1).await.expect("project update is saved");

    sqlx::query(
        "CREATE TRIGGER reject_deletion BEFORE DELETE ON projects BEGIN SELECT RAISE(ABORT, 'test failure'); END",
    )
    .execute(&pool)
    .await
    .expect("SQL statement executes");
    assert!(projects.delete_archived(&archived.id, 1).await.is_err());
    assert_eq!(projects.find(&archived.id).await.expect("project lookup completes"), Some(archived));
    assert_eq!(workflows.find(&workflow.id).await.expect("workflow lookup completes"), Some(workflow));
    assert_eq!(
        search.current(&pending.document.key).await.expect("current search document loads"),
        Some(pending.document.clone())
    );
    assert_eq!(search.pending(0, 1).await.expect("pending search jobs load"), [pending]);
}

fn admin(id: &str) -> User {
    User { is_admin: true, ..user(id) }
}

#[tokio::test]
async fn administrators_demoting_each_other_leave_one_active_administrator() {
    let db = Database::new();
    let pool = db.open().await;
    let users = SqliteUserStore::new(pool);
    let (first, second) = (admin("first"), admin("second"));
    users.insert(&first, 0).await.expect("user is inserted");
    users.insert(&second, 0).await.expect("user is inserted");

    let demoted = User { is_admin: false, version: 1, ..first };
    let deactivated = User { active: false, version: 1, ..second };
    let (demotion, deactivation) = tokio::join!(users.update(&demoted, 0, 1), users.update(&deactivated, 0, 1));

    assert!(
        matches!(
            (&demotion, &deactivation),
            (Ok(()), Err(RepositoryError::LastAdmin)) | (Err(RepositoryError::LastAdmin), Ok(()))
        ),
        "{demotion:?} {deactivation:?}"
    );
    let remaining = users.list(false).await.expect("users load").into_iter().filter(|user| user.is_admin).count();
    assert_eq!(remaining, 1);
}

#[tokio::test]
async fn stale_update_of_the_last_administrator_reports_the_version_conflict() {
    let db = Database::new();
    let users = SqliteUserStore::new(db.open().await);
    let last = admin("last");
    users.insert(&last, 0).await.expect("user is inserted");
    let demoted = User { is_admin: false, version: 6, ..last };
    assert!(matches!(users.update(&demoted, 5, 1).await, Err(RepositoryError::VersionConflict { expected: 5 })));
}

#[tokio::test]
async fn completed_setup_stays_closed_without_an_active_administrator() {
    let db = Database::new();
    let pool = db.open().await;
    let users = SqliteUserStore::new(pool.clone());
    assert!(users.save_first_admin(&admin("first"), "hash", 0).await.expect("first administrator bootstrap completes"));
    sqlx::query("UPDATE users SET active = 0").execute(&pool).await.expect("SQL statement executes");

    assert!(users.setup_completed().await.expect("setup lookup completes"));
    assert!(!users.save_first_admin(&admin("second"), "hash", 1).await.expect("bootstrap is refused"));
    assert!(UserRepository::find(&users, &"second".into()).await.expect("user lookup completes").is_none());
}

#[tokio::test]
async fn bootstrap_can_promote_an_existing_user_without_replacing_its_sessions() {
    let db = Database::new();
    let pool = db.open().await;
    let users = SqliteUserStore::new(pool.clone());
    let sessions = SqliteSessionStore::new(pool);
    let member = user("member");
    users.insert(&member, 0).await.expect("user is inserted");
    let session = Session { token_digest: "session".into(), user_id: member.id.clone(), expires_at_ms: 100 };
    sessions.insert(&session, 1).await.expect("session is inserted");
    users.put(&member.id, "old-hash", 2).await.expect("credentials are saved");

    let admin = User { is_admin: true, version: 1, ..member };
    assert!(users.save_first_admin(&admin, "new-hash", 3).await.expect("first administrator bootstrap completes"));
    assert_eq!(
        sessions.find_with_user("session").await.expect("session lookup completes"),
        Some((session, Some(admin.clone())))
    );
    assert_eq!(
        CredentialRepository::find(&users, &admin.id).await.expect("credential lookup completes").as_deref(),
        Some("new-hash")
    );
}

#[tokio::test]
async fn assignments_report_a_missing_workflow_before_a_stale_version() {
    let db = Database::new();
    let pool = db.open().await;
    let assignments = SqliteAssignmentStore::new(pool);
    let changed = Assignments { version: 2, ..Assignments::default() };
    let result = assignments.save(&"deleted".into(), &changed, 1, &"actor".into(), 0).await;
    assert!(matches!(result, Err(RepositoryError::Backend(_))));
}

#[tokio::test]
async fn in_memory_pool_does_not_retire_its_only_connection() {
    for url in ["sqlite::memory:", "sqlite://named-memory?mode=memory"] {
        let pool = connect(&SqliteConfig { url: url.into() }).await.expect("SQLite database opens");
        assert_eq!(pool.options().get_max_connections(), 1);
        assert!(pool.options().get_max_lifetime().is_none(), "connection lifetime would destroy the memory database");
        assert!(pool.options().get_idle_timeout().is_none(), "idle expiry would destroy the memory database");
        assert!(!pool.options().get_test_before_acquire());
        pool.close().await;
    }
}

fn attachments(note: &str, digests: &[&str]) -> TaskRecord {
    let files = digests.iter().enumerate().map(|(index, digest)| {
        Evidence::File(FileEvidence {
            id: format!("file-{index}"),
            title: "File".into(),
            description: String::new(),
            file_name: "file.txt".into(),
            media_type: None,
            size: 3,
            digest: (*digest).into(),
        })
    });
    TaskRecord { note: note.into(), evidence: Some(files.collect()), ..TaskRecord::default() }
}

fn stored_file(digest: &str) -> EvidenceFile {
    EvidenceFile { digest: digest.into(), size: 3, base64: format!("content of {digest}") }
}

#[tokio::test]
async fn files_are_stored_once_kept_after_removal_and_deleted_with_the_project() {
    let db = Database::new();
    let pool = db.open().await;
    seed(&pool).await;
    let workflows = SqliteWorkflowStore::new(pool.clone());
    let mut current = workflow("w");
    workflows.insert(&current, 0).await.expect("workflow is inserted");
    let steps = [
        (attachments("first", &["a", "a"]), vec![stored_file("a"), stored_file("a")]),
        (attachments("second", &["a"]), vec![]),
        (attachments("third", &["b"]), vec![stored_file("b")]),
        (attachments("fourth", &[]), vec![]),
    ];
    for (record, files) in steps {
        let (next, event) = change(&current, "z", record);
        workflows.update(&next, current.version, &[event], &files).await.expect("workflow update is saved");
        current = next;
    }

    let stored = "SELECT digest FROM workflow_files ORDER BY digest";
    assert_eq!(
        sqlx::query_scalar::<_, String>(stored).fetch_all(&pool).await.expect("stored rows are readable"),
        ["a", "b"]
    );
    assert_eq!(workflows.stored_file_bytes(&current.id).await.expect("stored file bytes load"), 6);
    assert_eq!(workflows.stored_file_bytes(&"other".into()).await.expect("stored file bytes load"), 0);
    let snapshots = sqlx::query_as::<_, (i64, String)>(
        "SELECT e.version, f.digest FROM workflow_events e, json_each(e.payload, '$.evidence') item
         JOIN workflow_files f ON f.workflow_id = e.workflow_id AND f.digest = item.value ->> '$.digest'
         ORDER BY e.version, item.key",
    )
    .fetch_all(&pool)
    .await
    .expect("stored rows are readable");
    let expected = [(1, "a"), (1, "a"), (2, "a"), (3, "b")];
    assert_eq!(snapshots, expected.map(|(version, digest)| (version, digest.to_owned())));

    let projects = SqliteProjectStore::new(pool.clone());
    let archived = Project { archived: true, version: 1, ..project("project") };
    projects.update(&archived, 0, 1).await.expect("project update is saved");
    projects.delete_archived(&archived.id, 1).await.expect("archived project is deleted");
    assert!(
        sqlx::query_scalar::<_, String>(stored).fetch_all(&pool).await.expect("stored rows are readable").is_empty()
    );
}

#[tokio::test]
async fn files_embedded_in_older_records_are_extracted_when_opening_the_database() {
    let db = Database::new();
    let pool = db.open().await;
    seed(&pool).await;
    let workflows = SqliteWorkflowStore::new(pool.clone());
    let initial = workflow("w");
    workflows.insert(&initial, 0).await.expect("workflow is inserted");
    let (changed, event) = change(&initial, "z", attachments("note", &["unused"]));
    workflows.update(&changed, 0, &[event], &[]).await.expect("workflow update is saved");
    let older = r#"[{"id":"link","kind":"link","title":"Link","description":"","url":"https://example.com"},{"id":"file","kind":"file","title":"File","description":"","file_name":"file.txt","size":3,"base64":"YWJj"}]"#;
    sqlx::query("UPDATE task_records SET evidence = ?")
        .bind(older)
        .execute(&pool)
        .await
        .expect("SQL statement executes");
    pool.close().await;

    for _ in 0..2 {
        let pool = db.open().await;
        let workflows = SqliteWorkflowStore::new(pool.clone());
        let found = workflows.find(&initial.id).await.expect("workflow lookup completes").expect("workflow is stored");
        let evidence = found.state.records[&"z".into()].evidence.clone().expect("stored record has evidence");
        assert_eq!(evidence.len(), 2);
        let Evidence::File(file) = &evidence[1] else { panic!("expected file evidence") };
        let content = workflows
            .file(&initial.id, &file.digest)
            .await
            .expect("workflow file lookup completes")
            .expect("extracted file is stored");
        assert_eq!((file.size, content.size, content.base64.as_str()), (3, 3, "YWJj"));
        pool.close().await;
    }
}

#[tokio::test]
async fn workflow_origin_is_found_without_reading_task_records() {
    let db = Database::new();
    let pool = db.open().await;
    seed(&pool).await;
    let workflows = SqliteWorkflowStore::new(pool.clone());
    let initial = workflow("w");
    workflows.insert(&initial, 0).await.expect("workflow is inserted");
    let (changed, event) = change(&initial, "z", attachments("note", &["a"]));
    workflows.update(&changed, 0, &[event], &[]).await.expect("workflow update is saved");
    sqlx::query("UPDATE task_records SET evidence = '[{}]'").execute(&pool).await.expect("SQL statement executes");

    assert!(matches!(workflows.find(&initial.id).await, Err(RepositoryError::Corrupted(_))));
    let expected = WorkflowOrigin { project_id: "project".into(), process_id: "process".into() };
    assert_eq!(workflows.origin(&initial.id).await.expect("workflow origin lookup completes"), Some(expected));
    assert_eq!(workflows.origin(&"missing".into()).await.expect("workflow origin lookup completes"), None);
}
