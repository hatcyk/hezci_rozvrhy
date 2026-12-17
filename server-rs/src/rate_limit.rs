//! Port of `AttemptLimiter` (backend/admin.js) and of the client address helpers of
//! routes/admin.js (`headerIp`, `cloudflareClientIp`, `clientIp`, `rateLimitKey`).
//!
//! The limiter takes the current time as a `now_ms` argument (Unix milliseconds)
//! instead of an injected clock, so callers pass `clock.now().timestamp_millis()`.

use crate::cloudflare_ips::is_cloudflare_ip;
use crate::config::Config;
use crate::js_compat::js_trim;
use axum::extract::ConnectInfo;
use http::{Extensions, HeaderMap};
use std::collections::{BTreeMap, HashMap};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Mutex, MutexGuard};

/// Address used when the connection has no known peer address (JS `'unknown'`).
const UNKNOWN: &str = "unknown";

const FIFTEEN_MINUTES_MS: i64 = 15 * 60 * 1000;

/// Limits of an `AttemptLimiter`. `Default` gives the JS defaults
/// (5 attempts, 15 minute window, 15 minute lock, 10000 addresses).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttemptLimiterOptions {
    pub max: u32,
    pub window_ms: i64,
    pub lock_ms: i64,
    pub max_entries: usize,
}

impl Default for AttemptLimiterOptions {
    fn default() -> Self {
        Self { max: 5, window_ms: FIFTEEN_MINUTES_MS, lock_ms: FIFTEEN_MINUTES_MS, max_entries: 10_000 }
    }
}

/// Answer of `AttemptLimiter::status` (JS `{ locked, retryAfterSec }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitStatus {
    pub locked: bool,
    pub retry_after_sec: i64,
}

/// Answer of `AttemptLimiter::fail` (JS `{ first, lockedNow, failures, locked, retryAfterSec }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Failure {
    /// First failure of a fresh window (to log once).
    pub first: bool,
    /// This failure reached `max` and set the lock.
    pub locked_now: bool,
    pub failures: u32,
    pub locked: bool,
    pub retry_after_sec: i64,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    window_start: i64,
    failures: u32,
    locked_until: i64,
}

/// The entries of a limiter. `order` remembers the insertion order (a JS `Map`
/// iterates in it) so that the oldest entry can be evicted; a key that is set
/// again keeps its place, as with `Map.prototype.set`.
#[derive(Debug, Default)]
struct Table {
    entries: HashMap<String, (u64, Entry)>,
    order: BTreeMap<u64, String>,
    next_seq: u64,
    /// Set when a new key found every slot holding a live lock: the earliest `locked_until`,
    /// the moment a slot frees. Until then (and while the table is full) a key without an
    /// entry is answered locked. None: not saturated. Any removal ends it.
    saturated_until: Option<i64>,
}

impl Table {
    fn get(&self, key: &str) -> Option<&Entry> {
        self.entries.get(key).map(|(_, entry)| entry)
    }

    fn set(&mut self, key: &str, entry: Entry) {
        if let Some((_, slot)) = self.entries.get_mut(key) {
            *slot = entry;
            return;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.order.insert(seq, key.to_string());
        self.entries.insert(key.to_string(), (seq, entry));
    }

    /// Removes `key`; a removal frees a slot, so it ends the saturation.
    fn remove(&mut self, key: &str) {
        if let Some((seq, _)) = self.entries.remove(key) {
            self.order.remove(&seq);
            self.saturated_until = None;
        }
    }

    /// The oldest entry that is not locked at `now_ms`, other than `protect`.
    fn oldest_unlocked(&self, now_ms: i64, protect: Option<&str>) -> Option<String> {
        self.order
            .values()
            .find(|key| Some(key.as_str()) != protect && self.get(key).is_some_and(|e| e.locked_until <= now_ms))
            .cloned()
    }

    /// The lock that answers a key WITHOUT an entry while every slot holds a live lock.
    fn saturation(&self, now_ms: i64, max_entries: usize) -> Option<LimitStatus> {
        let until = self.saturated_until.filter(|&until| until > now_ms)?;
        (max_entries > 0 && self.entries.len() >= max_entries)
            .then(|| LimitStatus { locked: true, retry_after_sec: (until - now_ms + 999) / 1000 })
    }
}

/// Counts failed attempts per key (an IP address, a key derived from it) and
/// locks a key for `lock_ms` after `max` failures within `window_ms`.
///
/// Interior `Mutex`: one limiter can be shared between tasks (`Arc<AttemptLimiter>`).
#[derive(Debug)]
pub struct AttemptLimiter {
    options: AttemptLimiterOptions,
    table: Mutex<Table>,
}

impl Default for AttemptLimiter {
    fn default() -> Self {
        Self::new(AttemptLimiterOptions::default())
    }
}

impl AttemptLimiter {
    pub fn new(options: AttemptLimiterOptions) -> Self {
        Self { options, table: Mutex::new(Table::default()) }
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        // A panic while the lock was held leaves the counters usable: keep going.
        self.table.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Whether `key` is locked at `now_ms`, and for how many seconds more (rounded up). A key
    /// without an entry is locked while every slot of a full table holds a live lock.
    pub fn status(&self, key: &str, now_ms: i64) -> LimitStatus {
        self.status_in(&self.table(), key, now_ms)
    }

    fn status_in(&self, table: &Table, key: &str, now_ms: i64) -> LimitStatus {
        match table.get(key) {
            Some(entry) => status_of(Some(entry), now_ms),
            None => table.saturation(now_ms, self.options.max_entries).unwrap_or_else(|| status_of(None, now_ms)),
        }
    }

    /// Records one failure of `key` at `now_ms`.
    pub fn fail(&self, key: &str, now_ms: i64) -> Failure {
        self.fail_in(&mut self.table(), key, now_ms)
    }

    /// `status`, then `fail` when `key` is not locked, under one lock: parallel callers cannot
    /// all pass the check before any of them is counted (Node runs both in one synchronous
    /// piece). `Err` is the lock that refused the attempt; nothing is counted then. That
    /// includes a new key that finds every slot holding a live lock (it cannot be counted,
    /// so it is refused rather than let through uncounted).
    pub fn fail_unless_locked(&self, key: &str, now_ms: i64) -> Result<Failure, LimitStatus> {
        let mut table = self.table();
        let status = self.status_in(&table, key, now_ms);
        if status.locked {
            return Err(status);
        }
        let failure = self.fail_in(&mut table, key, now_ms);
        if self.options.max_entries > 0 && table.get(key).is_none() {
            return Err(self.status_in(&table, key, now_ms));
        }
        Ok(failure)
    }

    /// `status`, then `reset` when `key` is not locked, under one lock (a successful attempt
    /// that raced a lock-out does not lift it). `Err` is the lock.
    pub fn reset_unless_locked(&self, key: &str, now_ms: i64) -> Result<(), LimitStatus> {
        let mut table = self.table();
        let status = self.status_in(&table, key, now_ms);
        if status.locked {
            return Err(status);
        }
        table.remove(key);
        Ok(())
    }

    fn fail_in(&self, table: &mut Table, key: &str, now_ms: i64) -> Failure {
        let previous = table.get(key).copied();
        if previous.is_none()
            && let Some(status) = table.saturation(now_ms, self.options.max_entries)
        {
            // Every slot holds a live lock: an unknown key is refused, uncounted and without a scan.
            return Failure { first: false, locked_now: false, failures: 0, locked: true, retry_after_sec: status.retry_after_sec };
        }
        // A new window starts when there is none, the window is over, or a lock has expired.
        let mut entry = match previous {
            Some(e) if now_ms - e.window_start <= self.options.window_ms && !(e.locked_until != 0 && e.locked_until <= now_ms) => e,
            _ => Entry { window_start: now_ms, failures: 0, locked_until: 0 },
        };
        entry.failures = entry.failures.saturating_add(1);
        let first = entry.failures == 1;
        let mut locked_now = false;
        if entry.failures >= self.options.max {
            entry.locked_until = now_ms + self.options.lock_ms;
            locked_now = entry.failures == self.options.max;
        }
        if self.options.max_entries == 0 {
            // Nothing can ever be stored. The JS sets the entry and its own prune evicts it at
            // once, so nothing is limited: keep that result rather than lock everything forever.
            return Failure { first, locked_now, failures: entry.failures, locked: false, retry_after_sec: 0 };
        }
        table.set(key, entry);
        if table.entries.len() > self.options.max_entries {
            self.prune_table(table, now_ms, Some(key));
        }
        // Read after pruning, as the JS does: a key that found no free slot is answered locked.
        let status = self.status_in(table, key, now_ms);
        Failure { first, locked_now, failures: entry.failures, locked: status.locked, retry_after_sec: status.retry_after_sec }
    }

    /// Forgets `key` (a successful attempt).
    pub fn reset(&self, key: &str) {
        self.table().remove(key);
    }

    /// Drops the entries that are neither locked nor in their window, then, while there are
    /// still more than `max_entries`, the oldest unlocked one; a locked entry is never evicted.
    /// Node evicts the oldest entry whatever it is, so a flood of single failures from many
    /// addresses lifted the lock of an attacker; here it does not (see `prune_table`).
    pub fn prune(&self, now_ms: i64) {
        self.prune_table(&mut self.table(), now_ms, None);
    }

    /// Pruning after `protect` (a new key) was recorded: `protect` is never evicted to make room
    /// for itself. When every other slot holds a live lock, the new key is not kept (the table
    /// stays bounded) and the table is saturated until the earliest lock ends: unknown keys are
    /// answered locked meanwhile (fail closed), so a key that finds no slot cannot guess on
    /// uncounted.
    fn prune_table(&self, table: &mut Table, now_ms: i64, protect: Option<&str>) {
        let expired: Vec<String> = table
            .entries
            .iter()
            .filter(|(_, (_, e))| e.locked_until <= now_ms && now_ms - e.window_start > self.options.window_ms)
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            table.remove(&key);
        }
        // Still too many (attack from many addresses): drop the oldest unlocked entry, so
        // that flooding the table does not lift a lock.
        while table.entries.len() > self.options.max_entries {
            match table.oldest_unlocked(now_ms, protect) {
                Some(key) => table.remove(&key),
                None => break,
            }
        }
        if table.entries.len() > self.options.max_entries
            && let Some(key) = protect
        {
            table.remove(key);
            // every remaining entry holds a live lock; the first one to end frees a slot
            table.saturated_until = table.entries.values().map(|(_, e)| e.locked_until).min();
        }
    }
}

fn status_of(entry: Option<&Entry>, now_ms: i64) -> LimitStatus {
    match entry {
        Some(e) if e.locked_until > now_ms => {
            // Math.ceil((lockedUntil - t) / 1000) for a positive difference
            let remaining_ms = e.locked_until - now_ms;
            LimitStatus { locked: true, retry_after_sec: (remaining_ms + 999) / 1000 }
        }
        _ => LimitStatus { locked: false, retry_after_sec: 0 },
    }
}

/// The value of a header as Node gives it: duplicates joined with ", ", bytes read as latin1.
/// None when the header is absent.
fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    let values: Vec<String> = headers
        .get_all(name)
        .iter()
        .map(|value| value.as_bytes().iter().map(|&b| char::from(b)).collect())
        .collect();
    if values.is_empty() { None } else { Some(values.join(", ")) }
}

/// `net.isIP(address) !== 0`: an IPv4 address, or an IPv6 address with an optional zone id.
fn is_ip(address: &str) -> bool {
    if address.parse::<Ipv4Addr>().is_ok() {
        return true;
    }
    match address.split_once('%') {
        Some((base, zone)) => {
            base.parse::<Ipv6Addr>().is_ok()
                && !zone.is_empty()
                && zone.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b':'))
        }
        None => address.parse::<Ipv6Addr>().is_ok(),
    }
}

/// `headerIp`: the value of a header that holds exactly one IP address (trimmed), else None.
pub fn header_ip(value: Option<&str>) -> Option<String> {
    let address = js_trim(value?);
    if is_ip(address) { Some(address.to_string()) } else { None }
}

/// `^(?:127\.\d+\.\d+\.\d+|::1|::ffff:127\.\d+\.\d+\.\d+)$`
fn is_loopback(ip: &str) -> bool {
    if ip == "::1" {
        return true;
    }
    let dotted = ip.strip_prefix("::ffff:").unwrap_or(ip);
    let parts: Vec<&str> = dotted.split('.').collect();
    parts.len() == 4
        && parts[0] == "127"
        && parts[1..].iter().all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// `cloudflareClientIp` (TRUST_PROXY=cloudflare): Cloudflare (proxy) -> a reverse proxy on
/// this machine (nginx, which writes the address it sees into X-Real-IP) -> here.
///
/// 1. The hop in front of nginx: X-Real-IP, but only when the connection came from this
///    machine; a direct connection is judged by its own address.
/// 2. When that hop is a Cloudflare node, the visitor is CF-Connecting-IP, except for
///    Worker subrequests (any `CF-Worker` header): a Worker of any account may send to the
///    server's IP with a CF-Connecting-IP it chose itself.
///
/// Anybody who goes around Cloudflare straight to the server's IP can forge
/// CF-Connecting-IP and X-Forwarded-For, but not the address nginx sees, so they are
/// counted as themselves. `None` only when the connection has no peer address.
pub fn cloudflare_client_ip(headers: &HeaderMap, socket_ip: Option<&str>) -> Option<String> {
    let mut peer = socket_ip.map(str::to_string);
    if socket_ip.is_some_and(is_loopback) {
        let real = header_text(headers, "x-real-ip");
        if let Some(address) = header_ip(real.as_deref()) {
            peer = Some(address);
        }
    }
    if is_cloudflare_ip(peer.as_deref()) && !headers.contains_key("cf-worker") {
        let connecting = header_text(headers, "cf-connecting-ip");
        if let Some(visitor) = header_ip(connecting.as_deref()) {
            return Some(visitor);
        }
    }
    peer
}

/// `clientIp(req, env)`: the client address for the rate limits and the audit hash.
///
/// On Vercel the platform overwrites X-Forwarded-For / X-Real-IP; elsewhere these headers
/// are client controlled, so the socket address is used unless TRUST_PROXY says otherwise:
/// `1` = a reverse proxy of our own overwrites X-Real-IP (or X-Forwarded-For),
/// `cloudflare` = see `cloudflare_client_ip`. The environment values are read with
/// `config.var` (exactly as set), like `process.env` in Node.
///
/// The Node server does not set Express' `trust proxy`, so `req.ip` is the socket address
/// there too; `clientIp` reads `req.socket.remoteAddress` directly, which is `socket_ip` here.
pub fn client_ip(headers: &HeaderMap, socket_ip: Option<&str>, config: &Config) -> String {
    let trust_proxy = config.var("TRUST_PROXY");
    if trust_proxy == Some("cloudflare") {
        return cloudflare_client_ip(headers, socket_ip).unwrap_or_else(|| UNKNOWN.to_string());
    }
    let on_vercel = matches!(config.var("VERCEL"), Some("1" | "true"));
    if on_vercel || trust_proxy == Some("1") {
        if let Some(real) = header_text(headers, "x-real-ip") {
            let real = js_trim(&real);
            if !real.is_empty() {
                return real.to_string();
            }
        }
        if let Some(forwarded) = header_text(headers, "x-forwarded-for").filter(|f| !js_trim(f).is_empty()) {
            let first = forwarded.split(',').next().unwrap_or_default();
            return js_trim(first).to_string();
        }
    }
    socket_ip.unwrap_or(UNKNOWN).to_string()
}

/// `rateLimitKey(ip)`: an IPv4 address as is (IPv4-mapped IPv6 too), an IPv6 address by its
/// /64 prefix (`2001:db8:1:2::/64`), anything else as given (lower case, trimmed).
/// One connection gets a whole /64, so a limit per IPv6 address would limit nothing.
pub fn rate_limit_key(ip: &str) -> String {
    if ip.is_empty() {
        return UNKNOWN.to_string();
    }
    let mut address = js_trim(ip).to_lowercase();
    // `replace(/%.*$/, '')`: the zone id, unless a line break follows the '%' (`.` does not match it)
    let last_break = address.rfind(['\n', '\r', '\u{2028}', '\u{2029}']);
    if let Some((at, _)) = address.char_indices().find(|&(i, c)| c == '%' && last_break.is_none_or(|b| i > b)) {
        address.truncate(at);
    }
    if let Some(dotted) = address.strip_prefix("::ffff:") {
        let parts: Vec<&str> = dotted.split('.').collect();
        if parts.len() == 4 && parts.iter().all(|p| (1..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit())) {
            return dotted.to_string();
        }
    }
    match address.parse::<Ipv6Addr>() {
        Ok(v6) => {
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
        Err(_) => address,
    }
}

/// The socket address of the connection (`ConnectInfo<SocketAddr>` of the request), as
/// Node's `req.socket.remoteAddress` gives it: `203.0.113.7`, `2001:db8::1`, `::ffff:198.51.100.2`.
pub fn socket_ip(req_extensions: &Extensions) -> Option<String> {
    req_extensions.get::<ConnectInfo<SocketAddr>>().map(|ConnectInfo(addr)| addr.ip().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(vars: &[(&str, &str)]) -> Config {
        Config::from_map(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                http::header::HeaderName::from_bytes(name.as_bytes()).expect("test header name"),
                http::HeaderValue::from_str(value).expect("test header value"),
            );
        }
        map
    }

    fn limiter(max: u32, window_ms: i64, lock_ms: i64, max_entries: usize) -> AttemptLimiter {
        AttemptLimiter::new(AttemptLimiterOptions { max, window_ms, lock_ms, max_entries })
    }

    // ---- AttemptLimiter (test/admin.test.js) ----

    #[test]
    fn defaults_are_the_js_defaults() {
        let o = AttemptLimiterOptions::default();
        assert_eq!((o.max, o.window_ms, o.lock_ms, o.max_entries), (5, 900_000, 900_000, 10_000));
        let l = AttemptLimiter::default();
        assert_eq!(l.options, o);
    }

    #[test]
    fn window_expires_lock_expires_success_resets() {
        let l = limiter(2, 1000, 5000, 10_000);
        let mut t = 0;
        assert!(l.fail("a", t).first);
        t = 2000; // window over: counts from 1 again
        assert!(l.fail("a", t).first);
        let second = l.fail("a", t);
        assert!(second.locked);
        assert!(second.locked_now);
        assert_eq!(second.failures, 2);
        assert_eq!(l.status("a", t), LimitStatus { locked: true, retry_after_sec: 5 });
        t = 7001;
        assert!(!l.status("a", t).locked);
        l.fail("b", t);
        l.reset("b");
        assert!(!l.table().entries.contains_key("b"));
    }

    #[test]
    fn lock_reports_seconds_rounded_up_and_locked_now_only_once() {
        let l = limiter(2, 60_000, 60_000, 10_000);
        l.fail("ip", 0);
        let locking = l.fail("ip", 0);
        assert_eq!(locking.retry_after_sec, 60);
        assert!(locking.locked && locking.locked_now);
        // a failure while locked extends the lock to now + lock_ms (JS sets lockedUntil again)
        let more = l.fail("ip", 1500);
        assert!(more.locked);
        assert!(!more.locked_now, "only the failure that reaches max");
        assert_eq!(more.failures, 3);
        assert_eq!(more.retry_after_sec, 60);
        assert!(!more.first);
    }

    #[test]
    fn status_of_unknown_key_is_unlocked() {
        let l = AttemptLimiter::default();
        assert_eq!(l.status("nobody", 0), LimitStatus { locked: false, retry_after_sec: 0 });
    }

    #[test]
    fn full_table_evicts_the_oldest_and_keeps_set_order() {
        let small = limiter(5, 60_000, 60_000, 2);
        small.fail("x", 0);
        small.fail("y", 0);
        small.fail("x", 0); // setting an existing key keeps its place (Map semantics)
        small.fail("z", 0); // three entries: x is the oldest
        let table = small.table();
        assert_eq!(table.entries.len(), 2);
        assert!(!table.entries.contains_key("x"));
        assert!(table.entries.contains_key("y") && table.entries.contains_key("z"));
    }

    #[test]
    fn prune_drops_expired_entries_before_the_oldest() {
        let l = limiter(5, 1000, 1000, 2);
        l.fail("old", 0);
        l.fail("fresh", 5000);
        l.fail("newest", 5000); // over the limit: "old" is out of its window and unlocked
        let table = l.table();
        assert!(!table.entries.contains_key("old"));
        assert_eq!(table.entries.len(), 2);
    }

    #[test]
    fn prune_never_drops_a_locked_key() {
        let l = limiter(1, 1000, 100_000, 1);
        l.fail("locked", 0); // locked until 100000
        // "locked" is past its window but still locked, so the expiry pass keeps it. Node then
        // evicts it as the oldest entry (lifting the lock); here the new key finds no slot and
        // is refused instead.
        let other = l.fail("other", 5000);
        assert!(other.locked && other.retry_after_sec == 95, "{other:?}");
        let table = l.table();
        assert!(table.entries.contains_key("locked") && !table.entries.contains_key("other"));
        assert_eq!(table.entries.len(), 1);
    }

    /// A table of `n` keys `lock0..`, each locked at `at + i` ms for `lock_ms`.
    fn full_of_locks(max: u32, lock_ms: i64, n: usize, at: i64) -> AttemptLimiter {
        let l = limiter(max, lock_ms, lock_ms, n);
        for i in 0..n {
            for _ in 0..max {
                l.fail(&format!("lock{i}"), at + i as i64);
            }
            assert!(l.status(&format!("lock{i}"), at + i as i64).locked);
        }
        l
    }

    #[test]
    fn a_new_key_in_a_table_full_of_locks_is_refused_and_stays_refused() {
        let l = full_of_locks(3, 60_000, 4, 0);
        // (a) the new key is answered locked until the earliest lock ends (lock0: 60000)
        let first = l.fail("new", 1000);
        assert!(first.locked, "{first:?}");
        assert_eq!(first.retry_after_sec, 59);
        // it cannot keep guessing: every following call is refused, nothing is counted
        for t in [1000, 2000, 30_000, 59_999] {
            assert!(l.status("new", t).locked, "{t}");
            assert!(l.fail_unless_locked("new", t).is_err(), "{t}");
            assert!(l.reset_unless_locked("new", t).is_err(), "{t}");
            let again = l.fail("new", t);
            assert!(again.locked && again.failures == 0, "{again:?}");
            assert!(l.fail_unless_locked("another", t).is_err(), "{t}");
        }
        assert_eq!(l.fail_unless_locked("new", 30_000), Err(LimitStatus { locked: true, retry_after_sec: 30 }));
        // (b) the flood lifted no lock, (f) the table stays bounded
        for i in 0..4 {
            assert!(l.status(&format!("lock{i}"), 59_999).locked, "lock{i}");
        }
        assert_eq!(l.table().entries.len(), 4);
        // (c) once the earliest lock is over, the new key is counted normally from 1
        let counted = l.fail_unless_locked("new", 60_000).expect("a slot is free");
        assert!(counted.first && counted.failures == 1 && !counted.locked, "{counted:?}");
        assert!(!l.status("lock0", 60_000).locked, "lock0 made room");
        assert!(l.status("lock1", 60_000).locked && l.status("lock3", 60_000).locked);
        assert_eq!(l.table().entries.len(), 4);
    }

    #[test]
    fn a_checked_attempt_that_finds_no_slot_is_refused_not_admitted() {
        // the callers admit on `Ok` (the attempt that reaches the maximum is still admitted), so a
        // key that could not be counted must be an `Err`
        let l = full_of_locks(2, 60_000, 3, 0);
        assert_eq!(l.fail_unless_locked("new", 10), Err(LimitStatus { locked: true, retry_after_sec: 60 }));
        assert_eq!(l.fail_unless_locked("new", 10), Err(LimitStatus { locked: true, retry_after_sec: 60 }));
        assert_eq!(l.table().entries.len(), 3);
    }

    #[test]
    fn keys_with_an_entry_keep_their_own_status_while_saturated() {
        let l = limiter(3, 60_000, 60_000, 2);
        l.fail("known", 0); // one failure, not locked
        for _ in 0..3 {
            l.fail("locker", 0);
        }
        // "known" is unlocked, so it is evicted for the newcomer: not saturated
        assert!(!l.fail("new", 10).locked);
        assert!(!l.status("known", 10).locked);
        for _ in 0..2 {
            l.fail("new", 10);
        }
        // now both slots hold locks: an unknown key is refused, the locked ones keep their time
        assert!(l.fail("unknown", 20).locked);
        assert_eq!(l.status("locker", 20), LimitStatus { locked: true, retry_after_sec: 60 });
        assert_eq!(l.status("new", 20), LimitStatus { locked: true, retry_after_sec: 60 });
    }

    #[test]
    fn a_reset_ends_the_saturation() {
        // (d)
        let l = full_of_locks(2, 60_000, 3, 0);
        assert!(l.fail("new", 100).locked);
        assert!(l.status("new", 100).locked);
        l.reset("lock1");
        assert!(!l.status("new", 100).locked, "a slot is free again");
        let counted = l.fail_unless_locked("new", 100).expect("counted");
        assert_eq!(counted.failures, 1);
        assert!(l.status("lock0", 100).locked && l.status("lock2", 100).locked);
        // and the expiry pass ends it as well
        let l = full_of_locks(2, 1000, 2, 0);
        assert!(l.fail("new", 10).locked);
        l.prune(5000);
        assert!(!l.status("new", 5000).locked);
    }

    #[test]
    fn saturation_with_a_maximum_of_one() {
        // (e) every first failure locks
        let l = full_of_locks(1, 60_000, 2, 0);
        let new = l.fail("new", 5);
        assert!(new.locked && new.first && new.locked_now, "{new:?}");
        assert!(l.status("new", 5).locked);
        assert!(l.fail_unless_locked("other", 5).is_err());
        assert_eq!(l.table().entries.len(), 2);
        assert!(l.fail_unless_locked("new", 60_000).is_ok(), "lock0 ended");
        assert!(l.status("new", 60_000).locked, "and the new key locked itself");
    }

    #[test]
    fn the_table_never_exceeds_its_size() {
        // (f) a mixed flood: locks, single failures, resets
        let l = limiter(2, 10_000, 10_000, 16);
        for i in 0..5_000i64 {
            let key = format!("k{}", i % 97);
            l.fail(&key, i);
            if i % 3 == 0 {
                l.fail(&key, i);
            }
            if i % 11 == 0 {
                l.reset(&format!("k{}", i % 13));
            }
            assert!(l.table().entries.len() <= 16, "{i}");
        }
    }

    #[test]
    fn a_table_that_holds_nothing_limits_nothing() {
        // max_entries 0: the JS stores and evicts at once; never lock everything forever
        let l = limiter(1, 60_000, 60_000, 0);
        for _ in 0..5 {
            let failure = l.fail("k", 0);
            assert!(failure.first && !failure.locked, "{failure:?}");
            assert!(l.fail_unless_locked("k", 0).is_ok());
        }
        assert!(!l.status("k", 0).locked);
        assert!(l.table().entries.is_empty());
    }

    #[test]
    fn public_prune_evicts_only_unlocked_entries() {
        let l = full_of_locks(2, 60_000, 3, 0);
        l.prune(10);
        assert_eq!(l.table().entries.len(), 3, "locks are never evicted");
    }

    #[test]
    fn explicit_prune_removes_expired_entries() {
        let l = limiter(5, 1000, 1000, 10_000);
        l.fail("a", 0);
        l.fail("b", 900);
        l.prune(1500);
        let table = l.table();
        assert!(!table.entries.contains_key("a"));
        assert!(table.entries.contains_key("b"));
    }

    #[test]
    fn limiter_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<AttemptLimiter>();
    }

    // ---- header_ip ----

    #[test]
    fn header_ip_takes_exactly_one_address() {
        assert_eq!(header_ip(Some("203.0.113.7")), Some("203.0.113.7".to_string()));
        assert_eq!(header_ip(Some("  2001:db8::1  ")), Some("2001:db8::1".to_string()));
        assert_eq!(header_ip(Some("::ffff:104.16.0.1")), Some("::ffff:104.16.0.1".to_string()));
        assert_eq!(header_ip(Some("fe80::1%en0")), Some("fe80::1%en0".to_string()), "net.isIP accepts a zone id");
        for garbage in ["", "   ", "garbage", "203.0.113.7, 198.51.100.1", "1.2.3", "1.2.3.256", "01.2.3.4", "fe80::1%", "fe80::1%a b", "1.2.3.4%en0", "2001:db8::1::2"] {
            assert_eq!(header_ip(Some(garbage)), None, "{garbage:?}");
        }
        assert_eq!(header_ip(None), None);
    }

    // ---- client_ip / cloudflare_client_ip (test/admin.test.js, test/debug.test.js) ----

    #[test]
    fn spoofable_headers_are_ignored_off_vercel() {
        let h = headers(&[("x-real-ip", "203.0.113.5"), ("x-forwarded-for", "198.51.100.1, 10.0.0.1")]);
        assert_eq!(client_ip(&h, Some("10.0.0.9"), &config(&[])), "10.0.0.9", "spoofable headers ignored off Vercel");
        assert_eq!(client_ip(&h, Some("10.0.0.9"), &config(&[("VERCEL", "1")])), "203.0.113.5");
        assert_eq!(client_ip(&h, Some("10.0.0.9"), &config(&[("VERCEL", "true")])), "203.0.113.5");
        assert_eq!(client_ip(&h, Some("10.0.0.9"), &config(&[("VERCEL", "yes")])), "10.0.0.9", "VERCEL is compared exactly");
        let xff_only = headers(&[("x-forwarded-for", "198.51.100.1, 10.0.0.1")]);
        assert_eq!(client_ip(&xff_only, Some("10.0.0.9"), &config(&[("TRUST_PROXY", "1")])), "198.51.100.1");
    }

    #[test]
    fn trust_proxy_one_uses_x_real_ip_then_the_first_forwarded_address() {
        let nginx = headers(&[("x-real-ip", "203.0.113.7"), ("x-forwarded-for", "203.0.113.7")]);
        assert_eq!(client_ip(&nginx, Some("127.0.0.1"), &config(&[("TRUST_PROXY", "1")])), "203.0.113.7");
        let direct = headers(&[("x-real-ip", "1.2.3.4"), ("x-forwarded-for", "1.2.3.4")]);
        assert_eq!(client_ip(&direct, Some("198.51.100.9"), &config(&[])), "198.51.100.9", "without TRUST_PROXY the headers are ignored");
        // blank X-Real-IP falls through to X-Forwarded-For
        let blank = headers(&[("x-real-ip", "   "), ("x-forwarded-for", " 198.51.100.2 , 10.0.0.1")]);
        assert_eq!(client_ip(&blank, Some("127.0.0.1"), &config(&[("TRUST_PROXY", "1")])), "198.51.100.2");
        // no headers at all: the socket
        assert_eq!(client_ip(&HeaderMap::new(), Some("127.0.0.1"), &config(&[("TRUST_PROXY", "1")])), "127.0.0.1");
    }

    #[test]
    fn trusted_headers_are_taken_as_they_are() {
        // Node does not validate X-Real-IP in these modes; the rate limit key then is the raw text.
        let h = headers(&[("x-real-ip", "garbage")]);
        assert_eq!(client_ip(&h, Some("127.0.0.1"), &config(&[("TRUST_PROXY", "1")])), "garbage");
        // duplicate headers are joined with ", " by Node, so the first address is not the whole value
        let mut dup = HeaderMap::new();
        dup.append("x-real-ip", "203.0.113.1".parse().expect("header"));
        dup.append("x-real-ip", "203.0.113.2".parse().expect("header"));
        assert_eq!(client_ip(&dup, Some("127.0.0.1"), &config(&[("TRUST_PROXY", "1")])), "203.0.113.1, 203.0.113.2");
    }

    #[test]
    fn cloudflare_visitor_only_from_a_cloudflare_node() {
        let env = config(&[("TRUST_PROXY", "cloudflare")]);
        let via_nginx = |pairs: &[(&str, &str)], remote: &str| client_ip(&headers(pairs), Some(remote), &env);
        // through Cloudflare (IPv4 and IPv6 nodes, an IPv6 visitor)
        assert_eq!(
            via_nginx(&[("x-real-ip", "162.158.10.1"), ("cf-connecting-ip", "203.0.113.7"), ("x-forwarded-for", "203.0.113.7, 162.158.10.1")], "127.0.0.1"),
            "203.0.113.7"
        );
        assert_eq!(via_nginx(&[("x-real-ip", "2a06:98c0:3600::1"), ("cf-connecting-ip", "2001:db8:1:2::3")], "127.0.0.1"), "2001:db8:1:2::3");
        assert_eq!(via_nginx(&[("x-real-ip", "172.71.255.254"), ("cf-connecting-ip", "203.0.113.8")], "127.0.0.1"), "203.0.113.8", "last address of 172.64.0.0/13");
        assert_eq!(via_nginx(&[("x-real-ip", "::ffff:104.16.0.1"), ("cf-connecting-ip", "203.0.113.9")], "127.0.0.1"), "203.0.113.9", "IPv4-mapped");
        // around Cloudflare, straight to the server: the forged header is ignored
        assert_eq!(
            via_nginx(&[("x-real-ip", "198.51.100.9"), ("cf-connecting-ip", "203.0.113.7"), ("x-forwarded-for", "203.0.113.7, 198.51.100.9")], "127.0.0.1"),
            "198.51.100.9"
        );
        assert_eq!(via_nginx(&[("x-real-ip", "172.72.0.1"), ("cf-connecting-ip", "203.0.113.7")], "127.0.0.1"), "172.72.0.1", "just outside 172.64.0.0/13");
        // a Worker (of any account) sets CF-Connecting-IP itself
        assert_eq!(via_nginx(&[("x-real-ip", "162.158.10.1"), ("cf-connecting-ip", "203.0.113.7"), ("cf-worker", "evil.example")], "127.0.0.1"), "162.158.10.1");
        assert_eq!(via_nginx(&[("x-real-ip", "162.158.10.1"), ("cf-connecting-ip", "203.0.113.7"), ("cf-worker", "")], "127.0.0.1"), "162.158.10.1", "present is enough");
        // nonsense in the headers
        assert_eq!(via_nginx(&[("x-real-ip", "162.158.10.1"), ("cf-connecting-ip", "203.0.113.7, 198.51.100.1")], "127.0.0.1"), "162.158.10.1");
        assert_eq!(via_nginx(&[("x-real-ip", "162.158.10.1")], "127.0.0.1"), "162.158.10.1");
        assert_eq!(via_nginx(&[("x-real-ip", "garbage"), ("cf-connecting-ip", "203.0.113.7")], "127.0.0.1"), "127.0.0.1");
        assert_eq!(via_nginx(&[], "127.0.0.1"), "127.0.0.1");
        // X-Real-IP counts only from the proxy on this machine: a direct connection decides by its own address
        assert_eq!(via_nginx(&[("x-real-ip", "162.158.10.1"), ("cf-connecting-ip", "203.0.113.7")], "198.51.100.30"), "198.51.100.30");
        assert_eq!(via_nginx(&[("cf-connecting-ip", "203.0.113.7")], "162.158.10.2"), "203.0.113.7", "Cloudflare connected directly");
        // nginx with real_ip for Cloudflare (X-Real-IP is the visitor already) or the proxy switched off
        assert_eq!(via_nginx(&[("x-real-ip", "203.0.113.7")], "127.0.0.1"), "203.0.113.7");
        // the other modes are unchanged
        let req = [("x-real-ip", "162.158.10.1"), ("cf-connecting-ip", "203.0.113.7")];
        assert_eq!(client_ip(&headers(&req), Some("127.0.0.1"), &config(&[("TRUST_PROXY", "1")])), "162.158.10.1");
        assert_eq!(client_ip(&headers(&req), Some("127.0.0.1"), &config(&[])), "127.0.0.1");
    }

    #[test]
    fn spoofed_headers_from_a_non_cloudflare_peer_do_not_change_the_address() {
        let env = config(&[("TRUST_PROXY", "cloudflare")]);
        let forged = headers(&[
            ("cf-connecting-ip", "1.2.3.4"),
            ("x-forwarded-for", "1.2.3.4"),
            ("x-real-ip", "1.2.3.4"),
        ]);
        // a direct connection from an ordinary address
        assert_eq!(client_ip(&forged, Some("198.51.100.9"), &env), "198.51.100.9");
        // an IPv6 peer outside Cloudflare's ranges
        assert_eq!(client_ip(&forged, Some("2001:db8::9"), &env), "2001:db8::9");
        // an IPv4-mapped IPv6 peer outside Cloudflare's ranges
        assert_eq!(client_ip(&forged, Some("::ffff:198.51.100.9"), &env), "::ffff:198.51.100.9");
        // no TRUST_PROXY at all: the headers are never read
        assert_eq!(client_ip(&forged, Some("198.51.100.9"), &config(&[])), "198.51.100.9");
        // no peer address at all
        assert_eq!(client_ip(&forged, None, &config(&[])), UNKNOWN);
        assert_eq!(client_ip(&forged, None, &env), UNKNOWN);
    }

    #[test]
    fn ipv4_mapped_peers_are_judged_like_their_ipv4_address() {
        let env = config(&[("TRUST_PROXY", "cloudflare")]);
        // loopback nginx as an IPv4-mapped peer still counts as this machine
        let h = headers(&[("x-real-ip", "162.158.10.1"), ("cf-connecting-ip", "203.0.113.11")]);
        assert_eq!(client_ip(&h, Some("::ffff:127.0.0.1"), &env), "203.0.113.11");
        assert_eq!(client_ip(&h, Some("::1"), &env), "203.0.113.11");
        // a Cloudflare node as an IPv4-mapped peer: its visitor counts
        let edge = headers(&[("cf-connecting-ip", "203.0.113.12")]);
        assert_eq!(client_ip(&edge, Some("::ffff:104.16.0.1"), &env), "203.0.113.12");
        // the same node as a plain IPv4 peer
        assert_eq!(client_ip(&edge, Some("104.16.0.1"), &env), "203.0.113.12");
        // not a loopback mapped address: X-Real-IP ignored
        let other = headers(&[("x-real-ip", "162.158.10.1"), ("cf-connecting-ip", "203.0.113.13")]);
        assert_eq!(client_ip(&other, Some("::ffff:198.51.100.30"), &env), "::ffff:198.51.100.30");
    }

    #[test]
    fn garbage_header_values_never_become_a_cloudflare_visitor() {
        let env = config(&[("TRUST_PROXY", "cloudflare")]);
        let cases: [&[(&str, &str)]; 4] = [
            &[("x-real-ip", "162.158.10.1"), ("cf-connecting-ip", "")],
            &[("x-real-ip", "162.158.10.1"), ("cf-connecting-ip", "   ")],
            &[("x-real-ip", "162.158.10.1"), ("cf-connecting-ip", "not-an-ip")],
            &[("x-real-ip", "162.158.10.1"), ("cf-connecting-ip", "203.0.113.7:443")],
        ];
        for case in cases {
            assert_eq!(client_ip(&headers(case), Some("127.0.0.1"), &env), "162.158.10.1", "{case:?}");
        }
        // non-ASCII bytes in a header are read as latin1 and are not an address
        let mut h = HeaderMap::new();
        h.insert("x-real-ip", http::HeaderValue::from_bytes(b"\xff\xfe").expect("bytes"));
        assert_eq!(client_ip(&h, Some("127.0.0.1"), &env), "127.0.0.1");
        // a visitor with a zone id is still returned as Node returns it
        let zone = headers(&[("x-real-ip", "162.158.10.1"), ("cf-connecting-ip", "2001:db8::7%eth0")]);
        assert_eq!(client_ip(&zone, Some("127.0.0.1"), &env), "2001:db8::7%eth0");
    }

    #[test]
    fn cloudflare_client_ip_is_none_only_without_a_peer() {
        assert_eq!(cloudflare_client_ip(&HeaderMap::new(), None), None);
        assert_eq!(cloudflare_client_ip(&HeaderMap::new(), Some("198.51.100.9")), Some("198.51.100.9".to_string()));
    }

    #[test]
    fn unknown_peer_without_headers() {
        assert_eq!(client_ip(&HeaderMap::new(), None, &config(&[])), "unknown");
    }

    // ---- rate_limit_key (test/auth.test.js) ----

    #[test]
    fn rate_limit_key_ipv4_whole_ipv6_per_64() {
        assert_eq!(rate_limit_key("203.0.113.5"), "203.0.113.5");
        assert_eq!(rate_limit_key("::ffff:203.0.113.5"), "203.0.113.5");
        assert_eq!(rate_limit_key("2001:db8:1:2:3:4:5:6"), "2001:db8:1:2::/64");
        assert_eq!(rate_limit_key("2001:DB8:1:2::abcd"), "2001:db8:1:2::/64");
        assert_eq!(rate_limit_key("2001:0db8:0001:0002::"), "2001:db8:1:2::/64");
        assert_eq!(rate_limit_key("2001:db8::1"), "2001:db8:0:0::/64");
        assert_eq!(rate_limit_key("fe80::1%en0"), "fe80:0:0:0::/64");
        assert_eq!(rate_limit_key("::1"), "0:0:0:0::/64");
        assert_eq!(rate_limit_key("unknown"), "unknown");
        assert_eq!(rate_limit_key(""), "unknown");
        assert_eq!(rate_limit_key("  203.0.113.5 "), "203.0.113.5");
    }

    #[test]
    fn rate_limit_key_mapped_forms_and_odd_input() {
        assert_eq!(rate_limit_key("::FFFF:203.0.113.5"), "203.0.113.5", "case-insensitive");
        // a value that is not an address is its own key (Node keeps it as text)
        assert_eq!(rate_limit_key("garbage"), "garbage");
        assert_eq!(rate_limit_key("   "), "", "trimmed to nothing: Node returns the empty string");
        assert_eq!(rate_limit_key("2001:db8::1%eth0\n"), "2001:db8:0:0::/64", "trimmed first, then the zone id is cut");
    }

    #[test]
    fn rate_limit_key_keeps_the_same_key_for_one_64() {
        assert_eq!(rate_limit_key("2001:db8:aa:bb::1"), rate_limit_key("2001:db8:aa:bb:ffff:1:2:3"));
        assert_ne!(rate_limit_key("2001:db8:aa:bb::1"), rate_limit_key("2001:db8:aa:cc::1"));
    }

    // ---- socket_ip ----

    #[test]
    fn socket_ip_reads_connect_info() {
        let mut ext = Extensions::new();
        assert_eq!(socket_ip(&ext), None);
        ext.insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 7], 4000))));
        assert_eq!(socket_ip(&ext), Some("203.0.113.7".to_string()));
        let mut v6 = Extensions::new();
        v6.insert(ConnectInfo(SocketAddr::new("2001:db8::1".parse().expect("v6"), 443)));
        assert_eq!(socket_ip(&v6), Some("2001:db8::1".to_string()));
        let mut mapped = Extensions::new();
        mapped.insert(ConnectInfo(SocketAddr::new("::ffff:198.51.100.2".parse().expect("v6"), 443)));
        assert_eq!(socket_ip(&mapped), Some("::ffff:198.51.100.2".to_string()));
    }
}
