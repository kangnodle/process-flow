use process_flow_domain::user::{User, UserPatch};

use crate::error::{AppResult, ApplicationError};

#[derive(Debug)]
pub struct UserUpdateContext<'a> {
    pub user: &'a User,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserUpdatePlan {
    pub user: User,
    pub end_sessions: bool,
}

impl UserUpdateContext<'_> {
    pub fn plan(&self, patch: &UserPatch, expected_version: Option<u64>) -> AppResult<Option<UserUpdatePlan>> {
        if let Some(expected) = expected_version.filter(|version| *version != self.user.version) {
            return Err(ApplicationError::VersionConflict { expected });
        }
        Ok(self.user.apply(patch)?.map(|user| UserUpdatePlan { end_sessions: !user.active, user }))
    }
}
