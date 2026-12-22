use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;

use process_flow_application::contexts::auth::{
    AttemptWindow, ThrottleSettings, attempt_is_recent, refund_attempt, reserve_attempt,
};
use process_flow_application::error::{AppResult, ApplicationError};
use process_flow_domain::UserId;

const PRUNE_THRESHOLD: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum AttemptKey {
    LoginFromClient { email: String, client: Option<IpAddr> },
    LoginToAccount { email: String },
    PasswordChange { user_id: UserId },
}

#[derive(Debug, Default)]
pub(crate) struct AttemptLimiter {
    pub(crate) windows: Mutex<HashMap<AttemptKey, AttemptWindow>>,
}

impl AttemptLimiter {
    pub(crate) fn reserve(&self, limits: &[(&AttemptKey, ThrottleSettings)], now_ms: i64) -> AppResult<()> {
        let mut windows = self.windows.lock().map_err(|_| poisoned())?;
        if windows.len() >= PRUNE_THRESHOLD {
            let longest_ms = limits.iter().map(|(_, settings)| settings.window_ms).max().unwrap_or_default();
            windows.retain(|_, window| attempt_is_recent(*window, longest_ms, now_ms));
        }
        let reserved = limits
            .iter()
            .map(|(key, settings)| {
                reserve_attempt(windows.get(*key).copied(), *settings, now_ms).map(|window| ((*key).clone(), window))
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(ApplicationError::TooManyAttempts)?;
        windows.extend(reserved);
        Ok(())
    }

    pub(crate) fn clear(&self, key: &AttemptKey) -> AppResult<()> {
        self.windows.lock().map_err(|_| poisoned())?.remove(key);
        Ok(())
    }

    pub(crate) fn refund(&self, key: &AttemptKey) -> AppResult<()> {
        if let Some(window) = self.windows.lock().map_err(|_| poisoned())?.get_mut(key) {
            *window = refund_attempt(*window);
        }
        Ok(())
    }
}

fn poisoned() -> ApplicationError {
    ApplicationError::External("인증 시도 기록 잠금이 손상되었습니다".into())
}
