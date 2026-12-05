//! Signing in to Google, shared by the calendar (§11) and Drive backup (§11a).
//!
//! The installed-application loopback flow: a local HTTP server on a random port receives
//! the redirect, so no credential is ever pasted through a browser address bar the user
//! has to trust. PKCE (S256) throughout.
//!
//! Each connection is its own grant with its own scope and its own tokens in the
//! Keychain, so disconnecting one never disturbs the other and neither is ever granted
//! more than it asked for. They may share an OAuth client: the client only identifies the
//! user's Google Cloud project, and grants nothing by itself.

use anyhow::{anyhow, Context, Result};
use base64::Engine;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Duration;

const AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";

/// How long to wait for the user to finish signing in before giving up and shutting the
/// local server down.
const AUTH_TIMEOUT: Duration = Duration::from_secs(180);

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The user's own OAuth client, from Google Cloud Console.
///
/// Hearsay ships no client of its own: an embedded one would make every user's Google
/// access flow through credentials they do not control, which is the opposite of what
/// this app is for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientCredentials {
    pub client_id: String,
    pub client_secret: String,
}

/// One grant's tokens, stored as JSON in the Keychain.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Tokens {
    pub refresh_token: String,
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub expires_at: Option<DateTime<Utc>>,
    /// The Google account the grant belongs to, where the connection records it. Shown so
    /// the user can see *which* account they connected — with several signed in to the
    /// browser, picking the wrong one in Google's chooser is easy and silent.
    #[serde(default)]
    pub account: Option<String>,
}

/// What the browser tab says once Google hands the user back.
pub(crate) struct Landing {
    /// The headline on success, e.g. "Your calendar is connected".
    pub connected: &'static str,
    /// The line under the rule, saying what the grant can and cannot do. HTML.
    pub foot: &'static str,
}

/// Runs the full sign-in for one scope, blocking until the user finishes or the timeout
/// expires. The caller stores the tokens.
pub(crate) fn authorize(
    credentials: &ClientCredentials,
    scope: &str,
    landing: &Landing,
    open_url: impl FnOnce(&str),
) -> Result<Tokens> {
    let verifier = random_token();
    let challenge = code_challenge(&verifier);

    // Port 0: the OS picks a free one. A fixed port would collide with whatever else
    // the user happens to be running.
    let server = tiny_http::Server::http("127.0.0.1:0")
        .map_err(|error| anyhow!("could not start the local sign-in server: {error}"))?;
    let port = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| anyhow!("the local sign-in server has no address"))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}");

    let state = random_token();
    let auth_url = format!(
        "{AUTH_ENDPOINT}?client_id={}&redirect_uri={}&response_type=code&scope={}\
         &code_challenge={challenge}&code_challenge_method=S256&access_type=offline\
         &prompt=consent&state={state}",
        urlencoding::encode(&credentials.client_id),
        urlencoding::encode(&redirect_uri),
        urlencoding::encode(scope),
    );
    open_url(&auth_url);

    let code = wait_for_code(&server, &state, landing)?;
    exchange_code(credentials, &code, &redirect_uri, &verifier)
}

/// A usable access token, refreshing it in place if the stored one has expired.
///
/// Returns whether `tokens` changed, so the caller knows to store them again.
pub(crate) fn access_token(
    tokens: &mut Tokens,
    credentials: &ClientCredentials,
    what: &str,
) -> Result<(String, bool)> {
    if let (Some(token), Some(expires)) = (&tokens.access_token, tokens.expires_at) {
        if expires > Utc::now() {
            return Ok((token.clone(), false));
        }
    }

    #[derive(Deserialize)]
    struct RefreshResponse {
        access_token: String,
        #[serde(default)]
        expires_in: Option<i64>,
    }

    let client = http_client()?;
    let response = client
        .post(TOKEN_ENDPOINT)
        .form(&[
            ("client_id", credentials.client_id.as_str()),
            ("client_secret", credentials.client_secret.as_str()),
            ("refresh_token", tokens.refresh_token.as_str()),
            ("grant_type", "refresh_token"),
        ])
        .send()
        .with_context(|| format!("could not reach Google to refresh {what} access"))?;

    if !response.status().is_success() {
        return Err(anyhow!(
            "Google would not refresh {what} access ({}). Reconnect it in settings.",
            response.status()
        ));
    }

    let refreshed: RefreshResponse = response.json()?;
    tokens.access_token = Some(refreshed.access_token.clone());
    tokens.expires_at = refreshed
        .expires_in
        .map(|seconds| Utc::now() + ChronoDuration::seconds(seconds - 60));
    Ok((refreshed.access_token, true))
}

pub(crate) fn http_client() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("could not build the HTTP client")
}

/// Serves the redirect until the browser arrives with a code.
fn wait_for_code(
    server: &tiny_http::Server,
    expected_state: &str,
    landing: &Landing,
) -> Result<String> {
    let deadline = std::time::Instant::now() + AUTH_TIMEOUT;

    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let request = match server.recv_timeout(remaining.min(Duration::from_secs(2))) {
            Ok(Some(request)) => request,
            Ok(None) => continue,
            Err(error) => return Err(anyhow!("the local sign-in server failed: {error}")),
        };

        let url = request.url().to_string();
        let params = query_params(&url);

        if let Some(error) = params.iter().find(|(key, _)| key == "error") {
            let _ = request.respond(page(
                "Sign-in was declined",
                "Nothing was changed. You can close this tab and try again from Hearsay.",
                landing.foot,
                false,
            ));
            return Err(anyhow!("Google returned an error: {}", error.1));
        }

        let code = params.iter().find(|(key, _)| key == "code").map(|(_, v)| v.clone());
        let state = params.iter().find(|(key, _)| key == "state").map(|(_, v)| v.clone());

        match code {
            Some(code) => {
                // Guards against another page on this machine hitting the loopback
                // server and injecting a code from a different grant.
                if state.as_deref() != Some(expected_state) {
                    let _ = request.respond(page(
                        "Sign-in could not be verified",
                        "The response did not match the request, so nothing was saved. \
                         Close this tab and try again from Hearsay.",
                        landing.foot,
                        false,
                    ));
                    return Err(anyhow!(
                        "the sign-in response did not match the request; nothing was saved"
                    ));
                }
                let _ = request.respond(page(
                    landing.connected,
                    "You can close this tab and go back to Hearsay.",
                    landing.foot,
                    true,
                ));
                return Ok(code);
            }
            None => {
                // The browser also asks for /favicon.ico; ignore anything without a code.
                let _ = request.respond(page(
                    "Waiting for Google",
                    "Finish signing in and this page will update.",
                    landing.foot,
                    true,
                ));
            }
        }
    }

    Err(anyhow!(
        "sign-in timed out after {} seconds; nothing was changed",
        AUTH_TIMEOUT.as_secs()
    ))
}

fn exchange_code(
    credentials: &ClientCredentials,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> Result<Tokens> {
    #[derive(Deserialize)]
    struct TokenResponse {
        access_token: String,
        #[serde(default)]
        refresh_token: Option<String>,
        #[serde(default)]
        expires_in: Option<i64>,
    }

    let client = http_client()?;
    let response = client
        .post(TOKEN_ENDPOINT)
        .form(&[
            ("client_id", credentials.client_id.as_str()),
            ("client_secret", credentials.client_secret.as_str()),
            ("code", code),
            ("code_verifier", verifier),
            ("grant_type", "authorization_code"),
            ("redirect_uri", redirect_uri),
        ])
        .send()
        .context("could not reach Google to complete sign-in")?;

    if !response.status().is_success() {
        let status = response.status();
        // Google echoes the request in its error body; report the status only, never the
        // body, which would contain the client secret.
        return Err(anyhow!("Google rejected the sign-in ({status})"));
    }

    let token: TokenResponse = response.json().context("could not read Google's response")?;
    let refresh_token = token.refresh_token.ok_or_else(|| {
        anyhow!(
            "Google did not return a refresh token. Revoke Hearsay's access in your \
             Google account and connect again — Google only issues one on first consent."
        )
    })?;

    Ok(Tokens {
        refresh_token,
        access_token: Some(token.access_token),
        expires_at: token
            .expires_in
            .map(|seconds| Utc::now() + ChronoDuration::seconds(seconds - 60)),
        account: None,
    })
}

/// The page Google's redirect lands on.
///
/// Self-contained on purpose: it is served from a loopback port with no network
/// available to it, so every style is inline and every typeface is one already on the
/// machine. It is also the only part of Hearsay a browser ever renders, so it is set to
/// match the app rather than looking like a debug response.
fn page(
    headline: &str,
    detail: &str,
    foot: &str,
    ok: bool,
) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    tiny_http::Response::from_string(page_html(headline, detail, foot, ok)).with_header(
        tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..])
            .expect("a literal header is always valid"),
    )
}

pub(crate) fn page_html(headline: &str, detail: &str, foot: &str, ok: bool) -> String {
    // The app's palette, inline — this page cannot reach the stylesheet.
    let accent = if ok { "#3C507D" } else { "#9B4A3F" };
    let mark = if ok { "&#10003;" } else { "&#33;" };

    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Hearsay</title>
<style>
  :root {{ color-scheme: light; }}
  * {{ box-sizing: border-box; }}
  body {{
    margin: 0; min-height: 100vh;
    display: grid; place-items: center; padding: 8vh 24px;
    background: #F5F0E9; color: #112250;
    font-family: "Avenir Next", Avenir, -apple-system, BlinkMacSystemFont, sans-serif;
    -webkit-font-smoothing: antialiased;
  }}
  .card {{
    background: #FFFFFF; border: 1px solid #D9CBC2; border-radius: 14px;
    padding: 52px 56px; max-width: 560px; width: 100%; text-align: center;
  }}
  .mark {{
    width: 46px; height: 46px; margin: 0 auto 26px;
    border-radius: 50%; border: 1.5px solid {accent}; color: {accent};
    display: grid; place-items: center; font-size: 21px; line-height: 1;
  }}
  h1 {{
    font-family: ui-serif, "New York", "Iowan Old Style", Charter, Palatino, Georgia, serif;
    font-weight: 500; font-size: 40px; line-height: 1.15;
    letter-spacing: -0.018em; margin: 0 0 14px; text-wrap: balance;
  }}
  p {{ font-size: 17px; line-height: 1.55; margin: 0; color: #3C507D; text-wrap: pretty; }}
  .rule {{ height: 1px; background: #D9CBC2; margin: 32px 0 22px; border: 0; }}
  .foot {{ font-size: 13.5px; color: #3C507D; margin: 0; text-wrap: pretty; }}
  .foot strong {{ color: #112250; font-weight: 500; }}
</style></head>
<body><main class="card">
  <div class="mark">{mark}</div>
  <h1>{headline}</h1>
  <p>{detail}</p>
  <hr class="rule">
  <p class="foot">{foot}</p>
</main></body></html>"#
    )
}

// -- small helpers -----------------------------------------------------------------

/// A URL-safe random token, for the PKCE verifier and the state parameter.
///
/// Seeded from the OS clock and the address of a fresh allocation. Not a CSPRNG, but
/// these values only need to be unguessable to a local page racing a loopback redirect
/// within a three-minute window, and pulling in a full RNG for that would be more
/// dependency than the job needs.
fn random_token() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let boxed = Box::new(0u8);
    let address = &*boxed as *const u8 as usize;

    let mut state = now as u64 ^ (address as u64).rotate_left(17) ^ std::process::id() as u64;
    let mut bytes = [0u8; 32];
    for byte in bytes.iter_mut() {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *byte = (state >> 33) as u8;
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn code_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

fn query_params(url: &str) -> Vec<(String, String)> {
    let Some(query) = url.split_once('?').map(|(_, query)| query) else {
        return Vec::new();
    };
    query
        .split('&')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            Some((
                urlencoding::decode(key).ok()?.into_owned(),
                urlencoding::decode(value).ok()?.into_owned(),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pkce_challenge_is_the_url_safe_sha256_of_the_verifier() {
        // The worked example from RFC 7636 appendix B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            code_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_tokens_differ_between_calls() {
        assert_ne!(random_token(), random_token());
    }

    #[test]
    fn query_parameters_are_decoded() {
        let params = query_params("/?code=4%2F0Ab&state=xy%20z");
        assert_eq!(params[0], ("code".to_string(), "4/0Ab".to_string()));
        assert_eq!(params[1], ("state".to_string(), "xy z".to_string()));
    }

    /// Tokens stored before the account field existed must still read back, or every
    /// existing calendar connection would break on upgrade.
    #[test]
    fn tokens_stored_without_an_account_still_read() {
        let stored = r#"{"refresh_token":"r","access_token":"a","expires_at":null}"#;
        let tokens: Tokens = serde_json::from_str(stored).expect("old tokens read");
        assert_eq!(tokens.refresh_token, "r");
        assert_eq!(tokens.account, None);
    }

    #[test]
    fn the_landing_page_carries_its_grant_s_own_promise() {
        let html = page_html("Connected", "Close this tab.", "Only files Hearsay made.", true);
        assert!(html.contains("Only files Hearsay made."));
        assert!(html.contains("Connected"));
    }
}
