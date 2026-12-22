use std::net::{IpAddr, Ipv6Addr};

const IPV6_NETWORK_MASK: u128 = !0 << 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThrottleSettings {
    pub max_attempts: u32,
    pub window_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttemptWindow {
    pub count: u32,
    pub started_ms: i64,
}

pub fn attempt_is_recent(window: AttemptWindow, window_ms: i64, now_ms: i64) -> bool {
    now_ms - window.started_ms < window_ms
}

pub fn reserve_attempt(
    window: Option<AttemptWindow>,
    settings: ThrottleSettings,
    now_ms: i64,
) -> Option<AttemptWindow> {
    let current = window
        .filter(|window| attempt_is_recent(*window, settings.window_ms, now_ms))
        .unwrap_or(AttemptWindow { count: 0, started_ms: now_ms });
    (current.count < settings.max_attempts).then(|| AttemptWindow { count: current.count + 1, ..current })
}

pub fn refund_attempt(window: AttemptWindow) -> AttemptWindow {
    AttemptWindow { count: window.count.saturating_sub(1), ..window }
}

pub fn client_network(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(address) => Ipv6Addr::from_bits(address.to_bits() & IPV6_NETWORK_MASK).into(),
        address => address,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDecision {
    Expired,
    Keep,
    RenewUntil(i64),
}

pub fn session_decision(expires_at_ms: i64, now_ms: i64, session_ttl_ms: i64) -> SessionDecision {
    if expires_at_ms <= now_ms {
        return SessionDecision::Expired;
    }
    let renewed = now_ms + session_ttl_ms;
    let refresh_after_ms = (session_ttl_ms / 2).min(60 * 60 * 1000);
    if renewed - expires_at_ms >= refresh_after_ms {
        SessionDecision::RenewUntil(renewed)
    } else {
        SessionDecision::Keep
    }
}
