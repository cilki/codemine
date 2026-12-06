//! The one way the runner makes an HTTP request of its own. Both callers
//! (the Gitea API, which `tea` has no generic subcommand for, and
//! CLIProxyAPI's management API) send a secret in a header, so the request is
//! built with a typed client rather than assembled as text for a child
//! process: a `HeaderValue` cannot be anything but a header value, and a
//! `Url` cannot be read as an option.

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use reqwest::blocking::Client;
use reqwest::header::HeaderValue;

/// GET `url`, optionally with one header, and return the HTTP status and the
/// body. `Err` means no HTTP conversation happened at all — an error response
/// is a status, not an error, so callers can tell "the forge said 404" from
/// "the forge never answered".
pub fn get(url: &str, header: Option<(&str, &str)>, timeout_secs: u64) -> Result<(u16, String)> {
    send(reqwest::Method::GET, url, header, None, timeout_secs)
}

/// Send `method` to `url`, with `body` as its JSON payload if there is one,
/// the same way [`get`] asks: an error status is a status.
pub fn send(
    method: reqwest::Method,
    url: &str,
    header: Option<(&str, &str)>,
    body: Option<&serde_json::Value>,
    timeout_secs: u64,
) -> Result<(u16, String)> {
    let mut request = client()?
        .request(method.clone(), url)
        .timeout(Duration::from_secs(timeout_secs));
    if let Some((name, value)) = header {
        request = request.header(name, secret(name, value)?);
    }
    if let Some(body) = body {
        request = request
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
    }
    let response = request
        .send()
        .with_context(|| format!("failed to {method} {url}"))?;
    let status = response.status().as_u16();
    // Read as bytes rather than as text: both bodies are JSON, which is
    // UTF-8 by definition, so there is no charset to negotiate and a body
    // that isn't JSON at all is the caller's error to report.
    let body = response
        .bytes()
        .with_context(|| format!("failed to read the answer to {url}"))?;
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

/// Percent-encode text the runner didn't choose — a repository path, a
/// branch name, a credential — for one place in a URL. Everything outside
/// the unreserved set goes, `/` included unless `keep_slashes`, which is more
/// than any one spot strictly reserves: the point is that whatever reads the
/// URL decodes it back to exactly the bytes it was given, so what the value
/// may contain stops being a question anyone has to answer.
pub fn encode(value: &str, keep_slashes: bool) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            b'/' if keep_slashes => out.push('/'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The shared client. Built once: a blocking client owns a connection pool
/// and the thread the runtime lives on, and the proxy probe runs on the
/// event stream's tick.
fn client() -> Result<&'static Client> {
    static CLIENT: OnceLock<std::result::Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            // reqwest is built without a rustls provider (see `Cargo.toml`),
            // so one has to be in place before the first handshake. An `Err`
            // here only means something else installed one first, which is
            // just as good. aws-lc-rs rather than ring: rustls deprecated
            // ring's provider in 0.23.48 for lacking post-quantum key
            // exchange, and aws-lc-sys now builds with the plain C compiler
            // `rusqlite = ["bundled"]` already needs, no cmake.
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
            let builder = Client::builder()
                // No redirect following, which is also curl's default and
                // what the previous implementation therefore did. Both
                // callers address an API they configured; a 3xx from one is
                // a misconfiguration to report, not a hop to take with the
                // secret header still attached.
                .redirect(reqwest::redirect::Policy::none());
            // The platform verifier refuses to build on a host with no CA
            // bundle, even for a client that never speaks TLS. Tests only
            // talk plain HTTP to a loopback listener, so they need no roots
            // and shouldn't depend on whether the host has any.
            #[cfg(test)]
            let builder = builder.tls_certs_only([]);
            builder
                .build()
                // reqwest's own message is only "builder error"; the reason
                // (no CA certificates, a malformed proxy variable) is in the
                // source chain, which `{:#}` spells out.
                .map_err(|err| format!("{:#}", anyhow::Error::from(err)))
        })
        .as_ref()
        .map_err(|err| anyhow!("failed to build the http client: {err}"))
}

/// One header value holding a secret the runner was handed — a forge token,
/// the proxy's management key.
///
/// It is untrusted text: it arrives over the settings API as arbitrary JSON,
/// or straight out of a hand-edited `config.json`, which `SettingsStore::load`
/// deserializes without going through the UI's validation at all. `HeaderValue`
/// is what makes that safe to send: it accepts only visible ASCII plus tab, so
/// a newline or a NUL is refused here instead of becoming part of the request.
fn secret(name: &str, value: &str) -> Result<HeaderValue> {
    let mut value = HeaderValue::from_str(value)
        .with_context(|| format!("the {name} value is not a usable header value"))?;
    // Keeps the secret out of `Debug` output and out of any header the client
    // would otherwise carry across a redirect.
    value.set_sensitive(true);
    Ok(value)
}

#[cfg(test)]
mod tests {
    #[test]
    fn encoding_keeps_only_unreserved_bytes() {
        assert_eq!(super::encode("fix/a b", true), "fix/a%20b");
        assert_eq!(super::encode("fix/a b", false), "fix%2Fa%20b");
        assert_eq!(super::encode("v1.2_x-y~z", false), "v1.2_x-y~z");
        assert_eq!(super::encode("a#b?c", true), "a%23b%3Fc");
    }
}
