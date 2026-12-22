use std::net::IpAddr;

use process_flow_application::contexts::auth::{
    AttemptWindow, SessionDecision, ThrottleSettings, client_network, refund_attempt, reserve_attempt, session_decision,
};

#[test]
fn attempts_are_reserved_up_to_the_limit_until_the_window_expires() {
    let settings = ThrottleSettings { max_attempts: 3, window_ms: 100 };
    let window = |count| AttemptWindow { count, started_ms: 10 };
    assert_eq!(reserve_attempt(None, settings, 10), Some(window(1)));
    assert_eq!(reserve_attempt(Some(window(2)), settings, 109), Some(window(3)));
    assert_eq!(reserve_attempt(Some(window(3)), settings, 109), None);
    assert_eq!(reserve_attempt(Some(window(3)), settings, 110), Some(AttemptWindow { count: 1, started_ms: 110 }));
    assert_eq!(refund_attempt(window(3)), window(2));
    assert_eq!(refund_attempt(window(0)), window(0));
}

#[test]
fn ipv6_clients_are_grouped_by_their_64_bit_network() {
    let network = |value: &str| client_network(value.parse::<IpAddr>().expect("IP address is valid"));
    assert_eq!(network("2001:db8:1:2:3:4:5:6"), network("2001:db8:1:2::1"));
    assert_ne!(network("2001:db8:1:2::1"), network("2001:db8:1:3::1"));
    assert_eq!(network("::ffff:203.0.113.9"), network("203.0.113.9"));
    assert_ne!(network("203.0.113.9"), network("203.0.113.10"));
}

#[test]
fn session_expiry_and_refresh_boundaries_are_explicit() {
    assert_eq!(session_decision(100, 100, 200), SessionDecision::Expired);
    assert_eq!(session_decision(200, 100, 200), SessionDecision::RenewUntil(300));
    assert_eq!(session_decision(200, 99, 200), SessionDecision::Keep);
    assert_eq!(session_decision(10_000_000, 3_599_999, 10_000_000), SessionDecision::Keep);
    assert_eq!(session_decision(10_000_000, 3_600_000, 10_000_000), SessionDecision::RenewUntil(13_600_000));
}
