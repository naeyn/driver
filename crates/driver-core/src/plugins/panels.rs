//! Panels: `ui://` HTML resources of active plugins (MCP Apps), rendered by the shell.
//!
//! Every `panel.*` method is user-only and reaches one plugin only: the one named in
//! the params. A panel's CSP domains are limited to the plugin's approved
//! `capabilities.network`. Text a panel offers (`panel.message`) becomes a
//! `session.draft` for the shell's message field; it is never sent to an agent.

use std::sync::Arc;
use std::time::Instant;

use driver_proto::methods::{
    Empty, PanelCallToolParams, PanelMessageParams, PanelReadResourceParams,
};
use driver_proto::notifications::{SessionDraft, SessionDraftParams};
use driver_proto::{
    ErrorCode, EventData, PanelContent, PanelCsp, PanelInfo, PluginState, PluginTool, SessionId,
    ToolOp,
};
use serde_json::{json, Value};

use super::{load_approvals, mcp, plugin_tool};
use crate::app::{App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::gateway::est_tokens;

/// MIME type of MCP Apps views.
pub const APP_MIME: &str = mcp::APP_MIME;
/// Longest text a panel may offer as a draft.
pub const MAX_DRAFT_CHARS: usize = 20_000;

fn not_active(plugin: &str) -> CoreError {
    CoreError::new(
        ErrorCode::PluginNotActive,
        format!("plugin {plugin} is not running"),
    )
}

fn server(p: &ProjectCtx, plugin: &str) -> CoreResult<Arc<mcp::Server>> {
    if p.plugins.info(plugin).is_none() {
        return Err(CoreError::not_found(format!("plugin {plugin}")));
    }
    p.plugins.server(plugin).ok_or_else(|| not_active(plugin))
}

#[allow(clippy::too_many_arguments)]
fn record(
    app: &App,
    p: &ProjectCtx,
    session: Option<&SessionId>,
    op: ToolOp,
    tool: &str,
    plugin: &str,
    input: &str,
    output: &str,
    is_error: bool,
    started: Instant,
) {
    app.record(
        p,
        session,
        EventData::ToolUsage {
            op,
            tool: tool.to_string(),
            source: format!("plugin:{plugin}"),
            input_bytes: input.len() as u64,
            est_input_tokens: est_tokens(input),
            output_bytes: output.len() as u64,
            est_output_tokens: est_tokens(output),
            is_error,
            duration_ms: Some(started.elapsed().as_millis() as u64),
            spilled: None,
            full_bytes: None,
        },
    );
}

/// `panel.list`: declared panels (`plugin.toml`) and the `ui://` app resources the
/// running servers list.
pub fn list(p: &ProjectCtx) -> Vec<PanelInfo> {
    let mut out = Vec::new();
    for info in p.plugins.infos() {
        let available = info.state == PluginState::Active;
        let mut seen = Vec::new();
        if let Some(m) = &info.manifest {
            for d in &m.panels {
                seen.push(d.uri.clone());
                out.push(PanelInfo {
                    project_id: p.id.clone(),
                    plugin: info.name.clone(),
                    id: d.id.clone(),
                    title: d.title.clone(),
                    uri: d.uri.clone(),
                    available,
                });
            }
        }
        if !available {
            continue;
        }
        for r in p.plugins.resources(&info.name) {
            let Some(uri) = r.get("uri").and_then(Value::as_str) else {
                continue;
            };
            let mime = r.get("mimeType").and_then(Value::as_str).unwrap_or("");
            if !uri.starts_with("ui://") || !mime.starts_with("text/html") || seen.iter().any(|u| u == uri) {
                continue;
            }
            seen.push(uri.to_string());
            let name = r.get("name").and_then(Value::as_str).unwrap_or(uri);
            out.push(PanelInfo {
                project_id: p.id.clone(),
                plugin: info.name.clone(),
                id: name.to_string(),
                title: r
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(name)
                    .to_string(),
                uri: uri.to_string(),
                available,
            });
        }
    }
    out
}

/// Host part of a CSP source (`https://a.b:443/x` -> `a.b`).
fn host_of(d: &str) -> String {
    let d = d.trim().to_ascii_lowercase();
    let d = d.split("://").last().unwrap_or("").to_string();
    let d = d.split('/').next().unwrap_or("");
    d.split(':').next().unwrap_or("").to_string()
}

/// Whether a domain is covered by an approved network entry (`host` or `*.host`).
pub fn domain_allowed(domain: &str, approved: &[String]) -> bool {
    let h = host_of(domain);
    if h.is_empty() {
        return false;
    }
    approved.iter().any(|a| {
        let a = host_of(a);
        if let Some(base) = a.strip_prefix("*.") {
            h == base || h.ends_with(&format!(".{base}"))
        } else if let Some(base) = h.strip_prefix("*.") {
            // The panel asks for a wildcard: only an equal wildcard covers it.
            a == format!("*.{base}")
        } else {
            a == h
        }
    })
}

/// CSP-safe source: no spaces, quotes or `;`.
fn safe_source(d: &str) -> bool {
    !d.is_empty()
        && d
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '*' | ':' | '/' | '_'))
}

fn domains(meta: &Value, key: &str, approved: &[String]) -> Vec<String> {
    meta.pointer(&format!("/ui/csp/{key}"))
        .and_then(Value::as_array)
        .map(|v| {
            v.iter()
                .filter_map(Value::as_str)
                .filter(|d| safe_source(d) && domain_allowed(d, approved))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The panel's CSP, limited to the approved network.
pub fn csp_of(meta: &Value, approved: &[String]) -> PanelCsp {
    PanelCsp {
        connect_domains: domains(meta, "connectDomains", approved),
        resource_domains: domains(meta, "resourceDomains", approved),
        frame_domains: domains(meta, "frameDomains", approved),
        base_uri_domains: domains(meta, "baseUriDomains", approved),
    }
}

/// The `Content-Security-Policy` value for a panel (MCP Apps defaults plus the allowed
/// domains).
pub fn csp_header(c: &PanelCsp) -> String {
    let join = |v: &[String]| {
        v.iter()
            .map(|d| format!(" {d}"))
            .collect::<String>()
    };
    let res = join(&c.resource_domains);
    let connect = if c.connect_domains.is_empty() {
        " 'none'".to_string()
    } else {
        join(&c.connect_domains)
    };
    let frame = if c.frame_domains.is_empty() {
        " 'none'".to_string()
    } else {
        join(&c.frame_domains)
    };
    let base = if c.base_uri_domains.is_empty() {
        " 'self'".to_string()
    } else {
        join(&c.base_uri_domains)
    };
    format!(
        "default-src 'none'; script-src 'self' 'unsafe-inline'{res}; style-src 'self' 'unsafe-inline'{res}; img-src 'self' data:{res}; font-src 'self' data:{res}; media-src 'self' data:{res}; connect-src{connect}; frame-src{frame}; base-uri{base}; object-src 'none'"
    )
}

/// Standard base64 (with or without padding).
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a' + 26) as u32,
            b'0'..=b'9' => (c - b'0' + 52) as u32,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        })
    }
    let bytes: Vec<u8> = s
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= val(c)? << (18 - 6 * i);
        }
        match chunk.len() {
            4 => out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8]),
            3 => out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8]),
            2 => out.push((n >> 16) as u8),
            _ => return None,
        }
    }
    Some(out)
}

fn approved_network(app: &App, p: &ProjectCtx, plugin: &str) -> Vec<String> {
    load_approvals(app, p)
        .plugins
        .get(plugin)
        .map(|a| a.capabilities.network.clone())
        .unwrap_or_default()
}

/// `panel.fetch`: a panel's HTML with its CSP.
pub async fn fetch(app: &Arc<App>, p: &Arc<ProjectCtx>, plugin: &str, uri: &str) -> CoreResult<PanelContent> {
    if !uri.starts_with("ui://") {
        return Err(CoreError::invalid_params("panels are ui:// resources"));
    }
    let srv = server(p, plugin)?;
    let started = Instant::now();
    let r = srv.read_resource(uri).await.map_err(|e| {
        CoreError::new(ErrorCode::PluginCallFailed, format!("plugin {plugin}: {e}"))
    })?;
    let item = r
        .get("contents")
        .and_then(Value::as_array)
        .and_then(|v| v.iter().find(|c| c.get("uri").and_then(Value::as_str) == Some(uri)).or(v.first()))
        .cloned()
        .ok_or_else(|| {
            CoreError::new(
                ErrorCode::PluginCallFailed,
                format!("plugin {plugin} returned no content for {uri}"),
            )
        })?;
    let html = if let Some(t) = item.get("text").and_then(Value::as_str) {
        t.to_string()
    } else if let Some(b) = item.get("blob").and_then(Value::as_str) {
        let bytes = base64_decode(b).ok_or_else(|| {
            CoreError::new(ErrorCode::PluginCallFailed, format!("{uri}: invalid base64"))
        })?;
        String::from_utf8_lossy(&bytes).to_string()
    } else {
        return Err(CoreError::new(
            ErrorCode::PluginCallFailed,
            format!("{uri} has neither text nor blob"),
        ));
    };
    // `_meta` of the content, else of the resource listing.
    let meta = item
        .get("_meta")
        .cloned()
        .filter(|m| m.get("ui").is_some())
        .or_else(|| {
            p.plugins
                .resources(plugin)
                .into_iter()
                .find(|r| r.get("uri").and_then(Value::as_str) == Some(uri))
                .and_then(|r| r.get("_meta").cloned())
        })
        .unwrap_or(Value::Null);
    let approved = approved_network(app, p, plugin);
    let csp = csp_of(&meta, &approved);
    let header = csp_header(&csp);
    record(
        app,
        p,
        None,
        ToolOp::PanelRead,
        uri,
        plugin,
        "",
        &html,
        false,
        started,
    );
    Ok(PanelContent {
        project_id: p.id.clone(),
        plugin: plugin.to_string(),
        uri: uri.to_string(),
        mime_type: item
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or(APP_MIME)
            .to_string(),
        html,
        csp,
        csp_header: header,
        permissions: meta.pointer("/ui/permissions").cloned().unwrap_or(Value::Null),
        prefers_border: meta.pointer("/ui/prefersBorder").and_then(Value::as_bool),
        meta,
    })
}

fn session_of(app: &App, p: &ProjectCtx, sid: Option<&SessionId>) -> CoreResult<Option<SessionId>> {
    match sid {
        None => Ok(None),
        Some(id) => {
            let s = app.session(id)?;
            if s.project.id != p.id {
                return Err(CoreError::invalid_params(format!(
                    "session {id} is not in project {}",
                    p.id
                )));
            }
            Ok(Some(id.clone()))
        }
    }
}

/// `panel.call_tool`: a panel calls a tool of its own plugin. Tools hidden from apps
/// (`_meta.ui.visibility` without `app`) are refused.
pub async fn call_tool(app: &Arc<App>, p: &Arc<ProjectCtx>, params: PanelCallToolParams) -> CoreResult<Value> {
    let plugin = params.plugin.as_str();
    let sid = session_of(app, p, params.session_id.as_ref())?;
    let srv = server(p, plugin)?;
    let raw_tools = {
        let g = p.plugins.slots.lock().unwrap();
        g.get(plugin).map(|s| s.raw_tools.clone()).unwrap_or_default()
    };
    let tool = app_tool(&raw_tools, plugin, &params.name)?;
    let args = if params.arguments.is_null() {
        json!({})
    } else {
        params.arguments
    };
    let started = Instant::now();
    let r = srv.call_tool(&tool.name, args.clone()).await;
    let (out, is_error) = match &r {
        Ok(v) => (
            v.to_string(),
            v.get("isError").and_then(Value::as_bool).unwrap_or(false),
        ),
        Err(e) => (e.to_string(), true),
    };
    record(
        app,
        p,
        sid.as_ref(),
        ToolOp::PanelCall,
        &format!("plugin.{plugin}.{}", tool.name),
        plugin,
        &args.to_string(),
        &out,
        is_error,
        started,
    );
    r.map_err(|e| CoreError::new(ErrorCode::PluginCallFailed, format!("plugin {plugin}: {e}")))
}

/// The app-visible tool `name` among one plugin's listed tools. Panels reach only their
/// own plugin's tools (a qualified name such as `plugin.other.x` matches nothing) and
/// never model-only ones (`Forbidden`).
pub fn app_tool(raw_tools: &[Value], plugin: &str, name: &str) -> CoreResult<PluginTool> {
    let tool = raw_tools
        .iter()
        .find(|t| t.get("name").and_then(Value::as_str) == Some(name))
        .and_then(plugin_tool)
        .ok_or_else(|| CoreError::not_found(format!("tool {name} of plugin {plugin}")))?;
    if !tool.app_visible {
        return Err(CoreError::forbidden(format!(
            "tool {name} of plugin {plugin} is not visible to panels"
        )));
    }
    Ok(tool)
}

/// A panel may read only what its own plugin offers: the resources its server lists,
/// its declared panels and the views of its app-visible tools.
pub fn resource_allowed(uri: &str, own: &[String]) -> bool {
    !uri.is_empty() && own.iter().any(|u| u == uri)
}

/// `panel.read_resource`: a panel reads a resource of its own plugin (one the plugin
/// lists or declares; anything else is `Forbidden`).
pub async fn read_resource(app: &Arc<App>, p: &Arc<ProjectCtx>, params: PanelReadResourceParams) -> CoreResult<Value> {
    let plugin = params.plugin.as_str();
    let srv = server(p, plugin)?;
    let allowed = {
        let mut uris: Vec<String> = Vec::new();
        if let Some(m) = p.plugins.info(plugin).and_then(|i| i.manifest) {
            uris.extend(m.panels.into_iter().map(|d| d.uri));
        }
        let g = p.plugins.slots.lock().unwrap();
        if let Some(s) = g.get(plugin) {
            uris.extend(s.raw_tools.iter().filter_map(plugin_tool).filter(|t| t.app_visible).filter_map(|t| t.resource_uri));
            uris.extend(s.resources.iter().filter_map(|r| r.get("uri").and_then(Value::as_str)).map(str::to_string));
        }
        resource_allowed(&params.uri, &uris)
    };
    if !allowed {
        return Err(CoreError::forbidden(format!(
            "{} is not a resource of plugin {plugin}",
            params.uri
        )));
    }
    let started = Instant::now();
    let r = srv.read_resource(&params.uri).await;
    let (out, is_error) = match &r {
        Ok(v) => (v.to_string(), false),
        Err(e) => (e.to_string(), true),
    };
    record(
        app,
        p,
        None,
        ToolOp::PanelRead,
        &params.uri,
        plugin,
        "",
        &out,
        is_error,
        started,
    );
    r.map_err(|e| CoreError::new(ErrorCode::PluginCallFailed, format!("plugin {plugin}: {e}")))
}

/// `panel.message`: text a panel offers for a session. Published as `session.draft`
/// (the shell puts it into the message field) and recorded; never sent to the agent.
pub fn message(app: &Arc<App>, p: &Arc<ProjectCtx>, params: PanelMessageParams) -> CoreResult<Empty> {
    if p.plugins.info(&params.plugin).is_none() {
        return Err(CoreError::not_found(format!("plugin {}", params.plugin)));
    }
    let text = params.text.trim();
    if text.is_empty() {
        return Err(CoreError::invalid_params("the text is empty"));
    }
    if text.chars().count() > MAX_DRAFT_CHARS {
        return Err(CoreError::invalid_params(format!(
            "the text is longer than {MAX_DRAFT_CHARS} characters"
        )));
    }
    let sid = session_of(app, p, params.session_id.as_ref())?;
    // The user sends the draft as their own message: it must not hide characters or run a
    // slash command, expand `$` or mention a file by itself.
    let text = &crate::untrusted::neutralize(text);
    app.record(
        p,
        sid.as_ref(),
        EventData::DraftOffered {
            plugin: params.plugin.clone(),
            panel: params.panel.clone(),
            text: text.to_string(),
        },
    );
    app.bus.publish::<SessionDraft>(
        Some(&p.id),
        sid.as_ref(),
        &SessionDraftParams {
            project_id: p.id.clone(),
            session_id: sid.clone(),
            plugin: params.plugin,
            panel: params.panel,
            text: text.to_string(),
        },
    );
    Ok(Empty {})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csp_is_limited_to_approved_domains() {
        let meta = json!({"ui": {"csp": {
            "connectDomains": ["https://api.example.com", "evil.org", "x.com; script-src *"],
            "resourceDomains": ["cdn.example.com"],
        }}});
        let approved = vec!["api.example.com".to_string(), "*.example.com".to_string()];
        let c = csp_of(&meta, &approved);
        assert_eq!(c.connect_domains, ["https://api.example.com"]);
        assert_eq!(c.resource_domains, ["cdn.example.com"]);
        let h = csp_header(&c);
        assert!(h.contains("connect-src https://api.example.com;"), "{h}");
        assert!(h.contains("script-src 'self' 'unsafe-inline' cdn.example.com;"), "{h}");
        assert!(!h.contains("evil"));
        // Nothing approved: no network at all.
        let none = csp_header(&csp_of(&meta, &[]));
        assert!(none.contains("connect-src 'none'") && none.contains("frame-src 'none'"));
        assert!(none.starts_with("default-src 'none'"));

        assert!(domain_allowed("a.b.example.com", &approved));
        assert!(!domain_allowed("example.com.evil.org", &approved));
        assert!(!domain_allowed("*.example.com", &["api.example.com".into()]));
    }

    #[test]
    fn panels_reach_only_their_own_app_visible_tools_and_resources() {
        let tools = vec![
            json!({"name": "hello", "inputSchema": {}}),
            json!({"name": "secret", "_meta": {"ui": {"visibility": ["model"]}}}),
            json!({"name": "view", "_meta": {"ui": {"visibility": ["app"], "resourceUri": "ui://hello/view.html"}}}),
        ];
        assert_eq!(app_tool(&tools, "hello", "hello").unwrap().name, "hello");
        assert_eq!(app_tool(&tools, "hello", "view").unwrap().name, "view");
        let e = app_tool(&tools, "hello", "secret").unwrap_err();
        assert_eq!(e.code(), Some(ErrorCode::Forbidden));
        for other in ["plugin.other.hello", "other.hello", "nope"] {
            let e = app_tool(&tools, "hello", other).unwrap_err();
            assert_eq!(e.code(), Some(ErrorCode::NotFound), "{other}");
        }
        let own = vec!["ui://hello/main.html".to_string(), "ui://hello/view.html".to_string()];
        assert!(resource_allowed("ui://hello/main.html", &own));
        assert!(!resource_allowed("ui://other/main.html", &own));
        assert!(!resource_allowed("file:///C:/Windows/win.ini", &own));
        assert!(!resource_allowed("", &own));
    }

    #[test]
    fn base64() {
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode("aGVsbG8").unwrap(), b"hello");
        assert_eq!(base64_decode("PGI+aGk8L2I+").unwrap(), b"<b>hi</b>");
        assert!(base64_decode("a$==").is_none());
    }
}
