//! The access token the harness sends to Cloud Spanner. It comes from gcloud, is refreshed by the
//! wall clock well before it expires, and again on demand when a call comes back UNAUTHENTICATED.
//!
//! The wall clock matters: tokio's clock stops while the machine sleeps (macOS), so a timer
//! started before a sleep still counts down after the wake, when the token may already have
//! expired. The refresher wakes every [`TICK`] and compares the token's expiry with
//! [`SystemTime`].

use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Refresh a token this long before it expires.
const MARGIN: Duration = Duration::from_secs(15 * 60);
/// How often the refresher looks at the clock.
const TICK: Duration = Duration::from_secs(30);
/// `gcloud auth application-default print-access-token` mints a new token each time but doesn't
/// print its expiry; Google access tokens last an hour.
const ADC_LIFETIME: Duration = Duration::from_secs(3600);

/// An access token and when it stops working.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Token {
    pub value: String,
    pub expires: SystemTime,
}

/// Where tokens come from (`SPANBOLT_ORACLE_CREDENTIALS`).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Source {
    /// The application-default credentials.
    Adc,
    /// The gcloud CLI login, which also honours `CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT`.
    /// `config config-helper` prints the token with its expiry; `--force-auth-refresh` makes it
    /// a new one rather than a cached one that may expire in five minutes.
    Gcloud,
}

impl Source {
    fn from_env(credentials: Option<&str>) -> Result<Self, String> {
        match credentials {
            None | Some("") | Some("adc") => Ok(Source::Adc),
            Some("gcloud") => Ok(Source::Gcloud),
            Some(other) => Err(format!(
                "SPANBOLT_ORACLE_CREDENTIALS={other}: expected `adc` or `gcloud`"
            )),
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Source::Adc => &["auth", "application-default", "print-access-token"],
            Source::Gcloud => &[
                "config",
                "config-helper",
                "--format=json",
                "--force-auth-refresh",
            ],
        }
    }

    /// The token in gcloud's output, fetched at `now`.
    fn parse(self, stdout: &str, now: SystemTime) -> Result<Token, String> {
        match self {
            Source::Adc => Ok(Token {
                value: stdout.trim().to_string(),
                expires: now + ADC_LIFETIME,
            }),
            Source::Gcloud => {
                let j: serde_json::Value = serde_json::from_str(stdout)
                    .map_err(|e| format!("gcloud config config-helper: {e}"))?;
                let field = |name: &str| {
                    j["credential"][name]
                        .as_str()
                        .ok_or_else(|| format!("gcloud config config-helper: no credential.{name}"))
                };
                let expiry = field("token_expiry")?;
                let secs = crate::value::parse_timestamp_secs(expiry)
                    .and_then(|s| u64::try_from(s).ok())
                    .ok_or_else(|| format!("gcloud config config-helper: bad expiry `{expiry}`"))?;
                Ok(Token {
                    value: field("access_token")?.to_string(),
                    expires: UNIX_EPOCH + Duration::from_secs(secs),
                })
            }
        }
    }

    fn fetch(self) -> Result<Token, String> {
        let args = self.args();
        let out = std::process::Command::new("gcloud")
            .args(args)
            .output()
            .map_err(|e| format!("gcloud: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "gcloud {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        self.parse(&String::from_utf8_lossy(&out.stdout), SystemTime::now())
    }
}

fn needs_refresh(t: &Token, now: SystemTime) -> bool {
    now + MARGIN >= t.expires
}

type Fetch = Arc<dyn Fn() -> Result<Token, String> + Send + Sync>;

/// The current token, shared by every call of a run.
pub struct Tokens {
    fetch: Fetch,
    current: RwLock<Token>,
    /// Held while fetching, so callers that saw the same stale token fetch once.
    fetching: tokio::sync::Mutex<()>,
}

impl Tokens {
    /// Fetches a first token from gcloud and starts the refresher.
    pub fn start() -> Result<Arc<Self>, String> {
        let source =
            Source::from_env(std::env::var("SPANBOLT_ORACLE_CREDENTIALS").ok().as_deref())?;
        let tokens = Self::new(Arc::new(move || source.fetch()))?;
        let refresher = tokens.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(TICK).await;
                refresher.tick(SystemTime::now()).await;
            }
        });
        Ok(tokens)
    }

    fn new(fetch: Fetch) -> Result<Arc<Self>, String> {
        Ok(Arc::new(Self {
            current: RwLock::new(fetch()?),
            fetch,
            fetching: tokio::sync::Mutex::new(()),
        }))
    }

    /// The refresher's check at wall-clock time `now`.
    async fn tick(&self, now: SystemTime) {
        let cur = self.current();
        if needs_refresh(&cur, now)
            && let Err(e) = self.refresh(&cur.value).await
        {
            eprintln!("token refresh failed: {e}");
        }
    }

    fn current(&self) -> Token {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn value(&self) -> String {
        self.current().value
    }

    /// Replaces `stale` with a new token, unless another caller already has.
    pub async fn refresh(&self, stale: &str) -> Result<(), String> {
        let _fetching = self.fetching.lock().await;
        if self.value() != stale {
            return Ok(());
        }
        let fetch = self.fetch.clone();
        let token = tokio::task::spawn_blocking(move || fetch())
            .await
            .map_err(|e| e.to_string())??;
        let left = token
            .expires
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        eprintln!(
            "access token refreshed; expires in {} min",
            left.as_secs() / 60
        );
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = token;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn credential_sources() {
        for adc in [None, Some(""), Some("adc")] {
            assert_eq!(Source::from_env(adc).unwrap(), Source::Adc);
        }
        assert_eq!(Source::from_env(Some("gcloud")).unwrap(), Source::Gcloud);
        assert!(Source::from_env(Some("key.json")).is_err());
        assert_eq!(
            Source::Adc.args(),
            &["auth", "application-default", "print-access-token"]
        );
        assert_eq!(Source::Gcloud.args()[..2], ["config", "config-helper"]);
    }

    #[test]
    fn gcloud_token_carries_its_expiry() {
        let out = r#"{"configuration": {"active_configuration": "default"},
            "credential": {"access_token": "ya29.x", "id_token": "e",
                           "token_expiry": "2026-12-05T08:15:44Z"}}"#;
        let t = Source::Gcloud.parse(out, UNIX_EPOCH).unwrap();
        assert_eq!(t.value, "ya29.x");
        assert_eq!(
            t.expires,
            UNIX_EPOCH + Duration::from_secs(1_796_458_544),
            "2026-12-05T08:15:44Z"
        );
        assert!(Source::Gcloud.parse("{}", UNIX_EPOCH).is_err());
        assert!(Source::Gcloud.parse("ya29.x", UNIX_EPOCH).is_err());
    }

    #[test]
    fn adc_token_lasts_an_hour_from_the_fetch() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let t = Source::Adc.parse("ya29.y\n", now).unwrap();
        assert_eq!(t.value, "ya29.y");
        assert_eq!(t.expires, now + ADC_LIFETIME);
    }

    /// Tokens whose fetch mints `t<n>`, valid for an hour from the wall clock `clock` shows.
    fn fake(clock: &Arc<std::sync::Mutex<SystemTime>>) -> (Arc<Tokens>, Arc<AtomicUsize>) {
        let fetches = Arc::new(AtomicUsize::new(0));
        let (c, f) = (clock.clone(), fetches.clone());
        let tokens = Tokens::new(Arc::new(move || {
            let n = f.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(Token {
                value: format!("t{n}"),
                expires: *c.lock().unwrap() + Duration::from_secs(3600),
            })
        }))
        .unwrap();
        (tokens, fetches)
    }

    #[tokio::test]
    async fn refresh_after_a_sleep_follows_the_wall_clock() {
        let start = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let clock = Arc::new(std::sync::Mutex::new(start));
        let (tokens, fetches) = fake(&clock);
        let mins = |m: u64| start + Duration::from_secs(m * 60);
        // Awake: ticks every 30 s; nothing to do until 15 minutes before expiry.
        for m in [1, 20, 40] {
            tokens.tick(mins(m)).await;
        }
        assert_eq!(
            (tokens.value(), fetches.load(Ordering::SeqCst)),
            ("t1".into(), 1)
        );
        // The machine sleeps from minute 40 to minute 82. The refresher's tokio timer stood
        // still, so its next tick comes 30 s after the wake, and the wall clock shows the token
        // expired: it fetches a new one.
        *clock.lock().unwrap() = mins(82);
        tokens.tick(mins(82)).await;
        assert_eq!(
            (tokens.value(), fetches.load(Ordering::SeqCst)),
            ("t2".into(), 2)
        );
        // The new token lasts from the wake.
        tokens.tick(mins(82 + 44)).await;
        assert_eq!(fetches.load(Ordering::SeqCst), 2);
        tokens.tick(mins(82 + 45)).await;
        assert_eq!(tokens.value(), "t3");
    }

    #[tokio::test]
    async fn callers_refused_with_the_same_token_fetch_once() {
        let clock = Arc::new(std::sync::Mutex::new(UNIX_EPOCH));
        let (tokens, fetches) = fake(&clock);
        tokens.refresh("t1").await.unwrap();
        // A second call that was refused with t1 finds t2 in place and keeps it.
        tokens.refresh("t1").await.unwrap();
        assert_eq!(
            (tokens.value(), fetches.load(Ordering::SeqCst)),
            ("t2".into(), 2)
        );
    }

    #[test]
    fn refreshes_well_before_expiry_by_the_wall_clock() {
        let issued = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let t = Token {
            value: "t".into(),
            expires: issued + Duration::from_secs(3600),
        };
        let at = |mins: u64| issued + Duration::from_secs(mins * 60);
        assert!(!needs_refresh(&t, at(0)));
        assert!(!needs_refresh(&t, at(44)));
        assert!(needs_refresh(&t, at(45)));
        // After a sleep that outlasted the token.
        assert!(needs_refresh(&t, at(90)));
    }
}
