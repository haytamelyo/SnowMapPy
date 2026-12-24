//! The web requests of this crate, all through one agent: connections are kept and used again,
//! and go out the way this computer is set to use.
use std::sync::{Arc, OnceLock};

/// Connections kept open between requests: as many as `rest` has in flight at most.
const KEPT: usize = 24;

/// A POST request. A test server on this computer is asked directly.
pub(crate) fn post(url: &str) -> ureq::Request {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    if url.starts_with("http://127.0.0.1:") { ureq::post(url) } else { AGENT.get_or_init(agent).post(url) }
}

fn agent() -> ureq::Agent {
    // the usual certificates and those this computer trusts: the networks of some institutions
    // open every connection and sign it again with a certificate of their own
    let mut roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    #[allow(deprecated)] // for its lack of post-quantum keys; ureq is built with it, and nothing else then needs a C compiler
    let ring = rustls::crypto::ring::default_provider();
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(ring))
        .with_safe_default_protocol_versions()
        .expect("ring has every usual version")
        .with_root_certificates(roots)
        .with_no_client_auth();
    let agent = ureq::AgentBuilder::new().tls_config(Arc::new(tls)).max_idle_connections(KEPT).max_idle_connections_per_host(KEPT);
    // a proxy named in the environment (HTTPS_PROXY), else the one set in Windows
    let named = ["ALL_PROXY", "HTTPS_PROXY", "HTTP_PROXY", "all_proxy", "https_proxy", "http_proxy"].iter().any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()));
    match system_proxy().filter(|_| !named).and_then(|proxy| ureq::Proxy::new(proxy).ok()) {
        Some(proxy) => agent.proxy(proxy).build(),
        None => agent.try_proxy_from_env(true).build(),
    }
}

/// The proxy of Windows' network settings, "Use a proxy server".
// shortcut: a setup script (PAC) is not read; such a network needs HTTPS_PROXY
#[cfg(windows)]
fn system_proxy() -> Option<String> {
    let key = windows_registry::CURRENT_USER.open(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings").ok()?;
    let on = key.get_u32("ProxyEnable").ok()? == 1;
    on.then(|| key.get_string("ProxyServer").ok()).flatten().and_then(|setting| for_https(&setting))
}
#[cfg(not(windows))]
fn system_proxy() -> Option<String> {
    None
}

/// The proxy for https addresses in Windows' setting: `host:port` for every address, or one for
/// each kind, as `http=host:port;https=host:port`.
#[cfg(any(windows, test))]
fn for_https(setting: &str) -> Option<String> {
    let proxy = if setting.contains('=') { setting.split(';').find_map(|part| part.trim().strip_prefix("https="))? } else { setting };
    Some(proxy.trim().to_owned()).filter(|proxy| !proxy.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_proxy_of_the_windows_setting() {
        assert_eq!(for_https("proxy.example.org:8080").as_deref(), Some("proxy.example.org:8080"));
        assert_eq!(for_https("http=a.example.org:80;https=b.example.org:8443;ftp=c:21").as_deref(), Some("b.example.org:8443"));
        assert_eq!(for_https("http=a.example.org:80"), None);
        assert_eq!(for_https(""), None);
    }

    /// Asks Google itself, with nothing of anyone's: run by hand, with HTTPS_PROXY too.
    #[test]
    #[ignore = "needs an internet connection"]
    fn google_is_reached_twice_on_one_agent() {
        for _ in 0..2 {
            match post("https://oauth2.googleapis.com/token").send_form(&[("grant_type", "refresh_token")]) {
                // read to its end: the connection is then used again
                Err(ureq::Error::Status(400 | 401, r)) => assert!(r.into_string().unwrap().contains("error")),
                other => panic!("{other:?}"),
            }
        }
    }
}
