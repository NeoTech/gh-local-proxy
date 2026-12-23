//! Decides when a request may go to GitHub. Time is passed in, so the rules can
//! be tested without waiting.

use crate::{QuotaView, ThrottleSettings};
use std::collections::{HashMap, VecDeque};

const MIN_PAUSE: f64 = 5.0;

#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Go,
    Wait { until: f64, reason: &'static str },
}

#[derive(Default)]
struct Quota {
    limit: u32,
    remaining: u32,
    reset: f64,
    blocked_until: f64,
    last_go: f64,
    in_flight: u32,
}

#[derive(Default)]
struct Account {
    /// (time, points) of the last minute, for REST and GraphQL.
    rest: VecDeque<(f64, u32)>,
    graphql: VecDeque<(f64, u32)>,
    last_write: f64,
    /// Secondary limits hit everything the account does.
    blocked_until: f64,
}

#[derive(Default)]
pub struct Throttle {
    quotas: HashMap<(String, String), Quota>,
    accounts: HashMap<String, Account>,
}

/// What a response said about limits.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LimitInfo {
    pub resource: Option<String>,
    pub limit: Option<u32>,
    pub remaining: Option<u32>,
    pub reset: Option<f64>,
    pub retry_after: Option<f64>,
}

impl Throttle {
    /// `Go` also books the request, so call `finish` once it is answered.
    pub fn ask(&mut self, account: &str, resource: &str, write: bool, now: f64, s: &ThrottleSettings) -> Decision {
        let quota = self.quotas.entry((account.into(), resource.into())).or_default();
        let acc = self.accounts.entry(account.into()).or_default();
        if resource == "none" || !s.enabled {
            quota.in_flight += 1;
            return Decision::Go;
        }
        let mut until = now;
        let mut reason = "";
        let mut wait = |t: f64, why| {
            if t > until {
                (until, reason) = (t, why);
            }
        };
        wait(acc.blocked_until, "GitHub asked us to slow down");
        wait(quota.blocked_until, "GitHub asked us to slow down");
        if quota.limit > 0 && quota.reset > now {
            let reserve = quota.limit as f64 * s.reserve_percent as f64 / 100.0;
            if quota.remaining == 0 {
                wait(quota.reset + 1.0, "Quota used up");
            } else if (quota.remaining as f64) < reserve {
                let gap = (quota.reset - now) / quota.remaining as f64;
                wait(quota.last_go + gap, "Quota is low, spreading requests");
            }
        }
        let points = points(resource, write);
        let (window, cap) = if resource == "graphql" {
            (&mut acc.graphql, s.graphql_points_per_min)
        } else {
            (&mut acc.rest, s.rest_points_per_min)
        };
        while window.front().is_some_and(|(t, _)| *t <= now - 60.0) {
            window.pop_front();
        }
        let mut over = (window.iter().map(|(_, p)| p).sum::<u32>() + points).saturating_sub(cap.max(points));
        for (t, p) in window.iter() {
            if over == 0 {
                break;
            }
            over = over.saturating_sub(*p);
            wait(t + 60.0, "Per-minute limit");
        }
        if write {
            wait(acc.last_write + s.write_gap_ms as f64 / 1000.0, "Gap between writes");
        }
        if until > now {
            return Decision::Wait { until, reason };
        }
        window.push_back((now, points));
        if write {
            acc.last_write = now;
        }
        quota.last_go = now;
        quota.in_flight += 1;
        quota.remaining = quota.remaining.saturating_sub(1);
        Decision::Go
    }

    /// Books the answer. Returns true when GitHub refused because of a limit.
    pub fn finish(&mut self, account: &str, resource: &str, status: Option<u16>, info: &LimitInfo, body: &[u8], now: f64) -> bool {
        let quota = self.quotas.entry((account.into(), resource.into())).or_default();
        quota.in_flight = quota.in_flight.saturating_sub(1);
        // GitHub names the quota it charged; trust that over our guess.
        let named = info.resource.clone().unwrap_or_else(|| resource.into());
        let others = quota.in_flight;
        let quota = self.quotas.entry((account.into(), named)).or_default();
        if let (Some(limit), Some(remaining), Some(reset)) = (info.limit, info.remaining, info.reset) {
            // An answer from the previous window can arrive late.
            if reset >= quota.reset {
                quota.limit = limit;
                quota.remaining = remaining.saturating_sub(others);
                quota.reset = reset;
            }
        }
        let Some(status) = status else { return false };
        // GraphQL reports a used-up quota as 200 with an error.
        let text = String::from_utf8_lossy(&body[..body.len().min(4096)]).to_ascii_lowercase();
        let graphql_limited = resource == "graphql" && status == 200 && text.contains("\"rate_limited\"");
        let refused = status == 429
            || (status == 403 && (info.retry_after.is_some() || info.remaining == Some(0) || text.contains("rate limit")))
            || graphql_limited;
        if !refused {
            return false;
        }
        if info.remaining == Some(0) && info.retry_after.is_none() {
            // Right after a reset GitHub can still refuse for a moment. Without a
            // minimum all retries would be spent at once.
            let reset = info.reset.map_or(now + 60.0, |r| r + 1.0);
            quota.blocked_until = reset.max(now + MIN_PAUSE);
        } else {
            // GitHub's advice without a Retry-After header is at least a minute.
            let acc = self.accounts.entry(account.into()).or_default();
            acc.blocked_until = acc.blocked_until.max(now + info.retry_after.unwrap_or(60.0));
        }
        true
    }

    pub fn view(&self, now: f64, s: &ThrottleSettings) -> Vec<QuotaView> {
        let mut out: Vec<_> = self
            .quotas
            .iter()
            .filter(|(_, q)| q.limit > 0)
            .map(|((account, resource), q)| {
                let fresh = q.reset > now;
                let blocked = q.blocked_until.max(self.accounts.get(account).map_or(0.0, |a| a.blocked_until));
                let remaining = if fresh { q.remaining } else { q.limit };
                QuotaView {
                    account: account.clone(),
                    resource: resource.clone(),
                    limit: q.limit,
                    remaining,
                    reset: q.reset,
                    blocked_until: (blocked > now).then_some(blocked),
                    pacing: s.enabled && fresh && remaining * 100 < q.limit * s.reserve_percent,
                }
            })
            .collect();
        out.sort_by(|a, b| (&a.account, &a.resource).cmp(&(&b.account, &b.resource)));
        out
    }
}

/// GitHub's own weights: a write costs 5, a read 1.
fn points(_resource: &str, write: bool) -> u32 {
    if write { 5 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: f64 = 1_000_000.0;

    fn info(remaining: u32, reset: f64) -> LimitInfo {
        LimitInfo { limit: Some(5000), remaining: Some(remaining), reset: Some(reset), ..Default::default() }
    }
    fn wait_of(d: Decision) -> f64 {
        match d {
            Decision::Go => 0.0,
            Decision::Wait { until, .. } => until - T,
        }
    }

    #[test]
    fn plenty_left_goes_at_once() {
        let (mut t, s) = (Throttle::default(), ThrottleSettings::default());
        assert_eq!(t.ask("a", "core", false, T, &s), Decision::Go);
        t.finish("a", "core", Some(200), &info(4000, T + 3600.0), b"", T);
        assert_eq!(t.ask("a", "core", false, T, &s), Decision::Go);
    }

    #[test]
    fn low_quota_is_spread_until_reset() {
        let (mut t, s) = (Throttle::default(), ThrottleSettings::default());
        t.ask("a", "core", false, T, &s);
        t.finish("a", "core", Some(200), &info(100, T + 1000.0), b"", T);
        assert!((wait_of(t.ask("a", "core", false, T, &s)) - 10.0).abs() < 0.01);
        // Another account and another quota are not affected.
        assert_eq!(t.ask("b", "core", false, T, &s), Decision::Go);
        assert_eq!(t.ask("a", "graphql", false, T, &s), Decision::Go);
    }

    #[test]
    fn empty_quota_waits_for_reset_then_goes() {
        let (mut t, s) = (Throttle::default(), ThrottleSettings::default());
        t.ask("a", "core", false, T, &s);
        t.finish("a", "core", Some(200), &info(0, T + 50.0), b"", T);
        assert!((wait_of(t.ask("a", "core", false, T, &s)) - 51.0).abs() < 0.01);
        assert_eq!(t.ask("a", "core", false, T + 51.5, &s), Decision::Go);
    }

    #[test]
    fn per_minute_cap() {
        let s = ThrottleSettings { rest_points_per_min: 3, ..Default::default() };
        let mut t = Throttle::default();
        for _ in 0..3 {
            assert_eq!(t.ask("a", "core", false, T, &s), Decision::Go);
        }
        assert!((wait_of(t.ask("a", "core", false, T, &s)) - 60.0).abs() < 0.01);
        assert_eq!(t.ask("a", "core", false, T + 60.0, &s), Decision::Go);
    }

    #[test]
    fn cap_below_a_write_still_lets_it_through() {
        let s = ThrottleSettings { rest_points_per_min: 1, ..Default::default() };
        assert_eq!(Throttle::default().ask("a", "core", true, T, &s), Decision::Go);
    }

    #[test]
    fn writes_keep_a_gap_and_reads_do_not() {
        let (mut t, s) = (Throttle::default(), ThrottleSettings::default());
        assert_eq!(t.ask("a", "core", true, T, &s), Decision::Go);
        assert!((wait_of(t.ask("a", "graphql", true, T, &s)) - 1.0).abs() < 0.01);
        assert_eq!(t.ask("a", "core", false, T, &s), Decision::Go);
    }

    #[test]
    fn secondary_limit_blocks_the_whole_account() {
        let (mut t, s) = (Throttle::default(), ThrottleSettings::default());
        t.ask("a", "core", false, T, &s);
        let i = LimitInfo { retry_after: Some(30.0), ..Default::default() };
        assert!(t.finish("a", "core", Some(403), &i, b"", T));
        assert!((wait_of(t.ask("a", "graphql", false, T, &s)) - 30.0).abs() < 0.01);
    }

    #[test]
    fn ordinary_403_is_not_a_limit() {
        let mut t = Throttle::default();
        let body = br#"{"message":"Resource not accessible by integration"}"#;
        assert!(!t.finish("a", "core", Some(403), &info(4000, T + 9.0), body, T));
    }

    #[test]
    fn graphql_limit_inside_a_200() {
        let mut t = Throttle::default();
        let body = br#"{"errors":[{"type":"RATE_LIMITED"}]}"#;
        assert!(t.finish("a", "graphql", Some(200), &info(0, T + 9.0), body, T));
    }

    #[test]
    fn refusal_with_a_past_reset_still_pauses() {
        let (mut t, s) = (Throttle::default(), ThrottleSettings::default());
        t.ask("a", "core", false, T, &s);
        assert!(t.finish("a", "core", Some(403), &info(0, T - 3.0), b"", T));
        assert!((wait_of(t.ask("a", "core", false, T, &s)) - 5.0).abs() < 0.01);
    }

    #[test]
    fn turned_off_never_waits() {
        let s = ThrottleSettings { enabled: false, ..Default::default() };
        let mut t = Throttle::default();
        t.finish("a", "core", Some(200), &info(0, T + 50.0), b"", T);
        assert_eq!(t.ask("a", "core", true, T, &s), Decision::Go);
    }

    #[test]
    fn late_answer_from_old_window_is_ignored() {
        let (mut t, s) = (Throttle::default(), ThrottleSettings::default());
        t.finish("a", "core", Some(200), &info(4900, T + 3600.0), b"", T);
        t.finish("a", "core", Some(200), &info(0, T + 1.0), b"", T);
        assert_eq!(t.ask("a", "core", false, T, &s), Decision::Go);
    }
}
