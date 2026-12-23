//! Environment settings; each field of [`BackupSettings`] names its variable. The token is a `Secret`,
//! never printed.

use std::str::FromStr;

use kit_egress::Secret;

/// Hour of day (UTC, 0 to 23) of the daily run when `BACKUP_HOUR_UTC` is unset.
pub const DEFAULT_HOUR_UTC: u8 = 1;
/// Limit on one `pg_dump` run, in seconds, when `BACKUP_TIMEOUT_SECS` is unset.
pub const DEFAULT_TIMEOUT_SECS: u64 = 1800;
/// Default part size in megabytes: small enough to keep the service well inside its memory limit
/// (the part being sent is in memory), far below Telegram's 50 MB.
pub const DEFAULT_PART_MB: u64 = 20;

/// The backup is on when the bot token, the chat and the recipient key are all set.
pub struct BackupSettings {
    /// Telegram bot token, `<number>:<key>` (`BACKUP_TELEGRAM_BOT_TOKEN`).
    pub bot_token: Secret,
    /// Number (negative for groups) or `@channel` (`BACKUP_TELEGRAM_CHAT_ID`).
    pub chat_id: String,
    /// age public key the dump is encrypted to (`BACKUP_AGE_RECIPIENT`).
    pub recipient: age::x25519::Recipient,
    /// UTC hour of the daily run, 0 to 23 (`BACKUP_HOUR_UTC`). A day on which no server is up at that
    /// hour has no backup.
    pub hour_utc: u8,
    /// Limit on one `pg_dump` run in seconds, 60 to 14400 (`BACKUP_TIMEOUT_SECS`).
    pub timeout_secs: u64,
    /// Bytes per part (`BACKUP_PART_MB`, 1-45 decimal megabytes).
    pub part_bytes: u64,
    /// Program to run (`BACKUP_PG_DUMP`, default `pg_dump` found on `PATH`); see
    /// [`PgDump`](crate::PgDump) on its version and on wrappers.
    pub pg_dump: String,
    /// Directory for the encrypted temp file (`BACKUP_TMP_DIR`); `None` uses the system one.
    pub tmp_dir: Option<String>,
    /// Short label in captions and file names (`production`, `staging`, ...), from `APP_ENV`.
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
    /// backup off. `BACKUP_HOUR_UTC` alone is ignored (off stays off). An empty `BACKUP_PG_DUMP` or
    /// `BACKUP_TMP_DIR`, as a compose file passes on for an unset variable, means the default.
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
        let text = |name: &str| var(name).filter(|v| !v.trim().is_empty());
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
            pg_dump: text("BACKUP_PG_DUMP").unwrap_or_else(|| "pg_dump".to_owned()),
            tmp_dir: text("BACKUP_TMP_DIR"),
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
    fn an_empty_program_or_directory_is_the_default() {
        let r = key();
        for blank in ["", "  "] {
            let s = BackupSettings::from_vars(&vars(&[
                ("BACKUP_TELEGRAM_BOT_TOKEN", "123:abc"),
                ("BACKUP_TELEGRAM_CHAT_ID", "-1001234"),
                ("BACKUP_AGE_RECIPIENT", &r),
                ("BACKUP_PG_DUMP", blank),
                ("BACKUP_TMP_DIR", blank),
            ]))
            .unwrap()
            .unwrap();
            assert_eq!(s.pg_dump, "pg_dump");
            assert_eq!(s.tmp_dir, None, "not the working directory");
        }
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
}
