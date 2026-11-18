//! Content-Security-Policy for a panel, built by the shell from the domains the core approved.
//!
//! The core already limits `PanelContent.csp` to the plugin's approved network and renders a
//! header (`csp_header`); the shell does not trust that string. It validates every source again
//! and builds the policy itself, so a bad or compromised core answer cannot widen what a panel
//! reaches. Rules follow MCP Apps (2026-01-26): restrictive defaults, declared domains added to
//! the matching directives only.

use driver_proto::gateway::PanelCsp;

/// Hosts of the shell's own pages (`https://drv.<host>/`): never valid as a panel source, or a
/// panel could load the host page or another panel's proxy.
pub const OWN_HOST_PREFIX: &str = "drv.";

/// The policy plus what was dropped and why (logged).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    pub header: String,
    pub dropped: Vec<(String, &'static str)>,
}

/// Why a declared source is not used, or `None` if it is fine.
pub fn reject_reason(source: &str) -> Option<&'static str> {
    let s = source.trim();
    if s.is_empty() {
        return Some("empty");
    }
    if !s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '*' | ':' | '/' | '_')) {
        return Some("characters not allowed in a CSP source");
    }
    let Some((scheme, rest)) = s.split_once("://") else {
        return Some("needs a scheme (https:// or wss://)");
    };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "https" | "wss") {
        return Some("only https and wss sources");
    }
    let host = rest.split('/').next().unwrap_or("");
    let host = host.rsplit_once(':').map_or(host, |(h, port)| if port.chars().all(|c| c.is_ascii_digit() || c == '*') { h } else { host });
    let bare = host.strip_prefix("*.").unwrap_or(host);
    if bare.is_empty() || bare.contains('*') {
        return Some("wildcards only as a leading *.");
    }
    if !bare.contains('.') {
        return Some("needs a full domain");
    }
    if host.to_ascii_lowercase().starts_with(OWN_HOST_PREFIX) || bare.to_ascii_lowercase().starts_with(OWN_HOST_PREFIX) {
        return Some("the shell's own origins");
    }
    None
}

fn sources(list: &[String], dropped: &mut Vec<(String, &'static str)>) -> String {
    let mut out = String::new();
    for d in list {
        match reject_reason(d) {
            None => {
                if !out.split(' ').any(|x| x == d.trim()) {
                    out.push(' ');
                    out.push_str(d.trim());
                }
            }
            Some(why) => dropped.push((d.clone(), why)),
        }
    }
    out
}

/// The policy for a panel's document (the proxy page, which the panel's own document inherits).
pub fn policy(c: &PanelCsp) -> Policy {
    let mut dropped = Vec::new();
    let res = sources(&c.resource_domains, &mut dropped);
    let connect = sources(&c.connect_domains, &mut dropped);
    let frame = sources(&c.frame_domains, &mut dropped);
    let base = sources(&c.base_uri_domains, &mut dropped);
    let or = |s: String, default: &str| if s.is_empty() { format!(" {default}") } else { s };
    let header = format!(
        "default-src 'none'; \
         script-src 'self' 'unsafe-inline'{res}; \
         style-src 'self' 'unsafe-inline'{res}; \
         img-src 'self' data: blob:{res}; \
         font-src 'self' data:{res}; \
         media-src 'self' data: blob:{res}; \
         connect-src{connect}; \
         frame-src{frame}; \
         base-uri{base}; \
         object-src 'none'; \
         form-action 'none'",
        connect = or(connect, "'none'"),
        frame = or(frame, "'none'"),
        base = or(base, "'self'"),
    );
    Policy { header, dropped }
}

/// The host page: inline script and style only, one frame (the proxy origin), no network.
pub fn host_policy(proxy_origin: &str) -> String {
    format!(
        "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; frame-src {proxy_origin}; \
         connect-src 'none'; img-src 'none'; base-uri 'none'; form-action 'none'; object-src 'none'"
    )
}

/// Our policy plus the core's rendered header, sent as two policies (`a, b`): the browser
/// enforces both, so the result is never wider than either. The core header only ever narrows;
/// reporting directives and anything with control or non-ASCII characters are dropped from it
/// (it is not trusted to be well formed).
pub fn merged(ours: &str, core: &str) -> String {
    let mut policies = Vec::new();
    for p in core.split(',') {
        let directives: Vec<&str> = p
            .split(';')
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .filter(|d| d.chars().all(|c| c.is_ascii() && !c.is_ascii_control()))
            .filter(|d| {
                let name = d.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
                name != "report-uri" && name != "report-to"
            })
            .collect();
        if !directives.is_empty() {
            policies.push(directives.join("; "));
        }
    }
    if policies.is_empty() { ours.to_string() } else { format!("{ours}, {}", policies.join(", ")) }
}

/// The directive's sources (`connect-src a b` -> `["a", "b"]`), for tests and the log.
pub fn directive<'a>(header: &'a str, name: &str) -> Option<Vec<&'a str>> {
    header.split(';').map(str::trim).find_map(|d| {
        let mut parts = d.split_whitespace();
        (parts.next() == Some(name)).then(|| parts.collect())
    })
}

/// Whether a URL's origin is allowed by a list of CSP host sources (https/wss, optional `*.`).
/// Mirrors what the browser does for the subset of source syntax `reject_reason` admits; used to
/// state in tests and the log which requests a policy lets through.
pub fn allows(sources: &[&str], url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.split(':').next().unwrap_or("").to_ascii_lowercase();
    sources.iter().any(|s| {
        let Some((ss, sr)) = s.split_once("://") else { return false };
        let sh = sr.split('/').next().unwrap_or("");
        let sh = sh.split(':').next().unwrap_or("").to_ascii_lowercase();
        let scheme_ok = ss.eq_ignore_ascii_case(scheme) || (ss.eq_ignore_ascii_case("https") && scheme.eq_ignore_ascii_case("wss"));
        let host_ok = match sh.strip_prefix("*.") {
            Some(base) => host.ends_with(&format!(".{base}")),
            None => sh == host,
        };
        scheme_ok && host_ok
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn csp(connect: &[&str]) -> PanelCsp {
        PanelCsp { connect_domains: connect.iter().map(|s| s.to_string()).collect(), ..Default::default() }
    }

    #[test]
    fn defaults_are_restrictive() {
        let p = policy(&PanelCsp::default());
        assert!(p.dropped.is_empty());
        assert_eq!(directive(&p.header, "default-src"), Some(vec!["'none'"]));
        assert_eq!(directive(&p.header, "connect-src"), Some(vec!["'none'"]));
        assert_eq!(directive(&p.header, "frame-src"), Some(vec!["'none'"]));
        assert_eq!(directive(&p.header, "base-uri"), Some(vec!["'self'"]));
        assert_eq!(directive(&p.header, "object-src"), Some(vec!["'none'"]));
        assert_eq!(directive(&p.header, "script-src"), Some(vec!["'self'", "'unsafe-inline'"]));
    }

    #[test]
    fn declared_domain_is_reachable_and_undeclared_is_not() {
        let p = policy(&csp(&["https://example.com"]));
        let connect = directive(&p.header, "connect-src").unwrap();
        assert_eq!(connect, vec!["https://example.com"]);
        assert!(allows(&connect, "https://example.com/"));
        assert!(allows(&connect, "https://example.com/api?q=1"));
        assert!(!allows(&connect, "https://example.org/"));
        assert!(!allows(&connect, "https://evil.example.com/"));
        assert!(!allows(&connect, "http://example.com/"));
        assert!(!allows(&connect, "file:///C:/Windows/win.ini"));
        assert!(!allows(&connect, "https://drv.host/host.html"));
        // Only connect-src widens: no frames, scripts or images from it.
        assert_eq!(directive(&p.header, "frame-src"), Some(vec!["'none'"]));
        assert_eq!(directive(&p.header, "script-src"), Some(vec!["'self'", "'unsafe-inline'"]));
    }

    #[test]
    fn wildcard_subdomains() {
        let p = policy(&csp(&["https://*.tiles.example.net"]));
        let connect = directive(&p.header, "connect-src").unwrap();
        assert!(allows(&connect, "https://a.tiles.example.net/x"));
        assert!(!allows(&connect, "https://tiles.example.net.evil.com/x"));
    }

    #[test]
    fn unsafe_sources_are_dropped() {
        let bad = [
            "*",
            "https://*",
            "'unsafe-eval'",
            "https://a.com; script-src *",
            "https://a.com 'unsafe-eval'",
            "http://plain.example.com",
            "data:",
            "blob:",
            "https://drv.host",
            "https://drv.p-other",
            "https://localhost",
            "javascript:alert(1)",
            "https://a*.example.com",
        ];
        let p = policy(&csp(&bad));
        assert_eq!(p.dropped.len(), bad.len(), "{:?}", p.dropped);
        assert_eq!(directive(&p.header, "connect-src"), Some(vec!["'none'"]));
        assert!(!p.header.contains("unsafe-eval"));
    }

    #[test]
    fn resource_domains_go_to_resource_directives_only() {
        let p = policy(&PanelCsp { resource_domains: vec!["https://cdn.example.com".into()], ..Default::default() });
        for d in ["script-src", "style-src", "img-src", "font-src", "media-src"] {
            assert!(directive(&p.header, d).unwrap().contains(&"https://cdn.example.com"), "{d}");
        }
        assert_eq!(directive(&p.header, "connect-src"), Some(vec!["'none'"]));
    }

    #[test]
    fn core_header_is_added_as_a_second_policy() {
        let ours = policy(&csp(&["https://example.com"])).header;
        assert_eq!(merged(&ours, ""), ours);
        assert_eq!(merged(&ours, " ; , "), ours);
        let m = merged(&ours, "default-src 'none'; connect-src https://example.com; report-uri https://collect.example.org");
        assert!(m.starts_with(&format!("{ours}, ")), "{m}");
        assert!(m.ends_with("default-src 'none'; connect-src https://example.com"), "{m}");
        assert!(!m.contains("report-uri"));
        // A header with odd characters loses those directives, never our policy.
        let m = merged(&ours, "connect-src https://a.example\r\nX-Evil: 1; font-src https://ü.example; img-src 'self'");
        assert!(m.ends_with(", img-src 'self'"), "{m}");
        assert!(!m.contains('\n') && !m.contains("X-Evil") && !m.contains('ü'));
        // A second policy can only narrow: ours still has its own connect-src.
        assert_eq!(directive(&m, "connect-src"), Some(vec!["https://example.com"]));
    }

    #[test]
    fn host_page_policy() {
        let h = host_policy("https://drv.p-bridge-test");
        assert_eq!(directive(&h, "frame-src"), Some(vec!["https://drv.p-bridge-test"]));
        assert_eq!(directive(&h, "connect-src"), Some(vec!["'none'"]));
    }
}
