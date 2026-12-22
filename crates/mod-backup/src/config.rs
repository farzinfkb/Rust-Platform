//! Environment settings (names in docs/rebuild/env.md). The token is a `Secret`, never printed.

use std::str::FromStr;

use kit_egress::Secret;

pub const DEFAULT_HOUR_UTC: u8 = 1;
pub const DEFAULT_TIMEOUT_SECS: u64 = 1800;
/// Default part size in megabytes: small enough to keep the service well inside its memory limit
/// (a part is held in memory while it is sent), far below Telegram's 50 MB.
pub const DEFAULT_PART_MB: u64 = 20;

/// Where the dump comes from: the pieces of `DATABASE_URL` that libpq reads from `PG*` variables.
/// The password never travels on a command line.
#[derive(Clone)]
pub struct DbTarget {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub password: Option<Secret>,
    pub database: String,
    pub sslmode: Option<String>,
}

impl DbTarget {
    /// Parses a `postgres://user:pass@host:port/db?sslmode=...` URL (also `?host=/socket/dir`).
    /// The error text never contains the URL.
    pub fn from_url(raw: &str) -> Result<Self, String> {
        let bad = || "DATABASE_URL is not a valid postgres URL".to_owned();
        let url = url::Url::parse(raw).map_err(|_| bad())?;
        if !matches!(url.scheme(), "postgres" | "postgresql") {
            return Err(bad());
        }
        let decode = |s: &str| {
            percent_encoding::percent_decode_str(s)
                .decode_utf8()
                .map(std::borrow::Cow::into_owned)
        };
        let mut host = url.host_str().filter(|h| !h.is_empty()).map(str::to_owned);
        let mut sslmode = None;
        for (k, v) in url.query_pairs() {
            match k.as_ref() {
                "host" => host = Some(v.into_owned()),
                "sslmode" => sslmode = Some(v.into_owned()),
                _ => {}
            }
        }
        let user = match url.username() {
            "" => None,
            u => Some(decode(u).map_err(|_| bad())?),
        };
        let password = match url.password() {
            None => None,
            Some(p) => Some(Secret::new(decode(p).map_err(|_| bad())?)),
        };
        let database = decode(url.path().trim_start_matches('/')).map_err(|_| bad())?;
        if database.is_empty() {
            return Err(bad());
        }
        Ok(DbTarget {
            host,
            port: url.port(),
            user,
            password,
            database,
            sslmode,
        })
    }

    /// The `PG*` variables of the child process (`PGPASSWORD` only when the URL has one).
    pub fn env(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if let Some(h) = &self.host {
            out.push(("PGHOST", h.clone()));
        }
        if let Some(p) = self.port {
            out.push(("PGPORT", p.to_string()));
        }
        if let Some(u) = &self.user {
            out.push(("PGUSER", u.clone()));
        }
        if let Some(p) = &self.password {
            out.push(("PGPASSWORD", p.expose().to_owned()));
        }
        if let Some(s) = &self.sslmode {
            out.push(("PGSSLMODE", s.clone()));
        }
        out.push(("PGDATABASE", self.database.clone()));
        out
    }
}

/// The backup is on when the bot token, the chat and the recipient key are all set.
pub struct BackupSettings {
    pub bot_token: Secret,
    /// Number (negative for groups) or `@channel`.
    pub chat_id: String,
    pub recipient: age::x25519::Recipient,
    pub hour_utc: u8,
    pub timeout_secs: u64,
    /// Bytes per part (`BACKUP_PART_MB`, 1-45 decimal megabytes).
    pub part_bytes: u64,
    pub pg_dump: String,
    pub tmp_dir: Option<String>,
    /// Short label in captions and file names (`production`, `staging`, ...).
    pub instance: String,
}

/// A label safe in a file name and a `Content-Disposition` header.
pub(crate) fn instance_label(raw: Option<String>) -> String {
    let s: String = raw
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(20)
        .collect();
    if s.is_empty() { "dev".to_owned() } else { s }
}

impl BackupSettings {
    /// `Ok(None)` when none of the three required variables is set (feature off). Any one or
    /// two of them, or a bad value, is a startup error, so a typo never silently turns the
    /// backup off. `BACKUP_HOUR_UTC` alone is ignored (off stays off).
    pub fn from_vars(var: &dyn Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let token = var("BACKUP_TELEGRAM_BOT_TOKEN");
        let chat = var("BACKUP_TELEGRAM_CHAT_ID");
        let recipient = var("BACKUP_AGE_RECIPIENT");
        let (token, chat, recipient) = match (token, chat, recipient) {
            (None, None, None) => return Ok(None),
            (Some(t), Some(c), Some(r)) => (t, c, r),
            (t, c, r) => {
                let missing: Vec<&str> = [
                    (t.is_none(), "BACKUP_TELEGRAM_BOT_TOKEN"),
                    (c.is_none(), "BACKUP_TELEGRAM_CHAT_ID"),
                    (r.is_none(), "BACKUP_AGE_RECIPIENT"),
                ]
                .into_iter()
                .filter_map(|(m, n)| m.then_some(n))
                .collect();
                return Err(format!(
                    "the database backup needs all of BACKUP_TELEGRAM_BOT_TOKEN, \
                     BACKUP_TELEGRAM_CHAT_ID and BACKUP_AGE_RECIPIENT; missing: {}",
                    missing.join(", ")
                ));
            }
        };
        // It becomes a path segment of the request URL: `/`, `?` or `#` would change the target.
        let valid_token = token.trim().split_once(':').is_some_and(|(id, key)| {
            !id.is_empty()
                && id.chars().all(|c| c.is_ascii_digit())
                && !key.is_empty()
                && key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        });
        if !valid_token {
            return Err("BACKUP_TELEGRAM_BOT_TOKEN is not a bot token (<number>:<key>)".into());
        }
        let chat = chat.trim().to_owned();
        let numeric = chat
            .strip_prefix('-')
            .unwrap_or(&chat)
            .chars()
            .all(|c| c.is_ascii_digit())
            && !chat.trim_start_matches('-').is_empty();
        let channel = chat.strip_prefix('@').is_some_and(|n| {
            (4..=64).contains(&n.len()) && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        if !numeric && !channel {
            return Err("BACKUP_TELEGRAM_CHAT_ID must be a number or @channel".into());
        }
        let recipient = age::x25519::Recipient::from_str(recipient.trim()).map_err(|_| {
            "BACKUP_AGE_RECIPIENT must be an age public key (age1...); never the private key"
                .to_owned()
        })?;
        let number = |name: &str, default: u64, lo: u64, hi: u64| -> Result<u64, String> {
            match var(name) {
                None => Ok(default),
                Some(v) => v
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|n| (lo..=hi).contains(n))
                    .ok_or_else(|| format!("{name} must be a number from {lo} to {hi}")),
            }
        };
        let hour_utc = u8::try_from(number(
            "BACKUP_HOUR_UTC",
            u64::from(DEFAULT_HOUR_UTC),
            0,
            23,
        )?)
        .map_err(|_| "BACKUP_HOUR_UTC must be a number from 0 to 23".to_owned())?;
        Ok(Some(BackupSettings {
            bot_token: Secret::new(token.trim()),
            chat_id: chat,
            recipient,
            hour_utc,
            timeout_secs: number("BACKUP_TIMEOUT_SECS", DEFAULT_TIMEOUT_SECS, 60, 14_400)?,
            part_bytes: number("BACKUP_PART_MB", DEFAULT_PART_MB, 1, 45)? * 1_000_000,
            pg_dump: var("BACKUP_PG_DUMP").unwrap_or_else(|| "pg_dump".to_owned()),
            tmp_dir: var("BACKUP_TMP_DIR"),
            instance: instance_label(var("APP_ENV")),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| m.get(k).cloned()
    }

    fn key() -> String {
        age::x25519::Identity::generate().to_public().to_string()
    }

    #[test]
    fn nothing_set_is_off() {
        assert!(BackupSettings::from_vars(&vars(&[])).unwrap().is_none());
        // The hour alone changes nothing.
        let off = BackupSettings::from_vars(&vars(&[("BACKUP_HOUR_UTC", "3")])).unwrap();
        assert!(off.is_none());
    }

    #[test]
    fn partial_config_refuses_and_names_the_missing_variable() {
        let r = key();
        for set in [
            vec![("BACKUP_TELEGRAM_BOT_TOKEN", "t")],
            vec![("BACKUP_TELEGRAM_CHAT_ID", "-100123")],
            vec![("BACKUP_AGE_RECIPIENT", r.as_str())],
            vec![
                ("BACKUP_TELEGRAM_BOT_TOKEN", "t"),
                ("BACKUP_TELEGRAM_CHAT_ID", "-100123"),
            ],
            vec![
                ("BACKUP_TELEGRAM_CHAT_ID", "-100123"),
                ("BACKUP_AGE_RECIPIENT", r.as_str()),
            ],
        ] {
            let e = BackupSettings::from_vars(&vars(&set)).err().unwrap();
            assert!(e.contains("missing:"), "{e}");
            assert!(!e.contains(&r), "the error must not echo values");
        }
    }

    #[test]
    fn full_config_parses_with_defaults() {
        let r = key();
        let s = BackupSettings::from_vars(&vars(&[
            ("BACKUP_TELEGRAM_BOT_TOKEN", "123:abc"),
            ("BACKUP_TELEGRAM_CHAT_ID", "-1001234"),
            ("BACKUP_AGE_RECIPIENT", &r),
            ("APP_ENV", "Staging"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(s.hour_utc, DEFAULT_HOUR_UTC);
        assert_eq!(s.timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert_eq!(s.pg_dump, "pg_dump");
        assert_eq!(s.part_bytes, 20_000_000);
        assert_eq!(s.instance, "staging");
    }

    #[test]
    fn bad_values_refuse() {
        let r = key();
        let base = |extra: (&str, &str), key_value: &str| {
            BackupSettings::from_vars(&vars(&[
                ("BACKUP_TELEGRAM_BOT_TOKEN", "1:t"),
                ("BACKUP_TELEGRAM_CHAT_ID", "-100"),
                ("BACKUP_AGE_RECIPIENT", key_value),
                extra,
            ]))
            .is_err()
        };
        assert!(base(("BACKUP_HOUR_UTC", "24"), &r));
        assert!(base(("BACKUP_HOUR_UTC", "x"), &r));
        assert!(base(("BACKUP_TIMEOUT_SECS", "5"), &r));
        assert!(base(("BACKUP_PART_MB", "46"), &r));
        assert!(base(("BACKUP_PART_MB", "0"), &r));
        // A private key (AGE-SECRET-KEY-...) or garbage is refused as a recipient.
        assert!(base(("X", "1"), "AGE-SECRET-KEY-1ABC"));
        assert!(base(("X", "1"), "not-a-key"));
        let chat = BackupSettings::from_vars(&vars(&[
            ("BACKUP_TELEGRAM_BOT_TOKEN", "1:t"),
            ("BACKUP_TELEGRAM_CHAT_ID", "my chat"),
            ("BACKUP_AGE_RECIPIENT", &r),
        ]));
        assert!(chat.is_err());
        for token in ["t", "1:", ":x", "1:a/../b", "1:a?b", "1:a#b", "x:abc"] {
            let e = BackupSettings::from_vars(&vars(&[
                ("BACKUP_TELEGRAM_BOT_TOKEN", token),
                ("BACKUP_TELEGRAM_CHAT_ID", "-100"),
                ("BACKUP_AGE_RECIPIENT", &r),
            ]))
            .err()
            .unwrap();
            assert!(e.contains("BOT_TOKEN"), "{token}: {e}");
        }
    }

    #[test]
    fn database_url_becomes_libpq_variables() {
        let t =
            DbTarget::from_url("postgres://u%40x:p%2Fw%3Aord@127.0.0.1:25432/app_staging").unwrap();
        let env: HashMap<_, _> = t.env().into_iter().collect();
        assert_eq!(env["PGHOST"], "127.0.0.1");
        assert_eq!(env["PGPORT"], "25432");
        assert_eq!(env["PGUSER"], "u@x");
        assert_eq!(env["PGPASSWORD"], "p/w:ord");
        assert_eq!(env["PGDATABASE"], "app_staging");
        let s =
            DbTarget::from_url("postgres:///db?host=/var/run/postgresql&sslmode=disable").unwrap();
        let env: HashMap<_, _> = s.env().into_iter().collect();
        assert_eq!(env["PGHOST"], "/var/run/postgresql");
        assert_eq!(env["PGSSLMODE"], "disable");
        assert!(!env.contains_key("PGPASSWORD"));
        assert!(DbTarget::from_url("mysql://x/y").is_err());
        assert!(DbTarget::from_url("postgres://u:p@h:1/").is_err());
    }
}
