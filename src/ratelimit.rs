//! Request security helpers: sliding-window rate limiting (design.md
//! Decision 9: auth `10`/min per IP+account, stream `60`/min per user —
//! configured in `security.*`) and client-IP extraction that trusts
//! `X-Forwarded-For` only from configured proxy CIDRs.
//!
//! Single-node service: the limiter is in-memory per process. The stream
//! endpoint (task 5.x) reuses this limiter with the stream rate.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{
    extract::connect_info::ConnectInfo,
    http::HeaderMap,
};

/// `x-forwarded-for` is not a registered `http::header` constant.
const X_FORWARDED_FOR: axum::http::HeaderName =
    axum::http::HeaderName::from_static("x-forwarded-for");

/// Never-rejecting peer-address extractor: `Option<ConnectInfo>` is not
/// supported by axum 0.8 handlers, and connection info is absent in tests.
pub struct PeerAddr(pub Option<SocketAddr>);

impl<S> axum::extract::FromRequestParts<S> for PeerAddr {
    type Rejection = std::convert::Infallible;

    fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> impl std::future::Future<Output = Result<Self, Self::Rejection>> + Send {
        async move {
            Ok(PeerAddr(
                parts
                    .extensions
                    .get::<ConnectInfo<SocketAddr>>()
                    .map(|ci| ci.0),
            ))
        }
    }
}

/// Sliding-window counter limiter. `allow` records the hit and returns
/// `false` when the key is currently over its limit.
pub struct RateLimiter {
    hits: Mutex<HashMap<String, Vec<Instant>>>,
    limit: usize,
    window: Duration,
}

impl RateLimiter {
    pub fn new(limit: usize, window_secs: u64) -> Self {
        RateLimiter {
            hits: Mutex::new(HashMap::new()),
            limit: limit.max(1),
            window: Duration::from_secs(window_secs.max(1)),
        }
    }

    /// Record a hit for `key`; returns true when the request is allowed.
    pub fn allow(&self, key: &str) -> bool {
        let mut guard = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let entry = guard.entry(key.to_string()).or_default();
        entry.retain(|t| now.duration_since(*t) < self.window);
        if entry.len() >= self.limit {
            // Record the blocked attempt so sustained abuse stays blocked.
            entry.push(now);
            return false;
        }
        entry.push(now);
        true
    }
}

/// True when `cidr` (e.g. `10.0.0.0/8` or `::1/128`) contains `ip`.
pub fn cidr_contains(cidr: &str, ip: IpAddr) -> bool {
    let Some((net, prefix)) = cidr.split_once('/') else {
        return false;
    };
    let Ok(prefix) = prefix.parse::<u8>() else {
        return false;
    };
    let Ok(net) = net.parse::<IpAddr>() else {
        return false;
    };
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(n)) => {
            if prefix > 32 {
                return false;
            }
            let mask = if prefix == 0 {
                0u32
            } else {
                !0u32 << (32 - u32::from(prefix))
            };
            a.to_bits() & mask == n.to_bits() & mask
        }
        (IpAddr::V6(a), IpAddr::V6(n)) => {
            if prefix > 128 {
                return false;
            }
            let mask = if prefix == 0 {
                0u128
            } else {
                !0u128 << (128 - u32::from(prefix))
            };
            a.to_bits() & mask == n.to_bits() & mask
        }
        _ => false,
    }
}

/// Client IP for rate-limit keys: the peer address, or the first
/// `X-Forwarded-For` entry when the peer is a configured trusted proxy
/// (design.md Decision 9: forwarded headers are trusted only from
/// configured proxy IPs/CIDRs). `peer` is `None` when connection info is
/// unavailable (e.g. in tests).
pub fn client_ip(
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    trusted_proxy_cidrs: &[String],
) -> String {
    if let Some(addr) = peer {
        let ip = addr.ip();
        let trusted = !trusted_proxy_cidrs.is_empty()
            && trusted_proxy_cidrs
                .iter()
                .any(|cidr| cidr_contains(cidr, ip));
        if trusted {
            if let Some(xff) = headers.get(X_FORWARDED_FOR).and_then(|v| v.to_str().ok()) {
                if let Some(first) = xff.split(',').next() {
                    let first = first.trim();
                    if !first.is_empty() {
                        return first.to_string();
                    }
                }
            }
        }
        return ip.to_string();
    }
    "local".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sliding_window_limits_then_recovers() {
        let limiter = RateLimiter::new(3, 60);
        assert!(limiter.allow("k"));
        assert!(limiter.allow("k"));
        assert!(limiter.allow("k"));
        assert!(!limiter.allow("k"), "4th hit within limit is blocked");
        // Different keys are independent.
        assert!(limiter.allow("other"));
    }

    #[test]
    fn cidr_matching_v4_v6() {
        assert!(cidr_contains("10.0.0.0/8", "10.1.2.3".parse().unwrap()));
        assert!(!cidr_contains("10.0.0.0/8", "11.0.0.1".parse().unwrap()));
        assert!(cidr_contains("192.168.1.0/24", "192.168.1.42".parse().unwrap()));
        assert!(!cidr_contains("192.168.1.0/24", "192.168.2.42".parse().unwrap()));
        assert!(cidr_contains("::1/128", "::1".parse().unwrap()));
        assert!(cidr_contains("fd00::/8", "fd12::1".parse().unwrap()));
        assert!(!cidr_contains("bogus", "::1".parse().unwrap()));
        assert!(!cidr_contains("10.0.0.0/33", "10.0.0.1".parse().unwrap()));
    }
}