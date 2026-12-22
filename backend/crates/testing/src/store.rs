use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use process_flow_application::error::RepositoryError;
use process_flow_application::ports::{
    AssignmentRepository, CredentialRepository, EvidenceFile, MembershipRepository, PreferencesRepository,
    ProcessGraph, ProcessRepository, ProjectRepository, RecordedEvent, RepoResult, Session, SessionRepository,
    UserRepository, WorkflowOrigin, WorkflowRepository,
};
use process_flow_application::preferences::WorkspacePreferences;
use process_flow_domain::assignment::Assignments;
use process_flow_domain::membership::{Membership, Role};
use process_flow_domain::process::Process;
use process_flow_domain::project::Project;
use process_flow_domain::user::{User, ensure_admin_remains};
use process_flow_domain::workflow::Workflow;
use process_flow_domain::{ProcessId, ProjectId, TaskId, UserId, WorkflowId};

#[derive(Debug, Default)]
pub struct InMemoryStore {
    pub(crate) projection: Mutex<crate::search::MemoryProjection>,
    processes: Mutex<BTreeMap<ProcessId, Process>>,
    projects: Mutex<Vec<Project>>,
    users: Mutex<Vec<User>>,
    credentials: Mutex<BTreeMap<UserId, String>>,
    pub sessions: Mutex<Vec<Session>>,
    memberships: Mutex<Vec<Membership>>,
    workflows: Mutex<Vec<Workflow>>,
    files: Mutex<BTreeMap<(WorkflowId, String), EvidenceFile>>,
    pub events: Mutex<Vec<RecordedEvent>>,
    assignments: Mutex<BTreeMap<WorkflowId, Assignments>>,
    pub assignment_changes: Mutex<Vec<(WorkflowId, u64, UserId)>>,
    preferences: Mutex<BTreeMap<WorkflowId, WorkspacePreferences>>,
}

#[async_trait]
impl PreferencesRepository for InMemoryStore {
    async fn find(&self, workflow_id: &WorkflowId) -> RepoResult<WorkspacePreferences> {
        Ok(self.preferences.lock().expect("memory preferences lock").get(workflow_id).cloned().unwrap_or_default())
    }

    async fn merge(
        &self,
        workflow_id: &WorkflowId,
        patch: &WorkspacePreferences,
        _updated_at_ms: i64,
    ) -> RepoResult<WorkspacePreferences> {
        let mut all = self.preferences.lock().expect("memory preferences lock");
        let entry = all.entry(workflow_id.clone()).or_default();
        *entry = std::mem::take(entry).merged(patch);
        Ok(entry.clone())
    }
}

#[async_trait]
impl ProcessRepository for InMemoryStore {
    async fn find(&self, id: &ProcessId) -> RepoResult<Option<Process>> {
        Ok(self.processes.lock().expect("memory processes lock").get(id).cloned())
    }

    async fn save(&self, process: &Process) -> RepoResult<()> {
        self.processes.lock().expect("memory processes lock").insert(process.id().clone(), process.clone());
        Ok(())
    }
}

#[async_trait]
impl ProcessGraph for InMemoryStore {
    async fn prerequisites(&self, process_id: &ProcessId, task_id: &TaskId) -> RepoResult<Vec<TaskId>> {
        let processes = self.processes.lock().expect("memory processes lock");
        let Some(process) = processes.get(process_id) else { return Ok(Vec::new()) };
        let Ok(task) = process.task(task_id) else { return Ok(Vec::new()) };
        Ok(process.tasks().filter(|t| t.stage_index < task.stage_index).map(|t| t.id.clone()).collect())
    }
}

#[async_trait]
impl ProjectRepository for InMemoryStore {
    async fn insert(&self, project: &Project, owner: Option<&UserId>, _created_at_ms: i64) -> RepoResult<()> {
        let mut projects = self.projects.lock().expect("memory projects lock");
        if projects.iter().any(|p| p.id == project.id) {
            return Err(RepositoryError::AlreadyExists(project.id.to_string()));
        }
        projects.push(project.clone());
        if let Some(owner) = owner {
            self.memberships.lock().expect("memory memberships lock").push(Membership {
                project_id: project.id.clone(),
                user_id: owner.clone(),
                role: Role::Owner,
            });
        }
        Ok(())
    }

    async fn find(&self, id: &ProjectId) -> RepoResult<Option<Project>> {
        Ok(self.projects.lock().expect("memory projects lock").iter().find(|p| &p.id == id).cloned())
    }

    async fn list(&self, include_archived: bool) -> RepoResult<Vec<Project>> {
        let projects = self.projects.lock().expect("memory projects lock");
        Ok(projects.iter().filter(|p| include_archived || !p.archived).cloned().collect())
    }

    async fn delete_archived(&self, id: &ProjectId, expected_version: u64) -> RepoResult<()> {
        let mut projects = self.projects.lock().expect("memory projects lock");
        if !projects.iter().any(|p| &p.id == id && p.archived && p.version == expected_version) {
            return Err(RepositoryError::VersionConflict { expected: expected_version });
        }
        let mut workflows = self.workflows.lock().expect("memory workflows lock");
        let ids: Vec<_> = workflows.iter().filter(|w| &w.project_id == id).map(|w| w.id.clone()).collect();
        self.projection.lock().expect("memory projection lock").delete_workflows(&ids);
        workflows.retain(|w| !ids.contains(&w.id));
        self.memberships.lock().expect("memory memberships lock").retain(|m| &m.project_id != id);
        self.events.lock().expect("memory events lock").retain(|e| !ids.contains(&e.workflow_id));
        self.assignments.lock().expect("memory assignments lock").retain(|id, _| !ids.contains(id));
        self.assignment_changes.lock().expect("memory assignment changes lock").retain(|(id, _, _)| !ids.contains(id));
        self.preferences.lock().expect("memory preferences lock").retain(|id, _| !ids.contains(id));
        projects.retain(|p| &p.id != id);
        Ok(())
    }

    async fn update(&self, project: &Project, expected_version: u64, _updated_at_ms: i64) -> RepoResult<()> {
        let mut projects = self.projects.lock().expect("memory projects lock");
        match projects.iter_mut().find(|p| p.id == project.id) {
            Some(stored) if stored.version == expected_version => {
                *stored = project.clone();
                Ok(())
            }
            _ => Err(RepositoryError::VersionConflict { expected: expected_version }),
        }
    }
}

#[async_trait]
impl UserRepository for InMemoryStore {
    async fn insert(&self, user: &User, _created_at_ms: i64) -> RepoResult<()> {
        let mut users = self.users.lock().expect("memory users lock");
        if users.iter().any(|u| u.id == user.id || u.email == user.email) {
            return Err(RepositoryError::AlreadyExists(user.email.clone()));
        }
        users.push(user.clone());
        Ok(())
    }

    async fn find(&self, id: &UserId) -> RepoResult<Option<User>> {
        Ok(self.users.lock().expect("memory users lock").iter().find(|u| &u.id == id).cloned())
    }

    async fn find_by_email(&self, email: &str) -> RepoResult<Option<User>> {
        Ok(self.users.lock().expect("memory users lock").iter().find(|u| u.email == email).cloned())
    }

    async fn setup_completed(&self) -> RepoResult<bool> {
        Ok(self.users.lock().expect("memory users lock").iter().any(|u| u.active && u.is_admin))
    }

    async fn save_first_admin(&self, user: &User, password_hash: &str, _now_ms: i64) -> RepoResult<bool> {
        let mut users = self.users.lock().expect("memory users lock");
        if users.iter().any(|u| u.active && u.is_admin) {
            return Ok(false);
        }
        if users.iter().any(|u| u.id != user.id && u.email == user.email) {
            return Err(RepositoryError::AlreadyExists(user.email.clone()));
        }
        match users.iter_mut().find(|u| u.id == user.id) {
            Some(stored) => *stored = user.clone(),
            None => users.push(user.clone()),
        }
        self.credentials.lock().expect("memory credentials lock").insert(user.id.clone(), password_hash.to_owned());
        Ok(true)
    }

    async fn list(&self, include_inactive: bool) -> RepoResult<Vec<User>> {
        Ok(self
            .users
            .lock()
            .expect("memory users lock")
            .iter()
            .filter(|u| include_inactive || u.active)
            .cloned()
            .collect())
    }

    async fn update(&self, user: &User, expected_version: u64, _updated_at_ms: i64) -> RepoResult<()> {
        let mut users = self.users.lock().expect("memory users lock");
        if users.iter().any(|u| u.id != user.id && u.email == user.email) {
            return Err(RepositoryError::AlreadyExists(user.email.clone()));
        }
        let administrator_remains = ensure_admin_remains(&users, user);
        match users.iter_mut().find(|u| u.id == user.id) {
            Some(stored) if stored.version == expected_version => {
                administrator_remains.map_err(|_| RepositoryError::LastAdmin)?;
                *stored = user.clone();
                Ok(())
            }
            _ => Err(RepositoryError::VersionConflict { expected: expected_version }),
        }
    }
}

#[async_trait]
impl CredentialRepository for InMemoryStore {
    async fn find(&self, user_id: &UserId) -> RepoResult<Option<String>> {
        Ok(self.credentials.lock().expect("memory credentials lock").get(user_id).cloned())
    }

    async fn put(&self, user_id: &UserId, password_hash: &str, _now_ms: i64) -> RepoResult<()> {
        self.credentials.lock().expect("memory credentials lock").insert(user_id.clone(), password_hash.to_owned());
        Ok(())
    }
}

#[async_trait]
impl SessionRepository for InMemoryStore {
    async fn insert(&self, session: &Session, _now_ms: i64) -> RepoResult<()> {
        self.sessions.lock().expect("memory sessions lock").push(session.clone());
        Ok(())
    }

    async fn find(&self, token_digest: &str) -> RepoResult<Option<Session>> {
        Ok(self.sessions.lock().expect("memory sessions lock").iter().find(|s| s.token_digest == token_digest).cloned())
    }

    async fn find_with_user(&self, token_digest: &str) -> RepoResult<Option<(Session, Option<User>)>> {
        let Some(session) = SessionRepository::find(self, token_digest).await? else { return Ok(None) };
        let user = self.users.lock().expect("memory users lock").iter().find(|u| u.id == session.user_id).cloned();
        Ok(Some((session, user)))
    }

    async fn extend(&self, token_digest: &str, expires_at_ms: i64) -> RepoResult<()> {
        if let Some(session) =
            self.sessions.lock().expect("memory sessions lock").iter_mut().find(|s| s.token_digest == token_digest)
        {
            session.expires_at_ms = expires_at_ms;
        }
        Ok(())
    }

    async fn remove(&self, token_digest: &str) -> RepoResult<()> {
        self.sessions.lock().expect("memory sessions lock").retain(|s| s.token_digest != token_digest);
        Ok(())
    }

    async fn remove_for_user(&self, user_id: &UserId, keep: Option<&str>) -> RepoResult<()> {
        self.sessions
            .lock()
            .expect("memory sessions lock")
            .retain(|s| &s.user_id != user_id || keep == Some(s.token_digest.as_str()));
        Ok(())
    }

    async fn remove_expired(&self, now_ms: i64) -> RepoResult<()> {
        self.sessions.lock().expect("memory sessions lock").retain(|s| s.expires_at_ms > now_ms);
        Ok(())
    }
}

#[async_trait]
impl MembershipRepository for InMemoryStore {
    async fn members(&self, project_id: &ProjectId) -> RepoResult<Vec<Membership>> {
        let memberships = self.memberships.lock().expect("memory memberships lock");
        Ok(memberships.iter().filter(|m| &m.project_id == project_id).cloned().collect())
    }

    async fn memberships_of(&self, user_id: &UserId) -> RepoResult<Vec<Membership>> {
        let memberships = self.memberships.lock().expect("memory memberships lock");
        Ok(memberships.iter().filter(|m| &m.user_id == user_id).cloned().collect())
    }

    async fn put(&self, membership: &Membership, _now_ms: i64) -> RepoResult<()> {
        let mut memberships = self.memberships.lock().expect("memory memberships lock");
        match memberships.iter_mut().find(|m| m.project_id == membership.project_id && m.user_id == membership.user_id)
        {
            Some(stored) => stored.role = membership.role,
            None => memberships.push(membership.clone()),
        }
        Ok(())
    }

    async fn remove(&self, project_id: &ProjectId, user_id: &UserId) -> RepoResult<bool> {
        let mut memberships = self.memberships.lock().expect("memory memberships lock");
        let before = memberships.len();
        memberships.retain(|m| !(&m.project_id == project_id && &m.user_id == user_id));
        Ok(memberships.len() != before)
    }
}

#[async_trait]
impl WorkflowRepository for InMemoryStore {
    async fn insert(&self, workflow: &Workflow, _created_at_ms: i64) -> RepoResult<()> {
        let mut workflows = self.workflows.lock().expect("memory workflows lock");
        if workflows.iter().any(|w| w.id == workflow.id) {
            return Err(RepositoryError::AlreadyExists(workflow.id.to_string()));
        }
        workflows.push(workflow.clone());
        self.projection.lock().expect("memory projection lock").update(workflow, &[]);
        Ok(())
    }

    async fn find(&self, id: &WorkflowId) -> RepoResult<Option<Workflow>> {
        Ok(self.workflows.lock().expect("memory workflows lock").iter().find(|w| &w.id == id).cloned())
    }

    async fn origin(&self, id: &WorkflowId) -> RepoResult<Option<WorkflowOrigin>> {
        let workflow = WorkflowRepository::find(self, id).await?;
        Ok(workflow.map(|w| WorkflowOrigin { project_id: w.project_id, process_id: w.process_id }))
    }

    async fn file(&self, id: &WorkflowId, digest: &str) -> RepoResult<Option<EvidenceFile>> {
        Ok(self.files.lock().expect("memory files lock").get(&(id.clone(), digest.to_owned())).cloned())
    }

    async fn file_sizes(&self, id: &WorkflowId, digests: &[&str]) -> RepoResult<BTreeMap<String, u64>> {
        let files = self.files.lock().expect("memory files lock");
        Ok(digests
            .iter()
            .filter_map(|digest| files.get(&(id.clone(), (*digest).to_owned())))
            .map(|file| (file.digest.clone(), file.size))
            .collect())
    }

    async fn stored_file_bytes(&self, id: &WorkflowId) -> RepoResult<u64> {
        let files = self.files.lock().expect("memory files lock");
        Ok(files.iter().filter(|((workflow_id, _), _)| workflow_id == id).map(|(_, file)| file.size).sum())
    }

    async fn list(&self, project_id: Option<&ProjectId>) -> RepoResult<Vec<Workflow>> {
        let workflows = self.workflows.lock().expect("memory workflows lock");
        Ok(workflows.iter().rev().filter(|w| project_id.is_none_or(|id| &w.project_id == id)).cloned().collect())
    }

    async fn update(
        &self,
        workflow: &Workflow,
        expected_version: u64,
        events: &[RecordedEvent],
        files: &[EvidenceFile],
    ) -> RepoResult<()> {
        let mut workflows = self.workflows.lock().expect("memory workflows lock");
        match workflows.iter_mut().find(|w| w.id == workflow.id) {
            Some(stored) if stored.version == expected_version => {
                *stored = workflow.clone();
                self.files
                    .lock()
                    .expect("memory files lock")
                    .extend(files.iter().map(|file| ((workflow.id.clone(), file.digest.clone()), file.clone())));
                self.projection.lock().expect("memory projection lock").update(workflow, events);
                self.events.lock().expect("memory events lock").extend_from_slice(events);
                Ok(())
            }
            _ => Err(RepositoryError::VersionConflict { expected: expected_version }),
        }
    }
}

#[async_trait]
impl AssignmentRepository for InMemoryStore {
    async fn find(&self, workflow_id: &WorkflowId) -> RepoResult<Assignments> {
        Ok(self.assignments.lock().expect("memory assignments lock").get(workflow_id).cloned().unwrap_or_default())
    }

    async fn save(
        &self,
        workflow_id: &WorkflowId,
        assignments: &Assignments,
        expected_version: u64,
        changed_by: &UserId,
        _now_ms: i64,
    ) -> RepoResult<()> {
        let mut all = self.assignments.lock().expect("memory assignments lock");
        if all.get(workflow_id).map_or(0, |stored| stored.version) != expected_version {
            return Err(RepositoryError::VersionConflict { expected: expected_version });
        }
        all.insert(workflow_id.clone(), assignments.clone());
        self.assignment_changes.lock().expect("memory assignment changes lock").push((
            workflow_id.clone(),
            assignments.version,
            changed_by.clone(),
        ));
        Ok(())
    }
}
