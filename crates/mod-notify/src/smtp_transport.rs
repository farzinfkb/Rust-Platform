//! One SMTP server: its connections, a time limit for every step, and what a failure means.
//!
//! lettre's ready-made transport limits only the TCP connect, and its pool takes back a connection
//! whose send was dropped half way. Here a silent server costs a known time, a connection is kept
//! only after a complete exchange, and a failure before the message text is told apart from one
//! after it: only the second may have delivered something.

use std::{
    error::Error as _,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use lettre::{
    Message,
    address::Envelope,
    transport::smtp::{
        Error,
        authentication::{Credentials, DEFAULT_MECHANISMS},
        client::{AsyncSmtpConnection, TlsParameters},
        commands::{Data, Mail, Rcpt},
        extension::{ClientId, Extension, MailBodyParameter, MailParameter},
        response::Severity,
    },
};
use tokio::time::timeout;

use crate::{NotifyError, mail_failover::ADDRESS_UNCHECKED, smtp::SmtpTls};

/// Idle connections kept; a campaign needs one, login codes come in parallel.
const MAX_PARKED: usize = 4;
/// Idle connections are closed after this long, before the provider does it.
const MAX_IDLE: Duration = Duration::from_secs(20);

/// How long each step of a send may take. One send takes at most the sum.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    /// A kept connection's answer to "are you there", and the goodbye.
    pub probe: Duration,
    /// Connect, greeting, TLS and login together. One address gets less, so that a dead IPv6 route
    /// leaves time for IPv4.
    pub connect: Duration,
    /// Sender, recipient and the start of the message.
    pub commands: Duration,
    /// The message and its answer; servers scan the content before they answer.
    pub answer: Duration,
}

impl Limits {
    const PRODUCTION: Limits = Limits {
        probe: Duration::from_secs(3),
        connect: Duration::from_secs(10),
        commands: Duration::from_secs(10),
        answer: Duration::from_secs(20),
    };
}

enum Security {
    Implicit(TlsParameters),
    StartTls(TlsParameters),
    /// Local fake servers only; production has no way to ask for it.
    #[cfg(test)]
    None,
}

/// Clones share the kept connections.
#[derive(Clone)]
pub(crate) struct Transport(Arc<Server>);

struct Server {
    host: String,
    port: u16,
    security: Security,
    credentials: Option<Credentials>,
    hello: ClientId,
    limits: Limits,
    parked: Mutex<Vec<Parked>>,
}

struct Parked {
    conn: AsyncSmtpConnection,
    since: Instant,
}

/// Where in the exchange something failed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Up to the sender: the recipient was not named yet.
    Setup,
    /// From the recipient to the go-ahead for the text.
    Recipient,
    /// The text was sent, at least in part.
    Content,
}

struct Failure {
    error: NotifyError,
    /// The server answered, so it can be told goodbye.
    answered: bool,
}

impl Failure {
    fn new(e: &Error, step: Step) -> Self {
        Failure {
            error: map_error(e, step),
            answered: e.status().is_some(),
        }
    }

    fn silent(error: NotifyError) -> Self {
        Failure {
            error,
            answered: false,
        }
    }
}

impl Transport {
    /// Fails when `host` is not a valid TLS server name. Connects on the first send.
    pub(crate) fn new(
        host: &str,
        port: u16,
        tls: SmtpTls,
        credentials: Option<Credentials>,
    ) -> Result<Self, Error> {
        let parameters = TlsParameters::new(host.to_owned())?;
        let security = match tls {
            SmtpTls::Implicit => Security::Implicit(parameters),
            SmtpTls::StartTls => Security::StartTls(parameters),
        };
        Ok(Self::build(
            host,
            port,
            security,
            credentials,
            Limits::PRODUCTION,
        ))
    }

    #[cfg(test)]
    pub(crate) fn plaintext_for_tests(port: u16, limit: Duration) -> Self {
        let limits = Limits {
            probe: limit,
            connect: limit,
            commands: limit,
            answer: limit,
        };
        Self::build("127.0.0.1", port, Security::None, None, limits)
    }

    fn build(
        host: &str,
        port: u16,
        security: Security,
        credentials: Option<Credentials>,
        limits: Limits,
    ) -> Self {
        Transport(Arc::new(Server {
            host: host.to_owned(),
            port,
            security,
            credentials,
            hello: ClientId::default(),
            limits,
            parked: Mutex::default(),
        }))
    }

    /// [`Transport::send_raw`] with the message's own envelope.
    pub(crate) async fn send(&self, message: &Message) -> Result<(), NotifyError> {
        self.send_raw(message.envelope(), &message.formatted())
            .await
    }

    /// Hands one message over. [`NotifyError::Uncertain`] only when its text may have arrived.
    pub(crate) async fn send_raw(
        &self,
        envelope: &Envelope,
        message: &[u8],
    ) -> Result<(), NotifyError> {
        let server = &*self.0;
        let mut conn = server.connection().await?;
        match server.exchange(&mut conn, envelope, message).await {
            Ok(()) => {
                server.park(conn);
                Ok(())
            }
            Err(failure) => {
                if failure.answered {
                    let _ = timeout(server.limits.probe, conn.quit()).await;
                }
                Err(failure.error)
            }
        }
    }
}

impl Server {
    fn parked(&self) -> MutexGuard<'_, Vec<Parked>> {
        self.parked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take_parked(&self) -> Option<AsyncSmtpConnection> {
        let mut parked = self.parked();
        parked.retain(|p| p.since.elapsed() < MAX_IDLE);
        parked.pop().map(|p| p.conn)
    }

    fn park(&self, conn: AsyncSmtpConnection) {
        let mut parked = self.parked();
        parked.retain(|p| p.since.elapsed() < MAX_IDLE);
        if parked.len() < MAX_PARKED {
            parked.push(Parked {
                conn,
                since: Instant::now(),
            });
        }
    }

    /// A working connection. Nothing was sent when this fails.
    async fn connection(&self) -> Result<AsyncSmtpConnection, NotifyError> {
        if let Some(mut conn) = self.take_parked() {
            if let Ok(true) = timeout(self.limits.probe, conn.test_connected()).await {
                return Ok(conn);
            }
            // Whatever ended this one most likely ended the others: do not wait for each.
            self.parked().clear();
        }
        match timeout(self.limits.connect, self.connect()).await {
            Ok(Ok(conn)) => Ok(conn),
            Ok(Err(e)) => Err(map_error(&e, Step::Setup)),
            Err(_) => Err(NotifyError::Unreachable),
        }
    }

    async fn connect(&self) -> Result<AsyncSmtpConnection, Error> {
        let implicit = match &self.security {
            Security::Implicit(tls) => Some(tls.clone()),
            _ => None,
        };
        let mut conn = AsyncSmtpConnection::connect_tokio1(
            (self.host.as_str(), self.port),
            Some(self.limits.connect / 2),
            &self.hello,
            implicit,
            None,
        )
        .await?;
        if let Security::StartTls(tls) = &self.security {
            // An error when the server does not offer it: no login or mail in the clear.
            conn.starttls(tls.clone(), &self.hello).await?;
        }
        if let Some(credentials) = &self.credentials {
            conn.auth(DEFAULT_MECHANISMS, credentials).await?;
        }
        Ok(conn)
    }

    async fn exchange(
        &self,
        conn: &mut AsyncSmtpConnection,
        envelope: &Envelope,
        message: &[u8],
    ) -> Result<(), Failure> {
        let opened = open_message(conn, envelope, message.is_ascii());
        timeout(self.limits.commands, opened)
            .await
            .unwrap_or_else(|_| Err(Failure::silent(NotifyError::Unreachable)))?;
        match timeout(self.limits.answer, conn.message(message)).await {
            Ok(Ok(r)) if r.code().severity == Severity::PositiveCompletion => Ok(()),
            Ok(Err(e)) => Err(Failure::new(&e, Step::Content)),
            Ok(Ok(_)) | Err(_) => Err(Failure::silent(NotifyError::Uncertain)),
        }
    }
}

/// Everything before the text: sender, recipients, and the server's go-ahead.
async fn open_message(
    conn: &mut AsyncSmtpConnection,
    envelope: &Envelope,
    ascii: bool,
) -> Result<(), Failure> {
    let mut options = Vec::new();
    let ascii_only = |a: &lettre::Address| AsRef::<str>::as_ref(a).is_ascii();
    let sender_ascii = envelope.from().is_none_or(ascii_only);
    if !sender_ascii || !envelope.to().iter().all(ascii_only) {
        if !conn.server_info().supports_feature(Extension::SmtpUtfEight) {
            return Err(Failure::silent(if sender_ascii {
                NotifyError::BadRecipient
            } else {
                NotifyError::BadResponse
            }));
        }
        options.push(MailParameter::SmtpUtfEight);
    }
    if !ascii {
        if !conn.server_info().supports_feature(Extension::EightBitMime) {
            return Err(Failure::silent(NotifyError::BadResponse));
        }
        options.push(MailParameter::Body(MailBodyParameter::EightBitMime));
    }
    conn.command(Mail::new(envelope.from().cloned(), options))
        .await
        .map_err(|e| Failure::new(&e, Step::Setup))?;
    for to in envelope.to() {
        conn.command(Rcpt::new(to.clone(), Vec::new()))
            .await
            .map_err(|e| Failure::new(&e, Step::Recipient))?;
    }
    let go = conn
        .command(Data)
        .await
        .map_err(|e| Failure::new(&e, Step::Recipient))?;
    if go.code().severity == Severity::PositiveIntermediate {
        Ok(())
    } else {
        // The answer to some other command: the text would be read as commands.
        Err(Failure::silent(NotifyError::Unreachable))
    }
}

/// Transient (4xx, no connection) vs permanent (5xx) like the other adapters; without an answer to
/// the text it is [`NotifyError::Uncertain`]. The lettre error text is never forwarded: it may echo
/// the recipient.
fn map_error(e: &Error, step: Step) -> NotifyError {
    if e.is_permanent() {
        let code = e.status().map_or(550, |c| i64::from(u16::from(c)));
        let text = e.source().map(ToString::to_string).unwrap_or_default();
        let about_us = step == Step::Setup || refuses_sender(&text);
        let about_address = step == Step::Recipient
            && match enhanced(&text) {
                Some([5, 1, detail]) => !matches!(detail, 7 | 8),
                Some(_) => false,
                // Syntax error in the parameter of RCPT: the address.
                None => code == 501,
            };
        NotifyError::Provider(if (550..=553).contains(&code) {
            if about_us { SENDER_REFUSED } else { code }
        } else if about_address {
            RECIPIENT_REFUSED
        } else {
            code
        })
    } else if step == Step::Recipient
        && e.is_transient()
        && e.source()
            .and_then(|s| enhanced(&s.to_string()))
            .is_some_and(|c| match c {
                [4, 1, detail] => !matches!(detail, 7 | 8),
                // The mailbox: full, or not in use for now.
                [4, 2, _] => true,
                _ => false,
            })
    {
        NotifyError::Provider(ADDRESS_UNCHECKED)
    } else if e.is_client() || e.is_tls() {
        NotifyError::BadResponse
    } else if step == Step::Content && !e.is_transient() {
        NotifyError::Uncertain
    } else {
        NotifyError::Unreachable
    }
}

/// Reported for a refusal that is about us, whatever its code: callers take 550 to 553 as "this
/// address does not exist" and give up on it.
const SENDER_REFUSED: i64 = 554;

/// Reported for a refusal that is about the recipient under another code, such as `501 5.1.3`.
const RECIPIENT_REFUSED: i64 = 550;

/// Providers also use 550 to 553 for policy and quota ("5.7.1", "5.4.5"). The enhanced status
/// code (RFC 3463) tells them apart: classes 5.1 and 5.2 are the address and the mailbox, but 5.1.7
/// and 5.1.8 are the sender's address. Without one the basic code is believed.
fn refuses_sender(text: &str) -> bool {
    match enhanced(text) {
        Some([5, 1, detail]) => matches!(detail, 7 | 8),
        Some([5, class, _]) => class != 2,
        _ => false,
    }
}

/// The enhanced status code a reply starts with, `5.1.3` as `[5, 1, 3]`.
fn enhanced(text: &str) -> Option<[u16; 3]> {
    let parts: Vec<u16> = text
        .split_whitespace()
        .next()?
        .split('.')
        .map_while(|p| p.parse().ok())
        .collect();
    parts.try_into().ok()
}

#[cfg(test)]
mod tests {
    use std::{path::Path, process::Command};

    use lettre::transport::smtp::client::Certificate;
    use tokio::{
        io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
        net::TcpListener,
    };
    use tokio_rustls::{
        TlsAcceptor,
        rustls::{
            ServerConfig,
            crypto::ring,
            pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
        },
    };

    use super::*;

    /// What the server read, each line with whether it came encrypted.
    type Seen = Arc<Mutex<Vec<(bool, String)>>>;

    #[derive(Clone, Copy, PartialEq)]
    enum Offer {
        Implicit,
        StartTls,
        /// Plain text only, as when somebody on the way strips the offer.
        Nothing,
    }

    /// A key and a certificate for `localhost`, fresh for every test.
    struct Identity {
        acceptor: TlsAcceptor,
        certificate: Vec<u8>,
    }

    fn identity() -> Identity {
        let dir = std::env::temp_dir().join(format!("smtp-tls-{}", kit_db::new_id()));
        std::fs::create_dir(&dir).unwrap();
        let config = dir.join("openssl.cnf");
        std::fs::write(
            &config,
            "[req]\nprompt = no\ndistinguished_name = name\nx509_extensions = ext\n\
             [name]\nCN = localhost\n[ext]\nsubjectAltName = DNS:localhost\n",
        )
        .unwrap();
        let read = |file: &Path| std::fs::read(file).unwrap();
        let (key, cert) = (dir.join("key.pem"), dir.join("cert.pem"));
        let made = Command::new("openssl")
            .args(["req", "-x509", "-nodes", "-days", "2", "-newkey", "ec"])
            .args(["-pkeyopt", "ec_paramgen_curve:prime256v1", "-config"])
            .arg(&config)
            .arg("-keyout")
            .arg(&key)
            .arg("-out")
            .arg(&cert)
            .output()
            .expect("this test needs the openssl command");
        assert!(
            made.status.success(),
            "{}",
            String::from_utf8_lossy(&made.stderr)
        );
        let certificate = read(&cert);
        #[expect(
            deprecated,
            reason = "ring has no post-quantum key exchange; a local test server needs none"
        )]
        let provider = ring::default_provider();
        let server = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from_pem_slice(&certificate).unwrap()],
                PrivateKeyDer::from_pem_slice(&read(&key)).unwrap(),
            )
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        Identity {
            acceptor: TlsAcceptor::from(Arc::new(server)),
            certificate,
        }
    }

    /// Answers every command with success. Returns the stream when the client asks for TLS.
    async fn talk<S: AsyncRead + AsyncWrite + Unpin>(
        stream: S,
        encrypted: bool,
        greet: bool,
        starttls: bool,
        seen: &Seen,
    ) -> Option<S> {
        let mut stream = BufReader::new(stream);
        if greet {
            stream.write_all(b"220 ready\r\n").await.ok()?;
        }
        let mut in_text = false;
        loop {
            let mut line = String::new();
            if stream.read_line(&mut line).await.ok()? == 0 {
                return None;
            }
            let line = line.trim_end().to_owned();
            seen.lock().unwrap().push((encrypted, line.clone()));
            let answer = match line.split(' ').next().unwrap_or_default() {
                _ if in_text && line != "." => continue,
                "EHLO" if starttls => "250-localhost\r\n250-STARTTLS\r\n250 AUTH PLAIN\r\n",
                "EHLO" => "250-localhost\r\n250 AUTH PLAIN\r\n",
                "STARTTLS" if starttls => {
                    stream.write_all(b"220 go ahead\r\n").await.ok()?;
                    return Some(stream.into_inner());
                }
                "AUTH" => "235 welcome\r\n",
                "DATA" => {
                    in_text = true;
                    "354 send it\r\n"
                }
                _ => {
                    in_text = false;
                    "250 ok\r\n"
                }
            };
            stream.write_all(answer.as_bytes()).await.ok()?;
        }
    }

    async fn server(offer: Offer, acceptor: TlsAcceptor) -> (u16, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Seen::default();
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                if offer != Offer::Implicit {
                    let starttls = offer == Offer::StartTls;
                    let Some(plain) = talk(tcp, false, true, starttls, &log).await else {
                        continue;
                    };
                    tcp = plain;
                }
                if let Ok(tls) = acceptor.accept(tcp).await {
                    talk(tls, true, offer == Offer::Implicit, false, &log).await;
                }
            }
        });
        (port, seen)
    }

    /// The production transport for `localhost`, which trusts `root` besides the public roots.
    fn transport(port: u16, tls: SmtpTls, root: Option<&[u8]>) -> Transport {
        let mut parameters = TlsParameters::builder("localhost".to_owned());
        if let Some(pem) = root {
            parameters = parameters.add_root_certificate(Certificate::from_pem(pem).unwrap());
        }
        let parameters = parameters.build().unwrap();
        let security = match tls {
            SmtpTls::Implicit => Security::Implicit(parameters),
            SmtpTls::StartTls => Security::StartTls(parameters),
        };
        let login = Credentials::new("user".to_owned(), "password".to_owned());
        Transport::build("localhost", port, security, Some(login), Limits::PRODUCTION)
    }

    async fn send(transport: &Transport) -> Result<(), NotifyError> {
        let address = |a: &str| a.parse().unwrap();
        let envelope = Envelope::new(
            Some(address("shop@example.com")),
            vec![address("customer@example.com")],
        )
        .unwrap();
        transport
            .send_raw(&envelope, b"Subject: hi\r\n\r\nsecret text\r\n")
            .await
    }

    /// Everything but the greeting and the request for encryption.
    fn in_the_clear(seen: &Seen) -> Vec<String> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(encrypted, line)| {
                !encrypted && !line.starts_with("EHLO") && line != "STARTTLS" && line != "QUIT"
            })
            .map(|(_, line)| line.clone())
            .collect()
    }

    #[tokio::test]
    async fn login_and_mail_go_through_tls_in_both_modes() {
        for (offer, tls) in [
            (Offer::Implicit, SmtpTls::Implicit),
            (Offer::StartTls, SmtpTls::StartTls),
        ] {
            let id = identity();
            let (port, seen) = server(offer, id.acceptor).await;
            let transport = transport(port, tls, Some(&id.certificate));
            assert_eq!(send(&transport).await, Ok(()));
            assert_eq!(send(&transport).await, Ok(()), "on the kept connection");
            assert_eq!(in_the_clear(&seen), Vec::<String>::new());
            let seen = seen.lock().unwrap();
            let count = |start: &str| {
                let lines = seen.iter().filter(|(tls, l)| *tls && l.starts_with(start));
                lines.count()
            };
            assert_eq!((count("AUTH PLAIN "), count("secret text")), (1, 2));
        }
    }

    #[tokio::test]
    async fn no_login_or_mail_without_starttls() {
        let id = identity();
        let (port, seen) = server(Offer::Nothing, id.acceptor).await;
        let transport = transport(port, SmtpTls::StartTls, Some(&id.certificate));
        assert_eq!(send(&transport).await, Err(NotifyError::BadResponse));
        assert_eq!(in_the_clear(&seen), Vec::<String>::new());
    }

    #[tokio::test]
    async fn an_unknown_certificate_gets_nothing() {
        for (offer, tls) in [
            (Offer::Implicit, SmtpTls::Implicit),
            (Offer::StartTls, SmtpTls::StartTls),
        ] {
            let (port, seen) = server(offer, identity().acceptor).await;
            let other = identity().certificate;
            for root in [None, Some(&other[..])] {
                let refused = send(&transport(port, tls, root)).await;
                assert!(
                    matches!(
                        refused,
                        Err(NotifyError::BadResponse | NotifyError::Unreachable)
                    ),
                    "{refused:?}"
                );
            }
            let seen = seen.lock().unwrap();
            assert!(!seen.iter().any(|(encrypted, _)| *encrypted), "{seen:?}");
        }
    }
}
