//! Failover between the primary and the optional fallback SMTP transport.
//!
//! The policy lives here, the sending in `smtp.rs`:
//! - a transient failure of the primary (connect, timeout, TLS, 4xx, or a 5xx that is not about
//!   the recipient) is retried on the fallback in the same attempt;
//! - a recipient rejection (550..=553) is the address, not the provider: no failover, and the
//!   provider counts as healthy;
//! - after `threshold` consecutive primary failures the breaker opens and the fallback goes
//!   first for `cooldown`; then one send probes the primary again.
//!
//! Nothing here sees an address, a code or a credential: only counters and error kinds.

use std::{
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::NotifyError;

/// Consecutive primary failures that open the breaker.
pub const DEFAULT_BREAKER_THRESHOLD: u32 = 3;
/// How long the fallback is preferred once the breaker opened.
pub const DEFAULT_BREAKER_COOLDOWN: Duration = Duration::from_secs(300);
/// A probe that never reported back (dropped future) is replaced after this long; longer than the
/// slowest send takes.
const PROBE_STALE: Duration = Duration::from_secs(60);

/// Breaker tuning. The defaults are right for production; tests shorten the cooldown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailoverPolicy {
    /// Consecutive primary failures that open the breaker.
    pub threshold: u32,
    /// How long the fallback is tried first before the primary is probed again.
    pub cooldown: Duration,
}

impl Default for FailoverPolicy {
    fn default() -> Self {
        Self {
            threshold: DEFAULT_BREAKER_THRESHOLD,
            cooldown: DEFAULT_BREAKER_COOLDOWN,
        }
    }
}

/// The two transports, as they appear in logs and metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// The main SMTP transport.
    Primary,
    /// The optional second SMTP transport.
    Fallback,
}

impl Lane {
    /// `primary` or `fallback`.
    pub fn as_str(self) -> &'static str {
        match self {
            Lane::Primary => "primary",
            Lane::Fallback => "fallback",
        }
    }
}

/// Which transport a send tries first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    /// Breaker closed: primary, fallback only on failure.
    PrimaryFirst,
    /// Cooldown over: this send is the single probe of the primary.
    Probe,
    /// Breaker open (or another probe is running): fallback first, primary as a last resort.
    FallbackFirst,
}

#[derive(Debug, Clone, Copy)]
enum State {
    Closed { failures: u32 },
    Open { until: Instant },
    Probing { since: Instant },
}

/// Pure state machine; the caller supplies the clock so tests need no sleeping.
pub(crate) struct Breaker {
    policy: FailoverPolicy,
    state: Mutex<State>,
}

impl Breaker {
    pub(crate) fn new(policy: FailoverPolicy) -> Self {
        Self {
            policy,
            state: Mutex::new(State::Closed { failures: 0 }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn route(&self, now: Instant) -> Route {
        let mut s = self.lock();
        match *s {
            State::Closed { .. } => Route::PrimaryFirst,
            State::Open { until } if now < until => Route::FallbackFirst,
            State::Open { .. } => {
                *s = State::Probing { since: now };
                Route::Probe
            }
            State::Probing { since } if now.saturating_duration_since(since) > PROBE_STALE => {
                *s = State::Probing { since: now };
                Route::Probe
            }
            State::Probing { .. } => Route::FallbackFirst,
        }
    }

    /// The primary answered (a recipient rejection also counts: the provider is alive).
    /// Returns true when this closed an open or probing breaker.
    pub(crate) fn primary_ok(&self) -> bool {
        let mut s = self.lock();
        let was_open = !matches!(*s, State::Closed { .. });
        *s = State::Closed { failures: 0 };
        was_open
    }

    /// The primary failed in a way that could be the provider. Returns true when this opened
    /// (or re-opened after a failed probe) the breaker.
    pub(crate) fn primary_failed(&self, now: Instant) -> bool {
        let mut s = self.lock();
        match *s {
            State::Closed { failures } => {
                let failures = failures.saturating_add(1);
                if failures >= self.policy.threshold {
                    *s = State::Open {
                        until: now + self.policy.cooldown,
                    };
                    true
                } else {
                    *s = State::Closed { failures };
                    false
                }
            }
            // A last-resort try while open keeps the running cooldown.
            State::Open { .. } => false,
            State::Probing { .. } => {
                *s = State::Open {
                    until: now + self.policy.cooldown,
                };
                true
            }
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        !matches!(*self.lock(), State::Closed { .. })
    }
}

/// An error that says the *address* is bad, not the provider: 550 mailbox unavailable, 551 user
/// not local, 552 mailbox full, 553 mailbox name invalid. The other providers would refuse it
/// too, so there is no failover and the primary is not blamed. A refusal of the sender under one of
/// these codes arrives here as 554 (see `smtp_transport.rs`). 554 and the rest of 5xx (auth,
/// config, policy) are provider-side and do fail over.
pub(crate) fn is_recipient_rejection(e: &NotifyError) -> bool {
    matches!(e, NotifyError::Provider(c) if (550..=553).contains(c))
}

/// An error that says nothing against the server: a rejection, an address it cannot take, or one it
/// could not look up for now. Anyone can cause these with invented addresses, so they never open the
/// breaker. Unlike a rejection, the last two still go to the other transport: it may know better.
pub(crate) fn is_about_address(e: &NotifyError) -> bool {
    is_recipient_rejection(e)
        || matches!(
            e,
            NotifyError::BadRecipient | NotifyError::Provider(ADDRESS_UNCHECKED)
        )
}

/// Reported for a temporary refusal of the address itself.
pub(crate) const ADDRESS_UNCHECKED: i64 = 450;

#[derive(Default)]
struct Counters {
    sent_primary: AtomicU64,
    sent_fallback: AtomicU64,
    failed_primary: AtomicU64,
    failed_fallback: AtomicU64,
    rejected: AtomicU64,
    failovers: AtomicU64,
    opened: AtomicU64,
}

/// State and counters shared by every clone of one `Smtp`. Cheap to clone; read by `/metrics`.
#[derive(Clone)]
pub struct MailTransportStats {
    inner: Arc<Shared>,
}

pub(crate) struct Shared {
    pub(crate) breaker: Breaker,
    counters: Counters,
    /// Whether a fallback is configured (the breaker series only exist then).
    has_fallback: bool,
}

/// A snapshot for tests and the metrics text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailTransportSnapshot {
    /// Whether a second transport is configured.
    pub has_fallback: bool,
    /// True while the fallback is preferred, including while the primary is being probed.
    pub breaker_open: bool,
    /// Mails accepted by the primary.
    pub sent_primary: u64,
    /// Mails accepted by the fallback.
    pub sent_fallback: u64,
    /// Sends the primary failed, recipient rejections excluded.
    pub failed_primary: u64,
    /// Sends the fallback failed, recipient rejections excluded.
    pub failed_fallback: u64,
    /// Sends refused because of the recipient address, on either transport.
    pub recipient_rejections: u64,
    /// Sends that moved to the other transport after the first one tried failed.
    pub failovers: u64,
    /// Times the breaker opened, including re-opening after a failed probe.
    pub breaker_opened: u64,
}

impl MailTransportStats {
    pub(crate) fn new(policy: FailoverPolicy, has_fallback: bool) -> Self {
        Self {
            inner: Arc::new(Shared {
                breaker: Breaker::new(policy),
                counters: Counters::default(),
                has_fallback,
            }),
        }
    }

    pub(crate) fn shared(&self) -> &Shared {
        &self.inner
    }

    pub(crate) fn sent(&self, lane: Lane) {
        let c = &self.inner.counters;
        match lane {
            Lane::Primary => c.sent_primary.fetch_add(1, Ordering::Relaxed),
            Lane::Fallback => c.sent_fallback.fetch_add(1, Ordering::Relaxed),
        };
    }

    pub(crate) fn failed(&self, lane: Lane) {
        let c = &self.inner.counters;
        match lane {
            Lane::Primary => c.failed_primary.fetch_add(1, Ordering::Relaxed),
            Lane::Fallback => c.failed_fallback.fetch_add(1, Ordering::Relaxed),
        };
    }

    pub(crate) fn rejected(&self) {
        self.inner.counters.rejected.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn failover(&self) {
        self.inner
            .counters
            .failovers
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn opened(&self) {
        self.inner.counters.opened.fetch_add(1, Ordering::Relaxed);
    }

    /// The current state and counters. Each value is read on its own, so they need not be mutually
    /// consistent under load.
    pub fn snapshot(&self) -> MailTransportSnapshot {
        let c = &self.inner.counters;
        MailTransportSnapshot {
            has_fallback: self.inner.has_fallback,
            breaker_open: self.inner.breaker.is_open(),
            sent_primary: c.sent_primary.load(Ordering::Relaxed),
            sent_fallback: c.sent_fallback.load(Ordering::Relaxed),
            failed_primary: c.failed_primary.load(Ordering::Relaxed),
            failed_fallback: c.failed_fallback.load(Ordering::Relaxed),
            recipient_rejections: c.rejected.load(Ordering::Relaxed),
            failovers: c.failovers.load(Ordering::Relaxed),
            breaker_opened: c.opened.load(Ordering::Relaxed),
        }
    }

    /// Prometheus text for the mail transports (labels are the two fixed lane names).
    pub fn metrics_text(&self) -> String {
        use std::fmt::Write as _;
        let s = self.snapshot();
        let mut out = String::new();
        let mut family = |name: &str, kind: &str, help: &str, rows: &[(&str, u64)]| {
            let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
            for (labels, v) in rows {
                let _ = writeln!(out, "{name}{labels} {v}");
            }
        };
        let mut sent = vec![("{transport=\"primary\"}", s.sent_primary)];
        let mut failed = vec![("{transport=\"primary\"}", s.failed_primary)];
        if s.has_fallback {
            sent.push(("{transport=\"fallback\"}", s.sent_fallback));
            failed.push(("{transport=\"fallback\"}", s.failed_fallback));
        }
        family(
            "app_mail_sent_total",
            "counter",
            "Mails accepted by an SMTP transport.",
            &sent,
        );
        family(
            "app_mail_failures_total",
            "counter",
            "Sends a transport failed on its own account (not a bad recipient).",
            &failed,
        );
        family(
            "app_mail_recipient_rejections_total",
            "counter",
            "Sends refused for the recipient (no failover).",
            &[("", s.recipient_rejections)],
        );
        if s.has_fallback {
            family(
                "app_mail_failovers_total",
                "counter",
                "Sends that moved to the other transport.",
                &[("", s.failovers)],
            );
            family(
                "app_mail_breaker_open",
                "gauge",
                "1 while the fallback is preferred.",
                &[("", u64::from(s.breaker_open))],
            );
            family(
                "app_mail_breaker_opened_total",
                "counter",
                "Times the breaker opened.",
                &[("", s.breaker_opened)],
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a failed test should panic"
    )]
    use std::sync::atomic::AtomicUsize;

    use kit_egress::Secret;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    use super::*;
    use crate::{Smtp, SmtpConfig, SmtpFallback, SmtpTls};

    // ---- breaker state machine (synthetic clock) ----

    #[test]
    fn breaker_opens_after_threshold_probes_after_cooldown_and_closes() {
        let policy = FailoverPolicy {
            threshold: 3,
            cooldown: Duration::from_secs(300),
        };
        let b = Breaker::new(policy);
        let t0 = Instant::now();
        assert_eq!(b.route(t0), Route::PrimaryFirst);
        assert!(!b.primary_failed(t0));
        assert!(!b.primary_failed(t0));
        // A success in between resets the streak.
        b.primary_ok();
        assert!(!b.primary_failed(t0));
        assert!(!b.primary_failed(t0));
        assert!(b.primary_failed(t0), "third consecutive failure opens");
        assert!(b.is_open());
        assert_eq!(b.route(t0 + Duration::from_secs(299)), Route::FallbackFirst);
        // Cooldown over: exactly one caller probes, the others keep the fallback first.
        let t1 = t0 + Duration::from_secs(301);
        assert_eq!(b.route(t1), Route::Probe);
        assert_eq!(b.route(t1), Route::FallbackFirst);
        // A failed probe re-opens for a full cooldown.
        assert!(b.primary_failed(t1));
        assert_eq!(b.route(t1 + Duration::from_secs(299)), Route::FallbackFirst);
        let t2 = t1 + Duration::from_secs(301);
        assert_eq!(b.route(t2), Route::Probe);
        // A successful probe closes it.
        assert!(b.primary_ok());
        assert!(!b.is_open());
        assert_eq!(b.route(t2), Route::PrimaryFirst);
        assert!(!b.primary_ok(), "already closed");
    }

    #[test]
    fn a_probe_that_never_reports_is_replaced() {
        let b = Breaker::new(FailoverPolicy {
            threshold: 1,
            cooldown: Duration::from_secs(10),
        });
        let t0 = Instant::now();
        assert!(b.primary_failed(t0));
        let t1 = t0 + Duration::from_secs(11);
        assert_eq!(b.route(t1), Route::Probe);
        assert_eq!(b.route(t1 + Duration::from_secs(5)), Route::FallbackFirst);
        assert_eq!(b.route(t1 + Duration::from_secs(61)), Route::Probe);
    }

    #[test]
    fn only_recipient_codes_skip_the_failover() {
        for c in [550, 551, 552, 553] {
            assert!(is_recipient_rejection(&NotifyError::Provider(c)), "{c}");
        }
        for c in [500, 530, 535, 554] {
            assert!(!is_recipient_rejection(&NotifyError::Provider(c)), "{c}");
        }
        assert!(!is_recipient_rejection(&NotifyError::Unreachable));
        assert!(!is_recipient_rejection(&NotifyError::BadResponse));
    }

    // ---- fake SMTP servers on a tokio listener ----

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Mode {
        Accept,
        /// Refuse `RCPT TO` with this code.
        Rcpt(u16),
        /// Answer `RCPT TO` with this line.
        RcptLine(&'static str),
        /// Answer the greeting with this code and hang up.
        Greeting(u16),
        /// Hang up without a word.
        Drop,
        /// Answer the finished message with this line.
        Final(&'static str),
        /// Take the whole message and hang up instead of answering.
        LostAnswer,
        /// Say nothing any more from this command on; an empty one is the greeting, a dot the
        /// finished message.
        Silent(&'static str),
        /// Hang up at this command.
        HangUp(&'static str),
        /// Refuse this command with 550.
        Refuse(&'static str),
    }

    struct Fake {
        port: u16,
        mode: Arc<Mutex<Mode>>,
        connections: Arc<AtomicUsize>,
        delivered: Arc<AtomicUsize>,
        mail_from: Arc<Mutex<Vec<String>>>,
        data: Arc<Mutex<Vec<String>>>,
    }

    impl Fake {
        fn set(&self, m: Mode) {
            *self.mode.lock().unwrap() = m;
        }
        fn connections(&self) -> usize {
            self.connections.load(Ordering::SeqCst)
        }
        fn delivered(&self) -> usize {
            self.delivered.load(Ordering::SeqCst)
        }
    }

    async fn fake(mode: Mode) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let f = Fake {
            port: listener.local_addr().unwrap().port(),
            mode: Arc::new(Mutex::new(mode)),
            connections: Arc::default(),
            delivered: Arc::default(),
            mail_from: Arc::default(),
            data: Arc::default(),
        };
        let (m, c, d, mf, data) = (
            f.mode.clone(),
            f.connections.clone(),
            f.delivered.clone(),
            f.mail_from.clone(),
            f.data.clone(),
        );
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    return;
                };
                c.fetch_add(1, Ordering::SeqCst);
                let mode = *m.lock().unwrap();
                let (d, mf, data, m) = (d.clone(), mf.clone(), data.clone(), m.clone());
                tokio::spawn(async move {
                    let (r, mut w) = sock.into_split();
                    let mut r = BufReader::new(r);
                    match mode {
                        Mode::Drop => return,
                        Mode::Greeting(code) => {
                            let _ = w
                                .write_all(format!("{code} service busy\r\n").as_bytes())
                                .await;
                            return;
                        }
                        Mode::Silent("") => std::future::pending::<()>().await,
                        _ => {}
                    }
                    let _ = w.write_all(b"220 fake ESMTP\r\n").await;
                    let mut line = String::new();
                    loop {
                        line.clear();
                        if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        // Connections are reused, so a changed mode must reach the open ones.
                        let mode = *m.lock().unwrap();
                        if matches!(mode, Mode::Drop | Mode::Greeting(_)) {
                            return;
                        }
                        let up = line.to_ascii_uppercase();
                        match mode {
                            Mode::Silent(at) if !at.is_empty() && up.starts_with(at) => {
                                std::future::pending::<()>().await;
                            }
                            Mode::HangUp(at) if up.starts_with(at) => return,
                            _ => {}
                        }
                        let reply = if matches!(mode, Mode::Refuse(at) if up.starts_with(at)) {
                            "550 Sender blocked\r\n".to_owned()
                        } else if up.starts_with("EHLO") || up.starts_with("HELO") {
                            "250 fake\r\n".to_owned()
                        } else if up.starts_with("MAIL FROM") {
                            mf.lock().unwrap().push(line.trim().to_owned());
                            "250 ok\r\n".to_owned()
                        } else if up.starts_with("RCPT TO") {
                            match mode {
                                Mode::Rcpt(code) => format!("{code} refused\r\n"),
                                Mode::RcptLine(line) => format!("{line}\r\n"),
                                _ => "250 ok\r\n".to_owned(),
                            }
                        } else if up.starts_with("DATA") {
                            let _ = w.write_all(b"354 go\r\n").await;
                            let mut body = String::new();
                            loop {
                                line.clear();
                                if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                                    return;
                                }
                                if line == ".\r\n" {
                                    break;
                                }
                                body.push_str(&line);
                            }
                            data.lock().unwrap().push(body);
                            d.fetch_add(1, Ordering::SeqCst);
                            match mode {
                                Mode::LostAnswer => return,
                                Mode::Silent(".") => std::future::pending().await,
                                Mode::Final(line) => format!("{line}\r\n"),
                                _ => "250 queued\r\n".to_owned(),
                            }
                        } else if up.starts_with("QUIT") {
                            let _ = w.write_all(b"221 bye\r\n").await;
                            return;
                        } else {
                            "250 ok\r\n".to_owned()
                        };
                        let _ = w.write_all(reply.as_bytes()).await;
                    }
                });
            }
        });
        f
    }

    /// A port nobody listens on (connection refused).
    async fn dead_port() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    }

    fn config(fallback: Option<SmtpFallback>) -> SmtpConfig {
        SmtpConfig {
            host: "smtp.example.com".into(),
            port: 587,
            tls: SmtpTls::StartTls,
            username: Some("primary-user".into()),
            password: Some(Secret::new("primary-pw-123")),
            from_address: "no-reply@example.com".into(),
            from_name: "Acme".into(),
            brand: "Acme".into(),
            fallback,
        }
    }

    fn fb(from: Option<&str>) -> SmtpFallback {
        SmtpFallback {
            host: "backup.example.net".into(),
            port: 587,
            tls: SmtpTls::StartTls,
            username: Some("fallback-user".into()),
            password: Some(Secret::new("fallback-pw-456")),
            from_address: from.map(Into::into),
        }
    }

    fn fast() -> FailoverPolicy {
        FailoverPolicy {
            threshold: 2,
            cooldown: Duration::from_millis(300),
        }
    }

    async fn send(s: &Smtp) -> Result<(), NotifyError> {
        s.send_otp("user@example.org", "123456", 2, "en").await
    }

    fn pair(primary: &Fake, fallback: &Fake, from: Option<&str>) -> Smtp {
        Smtp::new(config(Some(fb(from))))
            .unwrap()
            .with_failover_policy(fast())
            .plaintext_for_tests(primary.port, Some(fallback.port))
    }

    // ---- end to end through lettre ----

    #[tokio::test]
    async fn a_mail_of_the_host_goes_out_marked_and_falls_over() {
        let (p, f) = (fake(Mode::Greeting(421)).await, fake(Mode::Accept).await);
        let s = pair(&p, &f, None);
        let mail = |to: &str, subject: &str| {
            crate::TransactionalMail::new(to, subject, "plain words", "<p>rich words</p>")
        };
        let ok = mail("user@example.org", "Your link");
        s.send_transactional(&ok, "en").await.unwrap();
        assert_eq!(f.delivered(), 1);
        let sent = f.data.lock().unwrap().concat();
        for part in [
            "Auto-Submitted: auto-generated",
            "Subject: Your link",
            "Message-ID: <",
            "plain words",
            "<p>rich words</p>",
        ] {
            assert!(sent.contains(part), "{part} is missing in {sent}");
        }
        assert!(!format!("{ok:?}").contains("user@"));

        let connections = p.connections() + f.connections();
        for (bad, want) in [
            (mail("no address", "Hi"), NotifyError::BadRecipient),
            (
                mail("user@example.org", "Hi\r\nBcc: x@example.org"),
                NotifyError::BadResponse,
            ),
        ] {
            assert_eq!(s.send_transactional(&bad, "en").await, Err(want));
        }
        assert_eq!(p.connections() + f.connections(), connections);
    }

    #[tokio::test]
    async fn primary_ok_never_touches_the_fallback() {
        let (p, f) = (fake(Mode::Accept).await, fake(Mode::Accept).await);
        let s = pair(&p, &f, None);
        send(&s).await.unwrap();
        assert_eq!((p.delivered(), f.connections()), (1, 0));
        let snap = s.transport_stats().snapshot();
        assert_eq!(
            (snap.sent_primary, snap.sent_fallback, snap.failovers),
            (1, 0, 0)
        );
        assert!(!snap.breaker_open);
    }

    #[tokio::test]
    async fn primary_down_or_4xx_or_busy_falls_over_in_the_same_attempt() {
        for mode in [
            Mode::Drop,
            Mode::Greeting(421),
            Mode::Rcpt(451),
            Mode::Greeting(554),
        ] {
            let (p, f) = (fake(mode).await, fake(Mode::Accept).await);
            let s = pair(&p, &f, None);
            send(&s).await.unwrap_or_else(|e| panic!("{mode:?}: {e}"));
            assert_eq!((p.delivered(), f.delivered()), (0, 1), "{mode:?}");
            let snap = s.transport_stats().snapshot();
            assert_eq!(
                (snap.sent_fallback, snap.failed_primary, snap.failovers),
                (1, 1, 1),
                "{mode:?}"
            );
        }
        // Connection refused.
        let f = fake(Mode::Accept).await;
        let s = Smtp::new(config(Some(fb(None))))
            .unwrap()
            .plaintext_for_tests(dead_port().await, Some(f.port));
        send(&s).await.unwrap();
        assert_eq!(f.delivered(), 1);
    }

    #[tokio::test]
    async fn recipient_5xx_does_not_fail_over_and_does_not_blame_the_primary() {
        for code in [550u16, 551, 552, 553] {
            let (p, f) = (fake(Mode::Rcpt(code)).await, fake(Mode::Accept).await);
            let s = pair(&p, &f, None);
            // Even a threshold's worth of bad addresses must not open the breaker.
            for _ in 0..3 {
                assert_eq!(
                    send(&s).await.unwrap_err(),
                    NotifyError::Provider(i64::from(code))
                );
            }
            assert_eq!((f.connections(), f.delivered()), (0, 0), "{code}");
            let snap = s.transport_stats().snapshot();
            assert_eq!(
                (
                    snap.recipient_rejections,
                    snap.failed_primary,
                    snap.failovers
                ),
                (3, 0, 0)
            );
            assert!(!snap.breaker_open);
        }
    }

    async fn marketing(s: &Smtp) -> Result<(), NotifyError> {
        let mail = crate::mail::CustomerMail {
            subject: "s".into(),
            text: "t".into(),
            html: "<p>t</p>".into(),
        };
        crate::mail::MailSink::send_marketing_in(
            s,
            "user@example.test",
            &mail,
            "https://example.test/u",
            "en",
        )
        .await
    }

    #[tokio::test]
    async fn a_refused_sender_fails_over_and_is_not_blamed_on_the_address() {
        for line in [
            "550 5.7.1 blocked by policy",
            "550 5.4.5 daily quota exceeded",
        ] {
            let (p, f) = (fake(Mode::Final(line)).await, fake(Mode::Accept).await);
            send(&pair(&p, &f, None)).await.unwrap();
            assert_eq!(f.delivered(), 1, "{line}");
            let (p, f) = (fake(Mode::Final(line)).await, fake(Mode::Drop).await);
            assert_eq!(
                send(&pair(&p, &f, None)).await.unwrap_err(),
                NotifyError::Provider(554)
            );
        }
        for line in ["550 5.1.1 no such user", "552 5.2.2 mailbox full"] {
            let (p, f) = (fake(Mode::Final(line)).await, fake(Mode::Accept).await);
            let e = send(&pair(&p, &f, None)).await.unwrap_err();
            assert!(is_recipient_rejection(&e), "{line}: {e:?}");
            assert_eq!(f.connections(), 0, "{line}");
        }
    }

    #[tokio::test]
    async fn invented_addresses_never_open_the_breaker() {
        for (line, error, tries_the_other) in [
            ("501 5.1.3 bad address syntax", 550, false),
            ("501 syntax error", 550, false),
            ("554 5.1.1 no such user", 550, false),
            ("450 4.1.2 domain not found", 450, true),
            ("452 4.2.2 mailbox full", 450, true),
        ] {
            let (p, f) = (
                fake(Mode::RcptLine(line)).await,
                fake(Mode::Rcpt(451)).await,
            );
            let s = pair(&p, &f, None);
            for _ in 0..4 {
                let e = send(&s).await.unwrap_err();
                assert_eq!(e, NotifyError::Provider(error), "{line}");
            }
            assert_eq!(f.connections() > 0, tries_the_other, "{line}");
            assert!(!s.transport_stats().snapshot().breaker_open, "{line}");
        }
        // Neither the sender's address nor a policy is the recipient's fault.
        for line in [
            "501 5.1.7 bad sender",
            "501 5.5.4 bad argument",
            "451 4.7.1 later",
        ] {
            let (p, f) = (fake(Mode::RcptLine(line)).await, fake(Mode::Accept).await);
            let s = pair(&p, &f, None);
            for _ in 0..4 {
                send(&s).await.unwrap();
            }
            assert!(s.transport_stats().snapshot().breaker_open, "{line}");
        }
    }

    #[tokio::test]
    async fn an_address_the_server_cannot_write_is_not_blamed_on_it() {
        let (p, f) = (fake(Mode::Accept).await, fake(Mode::Accept).await);
        let s = pair(&p, &f, None);
        for _ in 0..4 {
            let e = s.send_otp("us\u{e9}r@example.org", "123456", 2, "en").await;
            assert_eq!(e, Err(NotifyError::BadRecipient));
        }
        assert!(!s.transport_stats().snapshot().breaker_open);
    }

    #[tokio::test]
    async fn a_lost_answer_is_repeated_for_a_code_but_never_for_marketing() {
        let (p, f) = (fake(Mode::LostAnswer).await, fake(Mode::Accept).await);
        send(&pair(&p, &f, None)).await.unwrap();
        assert_eq!((p.delivered(), f.delivered()), (1, 1));

        let (p, f) = (fake(Mode::LostAnswer).await, fake(Mode::Accept).await);
        assert_eq!(
            marketing(&pair(&p, &f, None)).await.unwrap_err(),
            NotifyError::Uncertain
        );
        assert_eq!((p.delivered(), f.delivered()), (1, 0));
    }

    /// Long enough for the fake server on a busy machine, short enough to wait for.
    const IMPATIENT: Duration = Duration::from_millis(700);

    #[tokio::test]
    async fn a_silent_server_is_given_up_and_a_code_takes_the_other_transport() {
        for at in ["", "EHLO", "MAIL", "RCPT", "DATA", "."] {
            let (p, f) = (fake(Mode::Silent(at)).await, fake(Mode::Accept).await);
            let s = pair(&p, &f, None).impatient_for_tests(p.port, IMPATIENT);
            let sent = tokio::time::timeout(Duration::from_secs(20), send(&s)).await;
            sent.expect("the send ends").expect("the fallback takes it");
            assert_eq!(f.delivered(), 1, "{at:?}");
            // The breaker counts it like any other failure.
            send(&s).await.unwrap();
            assert!(s.transport_stats().snapshot().breaker_open, "{at:?}");
        }
    }

    #[tokio::test]
    async fn marketing_is_uncertain_only_after_the_text() {
        for mode in [
            Mode::Drop,
            Mode::Silent(""),
            Mode::HangUp("EHLO"),
            Mode::HangUp("MAIL"),
            Mode::HangUp("RCPT"),
            Mode::HangUp("DATA"),
            Mode::Silent("DATA"),
        ] {
            // Nothing left, so the fallback may take it, and without one it can be tried again.
            let (p, f) = (fake(mode).await, fake(Mode::Accept).await);
            let s = pair(&p, &f, None).impatient_for_tests(p.port, IMPATIENT);
            marketing(&s)
                .await
                .unwrap_or_else(|e| panic!("{mode:?}: {e}"));
            assert_eq!(f.delivered(), 1, "{mode:?}");
            let alone = Smtp::new(config(None))
                .unwrap()
                .impatient_for_tests(p.port, IMPATIENT);
            assert_eq!(
                marketing(&alone).await.unwrap_err(),
                NotifyError::Unreachable,
                "{mode:?}"
            );
        }
        let (p, f) = (fake(Mode::Silent(".")).await, fake(Mode::Accept).await);
        let s = pair(&p, &f, None).impatient_for_tests(p.port, IMPATIENT);
        assert_eq!(marketing(&s).await.unwrap_err(), NotifyError::Uncertain);
        assert_eq!((p.delivered(), f.connections()), (1, 0));
    }

    #[tokio::test]
    async fn a_connection_that_timed_out_is_not_used_again() {
        let p = fake(Mode::Silent(".")).await;
        let s = Smtp::new(config(None))
            .unwrap()
            .impatient_for_tests(p.port, IMPATIENT);
        marketing(&s).await.unwrap_err();
        p.set(Mode::Accept);
        marketing(&s).await.unwrap();
        assert_eq!((p.connections(), p.delivered()), (2, 2));
        // The kept one goes silent when it is checked.
        p.set(Mode::Silent("NOOP"));
        marketing(&s).await.unwrap();
        assert_eq!((p.connections(), p.delivered()), (3, 3));
    }

    #[tokio::test]
    async fn a_550_before_the_recipient_is_about_the_sender() {
        for at in ["EHLO", "MAIL"] {
            let (p, f) = (fake(Mode::Refuse(at)).await, fake(Mode::Accept).await);
            send(&pair(&p, &f, None)).await.unwrap();
            assert_eq!(f.delivered(), 1, "{at}");
            let alone = Smtp::new(config(None))
                .unwrap()
                .plaintext_for_tests(p.port, None);
            assert_eq!(
                send(&alone).await.unwrap_err(),
                NotifyError::Provider(554),
                "{at}"
            );
        }
    }

    #[tokio::test]
    async fn mails_in_a_row_reuse_connections() {
        let (p, f) = (fake(Mode::Accept).await, fake(Mode::Accept).await);
        let s = pair(&p, &f, None);
        for _ in 0..8 {
            marketing(&s).await.unwrap();
        }
        assert_eq!(p.delivered(), 8);
        assert_eq!(p.connections(), 1);
    }

    #[tokio::test]
    async fn a_fallback_recipient_rejection_is_reported_as_such() {
        let (p, f) = (fake(Mode::Drop).await, fake(Mode::Rcpt(550)).await);
        let s = pair(&p, &f, None);
        assert_eq!(send(&s).await.unwrap_err(), NotifyError::Provider(550));
        // Both down: the caller sees the primary's (retryable) error.
        let (p, f) = (fake(Mode::Drop).await, fake(Mode::Drop).await);
        let s = pair(&p, &f, None);
        assert_eq!(send(&s).await.unwrap_err(), NotifyError::Unreachable);
    }

    /// Else a campaign takes the healthy fallback for broken and stops at every such address.
    #[tokio::test]
    async fn an_address_the_fallback_cannot_check_is_not_hidden_by_the_primary() {
        let (p, f) = (
            fake(Mode::Greeting(554)).await,
            fake(Mode::RcptLine("450 4.1.2 Domain not found")).await,
        );
        let s = pair(&p, &f, None);
        for _ in 0..4 {
            assert_eq!(
                send(&s).await.unwrap_err(),
                NotifyError::Provider(ADDRESS_UNCHECKED)
            );
        }
        assert!(s.transport_stats().snapshot().breaker_open, "both routes");
    }

    #[tokio::test]
    async fn breaker_opens_skips_the_primary_then_probes_and_closes() {
        let (p, f) = (fake(Mode::Drop).await, fake(Mode::Accept).await);
        let s = pair(&p, &f, None);
        let stats = s.transport_stats();
        send(&s).await.unwrap();
        send(&s).await.unwrap();
        assert_eq!(p.connections(), 2);
        assert!(stats.snapshot().breaker_open, "two failures open it");
        // Open: the primary is not even dialled, even though it recovered.
        p.set(Mode::Accept);
        send(&s).await.unwrap();
        send(&s).await.unwrap();
        assert_eq!((p.connections(), f.delivered()), (2, 4));
        // After the cooldown one send probes the primary and closes the breaker.
        tokio::time::sleep(Duration::from_millis(350)).await;
        send(&s).await.unwrap();
        assert_eq!((p.delivered(), f.delivered()), (1, 4));
        let snap = stats.snapshot();
        assert!(!snap.breaker_open);
        assert_eq!((snap.sent_primary, snap.breaker_opened), (1, 1));
        send(&s).await.unwrap();
        assert_eq!(p.delivered(), 2, "back to primary first");
    }

    #[tokio::test]
    async fn a_failed_probe_reopens_for_another_cooldown() {
        let (p, f) = (fake(Mode::Drop).await, fake(Mode::Accept).await);
        let s = pair(&p, &f, None);
        send(&s).await.unwrap();
        send(&s).await.unwrap();
        tokio::time::sleep(Duration::from_millis(350)).await;
        let before = p.connections();
        send(&s).await.unwrap(); // probe: primary still down, fallback delivers
        assert_eq!(p.connections(), before + 1);
        send(&s).await.unwrap(); // re-opened: primary skipped
        assert_eq!(p.connections(), before + 1);
        assert_eq!(f.delivered(), 4);
        assert_eq!(s.transport_stats().snapshot().breaker_opened, 2);
    }

    #[tokio::test]
    async fn open_breaker_still_tries_the_primary_when_the_fallback_is_down() {
        let (p, f) = (fake(Mode::Drop).await, fake(Mode::Accept).await);
        let s = pair(&p, &f, None);
        send(&s).await.unwrap();
        send(&s).await.unwrap();
        f.set(Mode::Drop);
        p.set(Mode::Accept);
        send(&s).await.unwrap();
        assert_eq!(p.delivered(), 1);
    }

    #[tokio::test]
    async fn fallback_unset_keeps_todays_behavior() {
        let p = fake(Mode::Drop).await;
        let s = Smtp::new(config(None))
            .unwrap()
            .plaintext_for_tests(p.port, None);
        assert_eq!(send(&s).await.unwrap_err(), NotifyError::Unreachable);
        let snap = s.transport_stats().snapshot();
        assert!(!snap.has_fallback);
        assert_eq!(
            (snap.failed_primary, snap.failovers, snap.breaker_opened),
            (1, 0, 0)
        );
        assert!(!s.transport_stats().metrics_text().contains("fallback"));
        // The breaker never engages without a fallback: still dialled every time.
        for _ in 0..4 {
            let _ = send(&s).await;
        }
        assert_eq!(p.connections(), 5);
        p.set(Mode::Accept);
        send(&s).await.unwrap();
        assert_eq!(p.delivered(), 1);
    }

    #[tokio::test]
    async fn fallback_from_address_is_used_in_envelope_and_header() {
        let (p, f) = (fake(Mode::Drop).await, fake(Mode::Accept).await);
        let s = pair(&p, &f, Some("alerts@other.example"));
        send(&s).await.unwrap();
        let mf = f.mail_from.lock().unwrap().clone();
        assert!(
            mf.iter().all(|l| l.contains("alerts@other.example")),
            "{mf:?}"
        );
        let data = f.data.lock().unwrap().clone();
        assert!(
            data[0].contains("From: Acme <alerts@other.example>"),
            "{}",
            data[0]
        );
        assert!(!data[0].contains("no-reply@example.com"));
        // Same address as the primary: nothing is rewritten.
        let (p, f) = (fake(Mode::Drop).await, fake(Mode::Accept).await);
        let s = pair(&p, &f, Some("no-reply@example.com"));
        send(&s).await.unwrap();
        assert!(f.mail_from.lock().unwrap()[0].contains("no-reply@example.com"));
    }

    #[test]
    fn bad_fallback_config_is_refused_without_echo() {
        let mut bad = fb(Some("not an address"));
        let err = Smtp::new(config(Some(bad.clone()))).err().unwrap();
        assert_eq!(err, "MAIL_FALLBACK_FROM is not a valid e-mail address");
        bad.from_address = None;
        assert!(Smtp::new(config(Some(bad))).is_ok());
    }

    #[tokio::test]
    async fn no_secret_or_recipient_in_debug_errors_or_metrics() {
        let cfg = config(Some(fb(Some("alerts@other.example"))));
        let dbg = format!("{cfg:?}");
        for secret in [
            "primary-pw-123",
            "fallback-pw-456",
            "primary-user",
            "fallback-user",
        ] {
            assert!(!dbg.contains(secret), "{secret} in {dbg}");
        }
        let (p, f) = (fake(Mode::Rcpt(550)).await, fake(Mode::Accept).await);
        let s = pair(&p, &f, None);
        let err = send(&s).await.unwrap_err();
        assert!(!err.to_string().contains("example.org"));
        let (p, f) = (fake(Mode::Drop).await, fake(Mode::Drop).await);
        let s = pair(&p, &f, None);
        let err = send(&s).await.unwrap_err();
        assert!(!format!("{err:?} {err}").contains("example.org"));
        let m = s.transport_stats().metrics_text();
        assert!(!m.contains("example") && !m.contains("pw"), "{m}");
        assert!(
            m.contains("app_mail_sent_total{transport=\"fallback\"}"),
            "{m}"
        );
    }
}
