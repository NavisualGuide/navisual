use anyhow::{anyhow, bail, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupabaseSession {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: i64, // Unix timestamp (seconds)
}

impl SupabaseSession {
    pub fn is_expired(&self) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        now >= self.expires_at - 60 // 60s buffer
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct BalanceResponse {
    pub tier: String,
    pub free_remaining: u32,
    pub coin_balance_microdollars: u64,
    /// Coins the signup promotion just granted, non-zero on the ONE response that
    /// granted them. `#[serde(default)]` because a relay deployed before the promotion
    /// does not send the field, and an app update can reach a user before a relay
    /// deploy does -- the older pairing must degrade to "no promo", not to a parse
    /// error that costs them their balance.
    #[serde(default)]
    pub promo_coins_granted: u32,
    /// The relay routes this connection the mainland's way (relay `video.ts`): a video's frames
    /// are read here there. Absent from an older relay: false.
    #[serde(default)]
    pub mainland: bool,
    /// The offer to advertise to someone who has not signed up, or `None` when no
    /// campaign is live. Deliberately server-supplied: the amount is tunable with a
    /// single UPDATE, so a number compiled into the app would start lying the first
    /// time it changed.
    #[serde(default)]
    pub promo_offer: Option<PromoOffer>,
    /// The account has bought coins at least once (relay, from 2026-12-16). `None` from an
    /// older relay or a failed check: the panel's low-coins banner then leaves out Contact us,
    /// which is only for those who never bought.
    #[serde(default)]
    pub purchased: Option<bool>,
}

/// A live signup promotion, exactly as the relay reports it.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PromoOffer {
    pub coins: u32,
    /// RFC3339, or `None` for an open-ended campaign.
    #[serde(default)]
    pub ends_at: Option<String>,
}

pub async fn sign_in_anonymously(supabase_url: &str, anon_key: &str) -> Result<SupabaseSession> {
    let client = Client::new();
    let url = format!("{}/auth/v1/signup", supabase_url);
    let resp = client
        .post(&url)
        .header("apikey", anon_key)
        .header("Content-Type", "application/json")
        .body(r#"{"data":{}}"#)
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!(
            "Supabase sign-in failed ({}): {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    let body: serde_json::Value = resp.json().await?;
    parse_session(&body)
}

pub async fn refresh_session(
    supabase_url: &str,
    anon_key: &str,
    refresh_token: &str,
) -> Result<SupabaseSession> {
    let client = Client::new();
    let url = format!("{}/auth/v1/token?grant_type=refresh_token", supabase_url);
    let resp = client
        .post(&url)
        .header("apikey", anon_key)
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({"refresh_token": refresh_token}))
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!(
            "Session refresh failed ({}): {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    let body: serde_json::Value = resp.json().await?;
    parse_session(&body)
}

fn parse_session(body: &serde_json::Value) -> Result<SupabaseSession> {
    let access_token = body["access_token"]
        .as_str()
        .ok_or_else(|| anyhow!("no access_token in response"))?
        .to_string();
    let refresh_token = body["refresh_token"]
        .as_str()
        .ok_or_else(|| anyhow!("no refresh_token in response"))?
        .to_string();
    let expires_in = body["expires_in"].as_i64().unwrap_or(3600);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    Ok(SupabaseSession {
        access_token,
        refresh_token,
        expires_at: now + expires_in,
    })
}

/// A stable, privacy-preserving per-machine identifier used to enforce the free
/// quota **per device** server-side. The relay keys the 50-request free cap on
/// this hash (sent as the `X-Device-Hash` header) rather than on the throwaway
/// anonymous user id, so signing out / deleting the account / re-anonymizing
/// can't farm a fresh 50 — a new anon on the same machine shares the same device
/// pool and sees the real remaining count.
///
/// Derived from the Windows `MachineGuid` (survives app reinstall + clear-app-data
/// because it lives in the registry), SHA-256'd so the raw machine id never
/// leaves the device. `None` if the source can't be read — the relay then falls
/// back to per-user enforcement (the pre-device-binding behaviour). Computed once
/// and cached. This is a device fingerprint and must be disclosed in the privacy
/// policy / first-run modal.
pub fn device_hash() -> Option<String> {
    static CACHE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            raw_machine_guid().map(|g| {
                let digest = Sha256::digest(g.as_bytes());
                URL_SAFE_NO_PAD.encode(digest)
            })
        })
        .clone()
}

#[cfg(windows)]
fn raw_machine_guid() -> Option<String> {
    use std::os::windows::process::CommandExt;
    // CREATE_NO_WINDOW — don't flash a console window for the one-time query.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("reg")
        .args([
            "query",
            r"HKLM\SOFTWARE\Microsoft\Cryptography",
            "/v",
            "MachineGuid",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    // Output line looks like: "    MachineGuid    REG_SZ    <guid>"
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some(idx) = line.find("REG_SZ") {
            let val = line[idx + "REG_SZ".len()..].trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

#[cfg(not(windows))]
fn raw_machine_guid() -> Option<String> {
    None
}

pub async fn get_balance(supabase_url: &str, access_token: &str) -> Result<BalanceResponse> {
    let client = Client::new();
    let url = format!("{}/functions/v1/relay", supabase_url);
    let mut req = client
        .get(&url)
        .header("Authorization", format!("Bearer {}", access_token));
    if let Some(dh) = device_hash() {
        req = req.header("X-Device-Hash", dh);
    }
    let resp = req.send().await?;
    if !resp.status().is_success() {
        bail!(
            "get_balance failed ({}): {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    Ok(resp.json().await?)
}

/// The `Authorization` bearer for a PostgREST call: the user's JWT when there is one, else
/// the project key only if it is a legacy JWT key (`eyJ...`). Supabase's publishable key
/// (`sb_publishable_...`) is not a JWT, and its docs say to send it on `apikey` only, which
/// already maps the request to the anon role. (Measured 2026-11-22: PostgREST also accepted
/// it as a bearer, so this follows the documented form rather than fixing a live failure.)
fn postgrest_bearer<'a>(access_token: Option<&'a str>, project_key: &'a str) -> Option<&'a str> {
    access_token.or_else(|| project_key.starts_with("eyJ").then_some(project_key))
}

/// Insert one feedback row into the Supabase `feedback` table via PostgREST.
/// Uses the user's JWT when signed in (so `auth.uid()` fills `user_id`), and
/// falls back to the project key (anon role) for BYOK / offline users.
pub async fn submit_feedback(
    supabase_url: &str,
    anon_key: &str,
    access_token: Option<&str>,
    row: &serde_json::Value,
) -> Result<()> {
    let client = Client::new();
    let url = format!("{}/rest/v1/feedback", supabase_url);
    let mut req = client.post(&url).header("apikey", anon_key);
    if let Some(bearer) = postgrest_bearer(access_token, anon_key) {
        req = req.header("Authorization", format!("Bearer {}", bearer));
    }
    let resp = req
        .header("Content-Type", "application/json")
        .header("Prefer", "return=minimal")
        .json(row)
        .send()
        .await?;
    if !resp.status().is_success() {
        // PostgREST's `code` and `message` only: on a constraint failure its `details` is
        // "Failing row contains (...)" -- every column, the user's typed task included -- and
        // this error is written to the log.
        let status = resp.status();
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        bail!(
            "submit_feedback failed ({}): {} {}",
            status,
            body["code"].as_str().unwrap_or(""),
            body["message"].as_str().unwrap_or("")
        );
    }
    Ok(())
}

// ── Google OAuth PKCE ────────────────────────────────────────────────────────

pub struct OAuthPkce {
    pub verifier: String,
    pub challenge: String, // base64url(SHA-256(verifier))
    /// Includes `?st=<state>` — see `generate_pkce`.
    pub redirect_uri: String,
    /// Per-attempt nonce echoed back in the callback query.
    pub state: String,
    pub port: u16,
}

pub fn generate_pkce(port: u16) -> OAuthPkce {
    // Use two UUIDs as entropy source (no rand crate needed; uuid v4 is CSPRNG-backed).
    let raw = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let verifier = URL_SAFE_NO_PAD.encode(raw.as_bytes());
    let hash = Sha256::digest(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(hash);

    // A per-attempt nonce, carried IN the redirect URI rather than as an OAuth
    // `state` parameter: GoTrue mints and signs its own `state` for the Google
    // leg and does not pass ours through, but it does redirect to the exact
    // `redirect_to` it was given, query string included.
    //
    // PKCE already defeats the attack that `state` classically prevents -- an
    // injected code is bound to the attacker's `code_challenge` and cannot be
    // redeemed with our verifier. What this adds is narrower: the loopback port
    // is reachable by any local process and any web page the user visits, so
    // without it anything could hit /callback?error=... and kill a sign-in that
    // was legitimately in flight.
    let state = uuid::Uuid::new_v4().simple().to_string();
    OAuthPkce {
        redirect_uri: format!("http://localhost:{}/callback?st={}", port, state),
        verifier,
        challenge,
        state,
        port,
    }
}

/// Build the Supabase Google OAuth URL for PKCE flow.
pub fn google_oauth_url(supabase_url: &str, pkce: &OAuthPkce) -> String {
    format!(
        "{}/auth/v1/authorize?provider=google\
         &response_type=code\
         &code_challenge={}\
         &code_challenge_method=S256\
         &redirect_to={}",
        supabase_url,
        pct_encode(&pkce.challenge),
        pct_encode(&pkce.redirect_uri),
    )
}

fn pct_encode(s: &str) -> String {
    s.bytes().flat_map(|b| {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~' {
            vec![b as char]
        } else {
            format!("%{:02X}", b).chars().collect()
        }
    }).collect()
}

/// How long a sign-in waits for the browser to come back, per round-trip.
///
/// This bounds the **wait**, not the port. It is a budget for a *human*, which
/// is why it is minutes rather than seconds: a first-time Google registration is
/// a possibly cold browser launch (Edge shows its first-run page before it ever
/// reaches the consent URL), an account chooser, a password, often an SMS 2FA
/// code, and only then the consent screen. The original 120 s was short enough
/// for a real first registration to overrun — reported live 2026-09-09 and
/// reproduced 2026-09-10.
///
/// What it costs when it expires is now only that the panel stops saying
/// "Signing in…" and frees the button. The port keeps listening, so a redirect
/// arriving after this still gets a page that explains itself — see
/// [`OAuthCallbackServer`].
///
/// **It must stay under GoTrue's own state expiry, and that is the binding
/// constraint** — not the user's patience. GoTrue signs the `state` it hands
/// Google and rejects it once expired; the evidence (2026-09-10, a deliberate
/// five-minute wait) is a redirect carrying
/// `error_code=bad_oauth_state&error_description=OAuth+state+has+expired`,
/// which means the sign-in was already unrecoverable at that point. A first
/// pass set this to 300 s, level with that expiry, which is the wrong
/// ordering: the app went on saying "Signing in…" over a flow that could no
/// longer succeed. It now expires first, so the panel tells the user to retry
/// while a retry still works.
///
/// Note what this does *not* fix: on an expired state GoTrue has no verified
/// `redirect_to` to honour, so it falls back to the project's **Site URL** —
/// the browser lands there, not on this port, and no amount of listening here
/// can answer it. That one is a dashboard setting; see `server-plan.md`.
const OAUTH_CALLBACK_TIMEOUT_SECS: u64 = 240;

/// The outcome parsed from the OAuth loopback callback: either the PKCE auth
/// `code`, or an `error` GoTrue redirected back with (e.g. the identity is
/// already linked to a different account during an in-place link attempt).
#[derive(Debug)]
pub enum OAuthCallback {
    Code(String),
    Error { error: String, description: String },
}

/// What a browser hitting `/callback` is told, which depends entirely on
/// whether a sign-in is actually waiting for it.
enum CallbackState {
    /// No sign-in has been started, or the last one gave up waiting. A redirect
    /// arriving now is a late one from an attempt that already timed out.
    Idle,
    /// A sign-in is waiting; the next callback is handed to it over `tx`.
    /// `bounced` is per attempt — see [`decide_callback_response`].
    Armed {
        tx: tokio::sync::oneshot::Sender<OAuthCallback>,
        bounced: bool,
        /// The `st` value this attempt put in its redirect URI, when it had one.
        expected_state: Option<String>,
    },
    /// The waiting sign-in got its callback. A second hit (a refresh, a
    /// duplicate tab) must not be reported to the user as an expiry.
    Handled,
}

/// The loopback HTTP server that receives the Google OAuth redirect.
///
/// **It outlives any single sign-in, deliberately.** The listener used to be a
/// local in `start_google_oauth`, so the port died when the command returned —
/// and a redirect arriving even a second later hit a closed port, which the
/// browser renders as `ERR_CONNECTION_REFUSED`: a page that neither names
/// Navisual nor says what to do, on the one surface the user is actually
/// looking at. Reported live 2026-09-09 and reproduced 2026-09-10.
///
/// Two separate things are needed for a real page to appear there, and
/// conflating them is easy: **binding** the port is what stops the connection
/// being refused, and an **always-on acceptor** is what actually answers it. A
/// bound socket with nobody sitting in `accept()` only converts a fast, honest
/// refusal into a browser spinner ending in `ERR_EMPTY_RESPONSE`, and leaks the
/// accept backlog while it does it. So this owns both.
///
/// The port is claimed once and never handed back, which also closes a small
/// hole: between attempts, nothing else on the machine can squat on 9876 and
/// receive the next real callback.
pub struct OAuthCallbackServer {
    state: parking_lot::Mutex<CallbackState>,
}

impl OAuthCallbackServer {
    /// Claim the next callback for a sign-in that is about to open the browser.
    /// Fails when one is already waiting — two concurrent sign-ins would race
    /// for the same redirect, and the loser would silently steal it.
    #[cfg(test)]
    pub fn arm(&self) -> Result<tokio::sync::oneshot::Receiver<OAuthCallback>> {
        self.arm_with_state(None)
    }

    /// `arm`, plus the per-attempt nonce the callback must echo back. Kept as a
    /// separate entry point so the existing `arm()` callers -- ten of them tests
    /// about the state machine, which this does not change -- stay as they are.
    pub fn arm_with_state(
        &self,
        expected_state: Option<String>,
    ) -> Result<tokio::sync::oneshot::Receiver<OAuthCallback>> {
        let mut st = self.state.lock();
        // Liveness, not just state: a claim whose receiver has gone (its command
        // was dropped without waiting) has nobody behind it, and treating that as
        // "in progress" would wedge every later sign-in for the life of the
        // process. Found by the test below, not by reasoning.
        if let CallbackState::Armed { tx, .. } = &*st {
            if !tx.is_closed() {
                bail!("A sign-in is already in progress — finish it in your browser, or wait a moment and try again.");
            }
            log::info!("[oauth] taking over an abandoned sign-in claim");
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        *st = CallbackState::Armed {
            tx,
            bounced: false,
            expected_state,
        };
        Ok(rx)
    }

    /// Wait for the armed callback, up to [`OAUTH_CALLBACK_TIMEOUT_SECS`].
    ///
    /// On timeout the attempt is disarmed but the server keeps listening, so a
    /// late redirect still lands on a page rather than a connection error.
    pub async fn wait(
        &self,
        pending: tokio::sync::oneshot::Receiver<OAuthCallback>,
    ) -> Result<OAuthCallback> {
        let budget = std::time::Duration::from_secs(OAUTH_CALLBACK_TIMEOUT_SECS);
        match tokio::time::timeout(budget, pending).await {
            Ok(Ok(cb)) => Ok(cb),
            // The sender was dropped: the callback arrived carrying neither a
            // code nor an error, even after the fragment bounce.
            Ok(Err(_)) => Err(anyhow!("no code in callback")),
            Err(_) => {
                self.disarm();
                log::warn!(
                    "[oauth] no callback within {OAUTH_CALLBACK_TIMEOUT_SECS} s; the sign-in \
                     stopped waiting (the port stays open and will explain itself)"
                );
                Err(anyhow!(
                    "Sign-in timed out — the browser did not come back within {} minutes, \
                     and a Google sign-in stops being valid around that point. \
                     Press \"Continue with Google\" to start a fresh one.",
                    OAUTH_CALLBACK_TIMEOUT_SECS / 60
                ))
            }
        }
    }

    /// Give up the claim without having received a callback. Never clobbers
    /// `Handled`, so a callback that landed in the same instant still counts.
    pub fn disarm(&self) {
        let mut st = self.state.lock();
        if matches!(*st, CallbackState::Armed { .. }) {
            *st = CallbackState::Idle;
        }
    }
}

static CALLBACK_SERVER: std::sync::OnceLock<
    parking_lot::Mutex<Option<std::sync::Arc<OAuthCallbackServer>>>,
> = std::sync::OnceLock::new();

/// The process-wide callback server, binding the port on first use.
///
/// **Lazily, not at startup.** `9876` is a number this app picked, and most
/// users never sign in with Google at all (BYOK keys, Ollama, the anonymous
/// free tier) — there is no reason for them to hold the port, or to lose it to
/// whatever else on the machine wanted it first. Binding on the first sign-in
/// also surfaces a genuine conflict at a moment the user can make sense of,
/// instead of silently at launch.
pub fn oauth_callback_server(port: u16) -> Result<std::sync::Arc<OAuthCallbackServer>> {
    let slot = CALLBACK_SERVER.get_or_init(|| parking_lot::Mutex::new(None));
    let mut guard = slot.lock();
    if let Some(existing) = guard.as_ref() {
        return Ok(existing.clone());
    }

    // Bound through `std` so this stays a sync function: it runs under a
    // process-wide lock, and an `.await` inside one is how deadlocks start.
    let std_listener = std::net::TcpListener::bind(("127.0.0.1", port)).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AddrInUse {
            anyhow!(
                "Port {port} is already in use, so Google sign-in cannot start. \
                 Close whatever is using it, or sign in with an email address instead."
            )
        } else {
            anyhow!("Could not start the sign-in listener: {e}")
        }
    })?;
    std_listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(std_listener)?;

    let server = std::sync::Arc::new(OAuthCallbackServer {
        state: parking_lot::Mutex::new(CallbackState::Idle),
    });
    let acceptor = server.clone();
    tokio::spawn(async move { accept_callbacks(listener, acceptor).await });
    log::info!("[oauth] callback server listening on 127.0.0.1:{port} for the life of the process");

    *guard = Some(server.clone());
    Ok(server)
}

/// Accept forever.
///
/// Each connection is handled on its own task: a browser that opens a socket
/// and sends nothing (a speculative preconnect, a liveness probe) must never be
/// able to stall the one connection that carries the code.
async fn accept_callbacks(
    listener: tokio::net::TcpListener,
    server: std::sync::Arc<OAuthCallbackServer>,
) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let server = server.clone();
                tokio::spawn(async move { handle_callback_conn(stream, server).await });
            }
            Err(e) => {
                // Don't spin hot on a persistent accept failure.
                log::warn!("[oauth] callback accept failed: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    }
}

/// Read one request, answer it, hang up.
async fn handle_callback_conn(
    mut stream: tokio::net::TcpStream,
    server: std::sync::Arc<OAuthCallbackServer>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // A client that connects and then says nothing is dropped rather than held.
    let mut buf = [0u8; 4096];
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        stream.read(&mut buf),
    )
    .await;
    let n = match read {
        Ok(Ok(n)) if n > 0 => n,
        _ => return,
    };

    let request = String::from_utf8_lossy(&buf[..n]);
    // First line: "GET /callback?code=XXX&... HTTP/1.1"
    let first_line = request.lines().next().unwrap_or("");
    let target = first_line.split_whitespace().nth(1).unwrap_or("");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    // Stray requests (favicon, liveness probes) are not the callback.
    if !path.starts_with("/callback") {
        log::debug!("[oauth] ignoring stray loopback request: {path}");
        let _ = stream
            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .await;
        return;
    }

    let (code, error, description, st) = parse_callback_query(query);

    let expected_state: Option<String> = {
        let guard = server.state.lock();
        match &*guard {
            CallbackState::Armed { expected_state, .. } => expected_state.clone(),
            _ => None,
        }
    };
    let expected_state = expected_state.as_deref();

    // While a sign-in is armed, the callback must carry that attempt's nonce.
    // Anything else hitting the loopback port -- another local process, or a page
    // the user is browsing -- is refused instead of being handed to the sign-in.
    //
    // This started fail-open, because it rides inside `redirect_to` and whether
    // GoTrue preserves a query string there was unproven. It is proven now: a real
    // Google sign-in on 2026-09-15 logged `callback nonce matched` on BOTH legs of
    // the replace flow, the second of which is the fragment bounce. So a missing
    // nonce is no longer a possibility to tolerate; it is a callback that did not
    // come from us.
    if let Some(want) = expected_state {
        match st.as_deref() {
            Some(got) if got == want => log::info!("[oauth] callback nonce matched"),
            Some(_) => {
                log::warn!("[oauth] callback nonce did not match the attempt in flight — ignoring");
                let _ = stream
                    .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = stream.flush().await;
                return;
            }
            None => {
                log::warn!("[oauth] callback carried no nonce — not ours, ignoring");
                let _ = stream
                    .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = stream.flush().await;
                return;
            }
        }
    }
    let parsed = match (code, error) {
        (Some(code), _) => Some(OAuthCallback::Code(code)),
        (None, Some(error)) => Some(OAuthCallback::Error { error, description }),
        (None, None) => None,
    };

    let page = decide_callback_response(&server, parsed);
    let _ = stream.write_all(http_html(&page.render()).as_bytes()).await;
}

/// Decide what the browser is told and, when a sign-in is waiting, hand it the
/// callback. Split out from the socket work so the state lock is never held
/// across an `.await`.
fn decide_callback_response(
    server: &OAuthCallbackServer,
    parsed: Option<OAuthCallback>,
) -> CallbackPage {
    let mut st = server.state.lock();

    if !matches!(*st, CallbackState::Armed { .. }) {
        return if matches!(*st, CallbackState::Handled) {
            log::info!("[oauth] callback hit again after it was already handled");
            CallbackPage::AlreadyHandled
        } else {
            log::info!("[oauth] callback arrived with no sign-in waiting; serving the expired page");
            CallbackPage::Expired
        };
    }

    if let Some(cb) = parsed {
        match &cb {
            // Presence only — the code is a one-use credential and never
            // reaches the log file.
            OAuthCallback::Code(_) => log::info!("[oauth] callback delivered an auth code"),
            OAuthCallback::Error { error, .. } => {
                log::info!("[oauth] callback delivered error={error}")
            }
        }
        if let CallbackState::Armed { tx, .. } = std::mem::replace(&mut *st, CallbackState::Handled)
        {
            let _ = tx.send(cb);
        }
        return CallbackPage::Close;
    }

    // Nothing in the query. GoTrue returns OAuth *errors* in the URL
    // **fragment**, which a browser never sends to a server, so answer once
    // with a page whose JS copies `location.hash` into the query and reloads —
    // that is what lets the "identity already linked" conflict reach the replace
    // fallback instead of dying as "no code in callback". A PKCE success
    // arrives as `?code=` and never gets here. A second empty hit means the
    // fragment was empty too: drop the sender so the waiting sign-in fails
    // rather than hangs.
    if !matches!(*st, CallbackState::Armed { bounced: true, .. }) {
        if let CallbackState::Armed { bounced, .. } = &mut *st {
            *bounced = true;
        }
        log::info!("[oauth] callback had no query params, serving the fragment bounce");
        return CallbackPage::Bounce;
    }
    log::warn!("[oauth] callback carried neither code nor error after the bounce");
    *st = CallbackState::Handled;
    CallbackPage::Close
}

/// Pull `code` / `error` / `error_description` / `st` out of the callback query.
fn parse_callback_query(query: &str) -> (Option<String>, Option<String>, String, Option<String>) {
    let (mut code, mut error, mut description) = (None, None, String::new());
    let mut st = None;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        match k {
            "code" => code = Some(url_decode(v)),
            "error" => error = Some(url_decode(v)),
            // Fallback only — prefer the human-readable `error` over the code.
            "error_code" if error.is_none() => error = Some(url_decode(v)),
            "error_description" => description = url_decode(v),
            "st" => st = Some(url_decode(v)),
            _ => {}
        }
    }
    (code, error, description, st)
}

/// The pages the callback server can serve. The browser is the surface the user
/// is watching during a sign-in, so every one of them names Navisual and says
/// what to do next — including, and especially, the ones that report a failure.
enum CallbackPage {
    /// The callback was handed to a waiting sign-in.
    Close,
    /// Looks identical to `Close`; carries the fragment-to-query reload.
    Bounce,
    /// A redirect arrived with nothing waiting for it — the attempt it belongs
    /// to gave up. This is the page that used to be `ERR_CONNECTION_REFUSED`.
    Expired,
    /// A repeat hit on a callback that was already consumed.
    AlreadyHandled,
}

impl CallbackPage {
    fn render(&self) -> String {
        match self {
            CallbackPage::Close => html_page(
                "You can close this tab",
                "Navisual has what it needs. Head back to the app to carry on.",
                "",
            ),
            CallbackPage::Bounce => html_page(
                "You can close this tab",
                "Navisual has what it needs. Head back to the app to carry on.",
                // location.pathname, not href: the fragment becomes the query. But the
                // existing query has to survive that, because it carries the `st` nonce --
                // rebuilding from pathname alone dropped it, and this is the ONE path that
                // carries OAuth errors, so requiring the nonce would have refused every
                // "identity already linked" conflict and broken the replace flow.
                // Fragment params go last so they win any duplicate key; `st` appears only
                // in the query, so there is nothing to collide with.
                "<script>(function(){var h=location.hash?location.hash.slice(1):'';\
                 if(!h)return;var q=location.search?location.search.slice(1)+'&'+h:h;\
                 location.replace(location.pathname+'?'+q);})();</script>",
            ),
            CallbackPage::Expired => html_page(
                "This sign-in expired",
                "Navisual stopped waiting for it. Go back to Navisual and press \
                 &ldquo;Continue with Google&rdquo; to try again.",
                "",
            ),
            CallbackPage::AlreadyHandled => html_page(
                "Already done",
                "Navisual has already received this sign-in. You can close this tab.",
                "",
            ),
        }
    }
}

/// One small dark page, so a sign-in that ends in the browser still looks like
/// it came from the app the user started it in.
fn html_page(heading: &str, body: &str, script: &str) -> String {
    format!(
        "<html><head><meta charset=\"utf-8\"><title>Navisual</title><style>\
         body{{font-family:'Segoe UI',system-ui,sans-serif;background:#18181b;color:#e4e4e7;\
         margin:0;height:100vh;display:flex;align-items:center;justify-content:center;\
         text-align:center}}\
         main{{max-width:30rem;padding:0 24px}}\
         h1{{font-size:1.35rem;font-weight:600;margin:0 0 10px}}\
         p{{color:#a1a1aa;line-height:1.55;margin:0}}\
         </style></head><body><main><h1>{heading}</h1><p>{body}</p></main>{script}</body></html>"
    )
}

/// Build a `200 OK` HTTP/1.1 response with an HTML body and `Connection: close`.
fn http_html(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

/// Percent-decode an `application/x-www-form-urlencoded` query value (`%XX`
/// escapes + `+` for space). Byte-wise so it never panics on a multi-byte UTF-8
/// sequence split across escapes.
fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Exchange the PKCE auth code for a session.
pub async fn exchange_pkce_code(
    supabase_url: &str,
    anon_key: &str,
    code: &str,
    verifier: &str,
) -> Result<SupabaseSession> {
    let client = Client::new();
    let url = format!("{}/auth/v1/token?grant_type=pkce", supabase_url);
    let resp = client
        .post(&url)
        .header("apikey", anon_key)
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({ "auth_code": code, "code_verifier": verifier }))
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!("PKCE exchange failed ({}): {}", resp.status(), resp.text().await.unwrap_or_default());
    }
    let body: serde_json::Value = resp.json().await?;
    parse_session(&body)
}

/// Begin an **in-place** OAuth identity link for the current signed-in user.
/// Hits GoTrue's manual-linking authorize endpoint WITH the user's Bearer token,
/// so the provider identity attaches to *this* user id — preserving the
/// `user_profiles` row (free-request count + coins) instead of minting a brand-new
/// account the way the plain `/authorize` sign-in does. Requires "Manual linking"
/// enabled in the Supabase dashboard (Authentication → Sign In / Providers).
/// Returns the provider consent URL to open in the system browser; the PKCE `code`
/// comes back to the loopback callback and is redeemed with `exchange_pkce_code`,
/// identical to the sign-in flow. Mirrors the auth-js `linkIdentity` request
/// (`GET …/user/identities/authorize?…&skip_http_redirect=true`).
pub async fn link_identity_url(
    supabase_url: &str,
    anon_key: &str,
    access_token: &str,
    provider: &str,
    pkce: &OAuthPkce,
) -> Result<String> {
    let client = Client::new();
    let url = format!(
        "{}/auth/v1/user/identities/authorize?provider={}\
         &code_challenge={}\
         &code_challenge_method=S256\
         &redirect_to={}\
         &skip_http_redirect=true",
        supabase_url,
        pct_encode(provider),
        pct_encode(&pkce.challenge),
        pct_encode(&pkce.redirect_uri),
    );
    let resp = client
        .get(&url)
        .header("apikey", anon_key)
        .header("Authorization", format!("Bearer {}", access_token))
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!(
            "identity-link init failed ({}): {}",
            resp.status(),
            friendly_auth_error(resp).await
        );
    }
    let body: serde_json::Value = resp.json().await?;
    body["url"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("identity-link authorize returned no url"))
}

// ── Stripe Checkout ──────────────────────────────────────────────────────────

/// Call the `create-checkout` Edge Function. Returns the Stripe Checkout URL.
pub async fn create_checkout_session(
    supabase_url: &str,
    access_token: &str,
    amount_usd: f64,
) -> Result<String> {
    let client = Client::new();
    let url = format!("{}/functions/v1/create-checkout", supabase_url);
    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", access_token))
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({ "amount_usd": amount_usd }))
        .send()
        .await?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await?;
    if !status.is_success() {
        let err = body["error"].as_str().unwrap_or("unknown");
        let msg = body["message"].as_str().unwrap_or("");
        bail!("{}: {}", err, msg);
    }
    body["url"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("create-checkout returned no url"))
}

// ── Email / password auth + account management (S.2.1) ───────────────────────

#[derive(Debug, Deserialize, Serialize)]
pub struct AccountInfo {
    /// `None` for an anonymous account; the confirmed email otherwise.
    pub email: Option<String>,
    pub is_anonymous: bool,
    /// Auth providers on the account, e.g. `["email"]`, `["google"]`, or
    /// `["email","google"]`. Lets the UI hide "Change password" for an
    /// OAuth-only (Google) account — its password is managed by the provider,
    /// not by us.
    pub providers: Vec<String>,
}

/// A failed GoTrue auth call, kept structured so the caller can tell "wrong code"
/// from "too soon" from everything else without matching English prose. The panel
/// translates `ui_code()`; anything without one is shown as GoTrue worded it.
#[derive(Debug)]
pub struct AuthError {
    pub status: u16,
    /// GoTrue's `error_code` (`otp_expired`, `otp_disabled`, `email_exists`, ...);
    /// empty on the older servers that only send `msg`.
    pub error_code: String,
    pub msg: String,
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.msg, self.status)
    }
}

impl std::error::Error for AuthError {}

impl AuthError {
    /// The session this device holds no longer exists on the server: ended from another
    /// device (a sign-out there used to be global), or its account deleted. Nothing this
    /// device can do with it, the refresh token included, so the caller starts over.
    pub fn session_gone(&self) -> bool {
        session_gone(self.status, &self.error_code)
    }

    /// The stable code the panel maps to a sentence in the user's language, if any.
    pub fn ui_code(&self) -> Option<&'static str> {
        classify_auth_error(self.status, &self.error_code, &self.msg)
    }
}

/// Pure half of [`AuthError::session_gone`], so it is tested.
pub fn session_gone(status: u16, error_code: &str) -> bool {
    matches!(status, 401 | 403 | 404)
        && matches!(error_code, "session_not_found" | "user_not_found")
}

/// GoTrue's failures that the sign-in screen words itself. Pure, so the matching is
/// tested; a server that rewords a message still matches on `error_code`.
pub fn classify_auth_error(status: u16, error_code: &str, msg: &str) -> Option<&'static str> {
    let code = error_code.to_ascii_lowercase();
    let low = msg.to_lowercase();
    if status == 429 || code.starts_with("over_") || low.contains("only request this after") {
        return Some("email_code_too_soon");
    }
    if code == "otp_expired" || (low.contains("token") && (low.contains("expired") || low.contains("invalid"))) {
        return Some("email_code_wrong");
    }
    if code == "email_address_invalid" || low.contains("unable to validate email") || low.contains("invalid format") {
        return Some("email_invalid");
    }
    if code == "email_exists" || (low.contains("already") && (low.contains("regist") || low.contains("exist"))) {
        return Some("email_taken");
    }
    None
}

async fn auth_error(resp: reqwest::Response) -> AuthError {
    let status = resp.status().as_u16();
    let raw = resp.text().await.unwrap_or_default();
    let body: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
    let error_code = body["error_code"].as_str().unwrap_or("").to_string();
    let msg = ["error_description", "msg", "message", "error"]
        .iter()
        .filter_map(|k| body[*k].as_str())
        .find(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(raw);
    AuthError { status, error_code, msg }
}

/// Ask GoTrue to email a sign-in code to an EXISTING account (the Magic Link
/// template, which carries `{{ .Token }}`). `Ok(false)` means there is no account
/// with this email: with `create_user: false` GoTrue answers 422 `otp_disabled`
/// ("Signups not allowed for otp", checked against production 2026-12-15) and sends
/// nothing. The caller then signs up in place instead.
pub async fn send_sign_in_code(supabase_url: &str, anon_key: &str, email: &str) -> Result<bool> {
    let client = Client::new();
    let url = format!("{}/auth/v1/otp", supabase_url);
    let resp = client
        .post(&url)
        .header("apikey", anon_key)
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({ "email": email, "create_user": false }))
        .send()
        .await?;
    if resp.status().is_success() {
        return Ok(true);
    }
    let e = auth_error(resp).await;
    if e.error_code == "otp_disabled" || e.msg.to_lowercase().contains("signups not allowed") {
        return Ok(false);
    }
    Err(e.into())
}

/// Add an email to the CURRENT (anonymous) user, upgrading the account **in place**:
/// the user id and its `user_profiles` row (free-request count, any coins) are kept.
/// No password: from v0.8.2 every email sign-in is by code. GoTrue emails the
/// `email_change` code (8 digits, the "Change Email Address" template); the session
/// stays anonymous until `verify_email_otp` confirms it.
pub async fn add_email_to_anonymous(
    supabase_url: &str,
    anon_key: &str,
    access_token: &str,
    email: &str,
) -> Result<()> {
    let client = Client::new();
    let url = format!("{}/auth/v1/user", supabase_url);
    let resp = client
        .put(&url)
        .header("apikey", anon_key)
        .header("Authorization", format!("Bearer {}", access_token))
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({ "email": email }))
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(auth_error(resp).await.into());
    }
    Ok(())
}

/// Resend the email-confirmation OTP for a pending sign-up. Our anonymous→email
/// upgrade is tracked by GoTrue as an `email_change` (validated live), so that
/// type is tried first, with `signup` as a version fallback. Requires the user's
/// Bearer token (the email change is pending on that exact user). A fresh code is
/// emailed; the previous one is invalidated.
pub async fn resend_signup_otp(
    supabase_url: &str,
    anon_key: &str,
    access_token: &str,
    email: &str,
) -> Result<()> {
    let client = Client::new();
    let url = format!("{}/auth/v1/resend", supabase_url);
    let mut last: Option<AuthError> = None;
    for otp_type in ["email_change", "signup"] {
        let resp = client
            .post(&url)
            .header("apikey", anon_key)
            .header("Authorization", format!("Bearer {}", access_token))
            .header("Content-Type", "application/json")
            .json(&serde_json::json!({ "type": otp_type, "email": email }))
            .send()
            .await?;
        if resp.status().is_success() {
            return Ok(());
        }
        let e = auth_error(resp).await;
        // Too soon is the answer for every type; asking the next one only repeats it.
        if e.ui_code() == Some("email_code_too_soon") {
            return Err(e.into());
        }
        last = Some(e);
    }
    match last {
        Some(e) => Err(e.into()),
        None => bail!("resend failed"),
    }
}

/// Verify an email OTP. `otp_type` is one of `signup` / `email` / `email_change`
/// (which GoTrue uses for an anonymous→email upgrade varies by version — the
/// caller tries them in order; a failed verify does NOT consume the token).
/// Returns the now-confirmed session.
pub async fn verify_email_otp(
    supabase_url: &str,
    anon_key: &str,
    email: &str,
    token: &str,
    otp_type: &str,
) -> Result<SupabaseSession> {
    let client = Client::new();
    let url = format!("{}/auth/v1/verify", supabase_url);
    let resp = client
        .post(&url)
        .header("apikey", anon_key)
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({ "type": otp_type, "email": email, "token": token }))
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(auth_error(resp).await.into());
    }
    let body: serde_json::Value = resp.json().await?;
    parse_session(&body)
}

/// Revoke the current session server-side (best-effort).
pub async fn sign_out(supabase_url: &str, anon_key: &str, access_token: &str) -> Result<()> {
    let client = Client::new();
    // `scope=local`: this device only. GoTrue's default is `global`, which ended the
    // account's session on every other computer too: signing out of the installed app
    // left a dev build on the same account answering 403 `session_not_found` to every
    // call (2026-12-16, read off the auth logs).
    let url = format!("{}/auth/v1/logout?scope=local", supabase_url);
    let resp = client
        .post(&url)
        .header("apikey", anon_key)
        .header("Authorization", format!("Bearer {}", access_token))
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!("Sign-out failed ({})", resp.status());
    }
    Ok(())
}

/// Fetch the current user's email + anonymous flag (for the Account UI).
pub async fn get_account_info(
    supabase_url: &str,
    anon_key: &str,
    access_token: &str,
) -> Result<AccountInfo> {
    let client = Client::new();
    let url = format!("{}/auth/v1/user", supabase_url);
    let resp = client
        .get(&url)
        .header("apikey", anon_key)
        .header("Authorization", format!("Bearer {}", access_token))
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(auth_error(resp).await.into());
    }
    let body: serde_json::Value = resp.json().await?;
    let email = body["email"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let is_anonymous = body["is_anonymous"].as_bool().unwrap_or(false);
    // `app_metadata.providers` is the authoritative list; fall back to the
    // singular `provider`, then to scanning `identities[].provider`.
    let mut providers: Vec<String> = body["app_metadata"]["providers"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if providers.is_empty() {
        if let Some(p) = body["app_metadata"]["provider"].as_str() {
            providers.push(p.to_string());
        }
    }
    if providers.is_empty() {
        if let Some(ids) = body["identities"].as_array() {
            for id in ids {
                if let Some(p) = id["provider"].as_str() {
                    providers.push(p.to_string());
                }
            }
        }
    }
    Ok(AccountInfo {
        email,
        is_anonymous,
        providers,
    })
}

/// Permanently delete the current account via the service-role `delete-account`
/// Edge Function (a client can't delete `auth.users` under RLS). The
/// `user_profiles` row is removed by its `ON DELETE CASCADE` FK. Never refunds
/// coins — refunds are manual.
pub async fn delete_account(supabase_url: &str, access_token: &str) -> Result<()> {
    let client = Client::new();
    let url = format!("{}/functions/v1/delete-account", supabase_url);
    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", access_token))
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!(
            "Account deletion failed ({}): {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    Ok(())
}

/// Best-effort extraction of GoTrue's human-readable error message
/// (`error_description` / `msg` / `error`), falling back to the raw body.
async fn friendly_auth_error(resp: reqwest::Response) -> String {
    let raw = resp.text().await.unwrap_or_default();
    if let Ok(body) = serde_json::from_str::<serde_json::Value>(&raw) {
        for key in ["error_description", "msg", "message", "error"] {
            if let Some(s) = body[key].as_str() {
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
    }
    raw
}

/// Credential Manager entry holding the whole session as JSON.
pub const SESSION_VAULT_KEY: &str = "SUPABASE_SESSION";

/// True when `s` is the on-disk marker rather than a real session.
fn is_vaulted(s: &SupabaseSession) -> bool {
    s.refresh_token == crate::credvault::SENTINEL || s.access_token == crate::credvault::SENTINEL
}

pub fn load_session(path: &Path) -> Option<SupabaseSession> {
    let text = std::fs::read_to_string(path).ok()?;
    let on_disk: SupabaseSession = serde_json::from_str(&text).ok()?;
    if !is_vaulted(&on_disk) {
        // A session written before the tokens moved into the vault. Usable as-is;
        // `migrate_session_to_vault` re-saves it so the plaintext window is one
        // launch at most, the same shape as the `.env` secret migration.
        return Some(on_disk);
    }
    let json = crate::credvault::read(SESSION_VAULT_KEY)?;
    serde_json::from_str(&json).ok()
}

/// Write the session, keeping the tokens out of the file when the Credential
/// Manager will take them.
///
/// The file stays, holding only `expires_at` and two sentinels: something has to
/// record that a session EXISTS and when it lapses, and keeping the same shape
/// means `load_session` stays one code path. On a vault failure the real JSON is
/// written instead -- losing the session outright would sign the user out for a
/// reason they cannot see, and that is the same trade `credvault::store`'s own
/// doc comment makes for BYOK keys.
pub fn save_session(path: &Path, session: &SupabaseSession) {
    let Ok(json) = serde_json::to_string_pretty(session) else {
        return;
    };
    if crate::credvault::store(SESSION_VAULT_KEY, &json) {
        let marker = serde_json::json!({
            "access_token": crate::credvault::SENTINEL,
            "refresh_token": crate::credvault::SENTINEL,
            "expires_at": session.expires_at,
        });
        if let Ok(text) = serde_json::to_string_pretty(&marker) {
            let _ = std::fs::write(path, text);
        }
        return;
    }
    let _ = std::fs::write(path, json);
}

/// Remove both halves. Called wherever the session file is deleted -- a vault
/// entry that outlives its file is a refresh token nobody can see but anyone
/// with the machine can still use.
pub fn clear_session(path: &Path) {
    let _ = std::fs::remove_file(path);
    crate::credvault::remove(SESSION_VAULT_KEY);
}

/// Move a pre-vault plaintext session into the Credential Manager on startup.
/// Returns true when it actually rewrote something.
pub fn migrate_session_to_vault(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(session) = serde_json::from_str::<SupabaseSession>(&text) else {
        return false;
    };
    if is_vaulted(&session) {
        return false;
    }
    save_session(path, &session);
    log::info!("[auth] moved the stored session out of plaintext and into the Credential Manager");
    true
}

#[cfg(test)]
mod tests {
    use super::classify_auth_error as c;

    /// The 403 production gave a device whose session was ended from another computer
    /// (2026-12-16 auth logs: `session_not_found`, "Session not found") is a dead session;
    /// a wrong code or a rate limit is not.
    #[test]
    fn a_session_ended_elsewhere_is_told_from_other_failures() {
        assert!(super::session_gone(403, "session_not_found"));
        assert!(super::session_gone(404, "user_not_found"));
        assert!(!super::session_gone(403, "otp_expired"));
        assert!(!super::session_gone(429, "over_request_rate_limit"));
        assert!(!super::session_gone(500, "session_not_found"));
        assert_eq!(c(403, "session_not_found", "Session not found"), None);
    }

    /// GoTrue's answers as production gives them (the otp_disabled one was read off
    /// production on 2026-12-15; the rest are GoTrue's documented error codes).
    #[test]
    fn gotrue_failures_map_to_the_codes_the_panel_words() {
        assert_eq!(c(403, "otp_expired", "Token has expired or is invalid"), Some("email_code_wrong"));
        // An older server with no error_code still says it in the message.
        assert_eq!(c(401, "", "Token has expired or is invalid"), Some("email_code_wrong"));
        assert_eq!(c(429, "over_email_send_rate_limit", "Email rate limit exceeded"), Some("email_code_too_soon"));
        assert_eq!(
            c(429, "over_request_rate_limit", "For security purposes, you can only request this after 41 seconds."),
            Some("email_code_too_soon")
        );
        assert_eq!(c(400, "email_address_invalid", "Email address \"x\" is invalid"), Some("email_invalid"));
        assert_eq!(c(422, "email_exists", "A user with this email address has already been registered"), Some("email_taken"));
        // "No such account" is not an error the panel shows: send_sign_in_code turns it
        // into the sign-up branch before anything is classified.
        assert_eq!(c(422, "otp_disabled", "Signups not allowed for otp"), None);
        assert_eq!(c(500, "unexpected_failure", "Error sending magic link email"), None);
    }

    #[test]
    fn a_publishable_key_is_never_sent_as_a_bearer() {
        use super::postgrest_bearer;
        assert_eq!(postgrest_bearer(Some("user.jwt"), "sb_publishable_x"), Some("user.jwt"));
        assert_eq!(postgrest_bearer(None, "sb_publishable_x"), None);
        // The legacy anon key is a JWT and keeps its old behaviour.
        assert_eq!(postgrest_bearer(None, "eyJhbGciOi.x.y"), Some("eyJhbGciOi.x.y"));
    }

    use super::*;

    fn idle_server() -> OAuthCallbackServer {
        OAuthCallbackServer {
            state: parking_lot::Mutex::new(CallbackState::Idle),
        }
    }

    /// The whole point of keeping the port bound: a redirect from an attempt
    /// that already gave up gets a page naming Navisual, not the browser's own
    /// connection error. It carries a real code and is still refused work,
    /// because nothing is waiting to redeem it.
    #[test]
    fn a_late_callback_explains_itself_instead_of_being_refused() {
        let s = idle_server();
        let page = decide_callback_response(&s, Some(OAuthCallback::Code("abc".into())));
        assert!(matches!(page, CallbackPage::Expired));
    }

    #[test]
    fn an_armed_sign_in_receives_the_code_and_the_tab_is_told_to_close() {
        let s = idle_server();
        let mut pending = s.arm().unwrap();

        let page = decide_callback_response(&s, Some(OAuthCallback::Code("abc".into())));
        assert!(matches!(page, CallbackPage::Close));
        match pending.try_recv() {
            Ok(OAuthCallback::Code(c)) => assert_eq!(c, "abc"),
            _ => panic!("the waiting sign-in should have received the code"),
        }

        // Refreshing that same URL must not read as an expiry.
        assert!(matches!(
            decide_callback_response(&s, None),
            CallbackPage::AlreadyHandled
        ));
    }

    /// GoTrue puts OAuth errors in the fragment, which never reaches a server —
    /// the bounce is what surfaces them. It fires once; a second empty hit means
    /// the fragment was empty too, and the waiting sign-in must fail then rather
    /// than hang for the full timeout.
    #[test]
    fn a_fragment_only_callback_bounces_once_then_gives_up() {
        let s = idle_server();
        let mut pending = s.arm().unwrap();

        assert!(matches!(
            decide_callback_response(&s, None),
            CallbackPage::Bounce
        ));
        assert!(matches!(
            decide_callback_response(&s, None),
            CallbackPage::Close
        ));
        assert!(
            pending.try_recv().is_err(),
            "the sender must be dropped so the sign-in fails instead of hanging"
        );
    }

    #[test]
    fn an_armed_error_reaches_the_waiting_sign_in() {
        let s = idle_server();
        let mut pending = s.arm().unwrap();
        let cb = OAuthCallback::Error {
            error: "server_error".into(),
            description: "Identity is already linked to another user".into(),
        };
        assert!(matches!(
            decide_callback_response(&s, Some(cb)),
            CallbackPage::Close
        ));
        // This is the path the replace fallback depends on.
        assert!(matches!(
            pending.try_recv(),
            Ok(OAuthCallback::Error { .. })
        ));
    }

    #[test]
    fn two_sign_ins_cannot_race_for_one_redirect() {
        let s = idle_server();
        let _first = s.arm().unwrap();
        assert!(s.arm().is_err());
    }

    /// A timed-out attempt must not block the retry — that retry is the recovery
    /// path users actually take. And a `disarm` racing a callback that already
    /// landed must not rewrite the outcome.
    #[test]
    fn disarming_frees_the_claim_but_never_clobbers_a_handled_callback() {
        let s = idle_server();
        let first = s.arm().unwrap();
        s.disarm();
        let second = s.arm().expect("a timed-out attempt must not block the retry");
        drop(first);

        let _ = decide_callback_response(&s, Some(OAuthCallback::Code("abc".into())));
        s.disarm();
        assert!(matches!(
            decide_callback_response(&s, None),
            CallbackPage::AlreadyHandled
        ));
        drop(second);
    }

    /// If a command is dropped mid-wait, its claim is dead but still recorded.
    /// Reading it as "a sign-in is in progress" would break Google sign-in for
    /// the rest of the session — the one failure this whole change exists to
    /// prevent.
    #[test]
    fn an_abandoned_claim_never_wedges_the_next_sign_in() {
        let s = idle_server();
        drop(s.arm().unwrap());
        assert!(s.arm().is_ok());
    }

    #[test]
    fn every_page_names_the_app_and_declares_its_charset() {
        for page in [
            CallbackPage::Close,
            CallbackPage::Bounce,
            CallbackPage::Expired,
            CallbackPage::AlreadyHandled,
        ] {
            let html = page.render();
            assert!(html.contains("Navisual"), "a page that does not name the app is the bug");
            assert!(html.contains("charset=\"utf-8\""));
        }
        assert!(CallbackPage::Bounce.render().contains("location.hash"));
        assert!(!CallbackPage::Close.render().contains("location.hash"));
    }

    /// Everything above tests the decision; this tests the socket underneath it
    /// - bind, accept, read, respond - which is the half that turns a bound port
    /// The loopback port is reachable by any local process and by any web page the
    /// user visits, so a sign-in in flight can be interfered with. The nonce is what
    /// tells our own round trip apart from everything else hitting /callback.
    ///
    /// All three outcomes matter, and the third is the one that would be a
    /// regression if someone later "tightened" it: a callback with NO nonce is
    /// still accepted, because whether GoTrue preserves a query string on
    /// `redirect_to` is not yet proven against the live project and failing closed
    /// on an unproven assumption would break sign-in outright.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_callback_carrying_the_wrong_nonce_is_ignored() {
        let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = std_listener.local_addr().unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
        let server = std::sync::Arc::new(idle_server());
        tokio::spawn(accept_callbacks(listener, server.clone()));

        let mut pending = server.arm_with_state(Some("goodnonce".into())).unwrap();

        // Somebody else's hit: refused, and the real sign-in is still waiting.
        let body = http_get(addr, "/callback?code=evil&st=wrongnonce").await;
        assert!(
            body.starts_with("HTTP/1.1 400"),
            "a mismatched nonce should be refused, got: {body}"
        );
        assert!(
            pending.try_recv().is_err(),
            "the sign-in must still be waiting after a foreign callback"
        );

        // Ours: delivered.
        let _ = http_get(addr, "/callback?code=real&st=goodnonce").await;
        match pending.try_recv() {
            Ok(OAuthCallback::Code(c)) => assert_eq!(c, "real"),
            other => panic!("the matching callback should have been delivered, got {other:?}"),
        }
    }

    /// Settled on 2026-09-15: a real sign-in logged `callback nonce matched` on
    /// both legs, so GoTrue does preserve the redirect query and a nonce-less
    /// callback is not ours.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_callback_with_no_nonce_is_refused() {
        let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = std_listener.local_addr().unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
        let server = std::sync::Arc::new(idle_server());
        tokio::spawn(accept_callbacks(listener, server.clone()));

        let mut pending = server.arm_with_state(Some("goodnonce".into())).unwrap();
        let body = http_get(addr, "/callback?code=stripped").await;
        assert!(
            body.starts_with("HTTP/1.1 400"),
            "a nonce-less callback should be refused, got: {body}"
        );
        assert!(
            pending.try_recv().is_err(),
            "the sign-in must still be waiting"
        );
    }

    /// The bounce is the one path that can lose the nonce, because it rebuilds the
    /// URL from `location.pathname`. It must carry `location.search` across, or
    /// requiring the nonce refuses every OAuth error -- which is exactly what the
    /// bounce exists to deliver.
    /// Dump the real bounce page so its JS can be exercised in a browser -- the
    /// assertion above only proves the string contains `location.search`, not that
    /// the script does the right thing with it.
    ///
    /// `cargo test --lib -- --ignored dump_bounce_page --nocapture`
    #[test]
    #[ignore]
    fn dump_bounce_page() {
        let out = std::env::var("NAVISUAL_BOUNCE_OUT").unwrap_or_default();
        assert!(!out.is_empty(), "set NAVISUAL_BOUNCE_OUT to a file path");
        std::fs::write(&out, CallbackPage::Bounce.render()).unwrap();
        println!("wrote {out}");
    }

    #[test]
    fn the_bounce_carries_the_existing_query_across() {
        let page = CallbackPage::Bounce.render();
        assert!(
            page.contains("location.search"),
            "the bounce must preserve the query string holding `st`"
        );
    }

    /// into a page the browser can actually show. Port 0 lets the OS pick, so it
    /// never fights the real 9876 or another test run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_server_answers_on_a_real_socket() {
        let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = std_listener.local_addr().unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
        let server = std::sync::Arc::new(idle_server());
        tokio::spawn(accept_callbacks(listener, server.clone()));

        // Nothing armed: the reported failure, now answered instead of refused.
        let body = http_get(addr, "/callback?code=abc").await;
        assert!(body.starts_with("HTTP/1.1 200"));
        assert!(body.contains("This sign-in expired"));
        assert!(body.contains("Navisual"));

        // Armed: the waiting sign-in gets the code.
        let mut pending = server.arm().unwrap();
        let body = http_get(addr, "/callback?code=abc").await;
        assert!(body.contains("You can close this tab"));
        assert!(matches!(pending.try_recv(), Ok(OAuthCallback::Code(c)) if c == "abc"));

        // A stray hit is not the callback.
        let body = http_get(addr, "/favicon.ico").await;
        assert!(body.starts_with("HTTP/1.1 204"));
    }

    async fn http_get(addr: std::net::SocketAddr, path: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut out = String::new();
        stream.read_to_string(&mut out).await.unwrap();
        out
    }

    #[test]
    fn callback_query_parsing_prefers_the_readable_error() {
        let (code, err, desc, _st) =
            parse_callback_query("error_code=422&error=server_error&error_description=Already+linked");
        assert!(code.is_none());
        assert_eq!(err.as_deref(), Some("server_error"));
        assert_eq!(desc, "Already linked");

        let (code, err, _, _st) = parse_callback_query("code=f280bfa0-3db1-4ed9");
        assert_eq!(code.as_deref(), Some("f280bfa0-3db1-4ed9"));
        assert!(err.is_none());
    }
}
