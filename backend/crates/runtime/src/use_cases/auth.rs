use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use process_flow_domain::UserId;
use process_flow_domain::user::{Actor, PASSWORD_MAX_CHARS, User, UserPatch, normalize_email, validate_password};

use crate::attempts::{AttemptKey, AttemptLimiter};
use process_flow_application::contexts::auth::{SessionDecision, ThrottleSettings, client_network, session_decision};
use process_flow_application::error::{AppResult, ApplicationError, RepositoryError};
use process_flow_application::ports::{
    Clock, CredentialRepository, IdGenerator, PasswordHasher, Session, SessionRepository, TokenGenerator,
    UserRepository,
};

const DUMMY_PASSWORD: &str = "process-flow-dummy-password";
const ATTEMPT_WINDOW_MS: i64 = 15 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthSettings {
    pub session_ttl_ms: i64,
    pub client_login: ThrottleSettings,
    pub account_login: ThrottleSettings,
    pub password_change: ThrottleSettings,
}

impl Default for AuthSettings {
    fn default() -> Self {
        Self {
            session_ttl_ms: 7 * 24 * 60 * 60 * 1000,
            client_login: ThrottleSettings { max_attempts: 10, window_ms: ATTEMPT_WINDOW_MS },
            account_login: ThrottleSettings { max_attempts: 100, window_ms: ATTEMPT_WINDOW_MS },
            password_change: ThrottleSettings { max_attempts: 10, window_ms: ATTEMPT_WINDOW_MS },
        }
    }
}

#[derive(Clone)]
pub struct AuthServiceDeps {
    pub users: Arc<dyn UserRepository>,
    pub credentials: Arc<dyn CredentialRepository>,
    pub sessions: Arc<dyn SessionRepository>,
    pub hasher: Arc<dyn PasswordHasher>,
    pub tokens: Arc<dyn TokenGenerator>,
    pub clock: Arc<dyn Clock>,
    pub ids: Arc<dyn IdGenerator>,
}

impl std::fmt::Debug for AuthServiceDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthServiceDeps").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionGrant {
    pub token: String,
    pub expires_at_ms: i64,
    pub user: User,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authenticated {
    pub user: User,
    pub renewed_until_ms: Option<i64>,
}

impl Authenticated {
    pub fn actor(&self) -> Actor {
        self.user.actor()
    }
}

#[derive(Clone)]
pub struct AuthService {
    deps: AuthServiceDeps,
    settings: AuthSettings,
    attempts: Arc<AttemptLimiter>,
    dummy_hash: Arc<Mutex<Option<String>>>,
}

impl std::fmt::Debug for AuthService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthService").field("settings", &self.settings).finish_non_exhaustive()
    }
}

impl AuthService {
    pub fn new(deps: AuthServiceDeps, settings: AuthSettings) -> Self {
        Self { deps, settings, attempts: Arc::default(), dummy_hash: Arc::default() }
    }

    pub fn session_ttl_ms(&self) -> i64 {
        self.settings.session_ttl_ms
    }

    pub async fn setup_required(&self) -> AppResult<bool> {
        Ok(!self.deps.users.setup_completed().await?)
    }

    pub async fn setup(&self, email: &str, name: &str, password: &str) -> AppResult<SessionGrant> {
        let already = || ApplicationError::Conflict("초기 설정은 이미 끝났습니다".into());
        if !self.setup_required().await? {
            return Err(already());
        }
        validate_password(password)?;
        let email = normalize_email(email)?;
        let user = match self.deps.users.find_by_email(&email).await? {
            Some(existing) => {
                let patch = UserPatch {
                    name: Some(name.to_owned()),
                    active: Some(true),
                    is_admin: Some(true),
                    ..Default::default()
                };
                existing.apply(&patch)?.unwrap_or(existing)
            }
            None => {
                let created = User::create(UserId::new(self.deps.ids.next_id()), &email, name)?;
                User { is_admin: true, ..created }
            }
        };
        let hash = self.deps.hasher.hash(password).await.map_err(ApplicationError::External)?;
        let now = self.deps.clock.now_ms();
        match self.deps.users.save_first_admin(&user, &hash, now).await {
            Ok(true) => self.grant(user).await,
            Ok(false) => Err(already()),
            Err(RepositoryError::AlreadyExists(_)) => {
                Err(ApplicationError::Conflict(format!("이미 쓰는 이메일입니다: {email}")))
            }
            Err(other) => Err(other.into()),
        }
    }

    pub async fn login(&self, email: &str, password: &str, client: Option<IpAddr>) -> AppResult<SessionGrant> {
        let Ok(email) = normalize_email(email) else { return Err(ApplicationError::InvalidCredentials) };
        if password.chars().count() > PASSWORD_MAX_CHARS {
            return Err(ApplicationError::InvalidCredentials);
        }
        let from_client = AttemptKey::LoginFromClient { email: email.clone(), client: client.map(client_network) };
        let to_account = AttemptKey::LoginToAccount { email: email.clone() };
        self.attempts.reserve(
            &[(&from_client, self.settings.client_login), (&to_account, self.settings.account_login)],
            self.deps.clock.now_ms(),
        )?;

        let user = self.deps.users.find_by_email(&email).await?.filter(|user| user.active);
        let stored = match &user {
            Some(user) => self.deps.credentials.find(&user.id).await?,
            None => None,
        };
        let verified = match &stored {
            Some(hash) => self.deps.hasher.verify(password, hash).await,
            None => {
                let dummy = self.dummy_hash().await?;
                self.deps.hasher.verify(password, &dummy).await.map(|_| false)
            }
        }
        .map_err(ApplicationError::External)?;

        match user {
            Some(user) if verified => {
                self.attempts.clear(&from_client)?;
                self.attempts.refund(&to_account)?;
                self.grant(user).await
            }
            _ => Err(ApplicationError::InvalidCredentials),
        }
    }

    pub async fn authenticate(&self, token: &str) -> AppResult<Authenticated> {
        let digest = self.deps.tokens.digest(token);
        let (session, user) =
            self.deps.sessions.find_with_user(&digest).await?.ok_or(ApplicationError::Unauthenticated)?;
        let now = self.deps.clock.now_ms();
        let decision = session_decision(session.expires_at_ms, now, self.settings.session_ttl_ms);
        if decision == SessionDecision::Expired {
            self.deps.sessions.remove(&digest).await?;
            return Err(ApplicationError::Unauthenticated);
        }
        let user = user.filter(|user| user.active).ok_or(ApplicationError::Unauthenticated)?;
        let renewed_until_ms = match decision {
            SessionDecision::RenewUntil(renewed) => {
                self.deps.sessions.extend(&digest, renewed).await?;
                Some(renewed)
            }
            SessionDecision::Expired | SessionDecision::Keep => None,
        };
        Ok(Authenticated { user, renewed_until_ms })
    }

    pub async fn logout(&self, token: &str) -> AppResult<()> {
        Ok(self.deps.sessions.remove(&self.deps.tokens.digest(token)).await?)
    }

    pub async fn change_password(&self, actor: &Actor, token: &str, current: &str, new: &str) -> AppResult<()> {
        validate_password(new)?;
        let attempt = AttemptKey::PasswordChange { user_id: actor.user_id.clone() };
        self.attempts.reserve(&[(&attempt, self.settings.password_change)], self.deps.clock.now_ms())?;
        let stored = self.deps.credentials.find(&actor.user_id).await?;
        let matches = match stored {
            Some(hash) if current.chars().count() <= PASSWORD_MAX_CHARS => {
                self.deps.hasher.verify(current, &hash).await.map_err(ApplicationError::External)?
            }
            _ => false,
        };
        if !matches {
            return Err(ApplicationError::Invalid("지금 비밀번호가 올바르지 않습니다".into()));
        }
        self.attempts.clear(&attempt)?;
        let hash = self.deps.hasher.hash(new).await.map_err(ApplicationError::External)?;
        self.deps.credentials.put(&actor.user_id, &hash, self.deps.clock.now_ms()).await?;
        self.deps.sessions.remove_for_user(&actor.user_id, Some(&self.deps.tokens.digest(token))).await?;
        Ok(())
    }

    async fn grant(&self, user: User) -> AppResult<SessionGrant> {
        let now = self.deps.clock.now_ms();
        self.deps.sessions.remove_expired(now).await?;
        let token = self.deps.tokens.generate();
        let expires_at_ms = now + self.settings.session_ttl_ms;
        let session =
            Session { token_digest: self.deps.tokens.digest(&token), user_id: user.id.clone(), expires_at_ms };
        self.deps.sessions.insert(&session, now).await?;
        Ok(SessionGrant { token, expires_at_ms, user })
    }

    async fn dummy_hash(&self) -> AppResult<String> {
        if let Some(hash) = match self.dummy_hash.lock() {
            Ok(guard) => guard,
            Err(_) => return Err(ApplicationError::External("더미 비밀번호 해시 잠금이 손상되었습니다".into())),
        }
        .clone()
        {
            return Ok(hash);
        }
        let hash = self.deps.hasher.hash(DUMMY_PASSWORD).await.map_err(ApplicationError::External)?;
        *match self.dummy_hash.lock() {
            Ok(guard) => guard,
            Err(_) => return Err(ApplicationError::External("더미 비밀번호 해시 잠금이 손상되었습니다".into())),
        } = Some(hash.clone());
        Ok(hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use process_flow_testing::{FixedClock, InMemoryStore, PlainHasher, SequentialIds, SequentialTokens};

    #[derive(Debug)]
    struct YieldingHasher;

    #[async_trait::async_trait]
    impl PasswordHasher for YieldingHasher {
        async fn hash(&self, password: &str) -> Result<String, String> {
            PlainHasher.hash(password).await
        }

        async fn verify(&self, password: &str, hash: &str) -> Result<bool, String> {
            tokio::task::yield_now().await;
            PlainHasher.verify(password, hash).await
        }
    }

    fn auth_service() -> AuthService {
        auth_service_with(Arc::new(PlainHasher))
    }

    fn auth_service_with(hasher: Arc<dyn PasswordHasher>) -> AuthService {
        let store = Arc::new(InMemoryStore::default());
        AuthService::new(
            AuthServiceDeps {
                users: store.clone(),
                credentials: store.clone(),
                sessions: store,
                hasher,
                tokens: Arc::new(SequentialTokens::default()),
                clock: Arc::new(FixedClock::default()),
                ids: Arc::new(SequentialIds::default()),
            },
            AuthSettings::default(),
        )
    }

    fn poison<T>(lock: &Mutex<T>) {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = lock.lock().expect("test lock is not poisoned yet");
            panic!("poison authentication state for regression test");
        }));
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn poisoned_attempts_reject_login_without_panicking() {
        let auth = auth_service();
        poison(&auth.attempts.windows);
        assert!(matches!(auth.login("user@example.com", "password1", None).await, Err(ApplicationError::External(_))));
    }

    #[tokio::test]
    async fn concurrent_guesses_cannot_exceed_the_attempt_limit() {
        let auth = auth_service_with(Arc::new(YieldingHasher));
        let grant = auth.setup("root@example.com", "Root", "password1").await.expect("administrator is set up");
        let actor = grant.user.actor();
        let mut logins = tokio::task::JoinSet::new();
        let mut changes = tokio::task::JoinSet::new();
        for _ in 0..50 {
            let login = auth.clone();
            logins.spawn(async move { login.login("root@example.com", "wrong-password", None).await.err() });
            let (change, actor, token) = (auth.clone(), actor.clone(), grant.token.clone());
            changes.spawn(async move { change.change_password(&actor, &token, "wrong-password", "password2").await });
        }
        let verified_logins = logins.join_all().await;
        let verified_changes = changes.join_all().await;
        let verified = verified_logins.iter().filter(|e| matches!(e, Some(ApplicationError::InvalidCredentials)));
        assert_eq!(verified.count(), 10);
        let verified = verified_changes.iter().filter(|result| matches!(result, Err(ApplicationError::Invalid(_))));
        assert_eq!(verified.count(), 10);
    }

    #[tokio::test]
    async fn poisoned_dummy_hash_returns_an_error_without_panicking() {
        let auth = auth_service();
        poison(&auth.dummy_hash);
        assert!(matches!(auth.dummy_hash().await, Err(ApplicationError::External(_))));
    }
}
