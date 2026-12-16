use crate::postgres::{PgError, sim};
use nanocode_durability_core::SqlAccess;
use std::{path::PathBuf, time::Duration};

const DEFAULT_PORT: u16 = 5432;
const DEFAULT_HOST: &str = "localhost";
const SCHEMES: [&str; 2] = ["postgres://", "postgresql://"];
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
const SERVING_STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);
const SERVING_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const SCHEMA_STATEMENT_TIMEOUT: Duration = Duration::from_secs(600);
const SCHEMA_LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const INDEX_STATEMENT_TIMEOUT: Duration = Duration::from_secs(3600);
const SETTING_FLAG: &str = "-c";
pub(super) const SESSION: [(&str, &str); 4] = [
    ("DateStyle", "ISO, MDY"),
    ("client_encoding", "UTF8"),
    ("TimeZone", "UTC"),
    ("extra_float_digits", "2"),
];
const RESERVED: [&str; 5] = [
    "user",
    "database",
    "application_name",
    "options",
    "replication",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TlsMode {
    Disable,
    #[default]
    Prefer,
    Require,
    VerifyFull,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Host {
    Tcp(String),
    Unix(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgOptions {
    pub host: Host,
    pub port: u16,
    pub user: String,
    pub password: Option<String>,
    pub database: String,
    pub tls: TlsMode,
    pub root_certificate: Option<PathBuf>,
    pub application_name: Option<String>,
    pub settings: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PgBounds {
    pub statement: Duration,
    pub lock: Duration,
    pub idle_in_transaction: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PgLimits {
    pub acquire: Duration,
    pub read: PgBounds,
    pub write: PgBounds,
    pub schema: PgBounds,
    pub autocommit: PgBounds,
}

impl Default for PgLimits {
    fn default() -> Self {
        let serving = PgBounds {
            statement: SERVING_STATEMENT_TIMEOUT,
            lock: SERVING_LOCK_TIMEOUT,
            idle_in_transaction: SERVING_STATEMENT_TIMEOUT,
        };
        Self {
            acquire: ACQUIRE_TIMEOUT,
            read: serving,
            write: serving,
            schema: PgBounds {
                statement: SCHEMA_STATEMENT_TIMEOUT,
                lock: SCHEMA_LOCK_TIMEOUT,
                idle_in_transaction: SERVING_STATEMENT_TIMEOUT,
            },
            autocommit: PgBounds {
                statement: INDEX_STATEMENT_TIMEOUT,
                lock: SCHEMA_LOCK_TIMEOUT,
                idle_in_transaction: SERVING_STATEMENT_TIMEOUT,
            },
        }
    }
}

impl PgLimits {
    #[must_use]
    pub const fn bounds(&self, access: SqlAccess) -> PgBounds {
        match access {
            SqlAccess::Read => self.read,
            SqlAccess::Write => self.write,
            SqlAccess::Schema => self.schema,
            SqlAccess::Autocommit => self.autocommit,
        }
    }

    #[must_use]
    pub fn call_bound(&self) -> Duration {
        let cancel = if sim::mutated(sim::Mutation::CallBoundSkipsCancel) {
            Duration::ZERO
        } else {
            self.acquire
        };
        [self.read, self.write, self.schema]
            .iter()
            .map(|bounds| {
                self.acquire
                    .checked_add(bounds.statement)
                    .and_then(|waited| waited.checked_add(cancel))
                    .expect("a call's acquire, statement and cancel deadlines fit in a Duration")
            })
            .max()
            .expect("a pool has transaction classes")
    }

    pub(super) fn assert_bounded(&self) {
        assert!(
            self.acquire.as_millis() > 0,
            "a pool acquire deadline is at least a millisecond"
        );
        for bounds in [self.read, self.write, self.schema, self.autocommit] {
            bounds.assert_bounded();
        }
    }
}

impl PgBounds {
    fn assert_bounded(self) {
        assert!(
            self.statement.as_millis() > 0,
            "a statement_timeout under a millisecond turns the bound off"
        );
        assert!(
            self.lock.as_millis() > 0,
            "a lock_timeout under a millisecond turns the bound off"
        );
        assert!(
            self.idle_in_transaction.as_millis() > 0,
            "an idle_in_transaction_session_timeout under a millisecond turns the bound off"
        );
    }

    pub(super) fn settings(self) -> [String; 3] {
        [self.statement, self.lock, self.idle_in_transaction]
            .map(|bound| bound.as_millis().to_string())
    }
}

impl PgOptions {
    #[must_use]
    pub fn new(host: Host, user: &str, database: &str) -> Self {
        Self {
            host,
            port: DEFAULT_PORT,
            user: user.to_owned(),
            password: None,
            database: database.to_owned(),
            tls: TlsMode::default(),
            root_certificate: None,
            application_name: None,
            settings: Vec::new(),
        }
    }

    pub fn startup(&self) -> Result<Vec<(&str, &str)>, PgError> {
        let mut parameters = vec![
            ("user", self.user.as_str()),
            ("database", self.database.as_str()),
        ];
        parameters.extend(SESSION);
        if let Some(name) = &self.application_name {
            parameters.push(("application_name", name.as_str()));
        }
        if sim::mutated(sim::Mutation::StartupDropsSettings) {
            return Ok(parameters);
        }
        for (name, value) in &self.settings {
            if RESERVED.contains(&name.as_str())
                || SESSION
                    .iter()
                    .any(|(fixed, _)| fixed.eq_ignore_ascii_case(name))
                || parameters.iter().any(|(set, _)| *set == name.as_str())
            {
                return Err(PgError::Configuration(format!(
                    "the startup setting {name} is the connection's own or named twice"
                )));
            }
            parameters.push((name.as_str(), value.as_str()));
        }
        Ok(parameters)
    }

    pub fn parse(url: &str) -> Result<Self, PgError> {
        let invalid = |what: &str| PgError::Configuration(format!("{what} in a Postgres URL"));
        let rest = SCHEMES
            .iter()
            .find_map(|scheme| url.strip_prefix(scheme))
            .ok_or_else(|| invalid("no postgres:// or postgresql:// scheme"))?;
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        let (authority, database) = rest.split_once('/').unwrap_or((rest, ""));
        let (credentials, address) = match authority.rsplit_once('@') {
            Some((credentials, address)) => (Some(credentials), address),
            None => (None, authority),
        };
        let (user, password) = match credentials {
            Some(credentials) => match credentials.split_once(':') {
                Some((user, password)) => (decode(user)?, Some(decode(password)?)),
                None => (decode(credentials)?, None),
            },
            None => (String::new(), None),
        };
        let (host, port) = split_port(address)?;
        let mut options = Self::new(
            Host::Tcp(if host.is_empty() {
                DEFAULT_HOST.to_owned()
            } else {
                decode(host)?
            }),
            &user,
            &decode(database)?,
        );
        options.password = password;
        if let Some(port) = port {
            options.port = port;
        }
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| invalid("a parameter without a value"))?;
            let value = decode(value)?;
            match key {
                "sslmode" => options.tls = tls_mode(&value)?,
                "sslrootcert" => options.root_certificate = Some(PathBuf::from(value)),
                "application_name" => options.application_name = Some(value),
                "host" if value.starts_with('/') => options.host = Host::Unix(PathBuf::from(value)),
                "host" => options.host = Host::Tcp(value),
                "port" => {
                    options.port = value
                        .parse()
                        .map_err(|_| invalid("a port that is not a number"))?;
                }
                "user" => options.user = value,
                "password" => options.password = Some(value),
                "dbname" => options.database = value,
                "options" => options.settings.extend(settings(&value)?),
                _ => {
                    return Err(PgError::Configuration(format!(
                        "the Postgres URL parameter {key} is not supported"
                    )));
                }
            }
        }
        if options.user.is_empty() {
            return Err(invalid("no user"));
        }
        if options.database.is_empty() {
            options.database.clone_from(&options.user);
        }
        Ok(options)
    }
}

fn split_port(address: &str) -> Result<(&str, Option<u16>), PgError> {
    let port_at = if address.starts_with('[') {
        address.find("]:").map(|at| at + 1)
    } else {
        address.rfind(':')
    };
    let Some(at) = port_at else {
        return Ok((address.trim_start_matches('[').trim_end_matches(']'), None));
    };
    let port = address[at + 1..].parse().map_err(|_| {
        PgError::Configuration("a port that is not a number in a Postgres URL".to_owned())
    })?;
    Ok((
        address[..at].trim_start_matches('[').trim_end_matches(']'),
        Some(port),
    ))
}

fn settings(options: &str) -> Result<Vec<(String, String)>, PgError> {
    let invalid = |what: &str| {
        PgError::Configuration(format!(
            "{what} in the Postgres URL's options, which take only -c name=value"
        ))
    };
    let mut words = Vec::new();
    let mut word = String::new();
    let mut letters = options.chars();
    while let Some(letter) = letters.next() {
        match letter {
            '\\' => word.push(
                letters
                    .next()
                    .ok_or_else(|| invalid("a trailing backslash"))?,
            ),
            letter if letter.is_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            letter => word.push(letter),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    let mut settings = Vec::new();
    let mut words = words.into_iter();
    while let Some(word) = words.next() {
        let setting = match word.strip_prefix(SETTING_FLAG) {
            Some("") => words
                .next()
                .ok_or_else(|| invalid("a -c without a setting"))?,
            Some(setting) => setting.to_owned(),
            None => return Err(invalid(&format!("{word:?}"))),
        };
        let (name, value) = setting
            .split_once('=')
            .ok_or_else(|| invalid("a setting without ="))?;
        if name.is_empty() {
            return Err(invalid("a setting without a name"));
        }
        settings.push((name.to_owned(), value.to_owned()));
    }
    Ok(settings)
}

fn tls_mode(value: &str) -> Result<TlsMode, PgError> {
    match value {
        "disable" => Ok(TlsMode::Disable),
        "prefer" => Ok(TlsMode::Prefer),
        "require" => Ok(TlsMode::Require),
        "verify-full" => Ok(TlsMode::VerifyFull),
        _ => Err(PgError::Configuration(format!(
            "sslmode {value} is not supported; use disable, prefer, require or verify-full"
        ))),
    }
}

fn decode(text: &str) -> Result<String, PgError> {
    let invalid = || {
        PgError::Configuration(format!(
            "a bad percent escape in {text:?} in a Postgres URL"
        ))
    };
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        if byte == b'%' {
            let hex = bytes.get(at + 1..at + 3).ok_or_else(invalid)?;
            let hex = std::str::from_utf8(hex).map_err(|_| invalid())?;
            decoded.push(u8::from_str_radix(hex, 16).map_err(|_| invalid())?);
            at += 3;
        } else {
            decoded.push(byte);
            at += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| invalid())
}
