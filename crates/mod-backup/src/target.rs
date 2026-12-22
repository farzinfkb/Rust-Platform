//! `DATABASE_URL` as libpq variables, read the way sqlx reads it: the dump must come from the
//! database the app is connected to.

use std::net::IpAddr;

use kit_egress::Secret;

/// Where the dump comes from: the pieces of `DATABASE_URL` that libpq reads from `PG*` variables.
/// The password never travels on a command line. A field the URL does not set is `None` and leaves
/// libpq's default.
#[derive(Clone)]
#[non_exhaustive]
pub struct DbTarget {
    /// Host name, address (IPv6 without brackets) or absolute socket directory (`PGHOST`).
    pub host: Option<String>,
    /// Address to connect to instead of looking `host` up (`PGHOSTADDR`); never set together with
    /// a socket directory.
    pub hostaddr: Option<IpAddr>,
    /// `PGPORT`.
    pub port: Option<u16>,
    /// Percent-decoded user name (`PGUSER`).
    pub user: Option<String>,
    /// Percent-decoded password (`PGPASSWORD`).
    pub password: Option<Secret>,
    /// Database to dump (`PGDATABASE`); never empty when parsed by [`DbTarget::from_url`].
    pub database: String,
    /// TLS mode in lower case, one of libpq's six (`PGSSLMODE`).
    pub sslmode: Option<String>,
    /// Path of the root certificate file (`PGSSLROOTCERT`).
    pub sslrootcert: Option<String>,
    /// Path of the client certificate file (`PGSSLCERT`).
    pub sslcert: Option<String>,
    /// Path of the client key file (`PGSSLKEY`).
    pub sslkey: Option<String>,
    /// Server options, such as `-c search_path=app` (`PGOPTIONS`).
    pub options: Option<String>,
}

const SUPPORTED: &str = "host, hostaddr, port, user, password, dbname, sslmode, sslrootcert, \
                         sslcert, sslkey, options, application_name, statement-cache-capacity";

/// libpq settings that neither sqlx nor the backup reads: fixed words, so an error may name them.
const KNOWN: [&str; 27] = [
    "channel_binding",
    "client_encoding",
    "connect_timeout",
    "fallback_application_name",
    "gssencmode",
    "gsslib",
    "keepalives",
    "keepalives_count",
    "keepalives_idle",
    "keepalives_interval",
    "krbsrvname",
    "load_balance_hosts",
    "passfile",
    "pgbouncer",
    "replication",
    "require_auth",
    "requirepeer",
    "service",
    "ssl_max_protocol_version",
    "ssl_min_protocol_version",
    "sslcertmode",
    "sslcrl",
    "sslcrldir",
    "sslnegotiation",
    "sslsni",
    "target_session_attrs",
    "tcp_user_timeout",
];

fn bad() -> String {
    "DATABASE_URL is not a valid postgres URL".to_owned()
}

fn decode(s: &str) -> Result<String, String> {
    percent_encoding::percent_decode_str(s)
        .decode_utf8()
        .map(std::borrow::Cow::into_owned)
        .map_err(|_| bad())
}

/// A certificate or key file. sqlx also takes the PEM text itself, which libpq cannot.
fn pem_path(name: &str, value: String) -> Result<String, String> {
    if is_pem(&value) {
        return Err(format!(
            "DATABASE_URL: {name} must be a file path for the backup, not the PEM text"
        ));
    }
    Ok(value)
}

fn is_pem(value: &str) -> bool {
    value.trim_start().starts_with("-----BEGIN")
}

/// The same for the variables that `pg_dump` inherits.
pub(crate) fn check_pem_variables(var: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    for name in ["PGSSLROOTCERT", "PGSSLCERT", "PGSSLKEY"] {
        if var(name).is_some_and(|v| is_pem(&v)) {
            return Err(format!(
                "{name} must be a file path for the backup, not the PEM text"
            ));
        }
    }
    Ok(())
}

/// `verify-ca` and `verify-full` need a root certificate. sqlx brings a list of public ones, libpq has
/// none and refuses to connect: the app would run and every dump fail. `default_file` tells whether
/// libpq's own file exists.
pub(crate) fn check_root_certificate(
    target: &DbTarget,
    var: impl Fn(&str) -> Option<String>,
    default_file: bool,
) -> Result<(), String> {
    let mode = target.sslmode.clone().or_else(|| var("PGSSLMODE"));
    let verifies = mode.is_some_and(|m| m.to_ascii_lowercase().starts_with("verify-"));
    let has_root =
        target.sslrootcert.is_some() || var("PGSSLROOTCERT").is_some_and(|v| !v.is_empty());
    if verifies && !has_root && !default_file {
        return Err(
            "DATABASE_URL: with sslmode verify-ca or verify-full the backup needs sslrootcert, the \
             path of a file with the root certificates (the app itself has a list of public ones)"
                .to_owned(),
        );
    }
    Ok(())
}

fn ssl_mode(value: &str) -> Result<String, String> {
    let mode = value.to_ascii_lowercase();
    match mode.as_str() {
        "disable" | "allow" | "prefer" | "require" | "verify-ca" | "verify-full" => Ok(mode),
        _ => Err("DATABASE_URL: sslmode is not a known mode".to_owned()),
    }
}

/// Adds to the server options; a later one does not replace the earlier ones.
fn add_options(all: &mut Option<String>, more: &str) {
    let all = all.get_or_insert_with(String::new);
    if !all.is_empty() {
        all.push(' ');
    }
    all.push_str(more);
}

/// Backslash-escapes what separates or escapes server options.
fn escape_option(s: &str) -> String {
    s.replace('\\', "\\\\").replace(' ', "\\ ")
}

impl DbTarget {
    /// Parses a `postgres://user:pass@host:port/db?sslmode=...` URL. Query parameters win over the
    /// parts before them, as in sqlx: `host` (also a socket directory), `hostaddr`, `port`, `user`,
    /// `password`, `dbname`, `sslmode`, `sslrootcert`, `sslcert`, `sslkey` (and sqlx's other
    /// spellings of these four), `options` and `options[name]`. `application_name` and
    /// `statement-cache-capacity` concern only the app's own connections and are ignored.
    ///
    /// # Errors
    ///
    /// If the URL is malformed, names no database, or has another parameter: the dump could then
    /// come from somewhere else than the app's database. The text never contains any part of the
    /// URL.
    pub fn from_url(raw: &str) -> Result<Self, String> {
        let url = url::Url::parse(raw).map_err(|_| bad())?;
        if !matches!(url.scheme(), "postgres" | "postgresql") {
            return Err(bad());
        }
        let mut socket = None;
        let mut host = None;
        if let Some(h) = url.host_str().filter(|h| !h.is_empty()) {
            // Only a socket directory is written percent-encoded.
            if h.to_ascii_lowercase().starts_with("%2f") {
                socket = Some(decode(h)?);
            } else {
                host = Some(h.to_owned());
            }
        }
        let mut t = DbTarget {
            host: None,
            hostaddr: None,
            port: url.port(),
            user: match url.username() {
                "" => None,
                u => Some(decode(u)?),
            },
            password: url.password().map(decode).transpose()?.map(Secret::new),
            database: decode(url.path().trim_start_matches('/'))?,
            sslmode: None,
            sslrootcert: None,
            sslcert: None,
            sslkey: None,
            options: None,
        };
        for (i, (k, v)) in url.query_pairs().enumerate() {
            let v = v.into_owned();
            match k.as_ref() {
                "host" if v.starts_with('/') => socket = Some(v),
                "host" => host = Some(v),
                "hostaddr" => {
                    t.hostaddr =
                        Some(v.parse().map_err(|_| {
                            "DATABASE_URL: hostaddr is not an IP address".to_owned()
                        })?);
                }
                "port" => {
                    t.port = Some(
                        v.parse()
                            .map_err(|_| "DATABASE_URL: port is not a port number".to_owned())?,
                    );
                }
                "user" => t.user = Some(v),
                "password" => t.password = Some(Secret::new(v)),
                "dbname" => t.database = v,
                "sslmode" | "ssl-mode" => t.sslmode = Some(ssl_mode(&v)?),
                "sslrootcert" | "ssl-root-cert" | "ssl-ca" => {
                    t.sslrootcert = Some(pem_path("sslrootcert", v)?);
                }
                "sslcert" | "ssl-cert" => t.sslcert = Some(pem_path("sslcert", v)?),
                "sslkey" | "ssl-key" => t.sslkey = Some(pem_path("sslkey", v)?),
                "options" => add_options(&mut t.options, &v),
                "application_name" | "statement-cache-capacity" => {}
                k => {
                    let Some(name) = k.strip_prefix("options[").and_then(|k| k.strip_suffix(']'))
                    else {
                        // An unknown name may be a piece of a password with a bare `&` in it: only
                        // its position is told.
                        let which = KNOWN
                            .iter()
                            .find(|n| **n == k)
                            .map_or_else(|| format!("number {}", i + 1), |n| format!("`{n}`"));
                        return Err(format!(
                            "DATABASE_URL: query parameter {which} is not supported by the backup \
                             (supported: {SUPPORTED})"
                        ));
                    };
                    let option = format!("-c {}={}", escape_option(name), escape_option(&v));
                    add_options(&mut t.options, &option);
                }
            }
        }
        if t.database.is_empty() {
            return Err("DATABASE_URL names no database".to_owned());
        }
        t.host = if let Some(dir) = socket {
            // libpq would prefer the address; sqlx prefers the socket.
            t.hostaddr = None;
            Some(dir)
        } else {
            host.map(|h| {
                h.strip_prefix('[')
                    .and_then(|h| h.strip_suffix(']'))
                    .map_or_else(|| h.clone(), str::to_owned)
            })
        };
        Ok(t)
    }

    /// The `PG*` variables of the child process, only those the URL sets.
    pub fn env(&self) -> Vec<(&'static str, String)> {
        [
            ("PGHOST", self.host.clone()),
            ("PGHOSTADDR", self.hostaddr.map(|a| a.to_string())),
            ("PGPORT", self.port.map(|p| p.to_string())),
            ("PGUSER", self.user.clone()),
            (
                "PGPASSWORD",
                self.password.as_ref().map(|p| p.expose().to_owned()),
            ),
            ("PGDATABASE", Some(self.database.clone())),
            ("PGSSLMODE", self.sslmode.clone()),
            ("PGSSLROOTCERT", self.sslrootcert.clone()),
            ("PGSSLCERT", self.sslcert.clone()),
            ("PGSSLKEY", self.sslkey.clone()),
            ("PGOPTIONS", self.options.clone()),
        ]
        .into_iter()
        .filter_map(|(k, v)| v.map(|v| (k, v)))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pem_text_in_an_inherited_variable_is_refused() {
        let with = |name: &'static str, value: &'static str| {
            check_pem_variables(move |n| (n == name).then(|| value.to_owned()))
        };
        assert!(with("PGSSLROOTCERT", "/etc/ssl/ca.pem").is_ok());
        for name in ["PGSSLROOTCERT", "PGSSLCERT", "PGSSLKEY"] {
            let e = with(name, " -----BEGIN X-----\nabc").unwrap_err();
            assert!(e.contains(name) && !e.contains("abc"), "{e}");
        }
    }

    #[test]
    fn a_checked_certificate_needs_a_root_file() {
        let check = |query: &str, var: Option<(&'static str, &'static str)>, file: bool| {
            let t = DbTarget::from_url(&format!("postgres://db.example/db{query}")).unwrap();
            let var = move |n: &str| var.filter(|(k, _)| *k == n).map(|(_, v)| v.to_owned());
            check_root_certificate(&t, var, file)
        };
        for query in ["?sslmode=verify-ca", "?sslmode=Verify-Full"] {
            assert!(
                check(query, None, false)
                    .unwrap_err()
                    .contains("sslrootcert")
            );
            assert!(check(query, None, true).is_ok());
            assert!(check(query, Some(("PGSSLROOTCERT", "/c/ca.pem")), false).is_ok());
            assert!(check(&format!("{query}&sslrootcert=/c/ca.pem"), None, false).is_ok());
        }
        assert!(check("", Some(("PGSSLMODE", "verify-full")), false).is_err());
        // The URL wins over the variable.
        let var = Some(("PGSSLMODE", "verify-full"));
        assert!(check("?sslmode=require", var, false).is_ok());
        assert!(check("", None, false).is_ok());
    }

    #[test]
    fn urls_become_the_variables_sqlx_would_use() {
        let cases: &[(&str, &[(&str, &str)])] = &[
            (
                "postgres://u%40x:p%2Fw%3Aord@127.0.0.1:25432/app_staging",
                &[
                    ("PGHOST", "127.0.0.1"),
                    ("PGPORT", "25432"),
                    ("PGUSER", "u@x"),
                    ("PGPASSWORD", "p/w:ord"),
                    ("PGDATABASE", "app_staging"),
                ],
            ),
            (
                "postgresql://db.example/a%20b",
                &[("PGHOST", "db.example"), ("PGDATABASE", "a b")],
            ),
            // Query parameters win over the parts before them.
            (
                "postgres://u:p@h:1/db?host=h2&port=6543&user=u2&password=p%262&dbname=db2",
                &[
                    ("PGHOST", "h2"),
                    ("PGPORT", "6543"),
                    ("PGUSER", "u2"),
                    ("PGPASSWORD", "p&2"),
                    ("PGDATABASE", "db2"),
                ],
            ),
            (
                "postgres:///?dbname=db&host=/var/run/postgresql&sslmode=disable",
                &[
                    ("PGHOST", "/var/run/postgresql"),
                    ("PGDATABASE", "db"),
                    ("PGSSLMODE", "disable"),
                ],
            ),
            (
                "postgres://u@%2Fvar%2Frun%2Fpostgresql:5433/db",
                &[
                    ("PGHOST", "/var/run/postgresql"),
                    ("PGPORT", "5433"),
                    ("PGUSER", "u"),
                    ("PGDATABASE", "db"),
                ],
            ),
            // A socket stays chosen, whatever else is given.
            (
                "postgres://%2fsock/db?host=h&hostaddr=10.0.0.1",
                &[("PGHOST", "/sock"), ("PGDATABASE", "db")],
            ),
            (
                "postgres://[2001:db8::1]:5432/db",
                &[
                    ("PGHOST", "2001:db8::1"),
                    ("PGPORT", "5432"),
                    ("PGDATABASE", "db"),
                ],
            ),
            (
                "postgres://db.example/db?hostaddr=::1&sslmode=Verify-Full&sslrootcert=/c/ca.pem\
                 &sslcert=/c/me.pem&sslkey=/c/me.key",
                &[
                    ("PGHOST", "db.example"),
                    ("PGHOSTADDR", "::1"),
                    ("PGDATABASE", "db"),
                    ("PGSSLMODE", "verify-full"),
                    ("PGSSLROOTCERT", "/c/ca.pem"),
                    ("PGSSLCERT", "/c/me.pem"),
                    ("PGSSLKEY", "/c/me.key"),
                ],
            ),
            (
                "postgres://h/db?ssl-mode=require&ssl-ca=/a&ssl-cert=/b&ssl-key=/c",
                &[
                    ("PGHOST", "h"),
                    ("PGDATABASE", "db"),
                    ("PGSSLMODE", "require"),
                    ("PGSSLROOTCERT", "/a"),
                    ("PGSSLCERT", "/b"),
                    ("PGSSLKEY", "/c"),
                ],
            ),
            (
                "postgres://h/db?options=-c%20geqo%3Doff&options[search_path]=a,%20b\
                 &application_name=app&statement-cache-capacity=0",
                &[
                    ("PGHOST", "h"),
                    ("PGDATABASE", "db"),
                    ("PGOPTIONS", "-c geqo=off -c search_path=a,\\ b"),
                ],
            ),
        ];
        for (url, want) in cases {
            let got = DbTarget::from_url(url).unwrap().env();
            let want: Vec<_> = want.iter().map(|(k, v)| (*k, (*v).to_owned())).collect();
            assert_eq!(got, want, "{url}");
        }
    }

    #[test]
    fn what_the_dump_cannot_follow_is_refused_without_echoing_the_url() {
        for (url, says) in [
            ("mysql://u:s3cret@h/db", "not a valid"),
            ("s3cret", "not a valid"),
            ("postgres://u:s3cret@h:1/", "no database"),
            ("postgres://u:s3cret@h/db?dbname=", "no database"),
            ("postgres://u:s3cret@h/db?port=s3cret", "port"),
            ("postgres://u:s3cret@h/db?port=70000", "port"),
            ("postgres://u:s3cret@h/db?hostaddr=s3cret", "hostaddr"),
            ("postgres://u:s3cret@h/db?sslmode=s3cret", "sslmode"),
            (
                "postgres://u:s3cret@h/db?sslkey=-----BEGIN%20KEY-----s3cret",
                "sslkey must be a file path",
            ),
            ("postgres://u:s3cret@h/db?service=s3cret", "`service`"),
            (
                "postgres://u:s3cret@h/db?sslmode=require&channel_binding=s3cret",
                "`channel_binding`",
            ),
            // The second half of a password with a bare `&`.
            ("postgres://u@h/db?password=ab&s3cret=x", "number 2"),
        ] {
            let e = DbTarget::from_url(url).err().unwrap();
            assert!(e.contains(says), "{url}: {e}");
            assert!(!e.contains("s3cret"), "{url}: {e}");
        }
    }
}
